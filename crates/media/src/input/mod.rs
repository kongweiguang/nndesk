//! 跨平台键鼠输入注入抽象、多显示器虚拟桌面坐标精确映射、扫描码解码与光标状态去重追踪器。
//!
//! @author kongweiguang

pub mod coalesce_ring;
#[cfg(target_os = "linux")]
pub mod linux_portal;
#[cfg(target_os = "linux")]
pub mod linux_uinput;
#[cfg(target_os = "linux")]
pub mod linux_xtest;
pub mod mac_cgevent;
pub mod stub;
#[cfg(windows)]
pub(crate) mod win_desktop_attach;
#[cfg(windows)]
pub mod win_sendinput;
#[cfg(windows)]
pub mod win_sendinput_worker;
#[cfg(windows)]
pub mod win_window_input;

/// NNDesk 自注入键鼠事件的 `dwExtraInfo` 魔数标识（`"NNDS"` = `0x4E4E_4453`），
/// 供本地低级键鼠钩子（如 Windows `WH_KEYBOARD_LL`）识别并放行本进程注入事件，防止钩子自环回。
pub use nndesk_application::ports::media::NNDESK_INJECTED_EXTRA_INFO;

use nndesk_application::{
    AppError,
    ports::media::{CursorInfo, DisplayInfo, InputInjector},
};
use nndesk_protocol::CursorShapeUpdate;

mod scancode;
mod topology;

pub use scancode::{HardwareScancode, decode_hardware_scancode, hid_usage_to_ps2_scancode};
pub use topology::{
    DesktopRect, DisplayInputTopologyCache, VirtualDesktopBounds,
    cached_topology_matches_virtual_desktop, map_normalized_to_virtual_desktop,
    resolve_display_rect_aligned,
};

/// 光标状态追踪去重器：过滤完全重复的位置/可见性/形状上报，减少无意义的 Plane 0 广播。
#[derive(Clone, Debug, Default)]
pub struct CursorStateTracker {
    last_pos: Option<(i32, i32)>,
    last_visible: Option<bool>,
    last_shape_id: Option<u64>,
    last_shape: Option<CursorShapeUpdate>,
}

impl CursorStateTracker {
    /// 创建空白光标追踪去重器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 过滤完全重复状态，但可见性变化独立于形状去重；同形状隐藏/恢复时补回缓存位图与正确可见标志。
    pub fn filter_delta(&mut self, mut info: CursorInfo) -> Option<CursorInfo> {
        let pos_changed = self.last_pos != Some((info.x, info.y));
        let vis_changed = self.last_visible != Some(info.visible);
        let shape_changed = info
            .shape_update
            .as_ref()
            .is_some_and(|shape| self.last_shape_id != Some(shape.shape_id));

        if !pos_changed && !vis_changed && !shape_changed {
            return None;
        }
        if vis_changed {
            if info.shape_update.is_none() {
                info.shape_update = self.last_shape.clone();
            }
            if let Some(shape) = &mut info.shape_update {
                shape.visible = info.visible;
            }
        } else if !shape_changed {
            // 纯位置更新不重复传输已经交付的位图。
            info.shape_update = None;
        }
        if let Some(shape) = &info.shape_update {
            self.last_shape_id = Some(shape.shape_id);
            self.last_shape = Some(shape.clone());
        }
        self.last_pos = Some((info.x, info.y));
        self.last_visible = Some(info.visible);
        Some(info)
    }

    /// 重置历史缓存，用于新会话或切屏时强制同步当前光标。
    pub fn reset(&mut self) {
        self.last_pos = None;
        self.last_visible = None;
        self.last_shape_id = None;
        self.last_shape = None;
    }
}

/// 输入注入器工厂：按当前平台构造原生 `InputInjector`（Windows `SendInput` / macOS `CGEvent` / Linux Wayland Portal 或 uinput / X11 XTest）。
pub struct InputInjectorFactory;

impl InputInjectorFactory {
    /// 按给定显示器拓扑构造键鼠输入注入器。
    pub fn create(displays: Vec<DisplayInfo>) -> Result<Box<dyn InputInjector>, AppError> {
        #[cfg(windows)]
        {
            Ok(Box::new(
                win_sendinput::WinSendInputInjector::with_shared_worker(displays),
            ))
        }
        #[cfg(target_os = "macos")]
        {
            Ok(Box::new(mac_cgevent::MacCgEventInjector::new(displays)))
        }
        #[cfg(target_os = "linux")]
        {
            use crate::capture::linux_session::{
                LinuxDisplayBackend, detect_current_linux_display_backend,
            };

            match detect_current_linux_display_backend().map_err(AppError::Media)? {
                LinuxDisplayBackend::Wayland => {
                    if linux_uinput::is_uinput_accessible() {
                        match linux_uinput::LinuxUinputInjector::new(displays.clone()) {
                            Ok(injector) => return Ok(Box::new(injector)),
                            Err(err) => {
                                tracing::warn!(
                                    "Linux /dev/uinput 初始化失败，自动回退 Wayland RemoteDesktop Portal：{err}"
                                );
                            }
                        }
                    }
                    let injector =
                        linux_portal::WaylandPortalInjector::from_active_session(displays)?;
                    Ok(Box::new(injector))
                }
                LinuxDisplayBackend::X11 => {
                    let injector = linux_xtest::X11XTestInjector::new(displays)?;
                    Ok(Box::new(injector))
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = displays;
            Ok(Box::new(stub::StubInputInjector::new(
                "当前平台尚未实现原生键鼠输入注入器",
            )))
        }
    }

    /// 生产 Windows 路径的具体注入器构造入口：固定绑定进程共享 WinSendInputWorker，
    /// 供组合根与回归测试验证 SendInput 与 BlockInput 同线程。
    #[cfg(windows)]
    pub fn create_windows_sendinput_injector(
        displays: Vec<DisplayInfo>,
    ) -> Result<win_sendinput::WinSendInputInjector, AppError> {
        Ok(win_sendinput::WinSendInputInjector::with_shared_worker(
            displays,
        ))
    }

    /// 绑定已建立的 Wayland Portal 联合会话构造输入注入器：
    /// 若当前进程具备 `/dev/uinput` 权限则优先启用零弹窗内核注入，否则复用同一 `RemoteDesktop` 会话句柄。
    #[cfg(target_os = "linux")]
    pub fn create_for_wayland_session(
        session: std::sync::Arc<crate::capture::linux_wayland::WaylandPortalSharedSession>,
        displays: Vec<DisplayInfo>,
    ) -> Result<Box<dyn InputInjector>, AppError> {
        if linux_uinput::is_uinput_accessible() {
            match linux_uinput::LinuxUinputInjector::new(displays.clone()) {
                Ok(injector) => return Ok(Box::new(injector)),
                Err(err) => {
                    tracing::warn!(
                        "Linux /dev/uinput 初始化失败，自动复用 Wayland Portal 联合会话：{err}"
                    );
                }
            }
        }
        let injector = linux_portal::WaylandPortalInjector::from_shared_session(session, displays)?;
        Ok(Box::new(injector))
    }
}
