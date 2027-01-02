//! 运行期 DXGI→GDI 身份锁存、恢复事件代次围栏、同后端重编号与连续恢复链合并测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig, PixelFormat,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;

use super::fixtures::{NoopEncoder, RecordingCapturer};
use crate::pipeline::{
    HostMediaConfig, RuntimeDisplayRecoveryEvent,
    host_runner::{HostMediaRunner, recover_runtime_gdi_with},
    publish_frame_display_transition,
    still_keepalive::SharedHostCounters,
};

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

    let mut by_device_calls = Vec::new();
    let mut by_id_called = false;
    let recovered = recover_runtime_gdi_with(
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
    assert_eq!(
        (recovered.id, recovered.name.as_str()),
        (1, r"\\.\DISPLAY1")
    );

    let mut by_id_called = false;
    let missing = recover_runtime_gdi_with(
        0,
        Some(r"\\.\DISPLAY1"),
        |id, name| select_gdi_display_for_device(vec![monitor_c_at_zero.clone()], id, name),
        |_| {
            by_id_called = true;
            Ok(monitor_c_at_zero.clone())
        },
    );
    assert!(matches!(missing, Err(AppError::NotFound(_))));
    assert!(!by_id_called);

    let mut by_id_calls = Vec::new();
    let unnamed = recover_runtime_gdi_with(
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

#[test]
fn runtime_display_recovery_event_records_matching_instance_and_ignores_invalid() {
    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(42);
    assert_eq!(counters.runtime_recovery_generation(), 0);
    assert_eq!(
        counters.record_runtime_display_recovery(0, 0, r"\\.\DISPLAY1"),
        0
    );
    assert_eq!(counters.record_runtime_display_recovery(0, 1, "   "), 0);
    assert_eq!(counters.runtime_recovery_generation(), 0);
    assert_eq!(
        counters.record_runtime_display_recovery(0, 1, r"  \\.\DISPLAY1  "),
        1
    );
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
    assert!(counters.clear_runtime_display_recovery_if_generation(1));
    assert!(!counters.clear_runtime_display_recovery_if_generation(1));
    assert_eq!(
        counters.record_runtime_display_recovery(1, 2, r"\\.\DISPLAY2"),
        2
    );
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

    let recorded_selects = Arc::new(Mutex::new(Vec::<u16>::new()));
    let selects_for_cap = Arc::clone(&recorded_selects);
    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        move || Ok(Box::new(RecordingCapturer::new("DXGI", selects_for_cap))),
        Box::new(NoopEncoder),
        HostMediaConfig::default(),
        None,
    )
    .expect("spawn runner for recovery event test");
    let expected_instance_id = runner.instance_id();
    assert_eq!(
        runner.record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"),
        1
    );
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
    let fenced_err = runner
        .switch_display_confirmed_if_recovery_gen(0, 0)
        .expect_err("stale recovery generation must fail with Conflict");
    assert!(matches!(fenced_err, AppError::Conflict(_)));
    assert!(
        recorded_selects
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    assert!(runner.clear_runtime_display_recovery_if_generation(1));
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("shutdown runner");
}

#[test]
fn publish_frame_display_transition_emits_only_for_spontaneous_same_device_renumbering() {
    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(77);
    let active = AtomicU16::new(0);

    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            0,
            1,
            true,
            Some(r"\\.\DISPLAY1"),
            Some(r"\\.\DISPLAY1")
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
            0,
            false,
            Some(r"\\.\DISPLAY1"),
            Some(r"\\.\DISPLAY3")
        ),
        None
    );
    assert_eq!(
        counters.snapshot_runtime_display_recovery(&active),
        (None, 0, 0)
    );
    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            0,
            1,
            false,
            None,
            Some(r"\\.\DISPLAY1")
        ),
        None
    );
    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            1,
            1,
            false,
            Some(r"\\.\DISPLAY1"),
            Some(r"\\.\DISPLAY1")
        ),
        None
    );

    active.store(0, Ordering::Release);
    assert_eq!(
        publish_frame_display_transition(
            &counters,
            &active,
            0,
            1,
            false,
            Some(r"\\.\DISPLAY1"),
            Some(r"  \\.\display1  ")
        ),
        Some(1)
    );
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
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 1, 2, "   "),
        0
    );
    assert_eq!(counters.snapshot_runtime_display_recovery(&active).2, 2);
}

#[test]
fn run_host_loop_emits_recovery_event_on_spontaneous_same_backend_renumbering() {
    struct SpontaneousRenumberCapturer {
        label: &'static str,
        current_id: Arc<AtomicU16>,
    }
    impl ScreenCapturer for SpontaneousRenumberCapturer {
        fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
            Ok(vec![DisplayInfo {
                id: self.current_id.load(Ordering::Acquire),
                name: r"\\.\DISPLAY1".to_owned(),
                is_primary: true,
                width: 64,
                height: 64,
                ..DisplayInfo::default()
            }])
        }
        fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
            self.current_id.store(display_id, Ordering::Release);
            Ok(())
        }
        fn select_display_for_device(
            &mut self,
            display_id: u16,
            _name: &str,
        ) -> Result<(), AppError> {
            self.select_display(display_id)
        }
        fn active_display_device_name(&self) -> Option<&str> {
            Some(r"\\.\DISPLAY1")
        }
        fn selected_display_id(&self) -> Option<u16> {
            Some(self.current_id.load(Ordering::Acquire))
        }
        fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
            Ok(CaptureOutcome::Frame(CapturedFrame {
                display_id: self.current_id.load(Ordering::Acquire),
                width: 64,
                height: 64,
                stride: 256,
                pixel_format: PixelFormat::Bgra8,
                capture_timestamp_us: 1_000,
                dirty_rects: Vec::new(),
                data: vec![32; 256 * 64],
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
        let mut runner = HostMediaRunner::spawn_with_capturer_builder(
            move || {
                Ok(Box::new(SpontaneousRenumberCapturer {
                    label: backend,
                    current_id: cap_id,
                }))
            },
            Box::new(EmittingEncoder),
            HostMediaConfig {
                initial_display_id: 0,
                capture_timeout_ms: 5,
                encoded_queue_depth: 16,
                ..HostMediaConfig::default()
            },
            None,
        )
        .expect("spawn spontaneous renumber runner");
        let expected_instance_id = runner.instance_id();
        let encoded_rx = runner.encoded_receiver().clone();
        let first_frame = encoded_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("initial frame");
        assert_eq!(first_frame.header.display_id, 0);
        assert_eq!(runner.snapshot_runtime_display_recovery(), (None, 0, 0));
        current_id.store(1, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(2);
        let snapshot = loop {
            while encoded_rx.try_recv().is_ok() {}
            let snap = runner.snapshot_runtime_display_recovery();
            if snap.1 == 1 && snap.2 == 1 {
                break snap;
            }
            assert!(
                Instant::now() < deadline,
                "{backend}: timeout waiting recovery event: {snap:?}"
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
            )
        );
        runner
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .expect("shutdown");
    }
}

#[test]
fn consecutive_runtime_display_recoveries_coalesce_prior_ids_and_explicit_switch_clears() {
    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(99);
    let active = AtomicU16::new(0);

    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 0, 1, r"\\.\DISPLAY1"),
        1
    );
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 1, 2, r"\\.\display1"),
        2
    );
    let (evt, recovery_gen, live_id) = counters.snapshot_runtime_display_recovery(&active);
    assert_eq!((recovery_gen, live_id), (2, 2));
    let evt = evt.expect("coalesced event");
    assert_eq!(evt.prior_display_ids, vec![0, 1]);
    assert!(
        evt.accepts_previous_display_id(0)
            && evt.accepts_previous_display_id(1)
            && !evt.accepts_previous_display_id(2)
    );

    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 4, 5, r"\\.\DISPLAY1"),
        3
    );
    assert_eq!(
        counters
            .peek_runtime_display_recovery()
            .expect("new chain")
            .prior_display_ids,
        vec![4]
    );
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 5, 6, r"\\.\DISPLAY2"),
        4
    );
    assert_eq!(
        counters
            .peek_runtime_display_recovery()
            .expect("diff dev")
            .prior_display_ids,
        vec![5]
    );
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

    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 0, 1, r"\\.\DISPLAY1"),
        6
    );
    assert_eq!(
        counters.publish_runtime_display_recovery(&active, 1, 0, r"\\.\DISPLAY1"),
        7
    );
    let bounce = counters.peek_runtime_display_recovery().expect("bounce");
    assert_eq!(
        (bounce.previous_display_id, bounce.recovered_display_id),
        (0, 0)
    );
    assert_eq!(bounce.prior_display_ids, vec![0, 1]);
}
