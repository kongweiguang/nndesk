//! 持久化远程终端会话领域契约与配额常量，供协议层、应用层与基础设施层共享。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::domain::error::DomainError;

/// 被控端单用户会话允许同时保活的命名持久化终端会话硬上限。
pub const MAX_PERSISTENT_TERMINAL_SESSIONS: usize = 5;
/// 终端会话最小合法列数，防止极小或零值导致 PTY 布局除零崩溃。
pub const MIN_TERMINAL_COLS: u16 = 2;
/// 终端会话最小合法行数。
pub const MIN_TERMINAL_ROWS: u16 = 1;
/// 终端会话最大合法列数。
pub const MAX_TERMINAL_COLS: u16 = 1_000;
/// 终端会话最大合法行数。
pub const MAX_TERMINAL_ROWS: u16 = 500;

/// 命名持久化远程终端会话摘要元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TerminalSessionInfo {
    pub session_id: String,
    pub name: String,
    pub shell: String,
    pub rows: u16,
    pub cols: u16,
    pub created_at_unix_secs: i64,
    pub alive: bool,
}

impl TerminalSessionInfo {
    /// 校验持久化终端会话标识、显示名称与行列尺寸边界，防止非法尺寸注入底层 PTY。
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.session_id.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "session_id",
                "终端会话标识不能为空",
            ));
        }
        if self.name.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "name",
                "终端会话名称不能为空",
            ));
        }
        validate_terminal_dimensions(self.rows, self.cols)
    }
}

/// 校验终端视口行列数是否处于安全区间，供打开、附着与缩放指令复用。
pub fn validate_terminal_dimensions(rows: u16, cols: u16) -> Result<(), DomainError> {
    if !(MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows) {
        return Err(DomainError::invalid_argument(
            "rows",
            format!("终端行数必须在 {MIN_TERMINAL_ROWS}..={MAX_TERMINAL_ROWS} 之间"),
        ));
    }
    if !(MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols) {
        return Err(DomainError::invalid_argument(
            "cols",
            format!("终端列数必须在 {MIN_TERMINAL_COLS}..={MAX_TERMINAL_COLS} 之间"),
        ));
    }
    Ok(())
}
