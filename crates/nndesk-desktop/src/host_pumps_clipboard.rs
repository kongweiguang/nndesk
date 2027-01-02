//! 桌面内嵌被控端 250ms 剪贴板轮询发送泵（拆离自 `host_pumps_aux.rs`）。
//!
//! @author kongweiguang

use super::*;
#[path = "host_pumps_clipboard_vfile.rs"]
mod vfile;
use vfile::{VirtualFilePollOutcome, poll_virtual_file_offer_step};

/// 被控端剪贴板变化轮询发送泵参数包。
pub(crate) struct ClipboardTxArgs {
    pub clipboard: Arc<dyn ClipboardPort>,
    pub system_clipboard: Option<Arc<nndesk_infrastructure::SystemClipboardPort>>,
    pub file_guard: Arc<nndesk_infrastructure::HostFileAccessGuard>,
    pub local_clip_shelf: Arc<nndesk_application::tools::VirtualClipboardShelf>,
    pub orchestrator: Arc<nndesk_application::HostSessionOrchestrator>,
    pub session_id: nndesk_domain::SessionId,
    pub allow_file_transfer: Arc<AtomicBool>,
    pub peer_clip: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub clip_enabled: Arc<AtomicBool>,
    pub clip_gate: Option<Arc<crate::host_pumps::clip_bulk::ClipGate>>,
    /// 出站剪贴板摘要去重代次：远端覆写本机剪贴板后必须作废旧摘要。
    pub clipboard_outbound: nndesk_infrastructure::ClipboardOutboundGuard,
    pub cancel_clip: CancellationToken,
}

/// 两阶段剪贴板文件准备与短提交后的单步结果。
enum HostFileOfferStep {
    Offer {
        offer_id: u64,
        message: ControlMessage,
        rollback: Option<nndesk_infrastructure::ClipboardOfferRollback>,
    },
    Legacy {
        files: Vec<nndesk_protocol::OfferedRemoteFile>,
        rollback: Option<nndesk_infrastructure::ClipboardOfferRollback>,
    },
    /// 当前文件批次仍活跃、全部被安全策略过滤，或处于回声/隐私/虚源跳过态；必须跳过文本/图像轮询。
    UnchangedActive,
    Empty,
    Skip,
}

/// 在当前启用代次内按修订号回滚失败/漂移候选的白名单提交；若代次已取消则放弃回滚，绝不复活旧授权。
fn rollback_file_guard_if_live(
    file_guard: &nndesk_infrastructure::HostFileAccessGuard,
    gate: Option<&Arc<crate::host_pumps::clip_bulk::ClipGate>>,
    epoch: Option<&CancellationToken>,
    rollback: Option<nndesk_infrastructure::ClipboardOfferRollback>,
) {
    let Some(rollback) = rollback else {
        return;
    };
    match (gate, epoch) {
        (Some(gate), Some(token)) => {
            let _ = gate.with_epoch(token, || {
                file_guard.rollback_clipboard_offered_files(rollback)
            });
        }
        _ => {
            let _ = file_guard.rollback_clipboard_offered_files(rollback);
        }
    }
}

/// 复核桌面内嵌被控端当前剪贴板同步实时状态；文件供给分支额外要求 `allow_file_transfer` 仍开启。
fn desktop_host_clipboard_live(
    args: &ClipboardTxArgs,
    epoch: Option<&CancellationToken>,
    require_file_transfer: bool,
) -> bool {
    !args.cancel_clip.is_cancelled()
        && args.clip_enabled.load(Ordering::Acquire)
        && args.orchestrator.owns_clipboard_sync(args.session_id)
        && (!require_file_transfer || args.allow_file_transfer.load(Ordering::Acquire))
        && epoch.is_none_or(|token| !token.is_cancelled())
}

/// 生成 250ms 被控端剪贴板变化轮询发送泵：
/// 对支持 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 的对端走两阶段准备/短提交下发 `ClipboardVirtualFilesOffer`，
/// 对旧端走两阶段 `RemoteFilesOffered` 并共享 `last_files_seq` 候选游标与 `last_sent` 去重重置语义。
pub(crate) fn spawn_clipboard_tx_task(args: ClipboardTxArgs) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_polled_seq: Option<u64> = None;
        let mut last_files_cursor = nndesk_infrastructure::ClipboardFilesCursor::default();
        // 出站去重绑定远端覆写代次：远端写入本机剪贴板后，本地重新复制回原内容必须重发。
        let mut last_sent: Option<(u64, blake3::Hash)> = None;
        let mut next_offer_id = 1_u64;
        loop {
            tokio::select! {
                _ = args.cancel_clip.cancelled() => break,
                _ = interval.tick() => {
                    if !args.clip_enabled.load(Ordering::Acquire) {
                        continue;
                    }
                    if !args.orchestrator.owns_clipboard_sync(args.session_id) {
                        continue;
                    }
                    let epoch = args.clip_gate.as_ref().and_then(|gate| gate.token());
                    if args.clip_gate.is_some() && epoch.is_none() { continue; }
                    let seq_before = args.clipboard.change_sequence();
                    if seq_before.is_some() && seq_before == last_polled_seq {
                        continue;
                    }
                    if let Some(ref sys_clip) = args.system_clipboard
                        && args.allow_file_transfer.load(Ordering::Acquire)
                        && let Some(peer_ext) = args.orchestrator.peer_capabilities_ext(args.session_id)
                    {
                        let sys_seq_before = sys_clip.change_sequence();
                        if peer_ext.supports(nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE) {
                            match poll_virtual_file_offer_step(
                                &args,
                                sys_clip,
                                &peer_ext,
                                epoch.as_ref(),
                                seq_before,
                                sys_seq_before,
                                &mut last_files_cursor,
                                &mut last_polled_seq,
                                &mut last_sent,
                            )
                            .await
                            {
                                VirtualFilePollOutcome::ContinueLoop => continue,
                                VirtualFilePollOutcome::FallThrough => {}
                            }
                        } else if peer_ext.supports(nndesk_protocol::FEAT_REMOTE_FILE_OFFER) {
                            let sc = Arc::clone(sys_clip);
                            let fg = Arc::clone(&args.file_guard);
                            let gate = args.clip_gate.clone();
                            let offer_epoch = epoch.clone();
                            let cancel_bg = args.cancel_clip.clone();
                            let sync_bg = Arc::clone(&args.clip_enabled);
                            let orch_bg = Arc::clone(&args.orchestrator);
                            let sid_bg = args.session_id;
                            let allow_ft_bg = Arc::clone(&args.allow_file_transfer);
                            let files_cursor = last_files_cursor;
                            let join = tokio::task::spawn_blocking(move || {
                                use crate::host_net_diag::{
                                    ClipboardPostReadGate, PreparedLegacyClipboardFilesOutcome,
                                    evaluate_clipboard_slow_read_gate,
                                    prepare_offered_clipboard_files_since,
                                };
                                let mut cursor = files_cursor;
                                let prepared = prepare_offered_clipboard_files_since(
                                    &sc,
                                    &mut cursor,
                                    Some(&fg),
                                );
                                let live_ok = !cancel_bg.is_cancelled()
                                    && sync_bg.load(Ordering::Acquire)
                                    && orch_bg.owns_clipboard_sync(sid_bg)
                                    && allow_ft_bg.load(Ordering::Acquire)
                                    && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                                if evaluate_clipboard_slow_read_gate(
                                    live_ok,
                                    sys_seq_before,
                                    sc.change_sequence(),
                                ) != ClipboardPostReadGate::Proceed
                                {
                                    return (files_cursor, HostFileOfferStep::Skip);
                                }
                                match prepared {
                                    PreparedLegacyClipboardFilesOutcome::Prepared(prep) => {
                                        if fg.verify_console_identity().is_err() {
                                            let clear_op = || fg.commit_clipboard_offered_files(&[]);
                                            match (&gate, &offer_epoch) {
                                                (Some(gate), Some(token)) => {
                                                    let _ = gate.with_epoch(token, clear_op);
                                                }
                                                _ => clear_op(),
                                            }
                                            return (files_cursor, HostFileOfferStep::Skip);
                                        }
                                        let commit_op = || {
                                            let rollback =
                                                prep.commit_whitelist_with_rollback(Some(&fg));
                                            HostFileOfferStep::Legacy {
                                                files: prep.into_files(),
                                                rollback,
                                            }
                                        };
                                        match (&gate, &offer_epoch) {
                                            (Some(gate), Some(token)) => {
                                                match gate.with_epoch(token, commit_op) {
                                                    Some(step) => (cursor, step),
                                                    None => (files_cursor, HostFileOfferStep::Skip),
                                                }
                                            }
                                            _ => (cursor, commit_op()),
                                        }
                                    }
                                    PreparedLegacyClipboardFilesOutcome::AllFiltered => {
                                        let clear_op = || fg.commit_clipboard_offered_files(&[]);
                                        match (&gate, &offer_epoch) {
                                            (Some(gate), Some(token)) => {
                                                match gate.with_epoch(token, clear_op) {
                                                    Some(()) => (
                                                        cursor,
                                                        HostFileOfferStep::UnchangedActive,
                                                    ),
                                                    None => (files_cursor, HostFileOfferStep::Skip),
                                                }
                                            }
                                            _ => {
                                                clear_op();
                                                (cursor, HostFileOfferStep::UnchangedActive)
                                            }
                                        }
                                    }
                                    PreparedLegacyClipboardFilesOutcome::UnchangedActive => {
                                        (cursor, HostFileOfferStep::UnchangedActive)
                                    }
                                    PreparedLegacyClipboardFilesOutcome::Empty => {
                                        (cursor, HostFileOfferStep::Empty)
                                    }
                                    PreparedLegacyClipboardFilesOutcome::RetryLater => {
                                        (files_cursor, HostFileOfferStep::Skip)
                                    }
                                }
                            })
                            .await;
                            let (cursor, step) = match join {
                                Ok(pair) => pair,
                                Err(err) => {
                                    tracing::warn!(%err, "桌面被控端旧版剪贴板文件采集任务异常退出，跳过本轮");
                                    continue;
                                }
                            };
                            match step {
                                HostFileOfferStep::Skip => continue,
                                HostFileOfferStep::Legacy { files, rollback } => {
                                    if !desktop_host_clipboard_live(&args, epoch.as_ref(), true) {
                                        args.file_guard.clear_clipboard_offered_files();
                                        continue;
                                    }
                                    if args.clipboard.change_sequence() != seq_before
                                        || sys_clip.change_sequence() != sys_seq_before
                                    {
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        continue;
                                    }
                                    let offer_id = next_offer_id;
                                    next_offer_id = next_offer_id.saturating_add(1);
                                    if args
                                        .webrtc_slot
                                        .send_control_prefer_p2p(
                                            &args.peer_clip,
                                            &ControlMessage::RemoteFilesOffered { offer_id, files },
                                        )
                                        .await
                                        .is_err()
                                    {
                                        rollback_file_guard_if_live(
                                            &args.file_guard,
                                            args.clip_gate.as_ref(),
                                            epoch.as_ref(),
                                            rollback,
                                        );
                                        tracing::warn!("发送普通文件供给失败，已回滚候选白名单并保留轮询等待下一拍重试");
                                        continue;
                                    }
                                    crate::host_net_diag::commit_file_offer_sent(
                                        &mut last_files_cursor,
                                        &mut last_polled_seq,
                                        &mut last_sent,
                                        cursor,
                                        seq_before,
                                    );
                                    continue;
                                }
                                HostFileOfferStep::UnchangedActive => {
                                    if desktop_host_clipboard_live(&args, epoch.as_ref(), true)
                                        && args.clipboard.change_sequence() == seq_before
                                        && sys_clip.change_sequence() == sys_seq_before
                                    {
                                        last_files_cursor = cursor;
                                    }
                                    continue;
                                }
                                HostFileOfferStep::Empty => {
                                    if !desktop_host_clipboard_live(&args, epoch.as_ref(), true)
                                        || args.clipboard.change_sequence() != seq_before
                                        || sys_clip.change_sequence() != sys_seq_before
                                    {
                                        continue;
                                    }
                                    last_files_cursor = cursor;
                                }
                                HostFileOfferStep::Offer { .. } => {}
                            }
                        }
                    }
                    match args.clipboard.read().await {
                        Ok(Some(payload)) => {
                            if !desktop_host_clipboard_live(&args, epoch.as_ref(), false)
                                || args.clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            let clear_files = || {
                                args.file_guard.clear_clipboard_offered_files();
                                args.local_clip_shelf.clear_and_withdraw();
                            };
                            if let (Some(gate), Some(token)) = (&args.clip_gate, &epoch) {
                                if gate.with_epoch(token, clear_files).is_none() {
                                    continue;
                                }
                            } else {
                                clear_files();
                            }
                            let mut hasher = blake3::Hasher::new();
                            match &payload {
                                nndesk_application::ports::system::ClipboardPayload::Text(text) => {
                                    hasher.update(b"T:");
                                    hasher.update(text.as_bytes());
                                }
                                nndesk_application::ports::system::ClipboardPayload::ImagePng(
                                    png,
                                ) => {
                                    hasher.update(b"I:");
                                    hasher.update(png);
                                }
                            }
                            let digest = Some(hasher.finalize());
                            if !nndesk_infrastructure::clipboard_payload_fits_control_frame(&payload)
                            {
                                tracing::warn!(
                                    bytes = nndesk_application::clipboard_payload_len(&payload),
                                    "被控端剪贴板载荷超过单帧预算，本轮跳过同步"
                                );
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if digest.is_some_and(|digest| args.clipboard_outbound.is_duplicate(last_sent, digest)) {
                                last_polled_seq = seq_before;
                                continue;
                            }
                            if args.webrtc_slot
                                .send_control_prefer_p2p(&args.peer_clip, &ControlMessage::ClipboardUpdate(payload))
                                .await
                                .is_err()
                            {
                                tracing::warn!("发送被控端剪贴板更新失败，保留轮询等待下一拍重试");
                                continue;
                            }
                            if let Some(digest) = digest {
                                last_sent = Some((args.clipboard_outbound.generation(), digest));
                            }
                            last_polled_seq = seq_before;
                        }
                        Ok(None) => {
                            if !desktop_host_clipboard_live(&args, epoch.as_ref(), false)
                                || args.clipboard.change_sequence() != seq_before
                            {
                                continue;
                            }
                            last_polled_seq = seq_before;
                        }
                        Err(_) => {
                            debug!("读取被控端剪贴板失败，等待下一轮重试");
                        }
                    }
                }
            }
        }
    })
}
