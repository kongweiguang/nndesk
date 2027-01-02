//! 宿主/查看方光标协调器：统一协商 epoch、帧门限、旧端降级与单光标渲染状态。
//!
//! @author kongweiguang

mod host;
mod viewer;
mod viewer_ingest;
mod viewer_state;

pub use host::{HostCursorCoordinator, PreparedCursorUpdate};
pub use viewer::ViewerCursorCoordinator;
pub use viewer_state::{
    CommittedCursorPresentation, ConfirmedCursorPresentationIdentity, ViewerDecisionContext,
};
