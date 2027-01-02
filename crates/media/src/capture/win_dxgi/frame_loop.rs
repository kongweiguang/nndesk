//! Windows DXGI 帧获取调度、HDR 线性归一化降级、GPU/CPU 旋转回退与 Staging 缓冲管理子模块。
//!
//! 拆离自 `win_dxgi.rs` 以隔离热路径抓取状态机与会话初始化流程，确保各模块 `<500` 行。
//!
//! @author kongweiguang

use std::{
    thread,
    time::{Duration, Instant},
};

use nndesk_application::{AppError, ports::media::DirtyRect};
use tracing::{debug, info, warn};
use windows::{
    Win32::Graphics::{
        Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Texture2D},
        Dxgi::{
            Common::{
                DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_R16G16B16A16_FLOAT,
            },
            DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIOutputDuplication,
        },
    },
    core::Interface,
};

use super::{
    DxgiScreenCapturer,
    identity::query_display_rotation,
};
use crate::capture::{
    hdr_policy::should_mark_hdr_tonemap_unavailable,
    rotation::{DisplayRotation, rotate_bgra_cpu, rotated_dimensions},
    win_desktop_wake::{
        is_deterministic_dxgi_unsupported_hresult, is_transient_dxgi_capture_hresult,
        should_trigger_wake_pulse, wake_windows_display,
    },
    win_dxgi_bridge::{duplicate_output_bgra_only, readback_desktop_via_staging},
    win_dxgi_hdr::{DxgiHdrToSdrConverter, HdrTonemapError, mark_hdr_tonemap_unavailable},
    win_dxgi_rotate::DxgiRotationConverter,
};

/// `AcquireNextFrame` 返回 `DXGI_ERROR_WAIT_TIMEOUT` 退出复制作用域后主动让出的休眠时间（2ms），
/// 配合媒体线程 1ms 高精度定时器，既消除高频空转抢占 D3D11 锁饿死硬编线程，又把动静切换首帧响应缩短至 ~2ms。
const DXGI_WAIT_TIMEOUT_YIELD: Duration = Duration::from_millis(2);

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
pub(super) enum AcquiredStep<T> {
    Ready(T),
    Unchanged,
    AccessLost,
}

/// 连续 `AccessLost` / 桌面切换期间触发显示器唤醒脉冲的最小冷却间隔，防高频重复注入。
const RUNTIME_WAKE_COOLDOWN: Duration = Duration::from_secs(1);


impl DxgiScreenCapturer {
    /// 公共抓取调度：获取桌面帧、提取光标与 upright 脏区，并在需要时执行 GPU 旋转。
    ///
    /// 最后的布尔值仅标记 GPU 不可用时的 CPU 回退；Identity 帧保持原有零额外变换快速路径。
    pub(super) fn acquire_and_process<T, F>(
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
            bool,
        ) -> Result<T, AppError>,
    {
        if self.duplication.is_none()
            && let Err(err) =
                self.init_duplication_for_detailed(self.selected_display_id, false, None)
        {
            // 只有瞬态桌面访问/切换错误才退避重试；其余任何初始化错误都必须向上抛出，
            // 避免 `E_INVALIDARG` 等致命失败被伪装成 `AccessLost` 无限空转。
            let transient = err
                .hresult
                .map_or(err.recoverable, is_transient_dxgi_capture_hresult);
            if !transient {
                warn!(
                    error = %err.error,
                    "DXGI 重建遇到不可恢复错误，停止延迟恢复循环并交由上层降级或终止"
                );
                return Err(err.error);
            }
            let now = Instant::now();
            if should_trigger_wake_pulse(self.last_wake_at, now, RUNTIME_WAKE_COOLDOWN) {
                let _ = wake_windows_display();
                self.last_wake_at = Some(now);
            }
            debug!(
                "DXGI 重建尚未就绪，退避 50ms 等待桌面过渡完成：{}",
                err.error
            );
            thread::sleep(Duration::from_millis(50));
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
            if is_transient_dxgi_capture_hresult(code.0) {
                drop(duplication);
                warn!("DXGI 桌面复制句柄失效或桌面切换 ({code:?})，准备切桌面并安全重建");
                self.reset_duplication();
                let now = Instant::now();
                if should_trigger_wake_pulse(self.last_wake_at, now, RUNTIME_WAKE_COOLDOWN) {
                    let _ = wake_windows_display();
                    self.last_wake_at = Some(now);
                }
                if let Err(init_err) =
                    self.init_duplication_for_detailed(self.selected_display_id, false, None)
                {
                    let transient_init = init_err
                        .hresult
                        .map_or(init_err.recoverable, is_transient_dxgi_capture_hresult);
                    if !transient_init {
                        warn!(
                            error = %init_err.error,
                            "DXGI 重建遇到不可恢复错误，停止恢复循环并交由上层降级或终止"
                        );
                        return Err(init_err.error);
                    }
                }
                return Ok(AcquiredStep::AccessLost);
            }
            drop(duplication);
            self.reset_duplication();
            if is_deterministic_dxgi_unsupported_hresult(code.0) {
                warn!(
                    error = ?code,
                    "DXGI AcquireNextFrame 返回确定性不支持错误，停止恢复循环并交由上层降级 GDI"
                );
                return Err(AppError::Media(format!(
                    "DXGI AcquireNextFrame 不支持当前桌面复制：{err}"
                )));
            }
            warn!(
                error = ?code,
                "DXGI AcquireNextFrame 返回不可恢复错误，停止恢复循环并交由上层处理"
            );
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
        if !self.has_presented_initial_frame {
            info!(
                format = ?desc.Format,
                width = desc.Width,
                height = desc.Height,
                "DXGI 首帧桌面纹理格式已确认"
            );
        }

        let mut effective_tex = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            match self.tonemap_hdr_frame(&desktop_tex, &desc) {
                Ok((converted_tex, converted_desc)) => {
                    desc = converted_desc;
                    converted_tex
                }
                Err(hdr_err) => {
                    // 必须先释放当前已获取帧与 duplication 克隆，再重建 BGRA8 桌面复制会话。
                    drop(desktop_tex);
                    drop(_release_guard);
                    drop(duplication);
                    return self.abandon_hdr_tonemap(hdr_err);
                }
            }
        } else {
            if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            {
                return Err(AppError::Media(format!(
                    "DXGI 桌面纹理格式 {:?} 非 BGRA8/FP16，拒绝误解析",
                    desc.Format
                )));
            }
            // 若输出已切回普通 BGRA8 桌面，及时释放闲置的 HDR 渲染目标纹理，避免无谓显存驻留。
            self.hdr_converter = None;
            desktop_tex
        };

        // 脏区必须在纹理旋转前按原始宽高裁剪，再统一变换到 upright 坐标。
        let dirty_rects = self.metadata.extract_dirty_rects(
            &duplication,
            &frame_info,
            desc.Width,
            desc.Height,
            self.rotation,
        );
        let mut needs_cpu_rotation =
            self.rotation != DisplayRotation::Identity && self.rotation_gpu_unavailable;
        if self.rotation != DisplayRotation::Identity && !self.rotation_gpu_unavailable {
            match self.rotate_gpu_frame(&effective_tex, &desc) {
                Ok((rotated_tex, rotated_desc)) => {
                    effective_tex = rotated_tex;
                    desc = rotated_desc;
                }
                Err(error) => {
                    warn!(
                        error = %error,
                        rotation = ?self.rotation,
                        "DXGI GPU 旋转不可用，本帧及后续帧透明改用 CPU 保序旋转"
                    );
                    self.rotation_gpu_unavailable = true;
                    self.rotation_converter = None;
                    needs_cpu_rotation = true;
                }
            }
        }
        let value = on_frame(self, &effective_tex, &desc, dirty_rects, needs_cpu_rotation)?;
        self.has_presented_initial_frame = true;
        Ok(AcquiredStep::Ready(value))
    }

    /// 惰性创建 GPU 旋转器；初始化或绘制错误交由统一调度层标记并切入 CPU 回退。
    fn rotate_gpu_frame(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), AppError> {
        if self.rotation_converter.is_none() {
            let device = self
                .device
                .as_ref()
                .ok_or_else(|| AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()))?
                .clone();
            let context = self
                .context
                .as_ref()
                .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?
                .clone();
            self.rotation_converter = Some(DxgiRotationConverter::new(device, context)?);
        }
        let rotation = self.rotation;
        self.rotation_converter
            .as_mut()
            .ok_or_else(|| AppError::Media("DXGI 旋转转换器未就绪".to_owned()))?
            .rotate(source, desc, rotation)
    }

    /// GPU 失败时读回原始桌面并旋转到池化缓冲，返回 upright 宽高、紧凑步长和字节。
    ///
    /// 所有尺寸计算先于读回完成；原始 Vec 在旋转结果出来后无论成败都归还池，目标 PooledBuffer 由 RAII 回收。
    pub(super) fn readback_rotated_cpu(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(u32, u32, u32, Vec<u8>), AppError> {
        let (width, height) = rotated_dimensions(desc.Width, desc.Height, self.rotation);
        let dst_stride = width
            .checked_mul(4)
            .ok_or_else(|| AppError::Media("CPU 旋转目标步长溢出".to_owned()))?;
        let dst_len = (dst_stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| AppError::Media("CPU 旋转目标缓冲长度溢出".to_owned()))?;
        let staging = self.ensure_staging_texture(desc)?;
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| AppError::Media("DXGI 采集上下文缺失".to_owned()))?
            .clone();
        // SAFETY: 原始纹理与 staging 同设备，读回函数负责 Map/Unmap 和行步长处理。
        let (src_stride, src_data) =
            unsafe { readback_desktop_via_staging(&context, source, &staging, desc, &self.pool)? };
        let mut pooled = self.pool.acquire_sized(dst_len);
        let result = rotate_bgra_cpu(
            &src_data,
            src_stride as usize,
            desc.Width,
            desc.Height,
            self.rotation,
            pooled.as_vec_mut(),
            dst_stride as usize,
        );
        self.pool.recycle(src_data);
        result?;
        Ok((width, height, dst_stride, pooled.into_vec()))
    }

    /// 惰性初始化并将 `R16G16B16A16_FLOAT`（HDR / WCG scRGB）桌面纹理归一化渲染为 `B8G8R8A8_UNORM`。
    fn tonemap_hdr_frame(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), HdrTonemapError> {
        if self.hdr_converter.is_none() {
            let device = self
                .device
                .as_ref()
                .ok_or_else(|| HdrTonemapError {
                    kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                    error: AppError::Media("DXGI 采集器尚未初始化 D3D11 设备".to_owned()),
                })?
                .clone();
            let context = self
                .context
                .as_ref()
                .ok_or_else(|| HdrTonemapError {
                    kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                    error: AppError::Media("DXGI 采集上下文缺失".to_owned()),
                })?
                .clone();
            let output = self.output.as_ref().ok_or_else(|| HdrTonemapError {
                kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                error: AppError::Media("DXGI 输出句柄缺失，无法初始化 HDR 归一化".to_owned()),
            })?;
            let converter =
                DxgiHdrToSdrConverter::new(device, context, output, self.output_device_name)?;
            self.hdr_converter = Some(converter);
        }
        match self.hdr_converter.as_mut() {
            Some(converter) => converter.convert(source, desc),
            None => Err(HdrTonemapError {
                kind: crate::capture::hdr_policy::HdrTonemapFailureKind::DeviceScoped,
                error: AppError::Media("HDR 归一化转换器未就绪".to_owned()),
            }),
        }
    }

    /// 当 HDR 着色器初始化或渲染失败时安全丢弃转换器并原地重建纯 BGRA8 桌面复制会话：
    /// - 永久性故障（如缺少 `d3dcompiler_47.dll`）同步置位进程级禁用标记，避免后续采集器重复踩坑；
    /// - 重建成功返回 `Unchanged` 让下一帧无缝切入 BGRA8，重建失败则重置会话交由上层 `AccessLost` 恢复。
    fn abandon_hdr_tonemap<T>(
        &mut self,
        err: HdrTonemapError,
    ) -> Result<AcquiredStep<T>, AppError> {
        let permanent = should_mark_hdr_tonemap_unavailable(err.kind);
        if permanent {
            mark_hdr_tonemap_unavailable();
        }
        warn!(
            permanent,
            error = %err.error,
            "DXGI HDR 归一化失败，降级重建纯 BGRA8 桌面复制会话"
        );
        self.hdr_converter = None;
        self.duplication = None;

        if let (Some(output), Some(device)) = (self.output.clone(), self.device.clone()) {
            // SAFETY: 当前已先释放旧 `duplication`，可在同设备与输出上重建纯 BGRA8 桌面复制。
            match unsafe { duplicate_output_bgra_only(&output, &device) } {
                Ok(new_dup) => {
                    let rotation = unsafe { output.GetDesc() }
                        .map_err(|err| {
                            AppError::Media(format!("HDR 降级后读取输出描述失败：{err}"))
                        })
                        .and_then(|desc| query_display_rotation(&new_dup, &desc));
                    match rotation {
                        Ok(rotation) => {
                            self.rotation = rotation;
                            self.rotation_converter = None;
                            self.duplication = Some(new_dup);
                            // 重建后重置首帧门控与光标形状指纹，避免静止桌面新会话首帧被跳过。
                            self.has_presented_initial_frame = false;
                            self.metadata.reset_for_display_change();
                            return Ok(AcquiredStep::Unchanged);
                        }
                        Err(rotation_err) => {
                            warn!(
                                error = %rotation_err,
                                "HDR 降级后旋转描述无效，交由上层降级 GDI"
                            );
                            self.reset_duplication();
                            return Err(rotation_err);
                        }
                    }
                }
                Err(redup_err) => {
                    warn!(
                        error = %redup_err.error,
                        "降级重建 BGRA8 桌面复制失败，转入 AccessLost 完整恢复流程"
                    );
                }
            }
        }
        self.reset_duplication();
        Ok(AcquiredStep::AccessLost)
    }

    /// 确保采集设备侧的 CPU 可读 staging 纹理与当前桌面纹理尺寸及像素格式完全一致。
    pub(super) fn ensure_staging_texture(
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
