//! `host_runner` 切屏与显示恢复单元测试共用替身与状态构造助手。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, bounded};
use nndesk_proto::{CursorCaptureMode, VideoCodecKind};
use nndesk_session_core::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
        ScreenCapturer, VideoEncoder,
    },
};
use tokio::sync::watch;

use crate::{
    input::CursorStateTracker,
    pipeline::{
        PendingDisplaySwitch,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        host_recovery::EncoderFailureTracker,
        host_runner::{
            HostBudgetGate,
            loop_state::{HostLoopState, PendingSwitchRollbackCapturer},
        },
        still_keepalive::{HostMediaCore, SharedHostCounters},
    },
};

pub(super) struct RecordingCapturer {
    pub(super) label: &'static str,
    pub(super) selected: Arc<Mutex<Vec<u16>>>,
    pub(super) selected_devices: Arc<Mutex<Vec<(u16, String)>>>,
    pub(super) fail_select_id: Option<u16>,
    pub(super) active_device_name: Option<String>,
    pub(super) selected_id: Option<u16>,
    pub(super) override_active_device_after_select: Option<String>,
    pub(super) override_selected_id_after_select: Option<u16>,
    pub(super) capture_calls: Arc<AtomicU64>,
}

impl RecordingCapturer {
    pub(super) fn new(label: &'static str, selected: Arc<Mutex<Vec<u16>>>) -> Self {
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
        self.capture_calls.fetch_add(1, Ordering::SeqCst);
        Ok(CaptureOutcome::Unchanged)
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some(self.label)
    }
}

pub(super) struct NoopEncoder;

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

pub(super) type SwitchReplyRx = Receiver<(u64, Result<u16, AppError>)>;

pub(super) fn make_pending(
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

pub(super) fn make_loop_state(
    capturer: Box<dyn ScreenCapturer>,
    label_slot: Arc<Mutex<Option<&'static str>>>,
    shared_active_display_id: Arc<AtomicU16>,
    active_display_id: u16,
    saved: PendingSwitchRollbackCapturer,
) -> HostLoopState {
    let initial_device_name = capturer.active_display_device_name().map(str::to_owned);
    let (encoded_tx, _encoded_rx) = bounded(4);
    let (recovery_tx, _recovery_rx) = watch::channel(None);
    let mut core = HostMediaCore::new(
        60,
        Duration::from_millis(750),
        Duration::ZERO,
        0,
        Instant::now(),
    );
    core.pending_idr_reencode = false;
    core.frame_interval = Duration::from_millis(16);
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
        core,
        still_frame: None,
        still_frame_cursor_epoch: 0,
        still_refinement_enabled: Arc::new(AtomicBool::new(false)),
        still_refinement_link_probe: None,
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
