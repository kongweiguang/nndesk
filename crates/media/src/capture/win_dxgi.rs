//! Windows 原生 DXGI Desktop Duplication (`IDXGIOutput5::DuplicateOutput1` / `IDXGIOutput1`) 屏幕采集器：
//! 支持多显示器与 IddCx 虚拟屏切换、同 LUID 纯显存零拷贝与跨物理 GPU LUID Staging 快速上传、
//! `WAIT_TIMEOUT` 锁外主动让出 `5ms` 防硬编线程饥饿、首帧静止初始快照保底及 RAII 帧释放防泄漏。
//!
//! @author kongweiguang

use std::{thread, time::Duration};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DirtyRect, DisplayInfo, PixelFormat,
        ScreenCapturer,
    },
};
use tracing::{debug, warn};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
            ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB},
            CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL,
            DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1,
            IDXGIOutput, IDXGIOutputDuplication,
        },
    },
    core::Interface,
};

use crate::{
    capture::{
        win_dxgi_bridge::{
            CrossAdapterTextureBridge, StagingTextureCache, capture_gdi_desktop_snapshot_bgra,
            duplicate_output_prefer_v5, readback_desktop_via_staging,
            upload_bgra_frame_to_d3d11_texture,
        },
        win_dxgi_enum::{collect_output_bindings, now_unix_micros},
        win_dxgi_gpu::{
            DxgiMetadataExtractor, GpuCaptureOutcome, GpuCapturedFrame, GpuCopyTextureCache,
            create_adapter_d3d11_device, device_matches_adapter,
        },
    },
    frame_pool::FrameBufferPool,
};

pub use crate::capture::win_dxgi_enum::enumerate_dxgi_displays;
pub use crate::capture::win_dxgi_gpu::{
    GpuCaptureOutcome as DxgiGpuCaptureOutcome, GpuCapturedFrame as DxgiGpuCapturedFrame,
};

/// `AcquireNextFrame` 返回 `DXGI_ERROR_WAIT_TIMEOUT` 退出复制作用域后主动让出的休眠时间（5ms），
/// 消除采集线程高频轮询抢占 D3D11 `ID3D11DeviceContext` 非公平锁饿死同设备硬件编码线程。
const DXGI_WAIT_TIMEOUT_YIELD: Duration = Duration::from_millis(5);

/// RAII 帧释放守卫：无论抓取过程是否报错或提前返回，均保证调用 `ReleaseFrame` 绝不阻塞 DWM。
struct FrameReleaseGuard<'a> {
    duplication: &'a IDXGIOutputDuplication,
}

impl Drop for FrameReleaseGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: 该守卫仅在 `AcquireNextFrame` 成功后创建，按 DXGI 契约必须配对释放一次。
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }
}

/// 内部抓取中间结果，用于统一 CPU 读回与 VRAM 零拷贝/跨 LUID 上传两条采集路径。
enum AcquiredStep<T> {
    Ready(T),
    Unchanged,
    AccessLost,
}

/// Windows DXGI Desktop Duplication 屏幕采集器。
pub struct DxgiScreenCapturer {
    pool: FrameBufferPool,
    selected_display_id: u16,
    selected_display_info: DisplayInfo,
    shared_device: Option<ID3D11Device>,
    uses_shared_device: bool,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    duplication: Option<IDXGIOutputDuplication>,
    staging_cache: StagingTextureCache,
    gpu_copy_cache: GpuCopyTextureCache,
    cross_adapter_bridge: CrossAdapterTextureBridge,
    metadata: DxgiMetadataExtractor,
    has_presented_initial_frame: bool,
}

// SAFETY: `DxgiScreenCapturer` 仅由单一专用采集 OS 线程独占持有，且底层 D3D11 设备已开启多线程保护。
unsafe impl Send for DxgiScreenCapturer {}

impl DxgiScreenCapturer {
    /// 创建并初始化 DXGI 桌面复制采集器；`display_id` 为 `None` 时自动绑定主显示器。
    pub fn new(display_id: Option<u16>, pool: FrameBufferPool) -> Result<Self, AppError> {
        Self::new_with_device(display_id, pool, None)
    }

    /// 创建 DXGI 桌面复制采集器并尝试复用外部（如硬件编码器）的 `ID3D11Device`：
    /// 同物理 GPU LUID 时直接共享设备实现真 VRAM 零拷贝采集；跨适配器 LUID 时自动建桥安全上传至编码 GPU。
    pub fn new_with_device(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        shared_device: Option<ID3D11Device>,
    ) -> Result<Self, AppError> {
        let bindings = collect_output_bindings()?;
        if bindings.is_empty() {
            return Err(AppError::Media(
                "未检测到任何活跃的桌面 DXGI 显示器".to_owned(),
            ));
        }
        let target = match display_id {
            Some(id) => bindings
                .iter()
                .find(|b| b.info.id == id)
                .ok_or_else(|| AppError::NotFound(format!("未找到 DXGI 显示器 #{id}")))?,
            None => bindings
                .iter()
                .find(|b| b.info.is_primary)
                .unwrap_or(&bindings[0]),
        };
        let target_id = target.info.id;
        let mut capturer = Self {
            pool,
            selected_display_id: target_id,
            selected_display_info: target.info.clone(),
            shared_device,
            uses_shared_device: false,
            device: None,
            context: None,
            duplication: None,
            staging_cache: StagingTextureCache::new(),
            gpu_copy_cache: GpuCopyTextureCache::new(),
            cross_adapter_bridge: CrossAdapterTextureBridge::new(),
            metadata: DxgiMetadataExtractor::new(),
            has_presented_initial_frame: false,
        };
        capturer.init_duplication_for(target_id)?;
        Ok(capturer)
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
    ///   CPU 映射并 `UpdateSubresource` 快速上传至编码侧 GPU 纹理，彻底杜绝跨设备裸传 `ID3D11Texture2D` 黑屏或崩溃。
    pub fn capture_gpu_frame(&mut self, timeout_ms: u32) -> Result<GpuCaptureOutcome, AppError> {
        let step =
            self.acquire_and_process(timeout_ms, |this, desktop_tex, desc, dirty_rects| {
                let gpu_tex = match (&this.shared_device, this.uses_shared_device) {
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
                                AppError::Media(format!("dst_tex 转换 ID3D11Resource 失败：{err}"))
                            })?;
                            let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                                AppError::Media(format!(
                                    "desktop_tex 转换 ID3D11Resource 失败：{err}"
                                ))
                            })?;
                            context.CopyResource(&dst_res, &src_res);
                        }
                        dst_tex
                    }
                };

                Ok(GpuCapturedFrame {
                    display_id: this.selected_display_id,
                    width: desc.Width,
                    height: desc.Height,
                    texture: gpu_tex,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    cursor: this.metadata.take_pending_cursor(),
                })
            })?;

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

    /// 主动释放全部 D3D11 / DXGI 句柄，为切换显示器或 `ACCESS_LOST` 重建做好准备。
    fn reset_duplication(&mut self) {
        self.staging_cache.reset();
        self.gpu_copy_cache.reset();
        self.cross_adapter_bridge.reset();
        self.duplication = None;
        self.context = None;
        self.device = None;
        self.uses_shared_device = false;
        self.has_presented_initial_frame = false;
    }

    /// 按目标 `display_id` 重新创建或复用共享 D3D11 设备与 `IDXGIOutputDuplication`（优先 `DuplicateOutput1`）。
    fn init_duplication_for(&mut self, display_id: u16) -> Result<(), AppError> {
        self.reset_duplication();
        let bindings = collect_output_bindings()?;
        let binding = bindings
            .iter()
            .find(|b| b.info.id == display_id)
            .or_else(|| bindings.iter().find(|b| b.info.is_primary))
            .or_else(|| bindings.first())
            .ok_or_else(|| AppError::Media("无可用活跃 DXGI 显示输出".to_owned()))?;

        // SAFETY: 标准 Win32 DXGI 工厂枚举与 D3D11 设备初始化，全部返回值显式校验。
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
            let adapter: IDXGIAdapter1 = factory
                .EnumAdapters1(binding.adapter_index)
                .map_err(|err| AppError::Media(format!("EnumAdapters1 失败：{err}")))?;
            let output: IDXGIOutput = adapter
                .EnumOutputs(binding.output_index)
                .map_err(|err| AppError::Media(format!("EnumOutputs 失败：{err}")))?;

            let mut bound = None;
            if let Some(shared) = &self.shared_device
                && device_matches_adapter(shared, &adapter)
                && let Ok(ctx) = shared.GetImmediateContext()
                && let Ok(dup) = duplicate_output_prefer_v5(&output, shared)
            {
                bound = Some((shared.clone(), ctx, dup, true));
            }

            let (device, context, duplication, shared_flag) = match bound {
                Some(tuple) => tuple,
                None => {
                    let (dev, ctx) = create_adapter_d3d11_device(&adapter)?;
                    let dup = duplicate_output_prefer_v5(&output, &dev)?;
                    (dev, ctx, dup, false)
                }
            };

            if self.selected_display_id != binding.info.id {
                self.metadata.reset_for_display_change();
            }
            self.selected_display_id = binding.info.id;
            self.selected_display_info = binding.info.clone();
            self.device = Some(device);
            self.context = Some(context);
            self.duplication = Some(duplication);
            self.uses_shared_device = shared_flag;
            debug!(
                display_id = binding.info.id,
                model_name = ?binding.info.model_name,
                width = binding.info.width,
                height = binding.info.height,
                is_virtual = binding.info.is_virtual,
                shared_device = shared_flag,
                "DXGI Desktop Duplication 初始化完成"
            );
        }
        Ok(())
    }

    /// 公共抓取调度：获取下一桌面帧、提取光标与脏区、校验 BGRA8 格式并执行回调；
    /// 当遇到 `DXGI_ERROR_WAIT_TIMEOUT` 时先退出 `duplication` 作用域再主动让出 `5ms`，防止饿死同设备硬编线程。
    fn acquire_and_process<T, F>(
        &mut self,
        timeout_ms: u32,
        on_frame: F,
    ) -> Result<AcquiredStep<T>, AppError>
    where
        F: FnOnce(
            &mut Self,
            &ID3D11Texture2D,
            &D3D11_TEXTURE2D_DESC,
            Vec<DirtyRect>,
        ) -> Result<T, AppError>,
    {
        if self.duplication.is_none()
            && let Err(err) = self.init_duplication_for(self.selected_display_id)
        {
            warn!("DXGI 重建尚未就绪：{err}");
            return Ok(AcquiredStep::AccessLost);
        }
        let duplication = match &self.duplication {
            Some(dup) => dup.clone(),
            None => return Ok(AcquiredStep::AccessLost),
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut desktop_resource = None;
        // SAFETY: `AcquireNextFrame` 成功返回后立即由 `FrameReleaseGuard` 托管释放。
        let acquire_res = unsafe {
            duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_resource)
        };

        if let Err(err) = acquire_res {
            let code = err.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                drop(duplication);
                self.metadata
                    .poll_os_cursor_on_timeout(&self.selected_display_info);
                thread::sleep(DXGI_WAIT_TIMEOUT_YIELD);
                return Ok(AcquiredStep::Unchanged);
            }
            if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_INVALID_CALL {
                drop(duplication);
                warn!("DXGI 桌面复制句柄失效 ({code:?})，准备安全重建");
                self.reset_duplication();
                let _ = self.init_duplication_for(self.selected_display_id);
                return Ok(AcquiredStep::AccessLost);
            }
            return Err(AppError::Media(format!(
                "DXGI AcquireNextFrame 失败：{err}"
            )));
        }

        let _release_guard = FrameReleaseGuard {
            duplication: &duplication,
        };
        let disp_snapshot = self.selected_display_info.clone();
        self.metadata
            .update_cursor(&duplication, &frame_info, &disp_snapshot);

        if self.has_presented_initial_frame
            && frame_info.LastPresentTime == 0
            && frame_info.AccumulatedFrames == 0
        {
            return Ok(AcquiredStep::Unchanged);
        }

        let Some(resource) = desktop_resource else {
            return Ok(AcquiredStep::Unchanged);
        };
        let desktop_tex: ID3D11Texture2D = resource.cast().map_err(|err| {
            AppError::Media(format!("DXGI 桌面资源转换 ID3D11Texture2D 失败：{err}"))
        })?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `desktop_tex` 有效。
        unsafe { desktop_tex.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "DXGI 桌面纹理格式 {:?} 非 BGRA8，拒绝误解析",
                desc.Format
            )));
        }

        let dirty_rects =
            self.metadata
                .extract_dirty_rects(&duplication, &frame_info, desc.Width, desc.Height);
        let value = on_frame(self, &desktop_tex, &desc, dirty_rects)?;
        self.has_presented_initial_frame = true;
        Ok(AcquiredStep::Ready(value))
    }

    /// 确保采集设备侧的 CPU 可读 staging 纹理与当前桌面纹理尺寸及像素格式完全一致。
    fn ensure_staging_texture(
        &mut self,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let device = self
            .device
            .as_ref()
            .ok_or_else(|| AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()))?;
        self.staging_cache.ensure(device, desc)
    }
}

impl ScreenCapturer for DxgiScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        enumerate_dxgi_displays()
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.init_duplication_for(display_id)
    }

    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let step =
            self.acquire_and_process(timeout_ms, |this, desktop_tex, desc, dirty_rects| {
                let staging = this.ensure_staging_texture(desc)?;
                let context = this
                    .context
                    .as_ref()
                    .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;
                // SAFETY: 同设备 GPU -> staging 拷贝并在读取后立即 Unmap，快速归还 DWM 帧。
                let (stride, data) = unsafe {
                    readback_desktop_via_staging(context, desktop_tex, &staging, desc, &this.pool)?
                };

                Ok(CapturedFrame {
                    display_id: this.selected_display_id,
                    width: desc.Width,
                    height: desc.Height,
                    stride,
                    pixel_format: PixelFormat::Bgra8,
                    capture_timestamp_us: now_unix_micros(),
                    dirty_rects,
                    data,
                    cursor: this.metadata.take_pending_cursor(),
                })
            })?;

        Ok(match step {
            AcquiredStep::Ready(frame) => CaptureOutcome::Frame(frame),
            AcquiredStep::Unchanged => CaptureOutcome::Unchanged,
            AcquiredStep::AccessLost => CaptureOutcome::AccessLost,
        })
    }

    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        self.metadata.take_pending_cursor()
    }
}
