//! Windows 原生 DXGI Desktop Duplication (`IDXGIOutputDuplication`) 屏幕采集器：
//! 支持多显示器切换、脏区检测与静态画面 0fps `Unchanged` 节能、硬件光标增量提取、
//! `DXGI_ERROR_ACCESS_LOST` 自动安全重建、同 GPU 共享设备纯显存（VRAM）零拷贝采集及 RAII 帧释放防泄漏。
//!
//! @author kongweiguang

use std::ptr;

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
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Resource,
            ID3D11Texture2D,
        },
        Dxgi::{
            Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_UNKNOWN,
            },
            CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL,
            DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIFactory1,
            IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
        },
    },
    core::Interface,
};

use crate::{
    capture::{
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

/// 内部抓取中间结果，用于统一 CPU 读回与纯 VRAM 零拷贝两条采集路径。
enum AcquiredStep<T> {
    Ready(T),
    Unchanged,
    AccessLost,
}

/// Windows DXGI Desktop Duplication 屏幕采集器。
pub struct DxgiScreenCapturer {
    pool: FrameBufferPool,
    selected_display_id: u16,
    shared_device: Option<ID3D11Device>,
    uses_shared_device: bool,
    device: Option<ID3D11Device>,
    context: Option<ID3D11DeviceContext>,
    duplication: Option<IDXGIOutputDuplication>,
    staging: Option<ID3D11Texture2D>,
    staging_width: u32,
    staging_height: u32,
    staging_format: DXGI_FORMAT,
    gpu_copy_cache: GpuCopyTextureCache,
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
    /// 同物理 GPU 适配器时直接共享设备实现真 VRAM 零拷贝采集；跨适配器时自动安全回退至目标适配器自建设备。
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
        let target_id = match display_id {
            Some(id) if bindings.iter().any(|b| b.info.id == id) => id,
            Some(id) => {
                return Err(AppError::NotFound(format!("未找到 DXGI 显示器 #{id}")));
            }
            None => bindings
                .iter()
                .find(|b| b.info.is_primary)
                .map_or(bindings[0].info.id, |b| b.info.id),
        };
        let mut capturer = Self {
            pool,
            selected_display_id: target_id,
            shared_device,
            uses_shared_device: false,
            device: None,
            context: None,
            duplication: None,
            staging: None,
            staging_width: 0,
            staging_height: 0,
            staging_format: DXGI_FORMAT_UNKNOWN,
            gpu_copy_cache: GpuCopyTextureCache::new(),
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

    /// 返回当前是否成功复用了外部传入的共享 `ID3D11Device`（同 GPU 零拷贝就绪）。
    pub fn is_sharing_encoder_device(&self) -> bool {
        self.uses_shared_device
    }

    /// 更换外部共享 `ID3D11Device` 并安全重建桌面复制会话（内部先释放旧 `IDXGIOutputDuplication` 再重建，
    /// 彻底避免双复制会话并存争用；仅在编码器因分辨率/格式变化实际重建设备时调用）。
    pub fn rebind_shared_device(
        &mut self,
        shared_device: Option<ID3D11Device>,
    ) -> Result<(), AppError> {
        self.shared_device = shared_device;
        self.init_duplication_for(self.selected_display_id)
    }

    /// 纯显存（VRAM）零拷贝抓取下一帧：在 GPU 内通过 `CopyResource` 复制到独立显存纹理并立即释放 DWM 帧，
    /// 彻底跳过 `staging` 纹理映射与 CPU 像素读回。
    pub fn capture_gpu_frame(&mut self, timeout_ms: u32) -> Result<GpuCaptureOutcome, AppError> {
        let step =
            self.acquire_and_process(timeout_ms, |this, desktop_tex, desc, dirty_rects| {
                let device = this
                    .device
                    .as_ref()
                    .ok_or_else(|| AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()))?
                    .clone();
                let gpu_tex = this.gpu_copy_cache.ensure(&device, desc)?;
                let context = this
                    .context
                    .as_ref()
                    .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;
                // SAFETY: 同设备 GPU 显存内 `CopyResource`，无 CPU `Map` 停顿。
                unsafe {
                    let dst_res: ID3D11Resource = gpu_tex.cast().map_err(|err| {
                        AppError::Media(format!("gpu_tex 转换 ID3D11Resource 失败：{err}"))
                    })?;
                    let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                        AppError::Media(format!("desktop_tex 转换 ID3D11Resource 失败：{err}"))
                    })?;
                    context.CopyResource(&dst_res, &src_res);
                }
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

    /// 主动释放全部 D3D11 / DXGI 句柄，为切换显示器或 `ACCESS_LOST` 重建做好准备。
    fn reset_duplication(&mut self) {
        self.staging = None;
        self.staging_width = 0;
        self.staging_height = 0;
        self.staging_format = DXGI_FORMAT_UNKNOWN;
        self.gpu_copy_cache.reset();
        self.duplication = None;
        self.context = None;
        self.device = None;
        self.uses_shared_device = false;
        self.has_presented_initial_frame = false;
    }

    /// 按目标 `display_id` 重新创建或复用共享 D3D11 设备与 `IDXGIOutputDuplication`。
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
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|err| AppError::Media(format!("查询 IDXGIOutput1 失败：{err}")))?;

            let mut bound = None;
            if let Some(shared) = &self.shared_device
                && device_matches_adapter(shared, &adapter)
                && let Ok(ctx) = shared.GetImmediateContext()
                && let Ok(dup) = output1.DuplicateOutput(shared)
            {
                bound = Some((shared.clone(), ctx, dup, true));
            }

            let (device, context, duplication, shared_flag) = match bound {
                Some(tuple) => tuple,
                None => {
                    let (dev, ctx) = create_adapter_d3d11_device(&adapter)?;
                    let dup = output1
                        .DuplicateOutput(&dev)
                        .map_err(|err| AppError::Media(format!("DuplicateOutput 失败：{err}")))?;
                    (dev, ctx, dup, false)
                }
            };

            self.selected_display_id = binding.info.id;
            self.device = Some(device);
            self.context = Some(context);
            self.duplication = Some(duplication);
            self.uses_shared_device = shared_flag;
            debug!(
                display_id = binding.info.id,
                width = binding.info.width,
                height = binding.info.height,
                shared_device = shared_flag,
                "DXGI Desktop Duplication 初始化完成"
            );
        }
        Ok(())
    }

    /// 公共抓取调度：获取下一桌面帧、提取光标与脏区、校验 BGRA8 格式并执行回调，保证 `ReleaseFrame` 严格配对。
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
                return Ok(AcquiredStep::Unchanged);
            }
            if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_INVALID_CALL {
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
        self.metadata.update_cursor(&duplication, &frame_info);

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

    /// 确保 CPU 可读 staging 纹理与当前桌面纹理尺寸及像素格式完全一致，稳态下零重复创建。
    fn ensure_staging_texture(
        &mut self,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        if let Some(existing) = &self.staging
            && self.staging_width == desc.Width
            && self.staging_height == desc.Height
            && self.staging_format == desc.Format
        {
            return Ok(existing.clone());
        }
        let device = self
            .device
            .as_ref()
            .ok_or_else(|| AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()))?;
        let mut staging_desc = *desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        staging_desc.MiscFlags = 0;
        staging_desc.MipLevels = 1;
        staging_desc.ArraySize = 1;

        let mut texture = None;
        // SAFETY: `device` 有效，`staging_desc` 字段均经合法填充。
        unsafe {
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut texture))
                .map_err(|err| AppError::Media(format!("创建 DXGI staging 纹理失败：{err}")))?;
        }
        let texture = texture
            .ok_or_else(|| AppError::Media("CreateTexture2D 返回空 staging 纹理".to_owned()))?;
        self.staging = Some(texture.clone());
        self.staging_width = desc.Width;
        self.staging_height = desc.Height;
        self.staging_format = desc.Format;
        Ok(texture)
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
        let step = self.acquire_and_process(timeout_ms, |this, desktop_tex, desc, dirty_rects| {
            let staging = this.ensure_staging_texture(desc)?;
            let context = this
                .context
                .as_ref()
                .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?;
            // SAFETY: GPU -> staging 拷贝并在读取后立即 Unmap，确保随后快速归还 DWM 帧。
            let (stride, data) = unsafe {
                let dst_res: ID3D11Resource = staging.cast().map_err(|err| {
                    AppError::Media(format!("staging 转换 ID3D11Resource 失败：{err}"))
                })?;
                let src_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                    AppError::Media(format!("desktop_tex 转换 ID3D11Resource 失败：{err}"))
                })?;
                context.CopyResource(&dst_res, &src_res);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                context
                    .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|err| AppError::Media(format!("映射 staging 纹理失败：{err}")))?;

                let row_bytes = (desc.Width as usize) * 4;
                let total_bytes = row_bytes * (desc.Height as usize);
                let src_pitch = mapped.RowPitch as usize;
                let src_base = mapped.pData.cast::<u8>();
                if src_base.is_null() || src_pitch < row_bytes {
                    context.Unmap(&dst_res, 0);
                    return Err(AppError::Media(format!(
                        "DXGI staging 纹理映射无效：null={}, row_pitch={src_pitch}, min={row_bytes}",
                        src_base.is_null()
                    )));
                }
                let mut pooled = this.pool.acquire_sized(total_bytes);
                let dst_slice = pooled.as_vec_mut();
                if src_pitch == row_bytes {
                    ptr::copy_nonoverlapping(src_base, dst_slice.as_mut_ptr(), total_bytes);
                } else {
                    for row in 0..desc.Height as usize {
                        ptr::copy_nonoverlapping(
                            src_base.add(row * src_pitch),
                            dst_slice.as_mut_ptr().add(row * row_bytes),
                            row_bytes,
                        );
                    }
                }
                context.Unmap(&dst_res, 0);
                (row_bytes as u32, pooled.into_vec())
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
