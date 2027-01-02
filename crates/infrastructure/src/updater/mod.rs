//! 兼容门面：重导出 `crate::platform::updater` 下的全部自更新能力。
//!
//! @author kongweiguang

#[cfg(feature = "desktop")]
pub use crate::platform::updater::*;
