//! B3.1 `DeviceName` 强校验与 B3.2 `PendingSwitchRollbackCapturer` 回滚重选回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::bounded;
use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::{CursorCaptureMode, VideoCodecKind};
use tokio::sync::watch;

use super::{
    HostBudgetGate, HostLoopState, PendingSwitchRollbackCapturer,
    should_accept_confirmed_display_frame,
};
use crate::{
    input::CursorStateTracker,
    pipeline::{
        PendingDisplaySwitch,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        host_recovery::EncoderFailureTracker,
        still_keepalive::{SharedHostCounters, StillPacingTracker},
    },
};

struct RecordingCapturer {
    label: &'static str,
    selected: Arc<Mutex<Vec<u16>>>,
    selected_devices: Arc<Mutex<Vec<(u16, String)>>>,
    fail_select_id: Option<u16>,
    active_device_name: Option<String>,
    selected_id: Option<u16>,
    override_active_device_after_select: Option<String>,
    override_selected_id_after_select: Option<u16>,
    capture_calls: Arc<AtomicU64>,
}

impl RecordingCapturer {
    fn new(label: &'static str, selected: Arc<Mutex<Vec<u16>>>) -> Self {
        Self {
            label,
            selected,
            selected_devices: Arc::new(Mutex::new(Vec::new())),
            fail_select_id: None,
            active_device_name: None,
            selected_id: None,
            override_active_device_after_select: None,
            override_selected_id_after_select: None,
            capture_calls: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl ScreenCapturer for RecordingCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![
            DisplayInfo {
                id: 0,
                name: r"\\.\DISPLAY1".to_owned(),
                is_primary: true,
                ..DisplayInfo::default()
            },
            DisplayInfo {
                id: 1,
                name: r"\\.\DISPLAY2".to_owned(),
                is_primary: false,
                ..DisplayInfo::default()
            },
        ])
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(display_id);
        if self.fail_select_id == Some(display_id) {
            return Err(AppError::NotFound(format!(
                "模拟显示器 #{display_id} 不可用"
            )));
        }
        if let Some(name) = &self.override_active_device_after_select {
            self.active_device_name = Some(name.clone());
        }
        if let Some(id) = self.override_selected_id_after_select {
            self.selected_id = Some(id);
        }
        Ok(())
    }

    fn select_display_for_device(
        &mut self,
        display_id: u16,
        device_name: &str,
    ) -> Result<(), AppError> {
        self.selected_devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((display_id, device_name.to_owned()));
        if self.fail_select_id == Some(display_id) {
            return Err(AppError::NotFound(format!(
                "模拟设备显示器 #{display_id} ({device_name}) 不可用"
            )));
        }
        if let Some(name) = &self.override_active_device_after_select {
            self.active_device_name = Some(name.clone());
        } else {
            self.active_device_name = Some(device_name.to_owned());
        }
        if let Some(id) = self.override_selected_id_after_select {
            self.selected_id = Some(id);
        } else {
            self.selected_id = Some(display_id);
        }
        Ok(())
    }

    fn active_display_device_name(&self) -> Option<&str> {
        self.active_device_name.as_deref()
    }

    fn selected_display_id(&self) -> Option<u16> {
        self.selected_id
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.capture_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(CaptureOutcome::Unchanged)
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some(self.label)
    }
}

struct NoopEncoder;

impl VideoEncoder for NoopEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {}

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        _out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

type SwitchReplyRx = crossbeam_channel::Receiver<(u64, Result<u16, AppError>)>;

fn make_pending(
    target_display_id: u16,
    previous_display_id: u16,
    target_device_name: Option<&str>,
) -> (PendingDisplaySwitch, SwitchReplyRx) {
    let (reply_tx, reply_rx) = bounded(1);
    (
        PendingDisplaySwitch {
            command_id: 7,
            target_display_id,
            target_device_name: target_device_name.map(str::to_owned),
            previous_device_name: Some(r"\\.\DISPLAY1".to_owned()),
            reply: reply_tx,
            previous_display_id,
            deadline: Instant::now() + Duration::from_secs(2),
            cancelled: Arc::new(AtomicBool::new(false)),
        },
        reply_rx,
    )
}

fn make_loop_state(
    capturer: Box<dyn ScreenCapturer>,
    label_slot: Arc<Mutex<Option<&'static str>>>,
    shared_active_display_id: Arc<AtomicU16>,
    active_display_id: u16,
    saved: PendingSwitchRollbackCapturer,
) -> HostLoopState {
    let initial_device_name = capturer.active_display_device_name().map(str::to_owned);
    let (encoded_tx, _encoded_rx) = bounded(4);
    let (recovery_tx, _recovery_rx) = watch::channel(None);
    HostLoopState {
        startup_gate: None,
        startup_failures: 0,
        capturer,
        encoder: Box::new(NoopEncoder),
        recycle_pool: None,
        encoded_tx,
        counters: Arc::new(SharedHostCounters::new(1)),
        capture_backend_label: label_slot,
        active_display_id,
        active_display_device_name: initial_device_name,
        shared_active_display_id,
        pending_display_switch: None,
        budget_gate: HostBudgetGate {
            paused: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            min_active_seq: Arc::new(AtomicU64::new(0)),
        },
        frame_seq: 1,
        encoded_scratch: Vec::new(),
        cursor_tracker: CursorStateTracker::new(),
        cursor_mailbox: Arc::new(CursorMailbox::new()),
        cursor_mode: Arc::new(CursorModeControl::new(CursorCaptureMode::Excluded)),
        cursor_capture_epoch: 0,
        awaiting_cursor_epoch_frame: false,
        frame_interval: Duration::from_millis(16),
        captured_dimensions: None,
        last_pipeline_shape: None,
        still_frame: None,
        still_frame_cursor_epoch: 0,
        still_pacing: StillPacingTracker::new(Duration::from_millis(750), Instant::now()),
        still_refinement_enabled: Arc::new(AtomicBool::new(false)),
        still_refinement_link_probe: None,
        still_refinement: crate::pipeline::still_refinement::StillRefinementTracker::new(
            Duration::ZERO,
            Instant::now(),
        ),
        pending_idr_reencode: false,
        idr_reencode_non_keyframe_attempts: 0,
        encoder_recovery: recovery_tx,
        encoder_failure_tracker: EncoderFailureTracker::new(),
        output_starved_since: None,
        accepted_without_output: 0,
        missing_display_retries: 0,
        missing_display_retry_since: None,
        missing_display_fallback_used: false,
        pending_switch_rollback_capturer: Some(saved),
        capture_lease_suspended: false,
        capture_suspended_after_rollback_failure: false,
    }
}

/// B3.1 回归：Windows 上双方 `DeviceName` 均非空时必须严格匹配，
/// 即使 `captured_display_id != previous_display_id` 也不得放行冲突设备名；
/// 合法重编号导致 ID 变化但 `DeviceName` 匹配时必须放行。
#[test]
fn confirmed_display_frame_requires_matching_windows_device_name() {
    let (pending, _rx) = make_pending(1, 0, Some(r"\\.\DISPLAY2"));
    // 冲突设备名：即便 captured_display_id (1) != previous_display_id (0) 也必须拒绝
    assert!(
        !should_accept_confirmed_display_frame(&pending, 1, Some(r"\\.\DISPLAY1")),
        "冲突 DeviceName 必须拒绝确认"
    );
    // 合法重编号：即便 captured_display_id (0) == previous_display_id (0)，DeviceName 匹配必须放行
    assert!(
        should_accept_confirmed_display_frame(&pending, 0, Some(r"\\.\display2")),
        "DeviceName 大小写不敏感匹配应允许重编号确认"
    );
    // 任一设备名缺失/空白时退回原有 ID 比对语义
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

/// B3.2 回归：`recover_capture_failure_to_gdi` 在原 DXGI 已切到 B 后才切到 GDI，
/// 回滚时除恢复原采集器对象与标签外，必须显式调用 `select_display_for_device(previous_display_id, previous_device_name)`。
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
    assert_eq!(shared_active.load(std::sync::atomic::Ordering::Acquire), 0);
    let reply = reply_rx.try_recv().expect("timeout error reply");
    assert_eq!(reply.0, 7);
    assert!(matches!(reply.1, Err(AppError::Timeout(_))));
}

/// B3.2 对比回归：当 `needs_reselect_previous=false` 时回滚仅恢复原采集器，不产生多余 `select_display`。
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

/// B3.2 回归：回滚时原采集器 `select_display(A)` 失败必须挂起采集、不覆写 `active_display_id` /
/// `shared_active_display_id`、且回复错误不得声称“已恢复显示器”；后续有效切屏成功后才解除挂起。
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

    assert_eq!(
        state.active_display_id, 1,
        "恢复失败不得覆写 active_display_id"
    );
    assert_eq!(
        shared_active.load(std::sync::atomic::Ordering::Acquire),
        1,
        "恢复失败不得覆写 shared_active_display_id"
    );
    assert!(
        state.capture_suspended_after_rollback_failure,
        "恢复失败必须置位采集挂起标志"
    );
    assert!(
        state
            .counters
            .access_lost_events
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
    );
    let reply = reply_rx.try_recv().expect("rollback failure reply");
    let err = reply.1.expect_err("rollback failure must return Err");
    let err_msg = err.to_string();
    assert!(
        !err_msg.contains("已恢复显示器"),
        "回滚失败错误绝不能虚假声称已恢复显示器：{err_msg}"
    );

    // 真实主循环验证：挂起期间不调用 capture_next，直到显式切屏成功解除挂起。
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
    expired_pending
        .cancelled
        .store(true, std::sync::atomic::Ordering::Release);
    let loop_handle = std::thread::spawn(move || {
        super::run_host_loop(super::HostLoopContext {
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
    assert_eq!(
        loop_captures.load(std::sync::atomic::Ordering::Acquire),
        0,
        "回滚恢复失败挂起期间主循环不得调用 capture_next"
    );

    cmd_tx
        .send(crate::pipeline::HostPipelineCommand::SwitchDisplay(1))
        .expect("send valid recovery switch");
    let deadline = Instant::now() + Duration::from_secs(2);
    while loop_captures.load(std::sync::atomic::Ordering::Acquire) == 0 && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    stop_flag.store(true, std::sync::atomic::Ordering::Release);
    loop_handle.join().expect("host loop exited cleanly");
    assert!(
        loop_captures.load(std::sync::atomic::Ordering::Acquire) > 0,
        "后续有效 SwitchDisplay 成功后必须解除挂起并恢复采集"
    );
}

/// B3.2 回归：`confirm_display_switch` 未确认目标且恢复暂存原采集器失败时，
/// 必须返回携带恢复上下文的错误、置位挂起标志且绝不覆写 `active_display_id`。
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

    // 99 不在 displays() 中，触发 capturer_display_confirmed -> Ok(false) 回滚分支
    let err = state
        .confirm_display_switch(99)
        .expect_err("rollback restore failure must propagate Err");
    assert!(
        matches!(err, AppError::InvalidState(_)),
        "expected InvalidState error, got {err:?}"
    );
    assert!(
        err.to_string().contains("无法恢复原显示器 #1"),
        "error should include restore failure context: {err}"
    );
    assert!(state.capture_suspended_after_rollback_failure);
    assert_eq!(state.active_display_id, 1);
}

/// B3.2 回归：验证 VRAM 回滚状态转移助手 `apply_vram_rollback_outcome` 在合法重编号成功与失败时的不变量。
#[test]
fn vram_rollback_outcome_suspends_on_restore_failure() {
    use crate::pipeline::win_vram_host::{VramRollbackOutcome, apply_vram_rollback_outcome};

    // 1. 恢复成功且设备合法重编号至 ID 2：提交真实 ID 2 并以 #2 文案回报超时
    let active_ok = AtomicU16::new(1);
    let mut suspended_ok = true;
    let (outcome_ok, err_ok) =
        apply_vram_rollback_outcome(Ok(2), 0, &active_ok, &mut suspended_ok, true);
    assert_eq!(outcome_ok, VramRollbackOutcome::Restored { display_id: 2 });
    assert_eq!(active_ok.load(std::sync::atomic::Ordering::Acquire), 2);
    assert!(!suspended_ok);
    assert!(
        err_ok
            .expect("timeout err")
            .to_string()
            .contains("已恢复显示器 #2")
    );

    // 2. 恢复失败：不覆写 active_display_id、置位挂起、且错误不得声称已恢复显示器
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
    assert_eq!(active_err.load(std::sync::atomic::Ordering::Acquire), 1);
    assert!(suspended_err);
    let msg = err_msg.expect("restore failure err").to_string();
    assert!(!msg.contains("已恢复显示器"), "错误文案失真：{msg}");
}

/// B3.2 回归：GDI 后端回滚时必须携带 `previous_device_name` 调用 `select_display_for_device`。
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
        vec![(0, r"\\.\DISPLAY1".to_owned())],
        "GDI 回滚必须按 (previous_display_id, previous_device_name) 调用 select_display_for_device"
    );
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
}

/// B3.2 回归：重选返回 `Ok(())` 但采集器实际绑定设备名为 C（`\\.\DISPLAY3` != `\\.\DISPLAY1`）时，
/// 必须被回滚身份校验拦截、置位挂起标志且绝不覆写 `active_display_id` / `shared_active_display_id`。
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
    assert_eq!(shared_active.load(std::sync::atomic::Ordering::Acquire), 1);
    let err = reply_rx
        .try_recv()
        .expect("mismatch reply")
        .1
        .expect_err("must fail on identity mismatch");
    let msg = err.to_string();
    assert!(msg.contains("身份不匹配"), "错误应说明身份不匹配：{msg}");
    assert!(!msg.contains("已恢复显示器"));
}

/// B3.2 回归：原设备 A（`\\.\DISPLAY1`）合法重编号 `0 -> 2` 时，
/// 回滚必须提交真实恢复 ID `2` 到局部与共享状态，并在超时消息中报告 `"已恢复显示器 #2"`。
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
    assert_eq!(shared_active.load(std::sync::atomic::Ordering::Acquire), 2);
    let err = reply_rx
        .try_recv()
        .expect("timeout reply")
        .1
        .expect_err("timeout error");
    assert!(
        err.to_string().contains("已恢复显示器 #2"),
        "超时回复必须包含真实恢复 ID #2：{err}"
    );
}

/// B3.2 回归：`confirm_display_switch` 与 `prepare_confirmed_display_switch` 在切向目标 B
/// 遭遇可触发重选的 DXGI 失败后，若重选原屏 A 返回 `AppError::NotFound`，必须置位挂起标志并返回真实恢复失败错误。
#[test]
fn immediate_switch_error_with_failed_previous_reselect_suspends_and_returns_truthful_error() {
    // 自定义采集器：目标 99 抛非 NotFound/非 GdiOnly 的 DXGI 错误，随后重选原屏 0 抛 NotFound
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

    // 1. confirm_display_switch 路径
    let dummy_saved = PendingSwitchRollbackCapturer {
        capturer: Box::new(RecordingCapturer::new(
            "DXGI",
            Arc::new(Mutex::new(Vec::new())),
        )),
        backend_label: Some("DXGI"),
        needs_reselect_previous: false,
        previous_device_name: None,
    };
    let shared1 = Arc::new(AtomicU16::new(0));
    let mut state1 = make_loop_state(
        Box::new(FailTargetThenPrevious {
            active_name: Some(r"\\.\DISPLAY1".to_owned()),
            selected_id: 0,
        }),
        Arc::new(Mutex::new(Some("DXGI"))),
        Arc::clone(&shared1),
        0,
        dummy_saved,
    );
    state1.pending_switch_rollback_capturer = None;
    let err1 = state1
        .confirm_display_switch(99)
        .expect_err("confirm_display_switch must return restore failure");
    assert!(state1.capture_suspended_after_rollback_failure);
    let msg1 = err1.to_string();
    assert!(msg1.contains("无法恢复原显示器 #0"), "{msg1}");
    assert!(!msg1.contains("已恢复显示器"), "{msg1}");

    // 2. prepare_confirmed_display_switch 路径
    let dummy_saved2 = PendingSwitchRollbackCapturer {
        capturer: Box::new(RecordingCapturer::new(
            "DXGI",
            Arc::new(Mutex::new(Vec::new())),
        )),
        backend_label: Some("DXGI"),
        needs_reselect_previous: false,
        previous_device_name: None,
    };
    let shared2 = Arc::new(AtomicU16::new(0));
    let mut state2 = make_loop_state(
        Box::new(FailTargetThenPrevious {
            active_name: Some(r"\\.\DISPLAY1".to_owned()),
            selected_id: 0,
        }),
        Arc::new(Mutex::new(Some("DXGI"))),
        Arc::clone(&shared2),
        0,
        dummy_saved2,
    );
    state2.pending_switch_rollback_capturer = None;
    let err2 = state2
        .prepare_confirmed_display_switch(99, None)
        .expect_err("prepare_confirmed_display_switch must return restore failure");
    assert!(state2.capture_suspended_after_rollback_failure);
    let msg2 = err2.to_string();
    assert!(msg2.contains("无法恢复原显示器 #0"), "{msg2}");
    assert!(!msg2.contains("已恢复显示器"), "{msg2}");
}

/// B8 回归：CPU 普通运行期 DXGI→GDI 恢复中，当 A(`\\.\DISPLAY1`, ID `0`) 转为 GDI-only 并重编号为 `1`、
/// C(`\\.\DISPLAY3`) 继承 ID `0` 时，`recover_runtime_gdi_with` 必须严格调用 `build_for_device(0, "\\\\.\\DISPLAY1")`
/// （绝不调用 `build_by_id`）并返回 A(ID `1`)；当 A 消失时必须拒绝回落 `build_by_id` 并返回 `AppError::NotFound`。
#[test]
fn runtime_gdi_recovery_preserves_named_device_and_refuses_id_fallback() {
    use crate::capture::win_gdi::select_gdi_display_for_device;

    let monitor_c_at_zero = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY3".to_owned(),
        is_primary: true,
        ..DisplayInfo::default()
    };
    let monitor_a_at_one = DisplayInfo {
        id: 1,
        name: r"\\.\DISPLAY1".to_owned(),
        is_primary: false,
        ..DisplayInfo::default()
    };

    // 1. A 重编号至 ID 1，C 继承 ID 0：精确调用 build_for_device 并返回 A(ID 1)
    let mut by_device_calls = Vec::new();
    let mut by_id_called = false;
    let recovered = super::recover_runtime_gdi_with(
        0,
        Some(r"  \\.\DISPLAY1  "),
        |id, name| {
            by_device_calls.push((id, name.to_owned()));
            select_gdi_display_for_device(
                vec![monitor_c_at_zero.clone(), monitor_a_at_one.clone()],
                id,
                name,
            )
        },
        |_| {
            by_id_called = true;
            panic!("有设备名时严禁回落 build_by_id");
        },
    )
    .expect("renumbered A must recover to ID 1");
    assert!(!by_id_called);
    assert_eq!(by_device_calls, vec![(0, r"\\.\DISPLAY1".to_owned())]);
    assert_eq!(recovered.id, 1);
    assert_eq!(recovered.name, r"\\.\DISPLAY1");

    // 2. A 消失而 C 继承 ID 0：必须返回 NotFound 且绝不调用 build_by_id 误绑 C
    let mut by_id_called = false;
    let missing = super::recover_runtime_gdi_with(
        0,
        Some(r"\\.\DISPLAY1"),
        |id, name| select_gdi_display_for_device(vec![monitor_c_at_zero.clone()], id, name),
        |_| {
            by_id_called = true;
            Ok(monitor_c_at_zero.clone())
        },
    );
    assert!(matches!(missing, Err(AppError::NotFound(_))));
    assert!(
        !by_id_called,
        "A 消失时严禁退化为 build_by_id 静默绑定继承 ID 0 的 C"
    );

    // 3. 仅当设备名为 None 或空白时才允许退回 build_by_id
    let mut by_id_calls = Vec::new();
    let unnamed = super::recover_runtime_gdi_with(
        0,
        Some("   "),
        |_, _| panic!("空白设备名不应调用 build_for_device"),
        |id| {
            by_id_calls.push(id);
            Ok(monitor_c_at_zero)
        },
    )
    .expect("blank device name may fall back to build_by_id");
    assert_eq!(by_id_calls, vec![0]);
    assert_eq!(unnamed.id, 0);
}

/// B8 / B8.1 回归：`SharedHostCounters` / `HostMediaRunner` 记录运行期按设备名透明恢复事件时
/// 必须绑定所属 `runner.instance_id()`、单调递增 `recovery_generation`、忽略 `0 -> 0` 和空白设备名，
/// 且 `clear_runtime_display_recovery_if_generation` 仅清空匹配代次；
/// `switch_display_confirmed_if_recovery_gen` 在代次已推进时必须立即返回 `Conflict` 且零次调用 `select_display`。
#[test]
fn runtime_display_recovery_event_records_matching_instance_and_ignores_invalid() {
    use crate::pipeline::RuntimeDisplayRecoveryEvent;

    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(42);
    assert_eq!(counters.runtime_recovery_generation(), 0);
    assert_eq!(
        counters.record_runtime_display_recovery(0, 0, r"\\.\DISPLAY1"),
        0
    );
    assert_eq!(counters.peek_runtime_display_recovery(), None);
    assert_eq!(counters.runtime_recovery_generation(), 0);
    assert_eq!(counters.record_runtime_display_recovery(0, 1, "   "), 0);
    assert_eq!(counters.peek_runtime_display_recovery(), None);
    assert_eq!(counters.runtime_recovery_generation(), 0);
    let gen1 = counters.record_runtime_display_recovery(0, 1, r"  \\.\DISPLAY1  ");
    assert_eq!(gen1, 1);
    assert_eq!(counters.runtime_recovery_generation(), 1);
    assert_eq!(
        counters.peek_runtime_display_recovery(),
        Some(RuntimeDisplayRecoveryEvent {
            previous_display_id: 0,
            prior_display_ids: vec![0],
            recovered_display_id: 1,
            device_name: r"\\.\DISPLAY1".to_owned(),
            runner_instance_id: 42,
            recovery_generation: 1,
        })
    );
    assert!(!counters.clear_runtime_display_recovery_if_generation(99));
    assert!(counters.peek_runtime_display_recovery().is_some());
    assert!(counters.clear_runtime_display_recovery_if_generation(1));
    assert_eq!(counters.peek_runtime_display_recovery(), None);
    assert!(!counters.clear_runtime_display_recovery_if_generation(1));
    let gen2 = counters.record_runtime_display_recovery(1, 2, r"\\.\DISPLAY2");
    assert_eq!(gen2, 2);
    assert_eq!(counters.runtime_recovery_generation(), 2);
    assert_eq!(
        counters.take_runtime_display_recovery(),
        Some(RuntimeDisplayRecoveryEvent {
            previous_display_id: 1,
            prior_display_ids: vec![1],
            recovered_display_id: 2,
            device_name: r"\\.\DISPLAY2".to_owned(),
            runner_instance_id: 42,
            recovery_generation: 2,
        })
    );
    assert_eq!(counters.take_runtime_display_recovery(), None);

    let recorded_selects = Arc::new(Mutex::new(Vec::<u16>::new()));
    let selects_for_cap = Arc::clone(&recorded_selects);
    let runner = super::HostMediaRunner::spawn_with_capturer_builder(
        move || Ok(Box::new(RecordingCapturer::new("DXGI", selects_for_cap))),
        Box::new(NoopEncoder),
        crate::pipeline::HostMediaConfig::default(),
        None,
    )
    .expect("spawn runner for recovery event test");
    let expected_instance_id = runner.instance_id();
    assert_eq!(runner.runtime_recovery_generation(), 0);
    assert_eq!(
        runner.record_runtime_display_recovery(0, 0, r"\\.\DISPLAY1"),
        0
    );
    assert_eq!(runner.record_runtime_display_recovery(0, 1, ""), 0);
    assert_eq!(runner.peek_runtime_display_recovery(), None);

    let rgen = runner.record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1");
    assert_eq!(rgen, 1);
    assert_eq!(runner.runtime_recovery_generation(), 1);
    assert_eq!(
        runner.peek_runtime_display_recovery(),
        Some(RuntimeDisplayRecoveryEvent {
            previous_display_id: 0,
            prior_display_ids: vec![0],
            recovered_display_id: 1,
            device_name: r"\\.\DISPLAY1".to_owned(),
            runner_instance_id: expected_instance_id,
            recovery_generation: 1,
        })
    );
    // B8.1: 过期恢复代次围栏必须在进入 select_display 前直接返回 Conflict。
    let fenced_err = runner
        .switch_display_confirmed_if_recovery_gen(0, 0)
        .expect_err("stale recovery generation must fail with Conflict");
    assert!(
        matches!(fenced_err, AppError::Conflict(_)),
        "expected AppError::Conflict, got {fenced_err:?}"
    );
    assert!(
        recorded_selects
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "stale fenced ABR switch must not invoke select_display"
    );
    assert!(!runner.clear_runtime_display_recovery_if_generation(0));
    assert!(runner.clear_runtime_display_recovery_if_generation(1));
    assert_eq!(runner.peek_runtime_display_recovery(), None);
    let mut runner = runner;
    runner
        .shutdown(nndesk_application::ShutdownDeadline::from_timeout(
            Duration::from_secs(2),
        ))
        .expect("shutdown runner");
}

/// B8.1 & B8.3 回归：`publish_runtime_display_recovery` / `snapshot_runtime_display_recovery`
/// 单锁一致发布三元组，且 `publish_frame_display_transition` 仅在无未决切屏、ID 变化且设备名
/// 大小写不敏感匹配时上报恢复事件。
#[test]
fn publish_frame_display_transition_emits_only_for_spontaneous_same_device_renumbering() {
    use crate::pipeline::{RuntimeDisplayRecoveryEvent, publish_frame_display_transition};

    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(77);
    let active = AtomicU16::new(0);

    // 1. 显式切屏完成（had_pending_switch = true）：不得上报恢复事件，仅更新 active_display_id
    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            0,
            1,
            true,
            Some(r"\\.\DISPLAY1"),
            Some(r"\\.\DISPLAY1"),
        ),
        None
    );
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (None, 0, 1)
    );

    // 2. 设备名不同（跨屏切换/兜底）：不得上报恢复事件
    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            1,
            0,
            false,
            Some(r"\\.\DISPLAY1"),
            Some(r"\\.\DISPLAY3"),
        ),
        None
    );
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (None, 0, 0)
    );

    // 3. 缺失设备名或 ID 未变化：不得上报恢复事件
    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            0,
            1,
            false,
            None,
            Some(r"\\.\DISPLAY1"),
        ),
        None
    );
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (None, 0, 1)
    );
    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            1,
            1,
            false,
            Some(r"\\.\DISPLAY1"),
            Some(r"\\.\DISPLAY1"),
        ),
        None
    );
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (None, 0, 1)
    );

    // 4. 自发同设备重编号（GDI→GDI / DXGI→DXGI / VRAM）：单锁原子发布事件、代次与新 ID
    active.store(0, std::sync::atomic::Ordering::Release);
    let rgen = publish_frame_display_transition(
        &counters,
        &active,
        0,
        1,
        false,
        Some(r"\\.\DISPLAY1"),
        Some(r"  \\.\display1  "),
    );
    assert_eq!(rgen, Some(1));
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (
            Some(RuntimeDisplayRecoveryEvent {
                previous_display_id: 0,
                prior_display_ids: vec![0],
                recovered_display_id: 1,
                device_name: r"\\.\display1".to_owned(),
                runner_instance_id: 77,
                recovery_generation: 1,
            }),
            1,
            1,
        )
    );

    // 5. 无效 publish_runtime_display_recovery 仍更新 active_display_id 并返回 0
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 1, 2, "   "),
        0
    );
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active).2,
        2,
        "无效恢复发布仍应更新 active_display_id"
    );
}

/// B8.3 回归：真实 `run_host_loop` 在 GDI→GDI 与 DXGI→DXGI 两种同后端下，
/// 收到无未决显式切屏、同 `\\.\DISPLAY1` 设备名但 `display_id` 从 `0` 跳变为 `1` 的真实帧时，
/// 必须通过 `snapshot_runtime_display_recovery()` 一致暴露 `(Some(event 0->1), gen 1, active_id 1)`。
#[test]
fn run_host_loop_emits_recovery_event_on_spontaneous_same_backend_renumbering() {
    use crate::pipeline::RuntimeDisplayRecoveryEvent;

    struct SpontaneousRenumberCapturer {
        label: &'static str,
        current_id: Arc<AtomicU16>,
    }

    impl ScreenCapturer for SpontaneousRenumberCapturer {
        fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
            let id = self.current_id.load(std::sync::atomic::Ordering::Acquire);
            Ok(vec![DisplayInfo {
                id,
                name: r"\\.\DISPLAY1".to_owned(),
                is_primary: true,
                width: 64,
                height: 64,
                ..DisplayInfo::default()
            }])
        }
        fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
            self.current_id
                .store(display_id, std::sync::atomic::Ordering::Release);
            Ok(())
        }
        fn select_display_for_device(
            &mut self,
            display_id: u16,
            _device_name: &str,
        ) -> Result<(), AppError> {
            self.select_display(display_id)
        }
        fn active_display_device_name(&self) -> Option<&str> {
            Some(r"\\.\DISPLAY1")
        }
        fn selected_display_id(&self) -> Option<u16> {
            Some(self.current_id.load(std::sync::atomic::Ordering::Acquire))
        }
        fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
            let id = self.current_id.load(std::sync::atomic::Ordering::Acquire);
            let width = 64u32;
            let height = 64u32;
            let stride = width * 4;
            Ok(CaptureOutcome::Frame(CapturedFrame {
                display_id: id,
                width,
                height,
                stride,
                pixel_format: nndesk_application::ports::media::PixelFormat::Bgra8,
                capture_timestamp_us: 1_000,
                dirty_rects: Vec::new(),
                data: vec![32; (stride * height) as usize],
                cursor: None,
            }))
        }
        fn backend_label(&self) -> Option<&'static str> {
            Some(self.label)
        }
    }

    struct EmittingEncoder;
    impl VideoEncoder for EmittingEncoder {
        fn kind(&self) -> VideoCodecKind {
            VideoCodecKind::H264
        }
        fn is_hardware(&self) -> bool {
            false
        }
        fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
            Ok(())
        }
        fn request_keyframe(&mut self) {}
        fn encode(
            &mut self,
            _frame: &CapturedFrame,
            out: &mut Vec<u8>,
        ) -> Result<EncodedPacketMeta, AppError> {
            out.clear();
            out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
            Ok(EncodedPacketMeta {
                is_keyframe: true,
                encode_time_us: 1,
                is_hdr10: false,
                is_chroma_444: false,
            })
        }
    }

    for backend in ["GDI", "DXGI"] {
        let current_id = Arc::new(AtomicU16::new(0));
        let cap_id = Arc::clone(&current_id);
        let runner = super::HostMediaRunner::spawn_with_capturer_builder(
            move || {
                Ok(Box::new(SpontaneousRenumberCapturer {
                    label: backend,
                    current_id: cap_id,
                }))
            },
            Box::new(EmittingEncoder),
            crate::pipeline::HostMediaConfig {
                initial_display_id: 0,
                capture_timeout_ms: 5,
                encoded_queue_depth: 16,
                ..crate::pipeline::HostMediaConfig::default()
            },
            None,
        )
        .expect("spawn spontaneous renumber runner");
        let expected_instance_id = runner.instance_id();

        // 等待首帧（display_id = 0）稳定落入管线，确保 active_display_device_name 已初始化为 \\.\DISPLAY1
        let encoded_rx = runner.encoded_receiver().clone();
        let first_frame = encoded_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("receive initial frame");
        assert_eq!(first_frame.header.display_id, 0);
        assert_eq!(
            runner.snapshot_runtime_display_recovery(),
            (None, 0, 0),
            "{backend}: 首帧未发生重编号不应产生恢复事件"
        );

        // 模拟同后端自发重编号 0 -> 1（无 SwitchDisplay 命令）
        current_id.store(1, std::sync::atomic::Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        let snapshot = loop {
            while encoded_rx.try_recv().is_ok() {}
            let snap = runner.snapshot_runtime_display_recovery();
            if snap.1 == 1 && snap.2 == 1 {
                break snap;
            }
            assert!(
                Instant::now() < deadline,
                "{backend}: 等待自发重编号恢复事件超时，当前快照：{snap:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            snapshot,
            (
                Some(RuntimeDisplayRecoveryEvent {
                    previous_display_id: 0,
                    prior_display_ids: vec![0],
                    recovered_display_id: 1,
                    device_name: r"\\.\DISPLAY1".to_owned(),
                    runner_instance_id: expected_instance_id,
                    recovery_generation: 1,
                }),
                1,
                1,
            ),
            "{backend}: 自发重编号必须原子暴露 (Some(event 0->1), gen 1, active_id 1)"
        );

        let mut runner = runner;
        runner
            .shutdown(nndesk_application::ShutdownDeadline::from_timeout(
                Duration::from_secs(2),
            ))
            .expect("shutdown spontaneous renumber runner");
    }
}

/// B8.4 & N11 回归：连续同设备恢复链合并 `prior_display_ids`（含 `0 -> 1 -> 2` 与 `0 -> 1 -> 0` 回弹），
/// 非连续或不同设备必须开启新链；显式切屏清理仅在存在待消费事件时递增 `recovery_generation`。
#[test]
fn consecutive_runtime_display_recoveries_coalesce_prior_ids_and_explicit_switch_clears() {
    use crate::pipeline::RuntimeDisplayRecoveryEvent;

    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(99);
    let active = AtomicU16::new(0);

    // 1. 0 -> 1 -> 2（同运行器、同设备、大小写不敏感）合并为 prior_display_ids = [0, 1]
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 0, 1, r"\\.\DISPLAY1"),
        1
    );
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 1, 2, r"\\.\display1"),
        2
    );
    let (evt, recovery_gen, live_id) = counters.snapshot_runtime_display_recovery(&active);
    assert_eq!(recovery_gen, 2);
    assert_eq!(live_id, 2);
    let evt = evt.expect("coalesced 0->1->2 event");
    assert_eq!(
        evt,
        RuntimeDisplayRecoveryEvent {
            previous_display_id: 0,
            prior_display_ids: vec![0, 1],
            recovered_display_id: 2,
            device_name: r"\\.\display1".to_owned(),
            runner_instance_id: 99,
            recovery_generation: 2,
        }
    );
    assert!(evt.accepts_previous_display_id(0));
    assert!(evt.accepts_previous_display_id(1));
    assert!(!evt.accepts_previous_display_id(2));

    // 2. 非连续前驱（2 != 4）开启新链
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 4, 5, r"\\.\DISPLAY1"),
        3
    );
    assert_eq!(
        counters.peek_runtime_display_recovery().expect("new chain"),
        RuntimeDisplayRecoveryEvent {
            previous_display_id: 4,
            prior_display_ids: vec![4],
            recovered_display_id: 5,
            device_name: r"\\.\DISPLAY1".to_owned(),
            runner_instance_id: 99,
            recovery_generation: 3,
        }
    );

    // 3. 不同设备（DISPLAY1 != DISPLAY2）即使 ID 连续也开启新链
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 5, 6, r"\\.\DISPLAY2"),
        4
    );
    let diff_dev = counters
        .peek_runtime_display_recovery()
        .expect("diff dev chain");
    assert_eq!(diff_dev.previous_display_id, 5);
    assert_eq!(diff_dev.prior_display_ids, vec![5]);
    assert_eq!(diff_dev.recovered_display_id, 6);

    // 4. N11: 有待消费事件时清理返回 true 并递增 recovery_generation；无事件时返回 false 且不递增
    assert!(counters.clear_runtime_display_recovery_and_store_active_display(&active, 0));
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (None, 5, 0)
    );
    assert!(!counters.clear_runtime_display_recovery_and_store_active_display(&active, 2));
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (None, 5, 2)
    );

    // 5. 0 -> 1 -> 0 回弹合并为 origin=0, prior=[0, 1], recovered=0
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 0, 1, r"\\.\DISPLAY1"),
        6
    );
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 1, 0, r"\\.\DISPLAY1"),
        7
    );
    let bounce = counters
        .peek_runtime_display_recovery()
        .expect("bounce chain");
    assert_eq!(bounce.previous_display_id, 0);
    assert_eq!(bounce.prior_display_ids, vec![0, 1]);
    assert_eq!(bounce.recovered_display_id, 0);
    assert!(bounce.accepts_previous_display_id(0));
    assert!(bounce.accepts_previous_display_id(1));
}
