//! `nndesk-client-runtime` 统一集成测试二进制（P7 收敛）：
//! 覆盖 B08 线缆序号防回退、B09 鉴权失败熔断与 Vault 清除决策、B10 有界命令通道、
//! B14 `desired_profile` 与协商态严格解耦、P1 稳态帧零冗余快照同步门控、
//! P4 鼠标栈上零中间分配编码与最新值合并器、对钟滤波、强制中转、偏好与窗口几何模型及单应用路由账本。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_application::{AppError, StreamNegotiation, ports::transport::PeerAddress};
use nndesk_client_runtime::{
    AUTH_FAILED_CLEARED_PASSWORD_MSG, AssistAuthMode, AuthFailureAction, ClientUiPrefs,
    ClockSyncFilter, CoalescedMouseEvent, DisplayWireSeqTracker, EncodeTimingTracker,
    FORCE_RELAY_UNAVAILABLE_REASON, ForceRelayResolution, MacModifierPref, MonotonicUnixClock,
    MouseMoveCoalescer, PersistedScaleMode, RememberedWindowSize,
    STANDALONE_INTENT_CHANNEL_CAPACITY, SessionDevicePrefsStore, SessionProfileState,
    SessionWindowBoundsStore, SessionWindowSlot, SnapshotSyncInput, StandaloneBinding,
    StandaloneRouter, TERMINAL_CMD_CHANNEL_CAPACITY, TrackedWindowSize, WindowGeometryState,
    WindowRect, WireSeqObservation, apply_force_relay_to_target, channels::BoundedSendOutcome,
    clamp_audio_volume, decide_auth_failure, effective_prefer_hardware_codec,
    encode_mouse_datagram_stack, force_relay_requires_rebind, resolve_force_relay,
    resolve_window_rect, should_sync_snapshot_before_frame, should_sync_snapshot_for_event,
    try_send_bounded,
};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, DeviceId, EndpointIdentity, SessionGeneration, StreamProfile,
    TransportPathKind, VideoCodecKind,
};
use nndesk_protocol::{DatagramPacket, RemoteAppWindowDescriptor};
use tokio::sync::mpsc;

/// B08：非关键帧迟到乱序或重复绝不回退 `last_seq`，仅真关键帧回退允许重锚，且多屏槽位完全隔离。
#[test]
fn b08_wire_seq_protects_last_seq_from_ooo_non_keyframe() {
    let mut tracker = DisplayWireSeqTracker::new();
    assert_eq!(
        tracker.observe_frame(0, 10, true),
        WireSeqObservation::Baseline
    );
    assert_eq!(
        tracker.observe_frame(0, 11, false),
        WireSeqObservation::Contiguous
    );
    // 迟到旧 P 帧不得回退水位，下一正常帧 12 仍为 Contiguous 而非 Gap。
    assert_eq!(
        tracker.observe_frame(0, 9, false),
        WireSeqObservation::OutOfOrder
    );
    assert_eq!(tracker.last_seq(0), Some(11));
    assert_eq!(
        tracker.observe_frame(0, 12, false),
        WireSeqObservation::Contiguous
    );
    // 重复非关键帧同样静默忽略。
    assert_eq!(
        tracker.observe_frame(0, 12, false),
        WireSeqObservation::OutOfOrder
    );
    // 另一块屏幕交错到达不得污染主屏序列。
    assert_eq!(
        tracker.observe_frame(1, 500, true),
        WireSeqObservation::Baseline
    );
    assert_eq!(
        tracker.observe_frame(0, 13, false),
        WireSeqObservation::Contiguous
    );
    // 向前跳跃精确上报 missing。
    assert_eq!(
        tracker.observe_frame(0, 16, false),
        WireSeqObservation::Gap { missing: 2 }
    );
    // 关键帧回到 1 表示被控端编码泵重建，合法重锚。
    assert_eq!(
        tracker.observe_frame(0, 1, true),
        WireSeqObservation::Rewound
    );
    assert_eq!(tracker.last_seq(0), Some(1));
    tracker.reset_display(0);
    assert_eq!(tracker.last_seq(0), None);
    assert_eq!(tracker.last_seq(1), Some(500));
}

/// B09：鉴权失败必须立即终止重连循环，且使用已存 Vault 密码时必须标记清除失效密文。
#[test]
fn b09_auth_failed_breaks_retry_and_requests_vault_purge() {
    let transient = AppError::Transport("network blip".to_owned());
    assert_eq!(
        decide_auth_failure(&transient, true, false),
        AuthFailureAction::ContinueRetry
    );

    let auth_err = AppError::AuthFailed("bad password".to_owned());
    match decide_auth_failure(&auth_err, true, true) {
        AuthFailureAction::BreakLoop(decision) => {
            assert!(decision.purge_vault_secret);
            assert!(
                decision
                    .user_message
                    .contains(AUTH_FAILED_CLEARED_PASSWORD_MSG)
            );
        }
        other => panic!("expected BreakLoop, got {other:?}"),
    }

    match decide_auth_failure(&auth_err, false, false) {
        AuthFailureAction::BreakLoop(decision) => {
            assert!(!decision.purge_vault_secret);
            assert_eq!(decision.user_message, "bad password");
        }
        other => panic!("expected BreakLoop, got {other:?}"),
    }
}

/// B10：终端与单应用意图通道必须为固定有界深度，满载返回 `Full` 不积压内存，关闭返回 `Closed`。
#[test]
fn b10_bounded_channels_enforce_capacity_and_backpressure() {
    assert_eq!(TERMINAL_CMD_CHANNEL_CAPACITY, 256);
    assert_eq!(STANDALONE_INTENT_CHANNEL_CAPACITY, 256);

    let (tx, mut rx) = mpsc::channel::<u32>(2);
    assert_eq!(try_send_bounded(&tx, 1), BoundedSendOutcome::Sent);
    assert_eq!(try_send_bounded(&tx, 2), BoundedSendOutcome::Sent);
    assert_eq!(try_send_bounded(&tx, 3), BoundedSendOutcome::Full);
    assert_eq!(rx.try_recv().ok(), Some(1));
    assert_eq!(try_send_bounded(&tx, 3), BoundedSendOutcome::Sent);
    drop(rx);
    assert_eq!(try_send_bounded(&tx, 4), BoundedSendOutcome::Closed);
}

/// B14：运行期协商降级与软解钳制绝不得反向覆写不可变用户期望 `desired_profile`。
#[test]
fn b14_desired_profile_isolated_from_negotiation_and_sw_clamp() {
    let mut desired = StreamProfile::balanced();
    desired.preferred_codec = VideoCodecKind::Hevc;
    desired.chroma = ChromaSubsampling::Yuv444;
    desired.color_depth = ColorDepth::Bit10;

    let now = Instant::now();
    let mut state = SessionProfileState::new(desired.clone(), Duration::from_millis(1500));

    // 远端协商降级至 H.264 / 4:2:0 / 8-bit。
    let downgraded = StreamNegotiation {
        selected_codec: VideoCodecKind::H264,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        width: 1280,
        height: 720,
        target_fps: 30,
        initial_bitrate_kbps: 2000,
        display_id: 0,
        audio_enabled: true,
        true_opus_enabled: true,
        adjustment_reasons: Vec::new(),
    };
    state.apply_negotiated(downgraded.clone());
    assert_eq!(state.desired(), &desired);
    assert_eq!(state.negotiated(), Some(&downgraded));

    // 软解拨号钳制仅返回瞬态副本。
    let clamped = state.clamped_for_software_decoder();
    assert_eq!(clamped.preferred_codec, VideoCodecKind::H264);
    assert_eq!(clamped.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(clamped.color_depth, ColorDepth::Bit8);
    assert_eq!(state.desired().preferred_codec, VideoCodecKind::Hevc);
    assert_eq!(state.desired().chroma, ChromaSubsampling::Yuv444);
    assert_eq!(state.desired().color_depth, ColorDepth::Bit10);

    // 乐观窗口期显示新期望，过期或协商确认后回落 `desired`。
    let mut next_user = desired.clone();
    next_user.max_bitrate_kbps = 12_000;
    state.set_user_desired(next_user.clone(), now);
    assert_eq!(
        state.effective_ui_profile(now + Duration::from_millis(100)),
        next_user
    );
    state.apply_negotiated(downgraded);
    assert_eq!(state.desired(), &next_user);
}

/// P1：稳态视频帧不触发快照克隆与整树 `cx.notify()`，仅在 chrome 修订/代次变化/强制刷新/轮询到期触发。
#[test]
fn p1_snapshot_sync_policy_skips_steady_video_frames() {
    assert!(!should_sync_snapshot_before_frame(false, true, 16));
    assert!(!should_sync_snapshot_before_frame(false, false, 239));
    assert!(should_sync_snapshot_before_frame(false, false, 240));
    assert!(should_sync_snapshot_before_frame(true, false, 0));

    let steady = SnapshotSyncInput {
        force_refresh: false,
        chrome_revision: 7,
        last_synced_chrome_revision: 7,
        current_generation: SessionGeneration(4),
        last_synced_generation: Some(SessionGeneration(4)),
        elapsed_since_last_snapshot_ms: 8,
    };
    assert!(!should_sync_snapshot_for_event(steady));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        chrome_revision: 8,
        ..steady
    }));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        current_generation: SessionGeneration(5),
        ..steady
    }));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        last_synced_generation: None,
        ..steady
    }));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        force_refresh: true,
        ..steady
    }));
}

/// P4：鼠标栈上编码字节流必须与 `nndesk_protocol::DatagramPacket` 逐比特一致，且合并器保尾点/饱和分块。
#[test]
fn p4_mouse_stack_encode_matches_protocol_and_coalescer_invariants() {
    let mut stack = [0u8; 16];
    let abs = CoalescedMouseEvent::Absolute {
        display_id: 2,
        x_norm: 32768,
        y_norm: 65535,
    };
    let len = encode_mouse_datagram_stack(abs, 42, &mut stack);
    let expected = DatagramPacket::MouseMove {
        seq: 42,
        display_id: 2,
        x_norm: 32768,
        y_norm: 65535,
    }
    .to_bytes()
    .expect("encode move");
    assert_eq!(&stack[..len], expected.as_slice());

    let rel = CoalescedMouseEvent::Relative { dx: -120, dy: 450 };
    let rlen = encode_mouse_datagram_stack(rel, 99, &mut stack);
    let rexpected = DatagramPacket::MouseRelative {
        seq: 99,
        dx: -120,
        dy: 450,
    }
    .to_bytes()
    .expect("encode relative");
    assert_eq!(&stack[..rlen], rexpected.as_slice());

    let coalescer = MouseMoveCoalescer::new();
    coalescer.push_absolute(0, 100, 100);
    coalescer.push_absolute(0, 500, 600);
    assert_eq!(
        coalescer.try_pop(),
        Some(CoalescedMouseEvent::Absolute {
            display_id: 0,
            x_norm: 500,
            y_norm: 600
        })
    );
    coalescer.push_relative(30_000, -30_000);
    coalescer.push_relative(10_000, -10_000);
    assert_eq!(
        coalescer.try_pop(),
        Some(CoalescedMouseEvent::Relative {
            dx: i16::MAX,
            dy: i16::MIN
        })
    );
    assert_eq!(
        coalescer.try_pop(),
        Some(CoalescedMouseEvent::Relative {
            dx: (40_000 - i32::from(i16::MAX)) as i16,
            dy: -(40_000 - i32::from(i16::MIN).unsigned_abs() as i32) as i16,
        })
    );

    // 验证 DrainGuard（in_flight 门禁）阻止事件 N 发送完成前直发超车。
    assert!(coalescer.can_send_direct());
    coalescer.push_absolute(0, 10, 20);
    assert!(!coalescer.can_send_direct());
    let (ev, guard) = coalescer.try_pop_guarded().expect("guarded pop");
    assert_eq!(
        ev,
        CoalescedMouseEvent::Absolute {
            display_id: 0,
            x_norm: 10,
            y_norm: 20
        }
    );
    assert!(!coalescer.can_send_direct());
    assert!(!coalescer.send_or_coalesce_absolute(None, 100, 0, 30, 40));
    drop(guard);
    assert!(!coalescer.can_send_direct());
    assert_eq!(
        coalescer.try_pop(),
        Some(CoalescedMouseEvent::Absolute {
            display_id: 0,
            x_norm: 30,
            y_norm: 40
        })
    );
    assert!(coalescer.can_send_direct());
}

/// 校验权威 `ClientUiPrefs` 与既有 `ui_preferences.json` 键名 100% 兼容且无 DTO 镜像。
#[test]
fn canonical_client_ui_prefs_roundtrip_and_legacy_defaults() {
    let legacy =
        r#"{"prevent_sleep":true,"assist_auth_mode":"unattended_only","mac_win":"command"}"#;
    let parsed: ClientUiPrefs = serde_json::from_str(legacy).expect("parse legacy json");
    assert!(parsed.prevent_sleep);
    assert!(parsed.clipboard_assist_auto_detect);
    assert!(parsed.hardware_codec_enabled);
    assert_eq!(
        parsed.effective_assist_auth_mode(),
        AssistAuthMode::UnattendedOnly
    );
    assert_eq!(parsed.mac_win, MacModifierPref::Command);
    assert_eq!(parsed.mac_alt, MacModifierPref::Option);
    assert_eq!(parsed.mac_ctrl, MacModifierPref::Control);

    let mut prefs = parsed;
    prefs.preferred_virtual_display_driver = Some("  auto  ".to_owned());
    prefs.normalize();
    assert_eq!(prefs.preferred_virtual_display_driver, None);
}

/// 校验对钟最小 RTT 滤波、编码耗时优先级解耦与强制中转寻址决策。
#[test]
fn clock_sync_and_force_relay_decisions() {
    let base = Instant::now();
    let clock = MonotonicUnixClock::from_anchor(base, 1_000_000);
    assert_eq!(
        clock.at_instant(base + Duration::from_micros(500)),
        1_000_500
    );

    let filter = ClockSyncFilter::new();
    assert_eq!(filter.record_pong(1000, 5000, 1200), Some(200));
    assert_eq!(filter.clock_offset_us(), Some(3900));
    assert_eq!(filter.record_pong(2000, 6000, 2050), Some(50));
    assert_eq!(filter.window_min_rtt_us(), Some(50));

    let timing = EncodeTimingTracker::new();
    timing.on_telemetry_pong(9000);
    assert_eq!(timing.effective_encode_us(), 9000);
    timing.on_video_frame(2500, 0, 0, &filter);
    assert_eq!(timing.effective_encode_us(), 2500);

    assert_eq!(
        resolve_force_relay(false, None, None),
        ForceRelayResolution::NotRequested
    );
    assert_eq!(
        resolve_force_relay(true, Some("https://r1.example"), Some("https://r2.example")),
        ForceRelayResolution::TargetRelay("https://r1.example".to_owned())
    );
    assert_eq!(
        resolve_force_relay(true, None, Some(" https://home.example ")),
        ForceRelayResolution::LocalHomeRelay("https://home.example".to_owned())
    );
    assert!(!FORCE_RELAY_UNAVAILABLE_REASON.is_empty());
    let mut addr = PeerAddress {
        endpoint_id: EndpointIdentity::parse("0123456789abcdef").expect("valid ep"),
        relay_url: None,
        direct_addrs: vec!["127.0.0.1:4444".to_owned()],
    };
    let res = apply_force_relay_to_target(&mut addr, true, Some("https://relay.test"));
    assert!(res.has_relay());
    assert!(addr.direct_addrs.is_empty());
    assert!(force_relay_requires_rebind(
        true,
        false,
        TransportPathKind::Relay
    ));
    assert!(!force_relay_requires_rebind(
        false,
        false,
        TransportPathKind::DirectLan
    ));
}

/// 校验按设备偏好隔离落盘与窗口几何求解器（使用独立临时目录）。
#[test]
fn device_prefs_window_bounds_and_standalone_router() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ep_a = EndpointIdentity::parse("aaaaaaaaaaaaaaaa").expect("ep a");
    let dev_a = DeviceId::new();
    let mut store = SessionDevicePrefsStore::default();
    store.set_audio_volume(Some(dev_a), Some(&ep_a), f32::NAN);
    assert_eq!(clamp_audio_volume(f32::NAN), 1.0);
    assert!(!effective_prefer_hardware_codec(false, true, Some(true)));
    store.save(tmp.path()).expect("save prefs");
    let reloaded = SessionDevicePrefsStore::load(tmp.path());
    assert_eq!(reloaded.resolve_audio_volume(Some(dev_a), Some(&ep_a)), 1.0);

    let mut wb = SessionWindowBoundsStore::default();
    let size = RememberedWindowSize {
        width_px: 1280.0,
        height_px: 720.0,
        maximized: false,
    };
    assert!(wb.upsert(dev_a, SessionWindowSlot::Primary, size, 100));
    assert!(wb.upsert_scale_mode(
        Some(dev_a),
        SessionWindowSlot::Primary,
        PersistedScaleMode::NativeOneToOne,
        101
    ));
    let (rect, max) = resolve_window_rect(
        Some(size),
        Some(WindowRect {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 600.0,
        }),
        400.0,
        300.0,
        800.0,
        600.0,
    );
    assert!(!max);
    assert_eq!((rect.width, rect.height), (1000.0, 600.0));
    let mut tracker = TrackedWindowSize::new(Some(size), 1280.0, 720.0);
    tracker.record_observation(
        WindowGeometryState::Fullscreen(WindowRect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        }),
        false,
        400.0,
        300.0,
    );
    assert!(tracker.snapshot_if_changed().is_none());

    let mut router = StandaloneRouter::default();
    assert!(router.begin_connection(1));
    let shell = router.create_shell("notepad".to_owned());
    assert!(router.attach(shell, 10));
    let desc = RemoteAppWindowDescriptor {
        window_id: 10,
        parent_window_id: None,
        app_id: "notepad".to_owned(),
        title: "Notepad".to_owned(),
        kind: nndesk_protocol::RemoteAppWindowKind::Main,
        x: 0,
        y: 0,
        width: 800,
        height: 600,
        dpi_scale_percent: 100,
        minimized: false,
        maximized: false,
        focused: true,
        stream_slot: Some(1),
        generation: 1,
        state: nndesk_protocol::RemoteAppWindowState::Streaming,
    };
    router.reconcile(&[desc]);
    let binding = StandaloneBinding {
        connection_generation: 1,
        window_id: 10,
        stream_slot: 1,
        generation: 1,
    };
    assert_eq!(router.bind(binding), Some(shell));
    assert_eq!(router.frame_binding(1, 1), Some((shell, binding)));
}
