//! 虚拟显示器与 CCD/DPI 拓扑管理能力域。
//!
//! @author kongweiguang

pub mod mac_virtual_display;
pub mod mtt_vdd_pool;
pub mod virtual_display;
pub(crate) mod virtual_display_ccd;
pub mod virtual_display_ccd_attach;
pub mod virtual_display_ccd_restore;
pub(crate) mod virtual_display_manager;
pub(crate) mod virtual_display_state;
pub(crate) mod virtual_display_topology;
pub(crate) mod virtual_display_win;
pub(crate) mod win_display_ccd_dpi;
#[cfg(windows)]
pub(crate) mod win_display_ccd_scale;
pub mod win_display_dpi_state;
#[cfg(windows)]
pub(crate) mod win_display_dxgi_enum;
pub mod win_display_mode;
#[cfg(windows)]
pub(crate) mod win_driver_pnp;
pub mod win_driver_setup;
pub mod win_idd_driver;
pub(crate) mod win_idd_ioctl;
pub mod win_idd_mtt;
pub mod win_mtt_pnp;
pub mod win_mtt_settings;
mod win_mtt_xml;

pub use mac_virtual_display::*;
pub use mtt_vdd_pool::*;
pub use virtual_display::*;
pub use win_display_mode::{
    COMMON_WINDOWS_DPI_SCALES, DISPLAY_DPI_MEMORY_FILENAME, DisplayRestoreTracker,
    PHYSICAL_DPI_STATE_FILENAME, PHYSICAL_DPI_STATE_SCHEMA_VERSION,
    PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE, PersistedPhysicalDpiEntry, PersistedPhysicalDpiState,
    PhysicalDpiRecoveryStore, PhysicalDpiRestoreReport, ResolutionDpiMemory,
    WINDOWS_DPI_SCALE_TABLE, ccd_relative_to_dpi_percent, compute_relative_dpi_scale,
    display_dpi_memory_path, filter_and_sort_display_modes, get_windows_display_scale,
    list_windows_display_modes, physical_display_dpi_state_path, recommended_dpi_for_resolution,
    recover_physical_display_dpi_on_startup, requires_virtual_display_fallback,
    resolve_default_physical_dpi_state_path, restore_windows_display_settings,
    select_closest_physical_mode, set_windows_display_mode, set_windows_display_scale,
};
pub use win_driver_setup::*;
pub use win_idd_driver::*;
pub use win_idd_mtt::*;
pub use win_mtt_pnp::*;
pub use win_mtt_settings::*;
