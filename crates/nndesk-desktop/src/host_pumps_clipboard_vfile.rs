//! 桌面内嵌被控端双向虚拟文件树剪贴板轮询分支（拆离自 `host_pumps_clipboard.rs`）。
//!
//! @author kongweiguang

use super::*;

/// 虚拟文件树轮询单拍控制结果。
pub(super) enum VirtualFilePollOutcome {
    ContinueLoop,
    FallThrough,
}

/// 轮询支持 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 的系统剪贴板并执行两阶段准备/短提交。
#[allow(clippy::too_many_arguments)]
pub(super) async fn poll_virtual_file_offer_step(
    args: &ClipboardTxArgs,
    sys_clip: &Arc<nndesk_infrastructure::SystemClipboardPort>,
    peer_ext: &nndesk_protocol::PeerCapabilitiesExtInfo,
    epoch: Option<&CancellationToken>,
    seq_before: Option<u64>,
    sys_seq_before: Option<u64>,
    last_files_cursor: &mut nndesk_infrastructure::ClipboardFilesCursor,
    last_polled_seq: &mut Option<u64>,
    last_sent: &mut Option<(u64, blake3::Hash)>,
) -> VirtualFilePollOutcome {
    let epoch = epoch.cloned();
    let sc = Arc::clone(sys_clip);
    let fg = Arc::clone(&args.file_guard);
    let sh = Arc::clone(&args.local_clip_shelf);
    let ext = peer_ext.clone();
    let gate = args.clip_gate.clone();
    let offer_epoch = epoch.clone();
    let cancel_bg = args.cancel_clip.clone();
    let sync_bg = Arc::clone(&args.clip_enabled);
    let orch_bg = Arc::clone(&args.orchestrator);
    let sid_bg = args.session_id;
    let allow_ft_bg = Arc::clone(&args.allow_file_transfer);
    let files_cursor = *last_files_cursor;
    let join = tokio::task::spawn_blocking(move || {
        use crate::host_net_diag::{ClipboardPostReadGate, evaluate_clipboard_slow_read_gate};
        let mut cursor = files_cursor;
        let raw = match sc.poll_changed_files_state_since(&mut cursor) {
            Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(paths)) if !paths.is_empty() => {
                paths
            }
            Ok(nndesk_infrastructure::ClipboardFilesPoll::UnchangedActive) => {
                let live_ok = !cancel_bg.is_cancelled()
                    && sync_bg.load(Ordering::Acquire)
                    && orch_bg.owns_clipboard_sync(sid_bg)
                    && allow_ft_bg.load(Ordering::Acquire)
                    && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                return if evaluate_clipboard_slow_read_gate(
                    live_ok,
                    sys_seq_before,
                    sc.change_sequence(),
                ) == ClipboardPostReadGate::Proceed
                {
                    (cursor, HostFileOfferStep::UnchangedActive)
                } else {
                    (files_cursor, HostFileOfferStep::Skip)
                };
            }
            Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(_))
            | Ok(nndesk_infrastructure::ClipboardFilesPoll::Absent) => {
                let live_ok = !cancel_bg.is_cancelled()
                    && sync_bg.load(Ordering::Acquire)
                    && orch_bg.owns_clipboard_sync(sid_bg)
                    && allow_ft_bg.load(Ordering::Acquire)
                    && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
                return if evaluate_clipboard_slow_read_gate(
                    live_ok,
                    sys_seq_before,
                    sc.change_sequence(),
                ) == ClipboardPostReadGate::Proceed
                {
                    (cursor, HostFileOfferStep::Empty)
                } else {
                    (files_cursor, HostFileOfferStep::Skip)
                };
            }
            Err(err) => {
                tracing::warn!(%err, "桌面被控端读取剪贴板文件失败，等待下一拍重试");
                return (files_cursor, HostFileOfferStep::Skip);
            }
        };
        // 慢速规范化、敏感黑名单过滤与 1.5s 目录树枚举全部在 `ClipGate` 锁外完成。
        let prepared_paths = fg.prepare_clipboard_offered_files(&raw);
        let prepared_offer =
            (!prepared_paths.is_empty()).then(|| sh.prepare_offer_paths(&prepared_paths));
        let live_ok = !cancel_bg.is_cancelled()
            && sync_bg.load(Ordering::Acquire)
            && orch_bg.owns_clipboard_sync(sid_bg)
            && allow_ft_bg.load(Ordering::Acquire)
            && offer_epoch.as_ref().is_none_or(|t| !t.is_cancelled());
        if evaluate_clipboard_slow_read_gate(live_ok, sys_seq_before, sc.change_sequence())
            != ClipboardPostReadGate::Proceed
        {
            return (files_cursor, HostFileOfferStep::Skip);
        }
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
            if prepared_paths.is_empty() {
                fg.commit_clipboard_offered_files(&[]);
                sh.clear_and_withdraw();
                return HostFileOfferStep::UnchangedActive;
            }
            let rollback = fg.commit_clipboard_offered_files_with_rollback(&prepared_paths);
            let Some(prep) = prepared_offer else {
                if let Some(rollback) = rollback {
                    fg.rollback_clipboard_offered_files(rollback);
                }
                sh.clear_and_withdraw();
                return HostFileOfferStep::UnchangedActive;
            };
            let snapshot = sh.commit_prepared_offer(prep);
            let offer_id = snapshot.offer_id;
            match snapshot.to_control_message_for_peer(&ext, true) {
                Some(message) => HostFileOfferStep::Offer {
                    offer_id,
                    message,
                    rollback,
                },
                None => {
                    sh.revoke_offer(offer_id);
                    if let Some(rollback) = rollback {
                        fg.rollback_clipboard_offered_files(rollback);
                    }
                    sh.clear_and_withdraw();
                    HostFileOfferStep::UnchangedActive
                }
            }
        };
        match (&gate, &offer_epoch) {
            (Some(gate), Some(token)) => match gate.with_epoch(token, commit_op) {
                Some(step) => (cursor, step),
                None => (files_cursor, HostFileOfferStep::Skip),
            },
            _ => (cursor, commit_op()),
        }
    })
    .await;
    let (cursor, step) = match join {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(%err, "桌面被控端剪贴板文件目录树采集任务异常退出，跳过本轮");
            return VirtualFilePollOutcome::ContinueLoop;
        }
    };
    match step {
        HostFileOfferStep::Skip => {
            return VirtualFilePollOutcome::ContinueLoop;
        }
        HostFileOfferStep::Offer {
            offer_id,
            message: msg,
            rollback,
        } => {
            let offer_guard = args.local_clip_shelf.guard_pending_offer(offer_id);
            if !desktop_host_clipboard_live(args, epoch.as_ref(), true) {
                offer_guard.disarm();
                args.local_clip_shelf.clear_and_withdraw();
                args.file_guard.clear_clipboard_offered_files();
                return VirtualFilePollOutcome::ContinueLoop;
            }
            if args.clipboard.change_sequence() != seq_before
                || sys_clip.change_sequence() != sys_seq_before
            {
                // 仅候选失效：精确撤销本批候选快照并回滚白名单，保留历史有效 A。
                offer_guard.revoke();
                rollback_file_guard_if_live(
                    &args.file_guard,
                    args.clip_gate.as_ref(),
                    epoch.as_ref(),
                    rollback,
                );
                return VirtualFilePollOutcome::ContinueLoop;
            }
            if args
                .webrtc_slot
                .send_control_prefer_p2p(&args.peer_clip, &msg)
                .await
                .is_err()
            {
                // 发送失败撤销本批候选，避免重试占位挤出 4 槽货架中的历史有效快照。
                offer_guard.revoke();
                rollback_file_guard_if_live(
                    &args.file_guard,
                    args.clip_gate.as_ref(),
                    epoch.as_ref(),
                    rollback,
                );
                tracing::warn!("发送剪贴板文件供给失败，已撤销候选快照并保留轮询等待下一拍重试");
                return VirtualFilePollOutcome::ContinueLoop;
            }
            // 已向对端发送文件供给：仅在确认货架快照成功时提交文件游标并作废旧文本/图像出站去重缓存；
            // 若在途发送期间被撤回/清空导致 confirm 返回 false，则放弃提交游标并按修订号回滚白名单。
            if !offer_guard.confirm() {
                rollback_file_guard_if_live(
                    &args.file_guard,
                    args.clip_gate.as_ref(),
                    epoch.as_ref(),
                    rollback,
                );
                return VirtualFilePollOutcome::ContinueLoop;
            }
            crate::host_net_diag::commit_file_offer_sent(
                last_files_cursor,
                last_polled_seq,
                last_sent,
                cursor,
                seq_before,
            );
            return VirtualFilePollOutcome::ContinueLoop;
        }
        HostFileOfferStep::UnchangedActive => {
            if desktop_host_clipboard_live(args, epoch.as_ref(), true)
                && args.clipboard.change_sequence() == seq_before
                && sys_clip.change_sequence() == sys_seq_before
            {
                *last_files_cursor = cursor;
            }
            return VirtualFilePollOutcome::ContinueLoop;
        }
        HostFileOfferStep::Empty => {
            if !desktop_host_clipboard_live(args, epoch.as_ref(), true)
                || args.clipboard.change_sequence() != seq_before
                || sys_clip.change_sequence() != sys_seq_before
            {
                return VirtualFilePollOutcome::ContinueLoop;
            }
            *last_files_cursor = cursor;
        }
        HostFileOfferStep::Legacy { .. } => {}
    }
    VirtualFilePollOutcome::FallThrough
}
