//! `DeviceName` 强校验与切屏回滚重选/挂起回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::bounded;
use nndesk_application::AppError;
use nndesk_domain::CursorCaptureMode;
use tokio::sync::watch;

use super::fixtures::{NoopEncoder, RecordingCapturer, make_loop_state, make_pending};
use crate::pipeline::{
    cursor_mailbox::{CursorMailbox, CursorModeControl},
    host_runner::{
        HostLoopContext, loop_state::PendingSwitchRollbackCapturer, run_host_loop,
    },
    should_accept_confirmed_display_frame,
    still_keepalive::SharedHostCounters,
};

#[test]
fn confirmed_display_frame_requires_matching_windows_device_name() {
    let (pending, _rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    assert!(
        !should_accept_confirmed_display_frame(&pending, 1, Some(r"\\.\DISPLAY1")),
        "冲突 DeviceName 必须拒绝确认"
    );
    assert!(
        should_accept_confirmed_display_frame(&pending, 0, Some(r"\\.\display2")),
        "DeviceName 大小写不敏感匹配应允许重编号确认"
    );
    assert!(should_accept_confirmed_display_frame(&pending, 1, None));
    assert!(should_accept_confirmed_display_frame(
        &pending,
        1,
        Some("   ")
    ));
    assert!(!should_accept_confirmed_display_frame(&pending, 0, None));

    let (pending_no_name, _rx2) = make_pending(1, 0, None);
    assert!(should_accept_confirmed_display_frame(
        &pending_no_name,
        1,
        Some(r"\\.\DISPLAY1")
    ));
}

#[test]
fn rollback_reselects_previous_display_when_saved_capturer_requires_it() {
    let dxgi_selections = Arc::new(Mutex::new(Vec::new()));
    let dxgi_selected_devices = Arc::new(Mutex::new(Vec::new()));
    let gdi_selections = Arc::new(Mutex::new(Vec::new()));
    let label_slot = Arc::new(Mutex::new(Some("GDI")));
    let shared_active = Arc::new(AtomicU16::new(0));
    let mut dxgi = RecordingCapturer::new("DXGI", Arc::clone(&dxgi_selections));
    dxgi.selected_devices = Arc::clone(&dxgi_selected_devices);
    let saved = PendingSwitchRollbackCapturer {
        capturer: Box::new(dxgi),
        backend_label: Some("DXGI"),
        needs_reselect_previous: true,
        previous_device_name: Some(r"\\.\DISPLAY1".to_owned()),
    };
    let mut state = make_loop_state(
        Box::new(RecordingCapturer::new("GDI", Arc::clone(&gdi_selections))),
        Arc::clone(&label_slot),
        Arc::clone(&shared_active),
        0,
        saved,
    );
    let (pending, reply_rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    state.rollback_display_switch(pending, true);

    assert_eq!(state.capturer.backend_label(), Some("DXGI"));
    assert_eq!(
        *label_slot.lock().unwrap_or_else(|p| p.into_inner()),
        Some("DXGI")
    );
    assert_eq!(
        *dxgi_selected_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner()),
        vec![(0, r"\\.\DISPLAY1".to_owned())],
        "needs_reselect_previous=true 且存在 previous_device_name 时 DXGI 回滚必须调用 select_display_for_device"
    );
    assert!(
        dxgi_selections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    assert!(
        gdi_selections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    assert_eq!(state.active_display_id, 0);
    assert_eq!(shared_active.load(Ordering::Acquire), 0);
    let reply = reply_rx.try_recv().expect("timeout error reply");
    assert_eq!(reply.0, 7);
    assert!(matches!(reply.1, Err(AppError::Timeout(_))));
}

#[test]
fn rollback_skips_reselect_when_saved_capturer_remained_on_previous() {
    let dxgi_selections = Arc::new(Mutex::new(Vec::new()));
    let label_slot = Arc::new(Mutex::new(Some("GDI")));
    let shared_active = Arc::new(AtomicU16::new(0));
    let saved = PendingSwitchRollbackCapturer {
        capturer: Box::new(RecordingCapturer::new("DXGI", Arc::clone(&dxgi_selections))),
        backend_label: Some("DXGI"),
        needs_reselect_previous: false,
        previous_device_name: Some(r"\\.\DISPLAY1".to_owned()),
    };
    let mut state = make_loop_state(
        Box::new(RecordingCapturer::new(
            "GDI",
            Arc::new(Mutex::new(Vec::new())),
        )),
        Arc::clone(&label_slot),
        Arc::clone(&shared_active),
        0,
        saved,
    );
    let (pending, _reply_rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    state.rollback_display_switch(pending, true);

    assert_eq!(state.capturer.backend_label(), Some("DXGI"));
    assert!(
        dxgi_selections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "needs_reselect_previous=false 时不应重复调用 select_display"
    );
}

#[test]
fn rollback_restore_failure_suspends_capture_until_valid_switch_succeeds() {
    let dxgi_selections = Arc::new(Mutex::new(Vec::new()));
    let label_slot = Arc::new(Mutex::new(Some("GDI")));
    let shared_active = Arc::new(AtomicU16::new(1));
    let mut dxgi = RecordingCapturer::new("DXGI", Arc::clone(&dxgi_selections));
    dxgi.fail_select_id = Some(0);
    let saved = PendingSwitchRollbackCapturer {
        capturer: Box::new(dxgi),
        backend_label: Some("DXGI"),
        needs_reselect_previous: true,
        previous_device_name: Some(r"\\.\DISPLAY1".to_owned()),
    };
    let mut state = make_loop_state(
        Box::new(RecordingCapturer::new(
            "GDI",
            Arc::new(Mutex::new(Vec::new())),
        )),
        Arc::clone(&label_slot),
        Arc::clone(&shared_active),
        1,
        saved,
    );
    let (pending, reply_rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    state.rollback_display_switch(pending, true);

    assert_eq!(state.active_display_id, 1);
    assert_eq!(shared_active.load(Ordering::Acquire), 1);
    assert!(state.capture_suspended_after_rollback_failure);
    assert!(state.counters.access_lost_events.load(Ordering::Acquire) > 0);
    let reply = reply_rx.try_recv().expect("rollback failure reply");
    let err = reply.1.expect_err("rollback failure must return Err");
    assert!(!err.to_string().contains("已恢复显示器"));

    let loop_captures = Arc::new(AtomicU64::new(0));
    let mut loop_cap = RecordingCapturer::new("DXGI", Arc::new(Mutex::new(Vec::new())));
    loop_cap.fail_select_id = Some(0);
    loop_cap.capture_calls = Arc::clone(&loop_captures);
    let (cmd_tx, cmd_rx) = bounded(8);
    let (encoded_tx, _encoded_rx) = bounded(4);
    let (cursor_tx, _cursor_rx) = bounded(4);
    let (fatal_tx, _fatal_rx) = watch::channel(None);
    let (recovery_tx, _recovery_rx) = watch::channel(None);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop_flag);
    let (expired_pending, expired_rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    expired_pending.cancelled.store(true, Ordering::Release);
    let loop_handle = std::thread::spawn(move || {
        run_host_loop(HostLoopContext {
            capturer: Box::new(loop_cap),
            encoder: Box::new(NoopEncoder),
            config: crate::pipeline::HostMediaConfig {
                initial_display_id: 1,
                capture_timeout_ms: 5,
                ..crate::pipeline::HostMediaConfig::default()
            },
            recycle_pool: None,
            cmd_rx,
            encoded_tx,
            cursor_tx,
            cursor_mailbox: Arc::new(CursorMailbox::new()),
            cursor_mode: Arc::new(CursorModeControl::new(CursorCaptureMode::Excluded)),
            stop_flag: stop_thread,
            pending_idr: Arc::new(AtomicBool::new(false)),
            budget_paused: Arc::new(AtomicBool::new(false)),
            budget_generation: Arc::new(AtomicU64::new(0)),
            min_active_seq: Arc::new(AtomicU64::new(0)),
            active_display_id: Arc::new(AtomicU16::new(1)),
            counters: Arc::new(SharedHostCounters::new(1)),
            capture_backend_label: Arc::new(Mutex::new(Some("DXGI"))),
            fatal_exit: fatal_tx,
            encoder_recovery: recovery_tx,
            startup_gate: None,
            require_fresh_cursor_frame: false,
            pending_display_switch: Some(expired_pending),
        });
    });

    let expired_reply = expired_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("expired rollback reply");
    assert!(matches!(expired_reply.1, Err(AppError::InvalidState(_))));
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(loop_captures.load(Ordering::Acquire), 0);

    cmd_tx
        .send(crate::pipeline::HostPipelineCommand::SwitchDisplay(1))
        .expect("send valid recovery switch");
    let deadline = Instant::now() + Duration::from_secs(2);
    while loop_captures.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    stop_flag.store(true, Ordering::Release);
    loop_handle.join().expect("host loop exited cleanly");
    assert!(loop_captures.load(Ordering::Acquire) > 0);
}
