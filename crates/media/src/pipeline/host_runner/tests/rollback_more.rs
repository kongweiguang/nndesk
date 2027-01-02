//! 切屏回滚失败传播、VRAM 状态转移、GDI 设备名回滚与重编号身份校验测试。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU16, Ordering},
};

use nndesk_session_core::{
    AppError,
    ports::media::{CaptureOutcome, DisplayInfo, ScreenCapturer},
};

use super::fixtures::{RecordingCapturer, make_loop_state, make_pending};
use crate::pipeline::host_runner::loop_state::PendingSwitchRollbackCapturer;

#[test]
fn confirm_display_switch_propagates_rollback_restore_failure() {
    let dxgi_selections = Arc::new(Mutex::new(Vec::new()));
    let mut dxgi = RecordingCapturer::new("DXGI", Arc::clone(&dxgi_selections));
    dxgi.fail_select_id = Some(1);
    let saved = PendingSwitchRollbackCapturer {
        capturer: Box::new(dxgi),
        backend_label: Some("DXGI"),
        needs_reselect_previous: true,
        previous_device_name: Some(r"\\.\DISPLAY2".to_owned()),
    };
    let shared_active = Arc::new(AtomicU16::new(1));
    let mut state = make_loop_state(
        Box::new(RecordingCapturer::new(
            "GDI",
            Arc::new(Mutex::new(Vec::new())),
        )),
        Arc::new(Mutex::new(Some("GDI"))),
        Arc::clone(&shared_active),
        1,
        saved,
    );

    let err = state
        .confirm_display_switch(99)
        .expect_err("rollback restore failure must propagate Err");
    assert!(matches!(err, AppError::InvalidState(_)));
    assert!(err.to_string().contains("无法恢复原显示器 #1"));
    assert!(state.capture_suspended_after_rollback_failure);
    assert_eq!(state.active_display_id, 1);
}

#[test]
fn vram_rollback_outcome_suspends_on_restore_failure() {
    use crate::pipeline::win_vram_host::{VramRollbackOutcome, apply_vram_rollback_outcome};

    let active_ok = AtomicU16::new(1);
    let mut suspended_ok = true;
    let (outcome_ok, err_ok) =
        apply_vram_rollback_outcome(Ok(2), 0, &active_ok, &mut suspended_ok, true);
    assert_eq!(outcome_ok, VramRollbackOutcome::Restored { display_id: 2 });
    assert_eq!(active_ok.load(Ordering::Acquire), 2);
    assert!(!suspended_ok);
    assert!(
        err_ok
            .expect("timeout err")
            .to_string()
            .contains("已恢复显示器 #2")
    );

    let active_err = AtomicU16::new(1);
    let mut suspended_err = false;
    let (outcome_err, err_msg) = apply_vram_rollback_outcome(
        Err(AppError::NotFound("原显示器已拔出".to_owned())),
        0,
        &active_err,
        &mut suspended_err,
        true,
    );
    assert!(matches!(
        outcome_err,
        VramRollbackOutcome::Suspended {
            previous_display_id: 0,
            ..
        }
    ));
    assert_eq!(active_err.load(Ordering::Acquire), 1);
    assert!(suspended_err);
    assert!(
        !err_msg
            .expect("restore failure err")
            .to_string()
            .contains("已恢复显示器")
    );
}

#[test]
fn rollback_uses_previous_device_name_for_gdi_capturer() {
    let selected = Arc::new(Mutex::new(Vec::new()));
    let selected_devices = Arc::new(Mutex::new(Vec::new()));
    let mut gdi = RecordingCapturer::new("GDI", Arc::clone(&selected));
    gdi.selected_devices = Arc::clone(&selected_devices);
    gdi.active_device_name = Some(r"\\.\DISPLAY2".to_owned());

    let dummy_saved = PendingSwitchRollbackCapturer {
        capturer: Box::new(RecordingCapturer::new(
            "GDI",
            Arc::new(Mutex::new(Vec::new())),
        )),
        backend_label: Some("GDI"),
        needs_reselect_previous: false,
        previous_device_name: None,
    };
    let mut state = make_loop_state(
        Box::new(gdi),
        Arc::new(Mutex::new(Some("GDI"))),
        Arc::new(AtomicU16::new(1)),
        1,
        dummy_saved,
    );
    state.pending_switch_rollback_capturer = None;

    let (pending, _reply_rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    state.rollback_display_switch(pending, true);

    assert_eq!(
        *selected_devices.lock().unwrap_or_else(|p| p.into_inner()),
        vec![(0, r"\\.\DISPLAY1".to_owned())]
    );
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
}

#[test]
fn rollback_rejects_ok_reselect_with_mismatched_device_identity() {
    let mut dxgi = RecordingCapturer::new("DXGI", Arc::new(Mutex::new(Vec::new())));
    dxgi.override_active_device_after_select = Some(r"\\.\DISPLAY3".to_owned());
    dxgi.override_selected_id_after_select = Some(0);
    let shared_active = Arc::new(AtomicU16::new(1));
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
        Arc::new(Mutex::new(Some("GDI"))),
        Arc::clone(&shared_active),
        1,
        saved,
    );

    let (pending, reply_rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    state.rollback_display_switch(pending, true);

    assert!(state.capture_suspended_after_rollback_failure);
    assert_eq!(state.active_display_id, 1);
    assert_eq!(shared_active.load(Ordering::Acquire), 1);
    let msg = reply_rx
        .try_recv()
        .expect("mismatch reply")
        .1
        .expect_err("must fail on identity mismatch")
        .to_string();
    assert!(msg.contains("身份不匹配"));
    assert!(!msg.contains("已恢复显示器"));
}

#[test]
fn rollback_commits_actual_renumbered_display_id_and_formats_message() {
    let mut dxgi = RecordingCapturer::new("DXGI", Arc::new(Mutex::new(Vec::new())));
    dxgi.override_active_device_after_select = Some(r"\\.\DISPLAY1".to_owned());
    dxgi.override_selected_id_after_select = Some(2);
    let shared_active = Arc::new(AtomicU16::new(1));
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
        Arc::new(Mutex::new(Some("GDI"))),
        Arc::clone(&shared_active),
        1,
        saved,
    );

    let (pending, reply_rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    state.rollback_display_switch(pending, true);

    assert!(!state.capture_suspended_after_rollback_failure);
    assert_eq!(state.active_display_id, 2);
    assert_eq!(shared_active.load(Ordering::Acquire), 2);
    let err = reply_rx
        .try_recv()
        .expect("timeout reply")
        .1
        .expect_err("timeout error");
    assert!(err.to_string().contains("已恢复显示器 #2"));
}

#[test]
fn immediate_switch_error_with_failed_previous_reselect_suspends_and_returns_truthful_error() {
    struct FailTargetThenPrevious {
        active_name: Option<String>,
        selected_id: u16,
    }
    impl ScreenCapturer for FailTargetThenPrevious {
        fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
            Ok(vec![DisplayInfo {
                id: 0,
                name: r"\\.\DISPLAY1".to_owned(),
                is_primary: true,
                ..DisplayInfo::default()
            }])
        }
        fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
            if display_id == 0 {
                return Err(AppError::NotFound("原显示器 A 已拔出".to_owned()));
            }
            Err(AppError::Media("DXGI E_FAIL".to_owned()))
        }
        fn select_display_for_device(
            &mut self,
            display_id: u16,
            _device_name: &str,
        ) -> Result<(), AppError> {
            self.select_display(display_id)
        }
        fn active_display_device_name(&self) -> Option<&str> {
            self.active_name.as_deref()
        }
        fn selected_display_id(&self) -> Option<u16> {
            Some(self.selected_id)
        }
        fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
            Ok(CaptureOutcome::Unchanged)
        }
        fn backend_label(&self) -> Option<&'static str> {
            Some("DXGI")
        }
    }

    let make_state = || {
        let dummy_saved = PendingSwitchRollbackCapturer {
            capturer: Box::new(RecordingCapturer::new(
                "DXGI",
                Arc::new(Mutex::new(Vec::new())),
            )),
            backend_label: Some("DXGI"),
            needs_reselect_previous: false,
            previous_device_name: None,
        };
        let mut s = make_loop_state(
            Box::new(FailTargetThenPrevious {
                active_name: Some(r"\\.\DISPLAY1".to_owned()),
                selected_id: 0,
            }),
            Arc::new(Mutex::new(Some("DXGI"))),
            Arc::new(AtomicU16::new(0)),
            0,
            dummy_saved,
        );
        s.pending_switch_rollback_capturer = None;
        s
    };

    let mut state1 = make_state();
    let msg1 = state1
        .confirm_display_switch(99)
        .expect_err("confirm_display_switch must return restore failure")
        .to_string();
    assert!(state1.capture_suspended_after_rollback_failure);
    assert!(msg1.contains("无法恢复原显示器 #0") && !msg1.contains("已恢复显示器"));

    let mut state2 = make_state();
    let msg2 = state2
        .prepare_confirmed_display_switch(99, None)
        .expect_err("prepare_confirmed_display_switch must return restore failure")
        .to_string();
    assert!(state2.capture_suspended_after_rollback_failure);
    assert!(msg2.contains("无法恢复原显示器 #0") && !msg2.contains("已恢复显示器"));
}
