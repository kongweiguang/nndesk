//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::*;

/// 建立完全隔离的环回 QUIC 连接，避免回归测试依赖外部中继。
pub(super) async fn feedback_loopback_pair() -> (
    iroh::Endpoint,
    iroh::Endpoint,
    iroh::endpoint::Connection,
    iroh::endpoint::Connection,
) {
    use iroh::{Endpoint, RelayMode, endpoint::presets};
    use nndesk_protocol::PROTOCOL_ALPN;

    let server_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    let address = server_ep.addr();
    let accept = tokio::spawn(async move {
        let conn = server_ep.accept().await.unwrap().await.unwrap();
        (server_ep, conn)
    });
    let client = client_ep.connect(address, PROTOCOL_ALPN).await.unwrap();
    let (server_ep, server) = accept.await.unwrap();
    (server_ep, client_ep, client, server)
}

/// 真实 QUIC 发送与接收循环在初始路径交换 29 字节反馈，不依赖直连升级。
#[tokio::test]
async fn real_sender_receiver_exchange_initial_epoch_feedback_datagrams() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize},
    };

    use bytes::Bytes;
    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
    use tokio::sync::{Notify, watch};
    use tokio_util::sync::CancellationToken;

    use crate::{
        multiplexer_sidecar::MediaRoute,
        quic_adapter::QuicConn,
        video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig},
        video_receiver::{
            IncomingVideoQueue, VideoReceiverFeedbackConfig, run_video_receiver_with_feedback,
        },
        video_sender::{
            BudgetPauseState, SenderFeedbackHandle, SenderSlotHooks, VideoSenderRunConfig,
            run_video_sender_with_slot_and_feedback,
        },
    };

    let (_server_ep, _client_ep, client, server) = feedback_loopback_pair().await;

    let shutdown = CancellationToken::new();
    let incoming = IncomingVideoQueue::new();
    let receiver_metrics = Arc::new(Mutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let tracker = Arc::new(Mutex::new(VideoDeliveryFeedbackTracker::new()));
    let received_epoch = Arc::new(AtomicU64::new(0));
    let feedback_conn = server.clone();
    let callback = Arc::new(move |packet: DatagramPacket| {
        let bytes = packet.to_bytes().unwrap();
        assert_eq!(bytes.len(), 29);
        feedback_conn.send_datagram(Bytes::from(bytes)).unwrap();
    });
    let receiver_task = tokio::spawn(run_video_receiver_with_feedback(
        QuicConn::Iroh(server),
        Arc::clone(&received_epoch),
        Arc::clone(&incoming),
        receiver_metrics,
        Arc::new(|| {}),
        VideoReceiverFeedbackConfig {
            delivery_feedback_enabled: Arc::new(AtomicBool::new(true)),
            on_delivery_feedback: Some(callback),
            feedback_tracker: tracker,
        },
        shutdown.clone(),
    ));

    let backlog = Arc::new(Mutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let notify = Arc::new(Notify::new());
    let feedback = SenderFeedbackHandle::new(7, true);
    let (_pause_tx, pause_rx) = watch::channel(BudgetPauseState::default());
    let sender_task = tokio::spawn(run_video_sender_with_slot_and_feedback(
        VideoSenderRunConfig {
            route: MediaRoute::new(client.clone()),
            backlog: Arc::clone(&backlog),
            video_notify: Arc::clone(&notify),
            preempt_notify: Arc::new(Notify::new()),
            on_idr_needed: Arc::new(|| {}),
            hooks: SenderSlotHooks {
                shared_skip_flag: Arc::new(AtomicBool::new(false)),
                bp_handle: None,
                active_slot_count: Arc::new(AtomicUsize::new(1)),
                target_bitrate_kbps: Arc::new(AtomicU32::new(2_664)),
                budget_pause_rx: pause_rx,
            },
            feedback: Some(feedback.clone()),
            shutdown: shutdown.clone(),
        },
    ));

    for seq in 1..=2 {
        if seq == 2 {
            // 以生产反馈节流周期驱动第二帧，形成可测量的接收时间窗口。
            let mut pacing = tokio::time::interval_at(
                tokio::time::Instant::now() + Duration::from_millis(120),
                Duration::from_millis(120),
            );
            pacing.tick().await;
        }
        let now = Instant::now();
        let flags = if seq == 1 {
            FrameFlags::empty().with(FrameFlags::KEY_FRAME)
        } else {
            FrameFlags::empty()
        };
        let frame = QueuedVideoFrame {
            header: VideoFrameHeader::new(seq, seq, 7, WireVideoCodec::Hevc, flags, 8_192),
            payload: Bytes::from(vec![0x22; 8_192]),
            enqueued_at: now,
        };
        backlog.lock().unwrap().push(frame, now);
        notify.notify_one();
        let delivered = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivered.header.frame_seq, seq);
        let wire = tokio::time::timeout(Duration::from_secs(3), client.read_datagram())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wire.len(), 29);
        let packet = DatagramPacket::decode(&wire).unwrap();
        assert!(matches!(
            packet,
            DatagramPacket::VideoDeliveryFeedback {
                route_epoch: 1,
                display_id: 7,
                ..
            }
        ));
        assert_eq!(feedback.ingest_datagram(&packet, Instant::now()), seq == 2);
    }
    assert!(
        feedback.effective_rb_bps(bounds(1_000, 1_000_000, None, None), Instant::now()) > 1_000
    );

    // 规范线缆映射下初始路径占代次 1，首次切换前导必须使用代次 2（`prefix(1)`）以推进到内部代际 1。
    let mut switched = client.open_uni().await.unwrap();
    switched
        .write_all(&crate::video_epoch::prefix(1))
        .await
        .unwrap();
    let switched_header = VideoFrameHeader::new(
        3,
        3,
        7,
        WireVideoCodec::Hevc,
        FrameFlags::empty().with(FrameFlags::KEY_FRAME),
        8_192,
    );
    switched
        .write_all(&switched_header.to_bytes().unwrap())
        .await
        .unwrap();
    switched.write_all(&[0x44; 8_192]).await.unwrap();
    switched.finish().unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivered.header.frame_seq, 3);
    assert_eq!(received_epoch.load(std::sync::atomic::Ordering::Acquire), 1);
    let wire = tokio::time::timeout(Duration::from_secs(3), client.read_datagram())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        DatagramPacket::decode(&wire).unwrap(),
        DatagramPacket::VideoDeliveryFeedback {
            route_epoch: 2,
            display_id: 7,
            ..
        }
    ));

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), sender_task)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), receiver_task)
        .await
        .unwrap()
        .unwrap();
}

/// 在真实接收流上跨越 `65535 -> 1`，并让旧代载荷在切换完成后才结束。
#[tokio::test]
async fn real_receiver_wrap_delivers_new_stream_and_rejects_late_payload() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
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
    let generation = u64::from(u16::MAX) - 1;
    let received_epoch = Arc::new(AtomicU64::new(generation));
    let tracker = Arc::new(Mutex::new(VideoDeliveryFeedbackTracker::new()));
    let incoming = IncomingVideoQueue::new();
    let shutdown = CancellationToken::new();
    let (feedback_tx, mut feedback_rx) = tokio::sync::mpsc::unbounded_channel();
    let callback = Arc::new(move |packet| {
        feedback_tx.send(packet).unwrap();
    });
    let receiver = tokio::spawn(run_video_receiver_with_feedback(
        QuicConn::Iroh(server),
        Arc::clone(&received_epoch),
        Arc::clone(&incoming),
        Arc::new(Mutex::new(VideoFrameBacklog::new(
            VideoQueueConfig::default(),
        ))),
        Arc::new(|| {}),
        VideoReceiverFeedbackConfig {
            delivery_feedback_enabled: Arc::new(AtomicBool::new(true)),
            on_delivery_feedback: Some(callback),
            feedback_tracker: Arc::clone(&tracker),
        },
        shutdown.clone(),
    ));
    let header = |seq, display| {
        VideoFrameHeader::new(
            seq,
            seq,
            display,
            WireVideoCodec::Hevc,
            FrameFlags::empty().with(FrameFlags::KEY_FRAME),
            8_192,
        )
        .to_bytes()
        .unwrap()
    };
    let payload = vec![0x33; 8_192];

    let mut before = client.open_uni().await.unwrap();
    before
        .write_all(&crate::video_epoch::prefix(generation))
        .await
        .unwrap();
    before.write_all(&header(10, 7)).await.unwrap();
    before.write_all(&payload).await.unwrap();
    before.finish().unwrap();
    let first = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((first.header.display_id, first.header.frame_seq), (7, 10));

    let mut late = client.open_uni().await.unwrap();
    late.write_all(&crate::video_epoch::prefix(generation))
        .await
        .unwrap();
    late.write_all(&header(11, 8)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if tracker.lock().unwrap().displays.contains_key(&8) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("旧代帧头必须先进入载荷等待");

    for (seq, display) in [(12, 7), (13, 8)] {
        let mut next = client.open_uni().await.unwrap();
        next.write_all(&crate::video_epoch::prefix(generation + 1))
            .await
            .unwrap();
        next.write_all(&header(seq, display)).await.unwrap();
        next.write_all(&payload).await.unwrap();
        next.finish().unwrap();
        let delivered = tokio::time::timeout(Duration::from_secs(3), incoming.pop())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (delivered.header.display_id, delivered.header.frame_seq),
            (display, seq)
        );
    }
    assert_eq!(received_epoch.load(Ordering::Acquire), generation + 1);
    late.write_all(&payload).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), late.stopped())
        .await
        .unwrap()
        .unwrap();
    {
        let guard = tracker.lock().unwrap();
        let state = guard.displays.get(&8).unwrap();
        assert_eq!(state.route_epoch, 1);
        assert_eq!(state.latest_frame_seq, 13);
        assert_eq!(
            state.received_wire_bytes,
            (8_192 + nndesk_protocol::VIDEO_FRAME_HEADER_SIZE) as u64
        );
    }
    let mut observed = Vec::new();
    for _ in 0..3 {
        observed.push(
            tokio::time::timeout(Duration::from_secs(3), feedback_rx.recv())
                .await
                .unwrap()
                .unwrap(),
        );
    }
    assert!(observed.iter().any(|packet| matches!(
        packet,
        DatagramPacket::VideoDeliveryFeedback {
            route_epoch: 1,
            display_id: 8,
            ..
        }
    )));
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), receiver)
        .await
        .unwrap()
        .unwrap();
}
