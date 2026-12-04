//! 命名持久化 PTY 终端会话池出站端口 Trait（由 `nndesk-infrastructure` 基于 `portable-pty` 实现）。
//!
//! @author kongweiguang

use nndesk_domain::TerminalSessionInfo;

use crate::error::AppError;

/// 从持久化 PTY 会话非阻塞拉取到的单块输出或退出通知。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalOutputChunk {
    /// 标准输出/错误合并字节流（`is_replay = true` 代表重连附着时的 `1MB` 环形历史缓冲回放）。
    Stdout {
        session_id: String,
        is_replay: bool,
        data: Vec<u8>,
    },
    /// 底层 Shell 子进程退出通知。
    Exited {
        session_id: String,
        exit_code: i32,
        reason: Option<String>,
    },
}

/// 被控端命名持久化 PTY 会话管理端口（硬上限 `MAX_PERSISTENT_TERMINAL_SESSIONS = 5`）。
pub trait PersistentTerminalPort: Send + Sync {
    /// 列出当前用户会话下全部活跃或待回收的持久化终端会话。
    fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, AppError>;

    /// 新建命名持久化 PTY 会话；当活跃会话数已达 5 个上限时必须返回 `AppError::InvalidState`。
    fn open_session(
        &self,
        session_id: String,
        name: String,
        shell: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<TerminalSessionInfo, AppError>;

    /// 附着到既有持久化终端会话，返回最新会话信息与环形历史缓冲回放字节，并触发尺寸重绘。
    fn attach_session(
        &self,
        session_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(TerminalSessionInfo, Vec<u8>), AppError>;

    /// 重命名指定持久化终端会话的标签名。
    fn rename_session(&self, session_id: &str, new_name: String) -> Result<(), AppError>;

    /// 向指定终端会话标准输入写入 UTF-8 文本或控制字节序列。
    fn write_stdin(&self, session_id: &str, data: &[u8]) -> Result<(), AppError>;

    /// 动态调整指定终端会话的伪终端行列尺寸。
    fn resize_session(&self, session_id: &str, rows: u16, cols: u16) -> Result<(), AppError>;

    /// 非阻塞拉取指定会话累积的新增输出块与退出事件。
    fn drain_output(&self, session_id: &str) -> Result<Vec<TerminalOutputChunk>, AppError>;

    /// 按无死锁顺序显式终止并销毁单个终端会话。
    fn kill_session(&self, session_id: &str) -> Result<(), AppError>;

    /// 用户注销或宿主服务退出时销毁全部持久化终端会话。
    fn kill_all_sessions(&self) -> Result<(), AppError>;
}
