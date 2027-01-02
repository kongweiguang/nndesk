//! 宿主窗口管理、视口账本、应用目录枚举、光标压制与物理输入锁能力域。
//!
//! @author kongweiguang

pub mod mac_cursor;
pub mod mac_window_fit;
pub mod physical_input_lock;
pub mod viewport_ledger;
pub mod win_apps;
pub mod win_dpi_awareness;
pub mod win_window_discovery;
pub mod win_window_fit;

pub use mac_cursor::{apply_transparent_nscursor, restore_arrow_and_invalidate_cursor_rects};
pub use mac_window_fit::{
    MAC_AX_MESSAGING_TIMEOUT_SECS, MacWindowFitBackend, decode_mac_window_id, encode_mac_window_id,
};
pub use physical_input_lock::{
    PhysicalInputLockLedger, PhysicalInputLockService, PhysicalInputOs, SystemBlockInputOs,
    global_physical_input_lock, global_physical_input_lock_ledger,
    install_global_physical_input_executor, retry_global_physical_input_unlock,
};
pub use viewport_ledger::*;
pub use win_apps::*;
pub use win_dpi_awareness::enable_per_monitor_dpi_awareness;
pub use win_window_discovery::WinWindowDiscoveryAdapter;
pub use win_window_fit::{WindowsWindowFitBackend, rect_from_ltrb, validate_hwnd_id};
