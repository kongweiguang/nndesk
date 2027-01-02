//! 显式主屏切屏锁序执行与无头被控端高权限输入请求评估（`session_control_dispatch` 子模块）。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::ControlMessage;
use nndesk_domain::AccessMode;

/// 显式主屏切屏在持有 `runner_op_lock` 下的最小执行依赖包，供控制面与回归测试复用同一套生产锁序。
pub(crate) struct ExplicitSwitchArgs<'a> {
    pub(crate) runner_op_lock: &'a tokio::sync::Mutex<()>,
    pub(crate) orchestrator: &'a nndesk_application::HostSessionOrchestrator,
    pub(crate) session_id: nndesk_domain::SessionId,
    pub(crate) subordinate_runners: &'a crate::session_pumps::subordinate::SubordinateDisplayMap,
    pub(crate) media_runner: &'a std::sync::Mutex<Option<nndesk_media::HostMediaRunner>>,
    pub(crate) capture_backend: &'static str,
    pub(crate) webrtc_slot: &'a crate::host_ext_handlers::WebRtcSessionSlot,
    pub(crate) peer: &'a Arc<nndesk_transport::IrohPeerTransport>,
}

/// 评估无头被控端 `RequestInputElevation` 请求的真实受理结果与面向用户的中文说明。
///
/// 设计原因：仅当会话为 `FullControl`、当前平台为 Windows 且进程实际具备 `SYSTEM` 或 `uiAccess=true`
/// 权限时才返回 `accepted = true`；其余场景必须如实拒绝并给出可执行的恢复指引，
/// 杜绝无头用户态进程虚报高权限后误清 UIPI 阻断跟踪器。
pub fn evaluate_headless_input_elevation_request(
    granted_mode: AccessMode,
    is_windows: bool,
    has_elevated_input_privilege: bool,
) -> (bool, &'static str) {
    if granted_mode != AccessMode::FullControl {
        return (false, "观看模式会话禁止请求启用被控端高权限系统服务");
    }
    if !is_windows {
        return (
            false,
            "被控端当前非 Windows 平台，暂不支持启用 Windows 高权限系统服务",
        );
    }
    if has_elevated_input_privilege {
        return (true, "被控端已运行于系统服务高权限模式");
    }
    (
        false,
        "当前无头被控端未运行于高权限系统服务模式（缺少 SYSTEM / uiAccess 权限），请以管理员身份安装并启动 NNDeskHostService 系统服务后重连",
    )
}

/// 在持有 `runner_op_lock` 下执行显式主屏切屏：先按 `(display_id, expected_revision)` 复核编排器逻辑目标，
/// 防止排队等待锁期间已被新目标（含 `1 → 2 → 1` 同 ID 回切）取代的旧请求发起多余物理切屏、
/// 误清更新请求的 pending 围栏或回滚新目标；随后消费真实确认的 `actual_display_id` 原子提交并推送权威 `NegotiateStream`。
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
            "显式切屏获得 runner_op_lock 前已被更新目标取代或会话已结束，跳过物理切屏"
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
            "显式切屏退订副屏后已被更新目标取代或会话结束，跳过物理切屏"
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
