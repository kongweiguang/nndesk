//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::tests_loopback::feedback_loopback_pair;
use super::*;

/// Issue #83 Round 2 回归：`< 40 ms` / 首帧基线 / 乱序样本仍单调推进 `confirmed_frame_seq` 而不污染 `R_b`，
/// 且 `route_epoch` 或 `native_path_id` 变化时立即将 `confirmed_frame_seq` 重置为 `None`。
#[test]
fn issue83_confirmed_frame_seq_advances_before_rb_window_and_resets_on_path_change() {
    let t0 = Instant::now();
    let r0 = 225_000;
    let b = bounds(r0, 6_250_000, None, None);
    let mut est = VideoDeliveryFeedbackEstimator::new(true);
    let id0 = DeliveryPathIdentity {
        route_epoch: 1,
        connection_generation: 0,
        stream_incarnation: 0,
        native_path_id: Some(PathId::from(1u32)),
        display_id: 0,
    };
    est.sync_identity(id0);
    assert_eq!(est.confirmed_frame_seq(), None);

    // 首帧基线（仅 10ms）：不更新 R_b，但必须立即推进 confirmed_frame_seq。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 180_000,
            receiver_elapsed_us: 10_000,
        },
        t0,
    ));
    assert_eq!(est.confirmed_frame_seq(), Some(1));
    assert_eq!(est.effective_rb_bps(b, t0), r0);

    // < 40ms 窗口（累计 25ms）：推进 confirmed_frame_seq 至 2，但不污染 R_b。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 2,
            received_wire_bytes: 200_000,
            receiver_elapsed_us: 25_000,
        },
        t0 + Duration::from_millis(15),
    ));
    assert_eq!(est.confirmed_frame_seq(), Some(2));
    assert_eq!(est.effective_rb_bps(b, t0 + Duration::from_millis(15)), r0);

    // 乱序低序号样本不得回退 confirmed_frame_seq。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 1,
            received_wire_bytes: 201_000,
            receiver_elapsed_us: 30_000,
        },
        t0 + Duration::from_millis(20),
    ));
    assert_eq!(est.confirmed_frame_seq(), Some(2));

    // 错误 route_epoch 或 display_id 不得推进 confirmed_frame_seq。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 2,
            display_id: 0,
            latest_frame_seq: 99,
            received_wire_bytes: 500_000,
            receiver_elapsed_us: 60_000,
        },
        t0 + Duration::from_millis(50),
    ));
    assert_eq!(est.confirmed_frame_seq(), Some(2));

    // native_path_id 变化立即清空 confirmed_frame_seq。
    let id1 = DeliveryPathIdentity {
        native_path_id: Some(PathId::from(2u32)),
        ..id0
    };
    assert!(est.sync_identity(id1));
    assert_eq!(est.confirmed_frame_seq(), None);

    // 重新确认后 route_epoch 变化同样立即清空 confirmed_frame_seq。
    assert!(!est.ingest(
        DeliveryFeedbackSample {
            route_epoch: 1,
            display_id: 0,
            latest_frame_seq: 5,
            received_wire_bytes: 180_000,
            receiver_elapsed_us: 10_000,
        },
        t0 + Duration::from_millis(60),
    ));
    assert_eq!(est.confirmed_frame_seq(), Some(5));
    assert!(est.sync_identity(DeliveryPathIdentity {
        route_epoch: 2,
        ..id1
    }));
    assert_eq!(est.confirmed_frame_seq(), None);
}

/// Issue #83 Round 2 回归：真实接收端对关键帧绕过 100ms 节流（`Duration::ZERO`）立即回传交付回执。
#[tokio::test]
async fn issue83_receiver_bypasses_emit_interval_for_keyframes() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64},
    };

    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
    use tokio_util::sync::CancellationToken;

    use crate::{
        quic_adapter::QuicConn,
        video_queue::{VideoFrameBacklog, VideoQueueConfig},
        video_receiver::{
            IncomingVideoQueue, VideoReceiverFeedbackConfig, run_video_receiver_with_feedback,
        },
    };

    let (_server_ep, _client_ep, client, server) = feedback_loopback_pair().await;
    let shutdown = CancellationToken::new();
    let incoming = IncomingVideoQueue::new();
    let tracker = Arc::new(Mutex::new(VideoDeliveryFeedbackTracker::new()));
    let (fb_tx, mut fb_rx) = tokio::sync::mpsc::unbounded_channel();
    let receiver = tokio::spawn(run_video_receiver_with_feedback(
        QuicConn::Iroh(server),
        Arc::new(AtomicU64::new(0)),
        Arc::clone(&incoming),
        Arc::new(Mutex::new(VideoFrameBacklog::new(
            VideoQueueConfig::default(),
        ))),
        Arc::new(|| {}),
        VideoReceiverFeedbackConfig {
            delivery_feedback_enabled: Arc::new(AtomicBool::new(true)),
            on_delivery_feedback: Some(Arc::new(move |pkt| {
                fb_tx.send((Instant::now(), pkt)).unwrap();
            })),
            feedback_tracker: tracker,
        },
        shutdown.clone(),
    ));

    // 先发关键帧 seq=1，紧接着仅隔 10ms 再发关键帧 seq=2，断言第二条回执无需等待 100ms 节流。
    let send_kf = |seq: u64| {
        let client = client.clone();
        async move {
            let mut stream = client.open_uni().await.unwrap();
            let header = VideoFrameHeader::new(
                seq,
                seq,
                0,
                WireVideoCodec::Hevc,
                FrameFlags::empty().with(FrameFlags::KEY_FRAME),
                4_096,
            );
            stream.write_all(&header.to_bytes().unwrap()).await.unwrap();
            stream.write_all(&[0x55; 4_096]).await.unwrap();
            stream.finish().unwrap();
        }
    };

    send_kf(1).await;
    let (t1, pkt1) = tokio::time::timeout(Duration::from_secs(2), fb_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        pkt1,
        DatagramPacket::VideoDeliveryFeedback {
            latest_frame_seq: 1,
            ..
        }
    ));

    tokio::time::sleep(Duration::from_millis(10)).await;
    send_kf(2).await;
    let (t2, pkt2) = tokio::time::timeout(Duration::from_millis(80), fb_rx.recv())
        .await
        .expect("关键帧回执必须绕过 100ms 节流立即发出")
        .unwrap();
    assert!(matches!(
        pkt2,
        DatagramPacket::VideoDeliveryFeedback {
            latest_frame_seq: 2,
            ..
        }
    ));
    assert!(
        t2.saturating_duration_since(t1) < DELIVERY_FEEDBACK_EMIT_INTERVAL,
        "连续关键帧回执间隔应小于 100ms 节流周期：delta={:?}",
        t2.saturating_duration_since(t1)
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), receiver)
        .await
        .unwrap()
        .unwrap();
}

/// Issue #83 Round 2 防死锁回归：空队列存在借债时 `report_backlog_lag` 保持背压，
/// 且无反馈包到达时真实发送协程按 `debt_drain_lag` 阈值差主动唤醒并自动解除背压。
#[tokio::test]
async fn issue83_empty_queue_debt_drain_lag_holds_and_auto_releases_backpressure_without_feedback()
{
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize},
    };

    use bytes::Bytes;
    use nndesk_domain::TransportPathKind;
    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
    use tokio::sync::{Notify, watch};
    use tokio_util::sync::CancellationToken;

    use crate::{
        multiplexer_sidecar::MediaRoute,
        video_backpressure_hub::VideoDisplayBackpressureHub,
        video_gop_stream::report_backlog_lag,
        video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig},
        video_sender::{
            BudgetPauseState, SenderFeedbackHandle, SenderSlotHooks, VideoSenderRunConfig,
            run_video_sender_with_slot_and_feedback,
        },
    };

    let now = Instant::now();
    // 确定性验证：空队列 + 180 KB 借债 @ 225 KB/s => debt_drain_lag = 800ms > 25ms，置位背压；
    // 借债排空归零后立即解除背压。
    let mut det_backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    det_backlog.set_outstanding_debt_bytes(180_000);
    det_backlog.update_target_bitrate(1_800);
    let det_backlog = Arc::new(Mutex::new(det_backlog));
    let det_hub = VideoDisplayBackpressureHub::new();
    let det_bp = Arc::new(det_hub.register_subscriber(0));
    let det_token = det_hub.token_for_display(0);
    let debt_lag = report_backlog_lag(&det_backlog, Some(&det_bp), now, 225_000);
    assert_eq!(debt_lag, Duration::from_millis(800));
    assert!(
        det_token.is_backpressured(),
        "空队列但 debt_drain_lag=800ms > 25ms 时必须置位背压"
    );
    det_backlog.lock().unwrap().set_outstanding_debt_bytes(0);
    let released_lag = report_backlog_lag(
        &det_backlog,
        Some(&det_bp),
        now + Duration::from_millis(800),
        225_000,
    );
    assert_eq!(released_lag, Duration::ZERO);
    assert!(
        !det_token.is_backpressured(),
        "借债排空归零后背压必须立即解除"
    );

    // 真实发送协程回归：即使不回传任何反馈包，空队列背压也不会死锁。
    let (_server_ep, _client_ep, client, _server) = feedback_loopback_pair().await;
    let shutdown = CancellationToken::new();
    let hub = VideoDisplayBackpressureHub::new();
    let bp_handle = Arc::new(hub.register_subscriber(0));
    let token = hub.token_for_display(0);
    let backlog = Arc::new(Mutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let video_notify = Arc::new(Notify::new());
    let preempt_notify = Arc::new(Notify::new());
    let (_pause_tx, pause_rx) = watch::channel(BudgetPauseState::default());
    let sender = tokio::spawn(run_video_sender_with_slot_and_feedback(
        VideoSenderRunConfig {
            route: MediaRoute::new(client),
            backlog: Arc::clone(&backlog),
            video_notify: Arc::clone(&video_notify),
            preempt_notify,
            on_idr_needed: Arc::new(|| {}),
            hooks: SenderSlotHooks {
                shared_skip_flag: Arc::new(AtomicBool::new(false)),
                bp_handle: Some(Arc::clone(&bp_handle)),
                active_slot_count: Arc::new(AtomicUsize::new(1)),
                target_bitrate_kbps: Arc::new(AtomicU32::new(1_000)),
                budget_pause_rx: pause_rx,
            },
            feedback: Some(SenderFeedbackHandle::new(0, true)),
            shutdown: shutdown.clone(),
        },
    ));

    let frame_at = Instant::now();
    let frame = QueuedVideoFrame {
        header: VideoFrameHeader::new(
            1,
            1,
            0,
            WireVideoCodec::Hevc,
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            20_000,
        ),
        payload: Bytes::from(vec![0x77; 20_000]),
        enqueued_at: frame_at,
    };
    {
        let mut guard = backlog.lock().unwrap();
        guard.update_link_state(Duration::from_millis(50), TransportPathKind::Relay);
        guard.update_target_bitrate(1_000);
        guard.push(frame, frame_at);
    }
    video_notify.notify_one();

    tokio::time::timeout(Duration::from_secs(2), async {
        while !backlog.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("发送协程必须完成首帧出队与写出");

    tokio::time::timeout(Duration::from_secs(2), async {
        while token.is_backpressured() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("空队列无反馈时背压必须在借债排空后自动解除（防死锁）");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), sender)
        .await
        .unwrap()
        .unwrap();
}
