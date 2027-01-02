//! 独立应用观看端纯状态归约与桥接意图回归。
//! @author kongweiguang

use super::*;
use nndesk_ui::{
    AppWindowControlState as Control, AppWindowInputBlock as Block, AppWindowInputEvent as UiInput,
    StandaloneAppWindowBridge, StandaloneAppWindowSnapshot as Snapshot,
    StandaloneAppWindowStatus as Status,
};
use tokio::sync::mpsc;

fn streaming_snapshot() -> Snapshot {
    Snapshot {
        status: Status::Streaming,
        window_id: 7,
        stream_slot: Some(3),
        generation: 9,
        control_state: Control::Ready,
        ..Snapshot::default()
    }
}

fn descriptor(generation: u64, focused: bool) -> nndesk_proto::RemoteAppWindowDescriptor {
    nndesk_proto::RemoteAppWindowDescriptor {
        window_id: 7,
        parent_window_id: None,
        app_id: "app".into(),
        title: "标题".into(),
        kind: nndesk_proto::RemoteAppWindowKind::Main,
        x: 0,
        y: 0,
        width: 800,
        height: 600,
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused,
        stream_slot: Some(3),
        generation,
        state: nndesk_proto::RemoteAppWindowState::Streaming,
    }
}

/// 软暂停保持 Streaming/槽位/代次不动，只撤销 Ready 输入资格；目录未聚焦更新不能误清阻塞。
#[test]
fn streaming_to_occluded_and_focus_preserves_binding_and_block() {
    let mut snapshot = streaming_snapshot();
    let binding = (
        snapshot.window_id,
        snapshot.stream_slot,
        snapshot.generation,
    );
    assert!(state::apply_soft_pause(
        &mut snapshot,
        9,
        nndesk_proto::AppWindowPauseReason::Occluded,
        false
    ));
    assert_eq!(snapshot.status, Status::Streaming);
    assert_eq!(
        (
            snapshot.window_id,
            snapshot.stream_slot,
            snapshot.generation
        ),
        binding
    );
    assert_eq!(snapshot.control_state, Control::Blocked(Block::Occluded));
    assert!(!state::input_allowed(&snapshot, true, false));
    state::reconcile_catalog_control(&mut snapshot, &descriptor(9, false), false);
    assert_eq!(snapshot.control_state, Control::Blocked(Block::Occluded));
    assert_eq!(snapshot.status, Status::Streaming);
    state::reconcile_catalog_control(&mut snapshot, &descriptor(9, true), false);
    assert_eq!(snapshot.control_state, Control::Ready);
    assert!(state::input_allowed(&snapshot, true, false));
}

/// 激活失败仍遮挡时升级为持久遮挡提示，旧代次软提示不得生效。
#[test]
fn activation_failure_upgrades_obstruction_and_rejects_old_generation() {
    let mut snapshot = streaming_snapshot();
    assert!(!state::apply_soft_pause(
        &mut snapshot,
        8,
        nndesk_proto::AppWindowPauseReason::Occluded,
        true
    ));
    assert!(state::apply_soft_pause(
        &mut snapshot,
        9,
        nndesk_proto::AppWindowPauseReason::Occluded,
        true
    ));
    assert_eq!(
        snapshot.control_state,
        Control::Blocked(Block::ObstructionPersistent)
    );
}

/// 软提示在 StreamBound 之前到达时保持阻塞控制态，绑定完成不会伪造 Ready。
#[test]
fn soft_notice_before_stream_bound_survives_binding() {
    let mut snapshot = Snapshot {
        status: Status::Launching {
            app_name: "app".into(),
            can_cancel: false,
        },
        window_id: 7,
        stream_slot: Some(3),
        generation: 9,
        control_state: Control::Background,
        ..Snapshot::default()
    };
    assert!(state::apply_soft_pause(
        &mut snapshot,
        9,
        nndesk_proto::AppWindowPauseReason::FocusLost,
        false
    ));
    snapshot.status = Status::Streaming;
    state::reconcile_catalog_control(&mut snapshot, &descriptor(9, false), false);
    assert_eq!(snapshot.status, Status::Streaming);
    assert_eq!(snapshot.control_state, Control::Blocked(Block::FocusLost));
    assert!(!state::input_allowed(&snapshot, true, false));
}

/// 硬屏障具体安全原因跨 PausedBlocked 目录保留，旧代次或未知原因回退捕获失败。
#[test]
fn hard_pause_preserves_specific_security_reason_across_catalog() {
    assert_eq!(
        state::hard_pause_reason(Some((9, nndesk_proto::AppWindowPauseReason::Locked)), 9),
        nndesk_ui::AppWindowPauseReason::Locked
    );
    assert_eq!(
        state::hard_pause_reason(
            Some((9, nndesk_proto::AppWindowPauseReason::UacOrSecureDesktop)),
            9
        ),
        nndesk_ui::AppWindowPauseReason::UacOrSecureDesktop
    );
    assert_eq!(
        state::hard_pause_reason(Some((8, nndesk_proto::AppWindowPauseReason::Locked)), 9),
        nndesk_ui::AppWindowPauseReason::CaptureError
    );
}

/// 旧代次目录不能覆盖新代次状态，硬暂停后的旧槽绑定仍被判定过期。
#[test]
fn older_generation_never_overwrites_newer_state() {
    assert!(state::generation_not_older(9, 9));
    assert!(state::generation_not_older(9, 10));
    assert!(!state::generation_not_older(9, 8));
    assert!(super::policy::paused_slot_is_stale(Some(3), Some(3)));
    assert!(!super::policy::paused_slot_is_stale(Some(3), Some(4)));
}

/// 撤销控制后排队普通输入丢弃，但 ReleaseAll 释放屏障始终放行，本地激活超时可退出。
#[test]
fn revoked_control_drops_queued_input_except_release_all_and_expires_activation() {
    let mut snapshot = streaming_snapshot();
    snapshot.control_state = Control::Activating;
    assert!(!state::input_allowed(&snapshot, true, false));
    assert!(state::input_allowed(&snapshot, true, true));
    assert!(!state::expire_activation_control(&mut snapshot, 8));
    assert!(state::expire_activation_control(&mut snapshot, 9));
    assert_eq!(snapshot.control_state, Control::Blocked(Block::FocusLost));
    assert!(!state::input_allowed(&snapshot, true, false));
    assert!(state::input_allowed(&snapshot, true, true));
    assert!(!state::expire_activation_control(&mut snapshot, 9));
}

/// 普通焦点请求只发送 Focus；首帧重试显式发送 RequestIdr 而不附带激活命令。
#[test]
fn focus_sends_zero_idr_and_keyframe_request_is_exclusive() {
    let shell = nndesk_proto::SessionId::new();
    let ticket = Ticket {
        connection_generation: 1,
        window_id: 7,
        generation: 3,
        stream_slot: Some(4),
        input_epoch: 1,
    };
    let (sender, mut receiver) = mpsc::channel(256);
    let bridge = Bridge::new(shell, Some(ticket), None, None, sender);
    bridge.request_focus();
    let focus_intent = receiver.try_recv().unwrap();
    assert!(matches!(
        focus_intent,
        Intent::Command(_, _, nndesk_proto::RemoteAppWindowCommand::Focus)
    ));
    assert!(receiver.try_recv().is_err());
    bridge.request_keyframe();
    let keyframe_intent = receiver.try_recv().unwrap();
    assert!(matches!(keyframe_intent, Intent::RequestIdr(_, Some(t)) if t == ticket));
    assert!(receiver.try_recv().is_err());
    // 释放屏障本身仍可被构造为输入意图，不混入激活路径。
    bridge.send_input(UiInput::ReleaseAllModifiers);
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Intent::Input {
            event: UiInput::ReleaseAllModifiers,
            ..
        }
    ));
}

/// P2-1：高频 `Pointer` / `Wheel` 独立于可靠队列并按壳合并；队满下生命周期命令必达且关闭压制复活。
#[test]
fn p2_1_coalesces_pointer_and_wheel_and_guarantees_lifecycle_under_pressure() {
    use super::input_hub::StandaloneInputHub;
    let shell_a = nndesk_proto::SessionId::new();
    let shell_b = nndesk_proto::SessionId::new();
    let ticket = Ticket {
        connection_generation: 1,
        window_id: 7,
        generation: 3,
        stream_slot: Some(4),
        input_epoch: 1,
    };
    let (full_tx, mut full_rx) = mpsc::channel(1);
    let hub2 = Arc::new(StandaloneInputHub::default());
    let ba = Bridge::with_input_hub(
        shell_a,
        Some(ticket),
        None,
        Some(99),
        full_tx.clone(),
        Arc::clone(&hub2),
    );
    let bb = Bridge::with_input_hub(
        shell_b,
        Some(ticket),
        None,
        Some(100),
        full_tx,
        Arc::clone(&hub2),
    );
    ba.request_focus(); // 占满容量=1

    // 高频移动和滚轮绝不挤占主队列，按壳独立保留最新移动与饱和累加滚轮。
    ba.send_input(UiInput::Pointer {
        pos: nndesk_proto::NormalizedCoord { x: 10, y: 20 },
    });
    ba.send_input(UiInput::Pointer {
        pos: nndesk_proto::NormalizedCoord { x: 111, y: 222 },
    });
    ba.send_input(UiInput::Wheel {
        pos: nndesk_proto::NormalizedCoord { x: 1, y: 2 },
        delta_x: 10,
        delta_y: -30,
        high_resolution: false,
    });
    ba.send_input(UiInput::Wheel {
        pos: nndesk_proto::NormalizedCoord { x: 5, y: 6 },
        delta_x: 15,
        delta_y: -20,
        high_resolution: false,
    });
    let coalesced = hub2.drain_coalesced();
    assert_eq!(coalesced.len(), 2);
    assert!(matches!(
        &coalesced[0],
        Intent::Input {
            shell,
            event: UiInput::Pointer { pos },
            ..
        } if *shell == shell_a && pos.x == 111 && pos.y == 222
    ));
    assert!(matches!(
        &coalesced[1],
        Intent::Input {
            shell,
            event: UiInput::Wheel { pos, delta_x: 25, delta_y: -50, high_resolution: false },
            ..
        } if *shell == shell_a && pos.x == 5 && pos.y == 6
    ));

    // 队满下预览 Resize 允许丢弃，提交 Resize / Select / Reconnect / Relaunch 必须保底投递。
    ba.request_resize(100, 100, false);
    ba.request_resize(800, 600, true);
    ba.select_candidate(42);
    ba.reconnect();
    ba.relaunch();
    let urgent = hub2.drain_urgent();
    assert_eq!(urgent.len(), 4);
    assert!(matches!(&urgent[0], Intent::Reconnect(s) if *s == shell_a));
    assert!(matches!(&urgent[1], Intent::Relaunch(s) if *s == shell_a));
    assert!(matches!(&urgent[2], Intent::Select(s, Some(99), 42) if *s == shell_a));
    assert!(matches!(
        &urgent[3],
        Intent::Command(s, Some(t), nndesk_proto::RemoteAppWindowCommand::Resize { width: 800, height: 600, commit: true })
        if *s == shell_a && *t == ticket
    ));

    // 队满下按键释放与按钮释放锁存 `release_all_needed`，避免远端卡键。
    ba.send_input(UiInput::Key {
        scancode: 0x1E,
        hid_usage: Some(0x04),
        state: nndesk_proto::KeyState::Released,
        modifiers: nndesk_proto::ModifierFlags(0),
    });
    let release_urgent = hub2.drain_urgent();
    assert_eq!(release_urgent.len(), 1);
    assert!(matches!(
        &release_urgent[0],
        Intent::Input {
            shell,
            event: UiInput::ReleaseAllModifiers,
            ..
        } if *shell == shell_a
    ));
    // 再次读取已归零（AtomicBool 锁存被消费）。
    assert!(hub2.drain_urgent().is_empty());

    // shell_b 标记 Detach 后压制同壳后续 Pointer / Reconnect / Resize，绝不复活。
    bb.send_input(UiInput::Pointer {
        pos: nndesk_proto::NormalizedCoord { x: 9, y: 9 },
    });
    bb.detach_and_close();
    bb.send_input(UiInput::Pointer {
        pos: nndesk_proto::NormalizedCoord { x: 77, y: 88 },
    });
    bb.reconnect();
    bb.request_resize(1280, 720, true);
    let closed_urgent = hub2.drain_urgent();
    assert_eq!(closed_urgent.len(), 1);
    assert!(matches!(&closed_urgent[0], Intent::Detach(s) if *s == shell_b));
    assert!(hub2.drain_coalesced().is_empty());
    // 原有容量=1 队列仍完好保存 Focus。
    assert!(matches!(
        full_rx.try_recv().unwrap(),
        Intent::Command(_, _, nndesk_proto::RemoteAppWindowCommand::Focus)
    ));
}
