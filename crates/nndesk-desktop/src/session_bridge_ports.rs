//! 会话端口映射桥接方法、剪贴板快捷复制与跨平台滚轮系统倍率缓存（拆离自 `session_bridge_os.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_session_core::ports::system::ClipboardPayload;
use nndesk_ui::PortForwardRuleView;
use uuid::Uuid;

use super::DesktopSessionBridge;

impl DesktopSessionBridge {
    /// 读取当前远控会话关联设备（或一次性协助会话）的端口映射规则列表。
    pub(super) fn session_port_forward_rules_impl(&self) -> Vec<PortForwardRuleView> {
        self.ui_bridge
            .as_ref()
            .map(|b| b.port_forward_rules_for(self.session.effective_device_id()))
            .unwrap_or_default()
    }

    /// 检查本地监听端口是否空闲可绑定。
    pub(super) fn session_is_local_port_available_impl(&self, local_port: u16) -> bool {
        if let Some(b) = &self.ui_bridge {
            return b.is_local_port_available(local_port);
        }
        local_port >= 1024 && std::net::TcpListener::bind(("127.0.0.1", local_port)).is_ok()
    }

    /// 基于偏好端口推荐一个当前未冲突的非特权本地监听端口。
    pub(super) fn session_recommend_available_local_port_impl(&self, preferred: u16) -> u16 {
        if let Some(b) = &self.ui_bridge {
            return b.recommend_available_local_port(preferred);
        }
        let base = if preferred < 1024 {
            preferred.saturating_add(10_000)
        } else {
            preferred
        };
        for offset in 0..=200u16 {
            let candidate = base.saturating_add(offset);
            if candidate >= 1024 && self.session_is_local_port_available_impl(candidate) {
                return candidate;
            }
        }
        18080
    }

    /// 在远控会话内新增并立即启用一条支持自定义名称的端口映射规则。
    pub(super) fn session_add_port_forward_rule_impl(
        &self,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        let ui = self
            .ui_bridge
            .as_ref()
            .ok_or_else(|| "当前会话尚未接入内嵌端口映射管理服务".to_owned())?;
        ui.add_port_forward_rule_named(
            self.session.effective_device_id(),
            name,
            local_port,
            remote_host,
            remote_port,
        )
    }

    /// 在远控会话内启停指定端口映射规则。
    pub(super) fn session_toggle_port_forward_rule_impl(
        &self,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        let ui = self
            .ui_bridge
            .as_ref()
            .ok_or_else(|| "当前会话尚未接入内嵌端口映射管理服务".to_owned())?;
        ui.toggle_port_forward_rule(self.session.effective_device_id(), rule_id, enabled)
    }

    /// 在远控会话内停止并删除指定端口映射规则。
    pub(super) fn session_remove_port_forward_rule_impl(
        &self,
        rule_id: Uuid,
    ) -> Result<(), String> {
        let ui = self
            .ui_bridge
            .as_ref()
            .ok_or_else(|| "当前会话尚未接入内嵌端口映射管理服务".to_owned())?;
        ui.remove_port_forward_rule(rule_id)
    }

    /// 在远控会话内将本地端口映射入口地址等文本复制到系统剪贴板。
    pub(super) fn session_copy_to_clipboard_impl(&self, text: &str) -> Result<(), String> {
        if let Some(b) = &self.ui_bridge {
            return b.copy_to_clipboard(text);
        }
        if let Some(clip) = &self.session.clipboard {
            let clip = Arc::clone(clip);
            let payload = ClipboardPayload::Text(text.to_owned());
            self.session.runtime.spawn(async move {
                let _ = clip.write(&payload).await;
            });
        }
        Ok(())
    }
}

/// Windows 滚轮系统倍率线程级缓存 TTL：兼顾高频滚轮/触控板热路径零系统调用与设置变更及时对齐。
pub const WHEEL_SCROLL_SCALE_CACHE_TTL: Duration = Duration::from_millis(250);

/// 带短时 TTL 的滚轮系统倍率缓存状态机（纯逻辑，供 Windows GUI 线程热路径与单元测试共用）。
///
/// 设计原因：官方 `gpui_platform_windows 0.3.0` 已在 `WM_SETTINGCHANGE` 实时更新滚轮倍率，
/// 若每次 `on_scroll` 都直调两次 `SystemParametersInfoW`，在 120–240Hz 触控板或无极滚轮连滚时会产生数百次/秒
/// 同步内核调用；通过 250ms TTL 缓存在每次新手势起手立即同步最新系统设置，同时在连续滚动突发内完全零 syscall。
#[derive(Clone, Copy, Debug, Default)]
pub struct WheelScrollScaleCache {
    cached: Option<(Instant, nndesk_ui::WheelSystemScrollScale)>,
}

impl WheelScrollScaleCache {
    /// 创建空白的滚轮倍率缓存。
    pub const fn new() -> Self {
        Self { cached: None }
    }

    /// 在 `now` 时刻读取缓存倍率；首次调用或距上次刷新达到 `WHEEL_SCROLL_SCALE_CACHE_TTL` 时触发 `query` 刷新。
    pub fn get_or_refresh(
        &mut self,
        now: Instant,
        query: impl FnOnce() -> nndesk_ui::WheelSystemScrollScale,
    ) -> nndesk_ui::WheelSystemScrollScale {
        if let Some((fetched_at, scale)) = self.cached
            && now.saturating_duration_since(fetched_at) < WHEEL_SCROLL_SCALE_CACHE_TTL
        {
            return scale;
        }
        let fresh = query();
        self.cached = Some((now, fresh));
        fresh
    }
}

/// 读取热路径缓存的本机系统滚轮倍率：
/// - Windows 走线程本地 250ms TTL 缓存，既实时对齐 `gpui_platform_windows 0.3.0` 的 `WM_SETTINGCHANGE` 更新，
///   又避免高频滚动热路径反复触发 `SystemParametersInfoW` 系统调用；
/// - Linux / macOS 为编译期常量，直接零开销返回。
pub fn cached_local_wheel_system_scroll_scale() -> nndesk_ui::WheelSystemScrollScale {
    #[cfg(windows)]
    {
        thread_local! {
            static SCALE_CACHE: std::cell::RefCell<WheelScrollScaleCache> =
                const { std::cell::RefCell::new(WheelScrollScaleCache::new()) };
        }
        let now = Instant::now();
        SCALE_CACHE.with(|cache| {
            cache
                .borrow_mut()
                .get_or_refresh(now, query_local_wheel_system_scroll_scale)
        })
    }
    #[cfg(not(windows))]
    {
        query_local_wheel_system_scroll_scale()
    }
}

/// 读取本机平台用于反归一化 GPUI `ScrollDelta::Lines` 的系统滚轮倍率。
///
/// 设计原因：官方 `gpui_platform_windows 0.3.0` 会将滚轮格数乘以 `SPI_GETWHEELSCROLLLINES/CHARS`
/// （含 `0` 与 `WHEEL_PAGESCROLL = u32::MAX` 原值，并在 `WM_SETTINGCHANGE` 实时更新），
/// `gpui_platform_linux` 固定乘以 `3.0`，`gpui_platform_macos` 保持 `1.0`。放在桌面层按需读取可即时响应系统设置变更且避免 `nndesk-ui` 引入 OS 依赖。
pub fn query_local_wheel_system_scroll_scale() -> nndesk_ui::WheelSystemScrollScale {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES, SystemParametersInfoW,
        };
        let query_spi = |action: u32| -> Option<u32> {
            let mut value: u32 = 0;
            // SAFETY: `value` 为有效栈上 `u32`，符合 `SPI_GETWHEELSCROLLLINES/CHARS` 的输出指针契约。
            let ok = unsafe {
                SystemParametersInfoW(action, 0, (&mut value as *mut u32).cast(), 0) != 0
            };
            ok.then_some(value)
        };
        let lines = query_spi(SPI_GETWHEELSCROLLLINES);
        let chars = query_spi(SPI_GETWHEELSCROLLCHARS);
        nndesk_ui::WheelSystemScrollScale::from_windows_spi(lines, chars)
    }
    #[cfg(target_os = "linux")]
    {
        nndesk_ui::WheelSystemScrollScale::linux_default()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        nndesk_ui::WheelSystemScrollScale::identity()
    }
}
