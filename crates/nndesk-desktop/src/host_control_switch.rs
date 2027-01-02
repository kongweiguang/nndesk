//! 桌面内嵌被控端显式主屏切屏锁内协调事务（拆离自 `host_control_dispatch.rs`）。
//
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::ControlMessage;
use nndesk_transport::IrohPeerTransport;

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 桌面被控端显式主屏切屏在持有 `runner_op_lock` 下的最小执行依赖包，供控制面与回归测试复用同一套生产锁序。
pub(crate) struct ExplicitSwitchArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a nndesk_application::HostSessionOrchestrator,
    pub(crate) session_id: nndesk_domain::SessionId,
    pub(crate) subordinate_runners: &'a crate::host_pumps::subordinate::SubordinateDisplayMap,
    pub(crate) media_runner: &'a std::sync::Mutex<Option<nndesk_media::HostMediaRunner>>,
    pub(crate) capture_backend: &'static str,
    pub(crate) webrtc_slot: &'a WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<IrohPeerTransport>,
}

/// 在持有 `runner_op_lock` 下执行桌面被控端显式主屏切屏：先按 `(display_id, expected_revision)` 复核编排器逻辑目标，
/// 退订副屏后二次复核，再消费真实确认的 `actual_display_id` 原子提交并推送权威 `NegotiateStream`。
pub(crate) async fn run_locked_explicit_display_switch(
    args: ExplicitSwitchArgs<'_>,
    display_id: u16,
    expected_revision: u64,
) {
    let _runner_guard = args.runner_op_lock.lock().await;
    if args
        .orchestrator
        .session_negotiated_if_explicit_display_selection(
            args.session_id,
            display_id,
            expected_revision,
        )
        .is_none()
    {
        tracing::debug!(
            session_id = %args.session_id,
            display_id,
            expected_revision,
            "桌面被控端显式切屏获得 runner_op_lock 前已被更新目标取代或会话已结束，跳过物理切屏"
        );
        return;
    }
    args.subordinate_runners
        .unsubscribe_display(display_id)
        .await;
    // 退订副屏的异步关闭窗口内可能已被更新切屏目标取代或会话结束，必须二次复核后再发起物理切屏。
    if args
        .orchestrator
        .session_negotiated_if_explicit_display_selection(
            args.session_id,
            display_id,
            expected_revision,
        )
        .is_none()
    {
        tracing::debug!(
            session_id = %args.session_id,
            display_id,
            expected_revision,
            "桌面被控端显式切屏退订副屏后已被更新目标取代或会话已结束，跳过物理切屏"
        );
        return;
    }
    match args
        .subordinate_runners
        .confirm_primary_display_switch(display_id, args.capture_backend)
        .await
    {
        Ok(actual_display_id) => {
            if let Some(latest_neg) = args
                .orchestrator
                .confirm_explicit_display_switch_if_matches(
                    args.session_id,
                    display_id,
                    expected_revision,
                    actual_display_id,
                )
            {
                let msg = ControlMessage::NegotiateStream(latest_neg);
                let _ = args
                    .webrtc_slot
                    .send_control_prefer_p2p(args.peer, &msg)
                    .await;
            }
        }
        Err(err) => {
            let actual_id = args
                .media_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .map(|runner| runner.active_display_id());
            if actual_id.is_none() {
                // 物理运行器在切屏失败结算前已消失，仅当逻辑目标与修订号仍为本次请求时清理排队标记。
                args.orchestrator
                    .clear_pending_explicit_display_selection_if_revision(
                        args.session_id,
                        display_id,
                        expected_revision,
                    );
            }
            if let Some(actual_display_id) = actual_id
                && let Some(restored_neg) = args
                    .orchestrator
                    .reconcile_explicit_display_switch_if_matches(
                        args.session_id,
                        display_id,
                        expected_revision,
                        actual_display_id,
                    )
            {
                if let Some(latest_neg) = args
                    .orchestrator
                    .session_negotiated_if_explicit_display_selection(
                        args.session_id,
                        restored_neg.display_id,
                        expected_revision,
                    )
                {
                    let msg = ControlMessage::NegotiateStream(latest_neg);
                    let _ = args
                        .webrtc_slot
                        .send_control_prefer_p2p(args.peer, &msg)
                        .await;
                }
                tracing::warn!(%err, display_id, expected_revision, actual_display_id, "确认主屏切屏失败，已回退逻辑目标至实际采集屏");
            } else {
                tracing::warn!(%err, display_id, expected_revision, actual_id = ?actual_id, "确认主屏切屏失败，跳过回退（可能已被更新切屏取代或无活跃运行器）");
            }
        }
    }
}
