//! 文件传输任务状态机与端口映射规则领域模型。
//!
//! @author kongweiguang

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::error::DomainError;

/// 文件传输分块默认大小（64 KiB），兼顾 QUIC 批量流吞吐与及时取消响应。
pub const DEFAULT_TRANSFER_CHUNK_SIZE: u32 = 64 * 1024;
/// 文件传输分块上限（4 MiB），防止单个 chunk 占用过多内存。
pub const MAX_TRANSFER_CHUNK_SIZE: u32 = 4 * 1024 * 1024;

/// 文件传输任务主键。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct TransferId(pub Uuid);

impl TransferId {
    /// 生成新的文件传输任务主键。
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for TransferId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TransferId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// 文件传输方向（相对主控端视角）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TransferDirection {
    Upload,
    Download,
}

/// 文件传输显式状态机。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TransferState {
    Queued,
    InProgress,
    Paused,
    Verifying,
    Completed,
    Cancelled,
    Failed,
}

impl TransferState {
    /// 校验文件传输状态转移合法性，强制完成后必须经过 `Verifying` 摘要验证。
    pub fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Queued,
                Self::InProgress | Self::Cancelled | Self::Failed
            ) | (
                Self::InProgress,
                Self::Paused | Self::Verifying | Self::Cancelled | Self::Failed
            ) | (
                Self::Paused,
                Self::InProgress | Self::Cancelled | Self::Failed
            ) | (
                Self::Verifying,
                Self::Completed | Self::Failed | Self::Cancelled
            )
        )
    }
}

impl fmt::Display for TransferState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// 文件传输聚合，封装路径穿越防护、进度单调递增与 BLAKE3 完整性终验不变量。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransferTask {
    pub id: TransferId,
    pub direction: TransferDirection,
    pub file_name: String,
    pub local_path: String,
    pub remote_path: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub chunk_size: u32,
    pub expected_blake3: Option<[u8; 32]>,
    pub verified_blake3: Option<[u8; 32]>,
    pub state: TransferState,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 创建文件传输任务所需的规格参数，避免过多位置参数造成调用歧义。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransferTaskSpec {
    pub direction: TransferDirection,
    pub file_name: String,
    pub local_path: String,
    pub remote_path: String,
    pub total_bytes: u64,
    pub chunk_size: u32,
    pub expected_blake3: Option<[u8; 32]>,
}

impl TransferTask {
    /// 创建排队中的文件传输任务，同时校验文件名安全性（禁止空名、路径分隔符与 `..` 穿越）。
    pub fn new(spec: TransferTaskSpec, now: DateTime<Utc>) -> Result<Self, DomainError> {
        let file_name = validate_safe_file_name(spec.file_name)?;
        let local_path = validate_non_empty_path("local_path", spec.local_path)?;
        let remote_path = validate_non_empty_path("remote_path", spec.remote_path)?;
        if spec.chunk_size == 0 || spec.chunk_size > MAX_TRANSFER_CHUNK_SIZE {
            return Err(DomainError::invalid_argument(
                "chunk_size",
                format!("分块大小必须在 1 到 {MAX_TRANSFER_CHUNK_SIZE} 字节之间"),
            ));
        }
        Ok(Self {
            id: TransferId::new(),
            direction: spec.direction,
            file_name,
            local_path,
            remote_path,
            total_bytes: spec.total_bytes,
            transferred_bytes: 0,
            chunk_size: spec.chunk_size,
            expected_blake3: spec.expected_blake3,
            verified_blake3: None,
            state: TransferState::Queued,
            error_message: None,
            created_at: now,
            updated_at: now,
        })
    }

    /// 推进文件传输状态机；非合法跳转立即返回 `InvalidStateTransition`。
    pub fn transition_to(
        &mut self,
        next: TransferState,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if !self.state.can_transition_to(next) {
            return Err(DomainError::InvalidStateTransition {
                from: self.state.to_string(),
                to: next.to_string(),
            });
        }
        self.state = next;
        self.updated_at = now;
        Ok(())
    }

    /// 更新已传输字节数，保证进度单调递增且不超过文件总长度。
    pub fn record_progress(
        &mut self,
        transferred: u64,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.state != TransferState::InProgress {
            return Err(DomainError::InvalidStateTransition {
                from: self.state.to_string(),
                to: "RecordProgress".to_owned(),
            });
        }
        if transferred < self.transferred_bytes || transferred > self.total_bytes {
            return Err(DomainError::invalid_argument(
                "transferred_bytes",
                "传输进度必须单调递增且不超过文件总字节数",
            ));
        }
        self.transferred_bytes = transferred;
        self.updated_at = now;
        Ok(())
    }

    /// 在 `Verifying` 阶段核对 BLAKE3 摘要；校验通过才允许进入 `Completed`，否则标记 `Failed`。
    pub fn finish_verification(
        &mut self,
        actual_blake3: [u8; 32],
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        if self.state != TransferState::Verifying {
            return Err(DomainError::InvalidStateTransition {
                from: self.state.to_string(),
                to: TransferState::Completed.to_string(),
            });
        }
        if self.transferred_bytes != self.total_bytes {
            self.state = TransferState::Failed;
            self.error_message = Some("传输字节数与预期总长度不一致".to_owned());
            self.updated_at = now;
            return Err(DomainError::IntegrityMismatch {
                reason: "传输字节数与预期总长度不一致".to_owned(),
            });
        }
        if let Some(expected) = self.expected_blake3
            && expected != actual_blake3
        {
            self.state = TransferState::Failed;
            self.error_message = Some("BLAKE3 摘要不匹配".to_owned());
            self.updated_at = now;
            return Err(DomainError::IntegrityMismatch {
                reason: "BLAKE3 摘要不匹配".to_owned(),
            });
        }
        self.verified_blake3 = Some(actual_blake3);
        self.state = TransferState::Completed;
        self.updated_at = now;
        Ok(())
    }

    /// 标记传输失败并保存可读错误描述。
    pub fn mark_failed(
        &mut self,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        self.transition_to(TransferState::Failed, now)?;
        self.error_message = Some(reason.into());
        Ok(())
    }

    /// 计算 `[0.0, 1.0]` 区间的进度比例；空文件在完成后为 `1.0`，其余时刻为 `0.0`。
    pub fn progress_ratio(&self) -> f32 {
        if self.total_bytes == 0 {
            return if self.state == TransferState::Completed {
                1.0
            } else {
                0.0
            };
        }
        (self.transferred_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
    }
}

/// 端口映射传输协议类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortProtocol {
    Tcp,
    Udp,
}

/// 端口映射隧道方向。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PortForwardDirection {
    LocalToRemote,
    RemoteToLocal,
}

/// 端口映射规则实体，保证监听端口、目标端口和主机地址有效且可检测绑定冲突。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortMappingRule {
    pub id: Uuid,
    pub name: String,
    pub protocol: PortProtocol,
    pub direction: PortForwardDirection,
    pub bind_host: String,
    pub bind_port: u16,
    pub target_host: String,
    pub target_port: u16,
    pub enabled: bool,
}

impl PortMappingRule {
    /// 校验规则名称、绑定地址/端口与目标地址/端口合法性。
    pub fn validate(&self) -> Result<(), DomainError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 64 {
            return Err(DomainError::invalid_argument(
                "rule.name",
                "规则名称长度必须在 1 到 64 个字符之间",
            ));
        }
        if self.bind_host.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "bind_host",
                "监听地址不能为空",
            ));
        }
        if self.target_host.trim().is_empty() {
            return Err(DomainError::invalid_argument(
                "target_host",
                "目标地址不能为空",
            ));
        }
        if self.bind_port == 0 {
            return Err(DomainError::invalid_argument(
                "bind_port",
                "监听端口不能为 0",
            ));
        }
        if self.target_port == 0 {
            return Err(DomainError::invalid_argument(
                "target_port",
                "目标端口不能为 0",
            ));
        }
        Ok(())
    }

    /// 判断两条规则是否在同一方向、协议和监听端口上冲突（含 `0.0.0.0` / `::` 通配监听冲突）。
    pub fn conflicts_with(&self, other: &Self) -> bool {
        if self.id == other.id
            || self.direction != other.direction
            || self.protocol != other.protocol
            || self.bind_port != other.bind_port
        {
            return false;
        }
        let lhs = self.bind_host.trim();
        let rhs = other.bind_host.trim();
        lhs.eq_ignore_ascii_case(rhs) || is_wildcard_host(lhs) || is_wildcard_host(rhs)
    }
}

/// 校验独立文件名不包含目录分隔符或上级目录引用，防止接收端写穿目标目录。
fn validate_safe_file_name(raw: String) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(DomainError::invalid_argument(
            "file_name",
            "文件名不能为空且禁止包含路径分隔符或目录穿越片段",
        ));
    }
    Ok(trimmed.to_owned())
}

/// 校验传输路径非空且不含 NUL 字节，避免平台系统调用截断路径。
fn validate_non_empty_path(field: &'static str, raw: String) -> Result<String, DomainError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(DomainError::invalid_argument(
            field,
            "路径不能为空且不能包含空字节",
        ));
    }
    Ok(trimmed.to_owned())
}

/// 判断主机字符串是否为通配监听地址（`0.0.0.0` 或 `::`）。
fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]")
}
