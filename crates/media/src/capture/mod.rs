//! 屏幕采集策略抽象、多显示器枚举工厂与优雅降级入口。
//!
//! @author kongweiguang

pub mod cursor;
pub mod dirty_region;
pub mod display_identity;
pub mod hdr_policy;
#[cfg(target_os = "linux")]
pub mod linux_pipewire_dl;
pub mod linux_session;
#[cfg(target_os = "linux")]
pub mod linux_wayland;
#[cfg(target_os = "linux")]
pub mod linux_x11;
#[cfg(target_os = "macos")]
pub mod mac_sck;
pub mod rotation;
pub mod sck_cursor_state;
pub mod stub;
mod topology;
pub mod win_desktop_wake;
#[cfg(windows)]
pub mod win_dxgi;
#[cfg(windows)]
pub mod win_dxgi_bridge;
#[cfg(windows)]
pub mod win_dxgi_enum;
#[cfg(windows)]
pub mod win_dxgi_gpu;
#[cfg(windows)]
pub mod win_dxgi_hdr;
#[cfg(windows)]
pub mod win_dxgi_rotate;
#[cfg(windows)]
pub mod win_gdi;
#[cfg(windows)]
pub mod win_wgc;
#[cfg(windows)]
mod win_wgc_d3d;
pub mod win_wgc_popup;

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector, ScreenCapturer},
};
use nndesk_domain::CursorCaptureMode;

use crate::frame_pool::FrameBufferPool;

pub use self::topology::{
    DXGI_GDI_ONLY_TARGET_MARKER, MS_BASIC_RENDER_DEVICE_ID, MS_BASIC_RENDER_VENDOR_ID,
    VirtualDisplaySettleTracker, compute_display_scale_percent, dxgi_gdi_only_target_error,
    evaluate_output_virtual_and_fallback_label, is_display_resolution_drifted,
    is_dxgi_capture_unsupported_error, is_dxgi_gdi_only_target_error,
    is_microsoft_basic_render_adapter, is_virtual_display_device_string,
    normalize_display_scale_percent, normalize_monitor_model_name, resolve_dxgi_output_geometry,
    resolve_windows_capture_plan_for_target, should_fallback_windows_dxgi_to_gdi,
    should_include_dxgi_adapter_output,
};

/// 屏幕采集后端策略枚举。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CaptureBackendKind {
    DxgiDesktopDuplication,
    WinGdi,
    MacScreenCaptureKit,
    LinuxWaylandPipeWire,
    LinuxX11Shm,
    Stub,
}

impl CaptureBackendKind {
    /// 返回面向协议 `PeerCapabilitiesExt` 与诊断面板的统一采集后端短标签。
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::DxgiDesktopDuplication => "DXGI",
            Self::WinGdi => "GDI",
            Self::MacScreenCaptureKit => "SCK",
            Self::LinuxWaylandPipeWire => "PipeWire",
            Self::LinuxX11Shm => "X11",
            Self::Stub => "Stub",
        }
    }
}

/// 配对构造的被控端屏幕采集器与键鼠输入注入器组合（在 Linux Wayland 下自动共享同一 Portal 会话）。
pub struct HostCaptureAndInput {
    pub backend: CaptureBackendKind,
    pub capturer: Box<dyn ScreenCapturer>,
    pub injector: Box<dyn InputInjector>,
}

/// 屏幕采集工厂：按平台优先实例化原生零拷贝/硬件桌面采集策略，失败时返回清晰诊断。
pub struct CaptureFactory;

impl CaptureFactory {
    /// 枚举当前主机所有可采集的物理与虚拟显示器。
    pub fn enumerate_displays() -> Result<Vec<DisplayInfo>, AppError> {
        #[cfg(windows)]
        {
            Ok(win_dxgi_enum::enumerate_canonical_windows_displays_with_fallback())
        }
        #[cfg(target_os = "macos")]
        {
            mac_sck::enumerate_macos_displays()
        }
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend() {
                Ok(linux_session::LinuxDisplayBackend::Wayland) => {
                    if let Some(session) = linux_wayland::active_wayland_portal_session() {
                        return Ok(session
                            .streams
                            .iter()
                            .enumerate()
                            .map(|(idx, s)| s.to_display_info(idx == 0))
                            .collect());
                    }
                    // Wayland 启动期避免提前弹出 Portal 授权框；若 XWayland 导出了 DISPLAY 则尝试只读 XRandR 拓扑。
                    if std::env::var_os("DISPLAY").is_some()
                        && let Ok(displays) = linux_x11::enumerate_x11_displays()
                    {
                        return Ok(displays);
                    }
                    Ok(Vec::new())
                }
                Ok(linux_session::LinuxDisplayBackend::X11) => linux_x11::enumerate_x11_displays(),
                Err(diag) => Err(AppError::Media(diag)),
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            Ok(Vec::new())
        }
    }

    /// 创建指定显示器（`None` 表示主屏）的屏幕采集器，默认排除光标以避免双光标。
    pub fn create(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        Self::create_with_cursor_mode(display_id, pool, CursorCaptureMode::Excluded)
    }

    /// 创建采集器并在首帧前应用请求的光标形态；Wayland 在首次 Portal 协商时直接使用该模式。
    /// 返回的采集器应通过 `cursor_capture_mode()` 读取真实降级值，不应假定请求必然原样生效。
    pub fn create_with_cursor_mode(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        mode: CursorCaptureMode,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        #[cfg(target_os = "linux")]
        if matches!(
            linux_session::detect_current_linux_display_backend(),
            Ok(linux_session::LinuxDisplayBackend::Wayland)
        ) {
            let capturer =
                linux_wayland::WaylandPortalCapturer::new_with_cursor_mode(display_id, pool, mode)?;
            return Ok((CaptureBackendKind::LinuxWaylandPipeWire, Box::new(capturer)));
        }
        let (backend, mut capturer) = Self::create_unconfigured(display_id, pool)?;
        capturer.set_cursor_capture_mode(mode)?;
        Ok((backend, capturer))
    }

    /// 按平台默认能力创建未配置光标形态的采集器，仅供上述统一入口在首帧前完成配置。
    fn create_unconfigured(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        #[cfg(windows)]
        {
            if win_desktop_wake::is_windows_remote_session() {
                tracing::info!(
                    "检测到 Windows 远程桌面（RDP）会话，跳过不支持的 DXGI 桌面复制并直接启用 GDI 屏幕采集"
                );
                let gdi_capturer = win_gdi::WinGdiScreenCapturer::new(display_id, pool)?;
                return Ok((CaptureBackendKind::WinGdi, Box::new(gdi_capturer)));
            }
            let canonical_plan = win_dxgi_enum::collect_canonical_windows_displays()
                .ok()
                .map(|entries| {
                    entries
                        .into_iter()
                        .map(|e| (e.info.id, e.info.name, e.info.is_primary, e.capture_source))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let resolved_target =
                resolve_windows_capture_plan_for_target(&canonical_plan, display_id)?;
            if let Some((target_id, target_name, source)) = resolved_target
                && source == nndesk_domain::WindowsDisplayCaptureSource::GdiOnly
            {
                tracing::info!(
                    display_id = target_id,
                    device_name = %target_name,
                    "目标显示器在规范拓扑中为 GdiOnly，跳过 DXGI 并直接启用精确目标 GDI 采集"
                );
                let gdi_capturer =
                    win_gdi::WinGdiScreenCapturer::new_for_device(target_id, &target_name, pool)?;
                return Ok((CaptureBackendKind::WinGdi, Box::new(gdi_capturer)));
            }
            match win_dxgi::DxgiScreenCapturer::new(display_id, pool.clone()) {
                Ok(capturer) => Ok((
                    CaptureBackendKind::DxgiDesktopDuplication,
                    Box::new(capturer),
                )),
                Err(dxgi_err) if should_fallback_windows_dxgi_to_gdi(&dxgi_err) => {
                    tracing::warn!(
                        error = %dxgi_err,
                        "DXGI 桌面复制初始化不支持或失败，自动透明降级至 Windows GDI 屏幕采集"
                    );
                    match win_gdi::WinGdiScreenCapturer::new(display_id, pool) {
                        Ok(gdi_capturer) => {
                            Ok((CaptureBackendKind::WinGdi, Box::new(gdi_capturer)))
                        }
                        Err(gdi_err) => {
                            tracing::warn!(error = %gdi_err, "Windows GDI 降级采集初始化同样失败");
                            Err(dxgi_err)
                        }
                    }
                }
                Err(dxgi_err) => Err(dxgi_err),
            }
        }
        #[cfg(target_os = "macos")]
        {
            let capturer = mac_sck::MacSckScreenCapturer::new(display_id, pool)?;
            Ok((CaptureBackendKind::MacScreenCaptureKit, Box::new(capturer)))
        }
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend().map_err(AppError::Media)? {
                linux_session::LinuxDisplayBackend::Wayland => {
                    let capturer = linux_wayland::WaylandPortalCapturer::new(display_id, pool)?;
                    Ok((CaptureBackendKind::LinuxWaylandPipeWire, Box::new(capturer)))
                }
                linux_session::LinuxDisplayBackend::X11 => {
                    let capturer = linux_x11::X11ScreenCapturer::new(display_id, pool)?;
                    Ok((CaptureBackendKind::LinuxX11Shm, Box::new(capturer)))
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = (display_id, pool);
            Ok((
                CaptureBackendKind::Stub,
                Box::new(stub::StubScreenCapturer::new(
                    "当前平台尚未实现原生屏幕采集器",
                )),
            ))
        }
    }

    /// 一次性配对创建被控端屏幕采集器与键鼠输入注入器：
    /// 在 Linux Wayland 会话中显式共享同一 `WaylandPortalSharedSession`（优先零弹窗 `/dev/uinput`，
    /// 否则复用同一 Portal `RemoteDesktop` 会话），彻底消除二次弹窗授权；其余平台自动同步最新显示器拓扑。
    pub fn create_host_capture_and_input(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<HostCaptureAndInput, AppError> {
        Self::create_host_capture_and_input_with_cursor_mode(
            display_id,
            pool,
            CursorCaptureMode::Excluded,
        )
    }

    /// 创建采集器与输入注入器，并确保 Wayland 二者共享同一份已协商光标形态的 Portal 会话。
    /// 运行期如需跨模式迁移，应整组销毁后调用此入口重建，不应只替换其中一侧。
    pub fn create_host_capture_and_input_with_cursor_mode(
        display_id: Option<u16>,
        pool: FrameBufferPool,
        mode: CursorCaptureMode,
    ) -> Result<HostCaptureAndInput, AppError> {
        #[cfg(target_os = "linux")]
        if matches!(
            linux_session::detect_current_linux_display_backend(),
            Ok(linux_session::LinuxDisplayBackend::Wayland)
        ) {
            let capturer =
                linux_wayland::WaylandPortalCapturer::new_with_cursor_mode(display_id, pool, mode)?;
            let shared_session = capturer.shared_session();
            let displays = capturer.displays().unwrap_or_default();
            let injector = crate::input::InputInjectorFactory::create_for_wayland_session(
                shared_session,
                displays,
            )?;
            return Ok(HostCaptureAndInput {
                backend: CaptureBackendKind::LinuxWaylandPipeWire,
                capturer: Box::new(capturer),
                injector,
            });
        }
        let mut paired = Self::create_host_capture_and_input_unconfigured(display_id, pool)?;
        paired.capturer.set_cursor_capture_mode(mode)?;
        Ok(paired)
    }

    /// 创建尚未统一光标形态的采集输入对，仅由上述入口在返回前完成配置。
    fn create_host_capture_and_input_unconfigured(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<HostCaptureAndInput, AppError> {
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend().map_err(AppError::Media)? {
                linux_session::LinuxDisplayBackend::Wayland => {
                    let capturer = linux_wayland::WaylandPortalCapturer::new(display_id, pool)?;
                    let shared_session = capturer.shared_session();
                    let displays = capturer.displays().unwrap_or_default();
                    let injector = crate::input::InputInjectorFactory::create_for_wayland_session(
                        shared_session,
                        displays,
                    )?;
                    Ok(HostCaptureAndInput {
                        backend: CaptureBackendKind::LinuxWaylandPipeWire,
                        capturer: Box::new(capturer),
                        injector,
                    })
                }
                linux_session::LinuxDisplayBackend::X11 => {
                    let capturer = linux_x11::X11ScreenCapturer::new(display_id, pool)?;
                    let displays = capturer.displays().unwrap_or_default();
                    let injector =
                        Box::new(crate::input::linux_xtest::X11XTestInjector::new(displays)?);
                    Ok(HostCaptureAndInput {
                        backend: CaptureBackendKind::LinuxX11Shm,
                        capturer: Box::new(capturer),
                        injector,
                    })
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (backend, capturer) = Self::create_unconfigured(display_id, pool)?;
            let displays = capturer
                .displays()
                .unwrap_or_else(|_| Self::enumerate_displays().unwrap_or_default());
            let injector = crate::input::InputInjectorFactory::create(displays)?;
            Ok(HostCaptureAndInput {
                backend,
                capturer,
                injector,
            })
        }
    }
}
