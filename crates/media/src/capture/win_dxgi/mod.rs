//! Windows 原生 DXGI Desktop Duplication (`IDXGIOutput5::DuplicateOutput1` / `IDXGIOutput1`) 屏幕采集器：
//! 支持多显示器与 IddCx 虚拟屏切换、同 LUID 纯显存零拷贝与跨物理 GPU LUID Staging 快速上传、
//! `WAIT_TIMEOUT` 锁外主动让出 `2ms` 防硬编线程饥饿、首帧静止初始快照保底及 RAII 帧释放防泄漏。
//!
//! @author kongweiguang

mod frame_loop;
mod identity;
mod init;

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DisplayInfo, PixelFormat, ScreenCapturer,
    },
};
use nndesk_domain::CursorCaptureMode;
use windows::{
    Win32::Graphics::{
        Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Resource},
        Dxgi::{IDXGIOutput, IDXGIOutputDuplication},
    },
    core::Interface,
};

use self::frame_loop::AcquiredStep;
pub use self::identity::{
    MAX_DXGI_REOPEN_ATTEMPTS, resolve_reopened_dxgi_binding_with_retry,
    select_dxgi_binding_index_for_device, select_dxgi_output_index,
    should_defer_dxgi_startup_recovery, should_defer_dxgi_startup_recovery_for_hresult,
    validate_reopened_dxgi_output_desc,
};
pub use crate::capture::win_dxgi_enum::enumerate_dxgi_displays;
pub use crate::capture::win_dxgi_gpu::{
    GpuCaptureOutcome as DxgiGpuCaptureOutcome, GpuCapturedFrame as DxgiGpuCapturedFrame,
};
use crate::{
    capture::{
        rotation::DisplayRotation,
        win_dxgi_bridge::{
            CrossAdapterTextureBridge, StagingTextureCache, capture_gdi_desktop_snapshot_bgra,
            readback_desktop_via_staging, upload_bgra_frame_to_d3d11_texture,
        },
        win_dxgi_enum::{enumerate_canonical_windows_displays_with_fallback, now_unix_micros},
        win_dxgi_gpu::{
            DxgiMetadataExtractor, GpuCaptureOutcome, GpuCapturedFrame, GpuCopyTextureCache,
        },
        win_dxgi_hdr::DxgiHdrToSdrConverter,
        win_dxgi_rotate::DxgiRotationConverter,
    },
    frame_pool::FrameBufferPool,
};

/// Windows DXGI Desktop Duplication 屏幕采集器。
pub struct DxgiScreenCapturer {
    pool: FrameBufferPool,
    selected_display_id: u16,
    selected_display_info: DisplayInfo,
    shared_device: Option<ID3D11Device>,
    uses_shared_device: bool,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    output: Option<IDXGIOutput>,
    output_device_name: [u16; 32],
    duplication: Option<IDXGIOutputDuplication>,
    hdr_converter: Option<DxgiHdrToSdrConverter>,
    rotation: DisplayRotation,
    rotation_converter: Option<DxgiRotationConverter>,
    rotation_gpu_unavailable: bool,
    staging_cache: StagingTextureCache,
    gpu_copy_cache: GpuCopyTextureCache,
    cross_adapter_bridge: CrossAdapterTextureBridge,
    metadata: DxgiMetadataExtractor,
    cursor_capture_mode: CursorCaptureMode,
    has_presented_initial_frame: bool,
    last_wake_at: Option<Instant>,
}

// SAFETY: `DxgiScreenCapturer` 仅由单一专用采集 OS 线程独占持有，且底层 D3D11 设备已开启多线程保护。
unsafe impl Send for DxgiScreenCapturer {}

impl DxgiScreenCapturer {
    /// 返回当前真实光标形态；DXGI 视频不烘焙光标，因此只可能为 `Separate` 或 `Excluded`。
    pub const fn cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor_capture_mode
    }

    /// 热切换光标元数据；`Embedded` 请求诚实降级为 `Separate`，`Excluded` 立即清空待发观察。
    pub fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        let actual = if mode == CursorCaptureMode::Excluded {
            CursorCaptureMode::Excluded
        } else {
            CursorCaptureMode::Separate
        };
        self.cursor_capture_mode = actual;
        self.metadata
            .set_cursor_capture_enabled(actual == CursorCaptureMode::Separate);
        Ok(actual)
    }

    /// 返回当前采集器绑定的 `ID3D11Device`，供外部核验是否与编码器同设备。
    pub fn d3d11_device(&self) -> Option<&ID3D11Device> {
        self.device.as_ref()
    }

    /// 返回当前是否成功复用了外部传入的共享 `ID3D11Device`（同 GPU LUID 零拷贝就绪）。
    pub fn is_sharing_encoder_device(&self) -> bool {
        self.uses_shared_device
    }

    /// 返回当前选中显示器的最新拓扑描述。
    pub fn selected_display_info(&self) -> &DisplayInfo {
        &self.selected_display_info
    }

    /// 更换外部共享 `ID3D11Device` 并安全重建桌面复制会话（内部先释放旧 `IDXGIOutputDuplication` 再重建）。
    pub fn rebind_shared_device(
        &mut self,
        shared_device: Option<ID3D11Device>,
    ) -> Result<(), AppError> {
        self.shared_device = shared_device;
        self.init_duplication_for(self.selected_display_id)
    }

    /// 抓取下一帧供硬件编码器消费的 GPU 纹理：
    /// - 当采集适配器与编码器适配器 **LUID 相同**（或未绑定外部编码设备）时，执行同设备 VRAM `CopyResource` 零拷贝；
    /// - 当 **跨物理 GPU LUID**（如虚拟屏落在核显/IddCx 而硬编在独显）时，自动经采集侧持久化 Staging Texture
    ///   CPU 映射并 `UpdateSubresource` 快速上传至编码侧 GPU 纹理，彻底杜绝跨设备裸传 `ID3D11Texture2D` 黑屏或崩溃；
    /// - 旋转帧先恢复 upright 方向，GPU 失败时读回并 CPU 旋转，两种路径最终都进入四槽环，不把转换器单目标直接交给异步编码器。
    pub fn capture_gpu_frame(&mut self, timeout_ms: u32) -> Result<GpuCaptureOutcome, AppError> {
        let step = self.acquire_and_process(
            timeout_ms,
            |this, desktop_tex, desc, dirty_rects, needs_cpu_rotation| {
                let mut output_desc = *desc;
                let gpu_tex = if needs_cpu_rotation {
                    let (width, height, stride, data) =
                        this.readback_rotated_cpu(desktop_tex, desc)?;
                    output_desc.Width = width;
                    output_desc.Height = height;
                    // 与 GPU 转换器一致保留源 UNORM/UNORM_SRGB 格式，环池也按格式隔离，避免回退时中途变格式。
                    let uploaded = match (&this.shared_device, this.uses_shared_device) {
                        (Some(enc_dev), false) => {
                            let enc_dev = enc_dev.clone();
                            this.cross_adapter_bridge.upload_rotated_bgra(
                                &enc_dev,
                                &output_desc,
                                &data,
                                stride,
                            )
                        }
                        _ => (|| {
                            let device = this
                                .device
                                .as_ref()
                                .ok_or_else(|| {
                                    AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned())
                                })?
                                .clone();
                            let context = this
                                .context
                                .as_ref()
                                .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?
                                .clone();
                            this.gpu_copy_cache.upload_bgra(
                                &device,
                                &context,
                                &output_desc,
                                &data,
                                stride,
                            )
                        })(),
                    };
                    // 无论上传成功或失败，同步调用结束后都必须归还池化字节。
                    this.pool.recycle(data);
                    uploaded?
                } else {
                    match (&this.shared_device, this.uses_shared_device) {
                        (Some(enc_dev), false) => {
                            let enc_dev = enc_dev.clone();
                            let staging = this.ensure_staging_texture(desc)?;
                            let capture_ctx = this
                                .context
                                .as_ref()
                                .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?
                                .clone();
                            this.cross_adapter_bridge.transfer_via_staging(
                                &capture_ctx,
                                desktop_tex,
                                &staging,
                                desc,
                                &enc_dev,
                            )?
                        }
                        _ => {
                            let device = this
                                .device
                                .as_ref()
                                .ok_or_else(|| {
                                    AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned())
                                })?
                                .clone();
                            let dst_tex = this.gpu_copy_cache.ensure(&device, desc)?;
                            let context = this
                                .context
                                .as_ref()
                                .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;
                            // SAFETY: 同物理 GPU 设备显存内 `CopyResource`，无 CPU `Map` 停顿。
                            unsafe {
                                let dst_res: ID3D11Resource = dst_tex.cast().map_err(|err| {
                                    AppError::Media(format!(
                                        "dst_tex 转换 ID3D11Resource 失败：{err}"
                                    ))
                                })?;
                                let src_res: ID3D11Resource =
                                    desktop_tex.cast().map_err(|err| {
                                        AppError::Media(format!(
                                            "desktop_tex 转换 ID3D11Resource 失败：{err}"
                                        ))
                                    })?;
                                context.CopyResource(&dst_res, &src_res);
                            }
                            dst_tex
                        }
                    }
                };

                Ok(GpuCapturedFrame {
                    display_id: this.selected_display_id,
                    width: output_desc.Width,
                    height: output_desc.Height,
                    texture: gpu_tex,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    cursor: this.metadata.take_pending_cursor(),
                })
            },
        )?;

        Ok(match step {
            AcquiredStep::Ready(frame) => GpuCaptureOutcome::Frame(frame),
            AcquiredStep::Unchanged => GpuCaptureOutcome::Unchanged,
            AcquiredStep::AccessLost => GpuCaptureOutcome::AccessLost,
        })
    }

    /// 在启动、切屏或 `AccessLost` 重建后首帧即遭遇 `WAIT_TIMEOUT` 时，立即合成桌面初始快照并上传至编码侧 GPU 纹理，
    /// 确保被控端在绝对静止桌面上也能 `0ms` 立即产出带内联 `VPS/SPS/PPS` 的首帧或恢复 IDR。
    pub fn capture_initial_gpu_snapshot(&mut self) -> Result<GpuCapturedFrame, AppError> {
        let cpu_frame = capture_gdi_desktop_snapshot_bgra(&self.selected_display_info, &self.pool);
        let target_device = self
            .shared_device
            .as_ref()
            .or(self.device.as_ref())
            .ok_or_else(|| AppError::Media("DXGI 采集器尚未持有可用 D3D11 设备".to_owned()))?
            .clone();
        let tex = upload_bgra_frame_to_d3d11_texture(&target_device, &cpu_frame);
        let capture_timestamp_us = cpu_frame.capture_timestamp_us;
        let width = cpu_frame.width;
        let height = cpu_frame.height;
        self.pool.recycle(cpu_frame.data);
        let texture = tex?;
        self.metadata
            .poll_os_cursor_on_timeout(&self.selected_display_info);
        Ok(GpuCapturedFrame {
            display_id: self.selected_display_id,
            width,
            height,
            texture,
            capture_timestamp_us,
            dirty_rects: Vec::new(),
            cursor: self.metadata.take_pending_cursor(),
        })
    }

    /// 抓取当前选中显示器的 CPU 内存桌面初始快照（供非 VRAM 通用管线首帧 `WAIT_TIMEOUT` 保底使用）。
    pub fn capture_initial_cpu_snapshot(&mut self) -> CapturedFrame {
        let mut frame = capture_gdi_desktop_snapshot_bgra(&self.selected_display_info, &self.pool);
        self.metadata
            .poll_os_cursor_on_timeout(&self.selected_display_info);
        frame.cursor = self.metadata.take_pending_cursor();
        frame
    }

    /// 主动释放全部 D3D11 / DXGI 句柄并复位旋转状态，为切换显示器或 `ACCESS_LOST` 重建做好准备。
    pub(super) fn reset_duplication(&mut self) {
        self.hdr_converter = None;
        self.rotation = DisplayRotation::Identity;
        self.rotation_converter = None;
        self.rotation_gpu_unavailable = false;
        self.staging_cache.reset();
        self.gpu_copy_cache.reset();
        self.cross_adapter_bridge.reset();
        self.duplication = None;
        self.output = None;
        self.context = None;
        self.device = None;
        self.uses_shared_device = false;
        self.has_presented_initial_frame = false;
    }

    /// 显式切换目标显示器前清空旧输出名身份，确保后续初始化优先采用调用方给定 `display_id`。
    pub(super) fn clear_output_identity(&mut self) {
        self.output_device_name = [0; 32];
    }

    /// 按目标 `display_id` 重新创建或复用共享 D3D11 设备与 `IDXGIOutputDuplication`（优先 `DuplicateOutput1`）。
    fn init_duplication_for(&mut self, display_id: u16) -> Result<(), AppError> {
        self.init_duplication_for_detailed(display_id, false, None)
            .map_err(|err| err.error)
    }

    /// 按显式 `(display_id, device_name)` 精确切换 DXGI 输出；目标缺失或设备名为空时保留原复制会话不破坏。
    pub fn select_display_for_device(
        &mut self,
        display_id: u16,
        device_name: &str,
    ) -> Result<(), AppError> {
        self.init_duplication_for_detailed(display_id, true, Some(device_name))
            .map_err(|err| err.error)
    }
}

impl ScreenCapturer for DxgiScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(enumerate_canonical_windows_displays_with_fallback())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.init_duplication_for_detailed(display_id, true, None)
            .map_err(|err| err.error)
    }

    fn select_display_for_device(
        &mut self,
        display_id: u16,
        device_name: &str,
    ) -> Result<(), AppError> {
        DxgiScreenCapturer::select_display_for_device(self, display_id, device_name)
    }

    /// 返回 upright 宽高、脏区和 BGRA 字节；仅 GPU 旋转不可用时额外执行池化 CPU 旋转。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let step = self.acquire_and_process(
            timeout_ms,
            |this, desktop_tex, desc, dirty_rects, needs_cpu_rotation| {
                let (width, height, stride, data) = if needs_cpu_rotation {
                    this.readback_rotated_cpu(desktop_tex, desc)?
                } else {
                    let staging = this.ensure_staging_texture(desc)?;
                    let context = this
                        .context
                        .as_ref()
                        .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;
                    // SAFETY: 同设备 GPU -> staging 拷贝并在读取后立即 Unmap，快速归还 DWM 帧。
                    let (stride, data) = unsafe {
                        readback_desktop_via_staging(
                            context,
                            desktop_tex,
                            &staging,
                            desc,
                            &this.pool,
                        )?
                    };
                    (desc.Width, desc.Height, stride, data)
                };

                Ok(CapturedFrame {
                    display_id: this.selected_display_id,
                    width,
                    height,
                    stride,
                    pixel_format: PixelFormat::Bgra8,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    data,
                    cursor: this.metadata.take_pending_cursor(),
                })
            },
        )?;

        Ok(match step {
            AcquiredStep::Ready(frame) => CaptureOutcome::Frame(frame),
            AcquiredStep::Unchanged => CaptureOutcome::Unchanged,
            AcquiredStep::AccessLost => CaptureOutcome::AccessLost,
        })
    }

    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.metadata.take_pending_cursor()
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some("DXGI")
    }

    /// 返回当前 DXGI 采集器绑定的真实 Windows GDI 设备名，供切屏确认防 ID 重编号误判。
    fn active_display_device_name(&self) -> Option<&str> {
        Some(self.selected_display_info().name.as_str())
    }

    /// 返回当前 DXGI 采集器实际选中的显示器 ID，供回滚提交重编号后的真实 ID。
    fn selected_display_id(&self) -> Option<u16> {
        Some(self.selected_display_id)
    }

    /// 返回 DXGI 实际光标元数据形态。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        DxgiScreenCapturer::cursor_capture_mode(self)
    }

    /// 应用光标形态并返回真实值，不假装支持视频内嵌光标。
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        DxgiScreenCapturer::set_cursor_capture_mode(self, mode)
    }

    /// 仅释放 `IDXGIOutputDuplication` 租约而保留 D3D11 设备、上下文及输出身份，以便同屏替代管线合法接管独占复制权。
    fn suspend_capture_lease(&mut self) -> Result<(), AppError> {
        self.duplication = None;
        Ok(())
    }

    /// 若租约已释放则按当前选中的输出身份重建 `IDXGIOutputDuplication`；已在持有态时幂等返回。
    fn resume_capture_lease(&mut self) -> Result<(), AppError> {
        if self.duplication.is_some() {
            return Ok(());
        }
        self.init_duplication_for(self.selected_display_id)
    }
}
