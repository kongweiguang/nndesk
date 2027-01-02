//! 无头被控端（`nndesk-host`）双向虚拟文件剪贴板桥接核心：
//! - 将 `ClipboardVirtualFilesOffer` 目录树条目安全映射为 1:1 对齐的 `VirtualFileDescriptor`（过滤非法路径）；
//! - 封装 Plane 3 `FileTransferFrame::StreamRangeRequest` 服务端会话取消桥接与本地剪贴板目录树采集；
//! - 窗口流数据源 `WindowedBulkVirtualFileSource` 见子模块 `source`。
//!
//! @author kongweiguang

mod source;
#[path = "../session_vclip_sta.rs"]
mod sta;

pub use source::WindowedBulkVirtualFileSource;
pub use sta::{HostVirtualClipboardMount, is_windows_interactive_desktop_session};

use std::{path::PathBuf, sync::Arc};

use nndesk_application::{
    AppError, FileTransferService,
    ports::transport::{BulkStream, PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_domain::TransferId;
use nndesk_infrastructure::{
    ClipboardFilesCursor, ClipboardFilesPoll, HostFileAccessGuard, SystemClipboardPort,
    platform::virtual_file_source::VirtualFileDescriptor,
};
use nndesk_protocol::{ControlMessage, PeerCapabilitiesExtInfo, VirtualClipboardTreeEntry};
use tokio_util::sync::CancellationToken;

/// 动态解析活跃会话传输句柄的回调类型（允许使用弱引用避免与会话形成 `Arc` 循环引用）。
pub type HostTransportProviderFn = Arc<dyn Fn() -> Option<Arc<dyn PeerTransport>> + Send + Sync>;

/// 将 `ClipboardVirtualFilesOffer` 目录树条目过滤并映射为 1:1 对齐的 `VirtualFileDescriptor` 与合法源条目列表。
///
/// 设计约束：
/// - 文件夹条目调用 `VirtualFileDescriptor::new_directory`（`FILE_ATTRIBUTE_DIRECTORY`，`size == 0`）；
/// - 普通文件条目调用 `VirtualFileDescriptor::new_relative_file`（统一为 `\` 相对路径供 Windows Explorer 重建目录树）；
/// - 任何含 `..`、盘符前缀、绝对根路径、控制字符或空路径的非法条目均被安全丢弃，且返回的 `descriptors` 与 `entries` 下标严格 1:1。
pub fn build_tree_virtual_descriptors(
    entries: Vec<VirtualClipboardTreeEntry>,
) -> (Vec<VirtualFileDescriptor>, Vec<VirtualClipboardTreeEntry>) {
    let mut descriptors = Vec::with_capacity(entries.len());
    let mut valid_entries = Vec::with_capacity(entries.len());
    for entry in entries {
        let built = if entry.is_dir {
            VirtualFileDescriptor::new_directory(&entry.relative_path)
        } else {
            VirtualFileDescriptor::new_relative_file(&entry.relative_path, entry.size_bytes)
        };
        if let Ok(mut desc) = built {
            if let Some(ts) = entry.modified_unix_secs {
                desc = desc.with_modified_unix_secs(ts);
            }
            descriptors.push(desc);
            valid_entries.push(entry);
        }
    }
    (descriptors, valid_entries)
}

/// 无头被控端采集剪贴板文件目录树供给的结果。
pub enum VirtualClipboardCollectOutcome {
    /// 成功采集并编码为控制消息。
    Offer(ControlMessage),
    /// 剪贴板仍持有同一批文件、全部被安全策略过滤，或处于回声/隐私/虚源跳过态；调用方不得退回文本通道。
    UnchangedActive,
    /// 当前剪贴板确认不含任何本地文件。
    Empty,
    /// 瞬时无法打开系统剪贴板（例如资源管理器刚执行 `Ctrl+C` 尚未释放锁），调用方不得推进轮询序号，应下一拍重试。
    RetryLater,
    /// 本轮剪贴板代次已取消/切换，调用方不得回落到文本分支推进外层序号。
    Cancelled,
}

/// 单次两阶段虚拟剪贴板目录树采集所需的只读上下文与期望序列号。
pub struct VirtualClipboardCollectContext<'a> {
    pub clipboard: &'a SystemClipboardPort,
    pub file_guard: &'a HostFileAccessGuard,
    pub shelf: &'a VirtualClipboardShelf,
    pub peer_caps: &'a PeerCapabilitiesExtInfo,
    /// 调用方采样时的剪贴板序列号；`Some` 时用于拦截慢读取或枚举期间跨代覆盖。
    pub expected_seq: Option<u64>,
}

/// 在成功发送剪贴板文件供给后统一提交两级游标并清空文本/图像出站去重缓存，确保 `文本 A → 文件 → 文本 A` 再次发送。
pub fn commit_file_offer_sent(
    last_files_cursor: &mut ClipboardFilesCursor,
    last_polled_seq: &mut Option<u64>,
    last_sent: &mut Option<(u64, blake3::Hash)>,
    candidate_files_cursor: ClipboardFilesCursor,
    seq_before: Option<u64>,
) {
    *last_files_cursor = candidate_files_cursor;
    *last_polled_seq = seq_before;
    *last_sent = None;
}

/// 附带单批 `offer_id` 与白名单回滚令牌的两阶段目录树采集；兼容旧签名的 `collect_virtual_clipboard_tree_offer_since` 薄包装本函数。
///
/// 设计原因：当候选 B 在发送前发生序列号漂移或发送失败时，调用方必须仅撤销 B 的货架条目并按修订号回滚白名单，
/// 既保留仍在分段拉流的历史快照 A，又避免重试重复占用 4 槽货架挤出 A。
/// 当全部文件被安全策略过滤或当前剪贴板仍持同一批文件时返回 `UnchangedActive`，防止无序列号平台回落至文本通道泄漏文件路径。
pub fn collect_virtual_clipboard_tree_offer_since_with_rollback(
    ctx: &VirtualClipboardCollectContext<'_>,
    cursor: &mut ClipboardFilesCursor,
    can_commit: impl FnOnce() -> bool,
    in_commit_lock: impl FnOnce(
        &mut dyn FnMut() -> VirtualClipboardCollectOutcome,
    ) -> Option<VirtualClipboardCollectOutcome>,
) -> (
    VirtualClipboardCollectOutcome,
    Option<u64>,
    Option<nndesk_infrastructure::ClipboardOfferRollback>,
) {
    let prev_cursor = *cursor;
    let seq_before = ctx.expected_seq.or_else(|| ctx.clipboard.change_sequence());
    let raw_paths: Vec<PathBuf> = match ctx.clipboard.poll_changed_files_state_since(cursor) {
        Ok(ClipboardFilesPoll::Changed(paths)) if !paths.is_empty() => paths,
        Ok(ClipboardFilesPoll::UnchangedActive) => {
            if !can_commit() {
                *cursor = prev_cursor;
                return (VirtualClipboardCollectOutcome::Cancelled, None, None);
            }
            if ctx.clipboard.change_sequence() != seq_before {
                *cursor = prev_cursor;
                return (VirtualClipboardCollectOutcome::RetryLater, None, None);
            }
            return (VirtualClipboardCollectOutcome::UnchangedActive, None, None);
        }
        Ok(ClipboardFilesPoll::Changed(_)) | Ok(ClipboardFilesPoll::Absent) => {
            if !can_commit() {
                *cursor = prev_cursor;
                return (VirtualClipboardCollectOutcome::Cancelled, None, None);
            }
            if ctx.clipboard.change_sequence() != seq_before {
                *cursor = prev_cursor;
                return (VirtualClipboardCollectOutcome::RetryLater, None, None);
            }
            return (VirtualClipboardCollectOutcome::Empty, None, None);
        }
        Err(err) => {
            *cursor = prev_cursor;
            tracing::warn!(%err, "无头被控端读取剪贴板文件列表失败，等待下一拍重试");
            return (VirtualClipboardCollectOutcome::RetryLater, None, None);
        }
    };

    // 慢速规范化、符号链接与敏感黑名单校验以及 1.5s 目录树枚举全部在 `ClipGate` 锁外执行。
    let prepared_paths = ctx.file_guard.prepare_clipboard_offered_files(&raw_paths);
    let prepared_offer =
        (!prepared_paths.is_empty()).then(|| ctx.shelf.prepare_offer_paths(&prepared_paths));

    if !can_commit() {
        *cursor = prev_cursor;
        return (VirtualClipboardCollectOutcome::Cancelled, None, None);
    }
    if ctx.clipboard.change_sequence() != seq_before {
        *cursor = prev_cursor;
        return (VirtualClipboardCollectOutcome::RetryLater, None, None);
    }
    if ctx.file_guard.verify_console_identity().is_err() {
        *cursor = prev_cursor;
        let mut clear_only = || {
            ctx.file_guard.commit_clipboard_offered_files(&[]);
            VirtualClipboardCollectOutcome::Cancelled
        };
        let _ = in_commit_lock(&mut clear_only);
        return (VirtualClipboardCollectOutcome::Cancelled, None, None);
    }

    let raw_count = raw_paths.len();
    let mut pending_paths = Some(prepared_paths);
    let mut pending_offer = Some(prepared_offer);
    let mut captured_offer_id = None;
    let mut captured_rollback = None;
    let mut commit_fn = || {
        let Some(safe_paths) = pending_paths.take() else {
            return VirtualClipboardCollectOutcome::Cancelled;
        };
        let offer_opt = pending_offer.take().flatten();
        if safe_paths.is_empty() {
            // 同步清空旧白名单与旧货架，并返回 `UnchangedActive` 避免回落文本通道泄漏敏感文件路径。
            ctx.file_guard.commit_clipboard_offered_files(&[]);
            ctx.shelf.clear_and_withdraw();
            tracing::warn!(
                raw_count,
                "无头被控端剪贴板文件全部被安全策略过滤或无法规范化"
            );
            return VirtualClipboardCollectOutcome::UnchangedActive;
        }
        let rollback = ctx
            .file_guard
            .commit_clipboard_offered_files_with_rollback(&safe_paths);
        let Some(prepared) = offer_opt else {
            if let Some(rollback) = rollback {
                ctx.file_guard.rollback_clipboard_offered_files(rollback);
            }
            ctx.shelf.clear_and_withdraw();
            return VirtualClipboardCollectOutcome::UnchangedActive;
        };
        let snapshot = ctx.shelf.commit_prepared_offer(prepared);
        let offer_id = snapshot.offer_id;
        match snapshot.to_control_message_for_peer(ctx.peer_caps, true) {
            Some(msg) => {
                captured_offer_id = Some(offer_id);
                captured_rollback = rollback;
                VirtualClipboardCollectOutcome::Offer(msg)
            }
            None => {
                ctx.shelf.revoke_offer(offer_id);
                if let Some(rollback) = rollback {
                    ctx.file_guard.rollback_clipboard_offered_files(rollback);
                }
                ctx.shelf.clear_and_withdraw();
                VirtualClipboardCollectOutcome::UnchangedActive
            }
        }
    };
    match in_commit_lock(&mut commit_fn) {
        Some(outcome) => (outcome, captured_offer_id, captured_rollback),
        None => {
            *cursor = prev_cursor;
            (VirtualClipboardCollectOutcome::Cancelled, None, None)
        }
    }
}

/// 在锁外完成读取、规范化、黑名单校验与目录树枚举，仅在 `in_commit_lock` 短临界区内提交白名单与货架。
///
/// 设计原因与约束：
/// - 慢速系统剪贴板读取、文件 `canonicalize` 及最长 `1.5s` 的目录树遍历全部在 `ClipGate` 锁外完成，
///   确保 `set_enabled(false)` 不会被阻塞；
/// - 准备完成后先复核 `can_commit()`、剪贴板序列号与活体控制台身份，任一失配均回滚游标且不污染货架；
/// - 仅在 `in_commit_lock` 返回 `Some(...)` 时提交纯内存白名单与货架（若期间代次被取消则回滚游标并返回 `Cancelled`）。
pub fn collect_virtual_clipboard_tree_offer_since(
    ctx: &VirtualClipboardCollectContext<'_>,
    cursor: &mut ClipboardFilesCursor,
    can_commit: impl FnOnce() -> bool,
    in_commit_lock: impl FnOnce(
        &mut dyn FnMut() -> VirtualClipboardCollectOutcome,
    ) -> Option<VirtualClipboardCollectOutcome>,
) -> VirtualClipboardCollectOutcome {
    let (outcome, offer_id, _) = collect_virtual_clipboard_tree_offer_since_with_rollback(
        ctx,
        cursor,
        can_commit,
        in_commit_lock,
    );
    if matches!(outcome, VirtualClipboardCollectOutcome::Offer(_))
        && let Some(offer_id) = offer_id
    {
        let _ = ctx.shelf.confirm_offer(offer_id);
    }
    outcome
}

/// 在阻塞线程中采集被控端本机复制的文件/文件夹路径（兼容旧签名：以临时游标薄包装 `collect_virtual_clipboard_tree_offer_since`）。
pub fn collect_virtual_clipboard_tree_offer_outcome(
    clipboard: &SystemClipboardPort,
    file_guard: &HostFileAccessGuard,
    shelf: &VirtualClipboardShelf,
    peer_caps: &PeerCapabilitiesExtInfo,
) -> VirtualClipboardCollectOutcome {
    let ctx = VirtualClipboardCollectContext {
        clipboard,
        file_guard,
        shelf,
        peer_caps,
        expected_seq: None,
    };
    let mut cursor = ClipboardFilesCursor::default();
    collect_virtual_clipboard_tree_offer_since(&ctx, &mut cursor, || true, |op| Some(op()))
}

/// 在阻塞线程中采集被控端本机复制的文件/文件夹路径（兼容旧签名）。
pub fn collect_virtual_clipboard_tree_offer(
    clipboard: &SystemClipboardPort,
    file_guard: &HostFileAccessGuard,
    shelf: &VirtualClipboardShelf,
    peer_caps: &PeerCapabilitiesExtInfo,
) -> Option<ControlMessage> {
    match collect_virtual_clipboard_tree_offer_outcome(clipboard, file_guard, shelf, peer_caps) {
        VirtualClipboardCollectOutcome::Offer(msg) => Some(msg),
        VirtualClipboardCollectOutcome::UnchangedActive
        | VirtualClipboardCollectOutcome::Empty
        | VirtualClipboardCollectOutcome::RetryLater
        | VirtualClipboardCollectOutcome::Cancelled => None,
    }
}

/// 将 `FileTransferFrame::StreamRangeRequest` 路由至应用层 `FileTransferService::serve_shelf_stream_range_request`，
/// 并将单会话 `CancellationToken` 桥接为 `watch::Receiver<bool>` 以在会话断开时 `0ms` 释放本地文件句柄。
pub async fn serve_stream_range_request_with_cancel(
    file_transfer: &FileTransferService,
    shelf: &VirtualClipboardShelf,
    stream: &dyn BulkStream,
    transfer_id: TransferId,
    remote_path: String,
    range: (u64, u64),
    cancel: CancellationToken,
) -> Result<PathBuf, AppError> {
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(cancel.is_cancelled());
    let cancel_for_watch = cancel.clone();
    let watcher = tokio::spawn(async move {
        cancel_for_watch.cancelled().await;
        let _ = cancel_tx.send_replace(true);
    });
    let res = file_transfer
        .serve_shelf_stream_range_request(
            shelf,
            stream,
            transfer_id,
            remote_path.clone(),
            range,
            Some(cancel_rx),
        )
        .await;
    watcher.abort();
    res.map(|_| PathBuf::from(remote_path))
}
