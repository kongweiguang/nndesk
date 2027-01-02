//! 被控端文件访问边界策略公共类型与常量定义。
//!
//! 拆分自 `vault/file_access_guard/mod.rs`，隔离纯数据类型与安全校验流程。
//!
//! @author kongweiguang

use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

/// 剪贴板显式 Offer 文件白名单上限，防止异常批次无限增长内存。
pub const MAX_OFFERED_CLIPBOARD_FILES: usize = 512;

/// 活体控制台身份探针；测试可注入确定性身份变化，生产默认查询已验证的活动控制台用户。
pub type ConsoleIdentityProbe = Arc<dyn Fn() -> Option<(u32, String)> + Send + Sync>;

/// 控制台会话身份漂移或注销时的统一拒绝文案。
pub(super) const CONSOLE_IDENTITY_MISMATCH_REASON: &str =
    "当前控制台会话用户已切换或注销，请重新连接会话后再访问文件";

/// 被控端文件操作类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileAccessOperation {
    /// 列出目录内容（`ListDir`）。
    ListDir,
    /// 读取并下载文件（`DownloadRequest`）。
    ReadDownload,
    /// 写入并上传文件（`Offer` / `Chunk`）。
    WriteUpload,
}

/// 远控会话对文件系统的信任等级。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileSessionTrust {
    /// 同账号免密自控（`TrustedPeerKey`）或无人值守密码机主。
    TrustedOwner,
    /// 临时 6 位协助 PIN 访客。
    AssistPin,
}

/// 被控端文件访问边界策略配置。
#[derive(Clone, Debug)]
pub struct HostFileAccessPolicy {
    /// 绝对禁止访问的根目录清单（规范化前/后均支持），任何会话与白名单均不可绕过。
    pub forbidden_roots: Vec<PathBuf>,
    /// 可选允许根目录白名单；`Some(roots)` 表示必须落入其中至少一个根目录（用于 `SYSTEM` 服务态收敛）。
    pub allowed_roots: Option<Vec<PathBuf>>,
    /// 当前会话信任等级。
    pub session_trust: FileSessionTrust,
    /// 是否允许临时 PIN 协助会话执行常规文件浏览与传输。
    pub allow_assist_file_transfer: bool,
}

#[derive(Default)]
pub(super) struct OfferedClipboardWhitelist {
    /// 当前已授权的规范化路径键集合（供 `authorize` 零分配快速查表）。
    pub(super) keys: BTreeSet<String>,
    /// 单调递增修订号：每次提交、回滚或清空均递增，防止过期回滚误覆盖清空/新批次授权。
    pub(super) revision: u64,
}

/// 待发送剪贴板白名单提交的回滚令牌；仅当修订号仍匹配本次提交时才恢复上一有效快照。
///
/// 设计约束：避免候选 B 因序列号漂移或发送失败而误清仍有效的历史白名单 A，同时绝不在会话禁用/清空后
/// 复活旧授权（若期间发生任何新提交或清空，修订号失配使回滚退化为安全无操作）。
#[derive(Clone, Debug)]
pub struct ClipboardOfferRollback {
    pub(super) expected_revision: u64,
    pub(super) previous_keys: BTreeSet<String>,
}
