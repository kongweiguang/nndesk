//! 桌面端平台壳集成域模块（单实例锁、系统托盘、自更新、窗口原生操作、低级键鼠钩子与零拷贝呈现层）。
//! @author kongweiguang

#[cfg(target_os = "macos")]
pub mod mac_window_ops;
#[cfg(target_os = "macos")]
pub mod macos_cursor_lock;
pub mod single_instance;
pub mod tray;
pub mod update_manager;
pub mod win_cursor_lock;
pub mod win_key_hook;
pub mod win_key_message;
pub mod win_taskbar_identity;
#[cfg(target_os = "windows")]
pub mod win_video_surface;
pub mod win_window_icon;
pub mod win_window_ops;
#[cfg(target_os = "linux")]
pub mod x11_cursor_lock;
