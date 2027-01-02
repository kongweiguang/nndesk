//! Wave B `LOSSLESS_STILL` 传输队列无损抢占、接收端 Reset 抑制与入站水位隔离回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::{Endpoint, VarInt, presets::Minimal};
use nndesk_application::ports::transport::IncomingVideoFrame;
use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};
use nndesk_transport::video_sender::{STILL_REFINEMENT_RESET_ERROR_CODE, VIDEO_RESET_ERROR_CODE};
use nndesk_transport::{
    IncomingVideoQueue, VideoFrameBacklog, VideoGopStreamOutcome, VideoQueueConfig, VideoRecvEvent,
    read_video_gop_stream,
};

fn make_frame(
    seq: u64,
    flags: u8,
    payload_len: usize,
    enqueued_at: Instant,
) -> nndesk_transport::QueuedVideoFrame {
    nndesk_transport::QueuedVideoFrame {
        header: VideoFrameHeader {
            frame_seq: seq,
            capture_timestamp_us: seq * 16_000,
            display_id: 0,
            codec: WireVideoCodec::H264 as u8,
            flags: flags | FrameFlags::END_OF_ACCESS_UNIT,
            payload_len: payload_len as u32,
            encode_time_us: 0,
        },
        payload: Bytes::from(vec![0x5Au8; payload_len]),
        enqueued_at,
    }
}

#[test]
fn backlog_evicts_lossless_still_on_motion_or_idr_without_breaking_chain() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 4,
        frame_timeout: Duration::from_millis(80),
        keyframe_timeout_multiplier: 2,
    });
    let now = Instant::now();

    assert!(
        backlog
            .push(make_frame(11, FrameFlags::LOSSLESS_STILL, 64, now), now)
            .is_empty()
    );
    assert_eq!(backlog.len(), 1);
    // 新静帧覆盖旧静帧，队列始终最多保留 1 帧。
    let evicted = backlog.push(make_frame(12, FrameFlags::LOSSLESS_STILL, 64, now), now);
    assert_eq!(evicted, vec![11]);
    assert_eq!(backlog.len(), 1);
    assert!(!backlog.is_reference_chain_broken());

    // 新运动帧入队立即淘汰待发 `LOSSLESS_STILL`，绝不标断链或计入拥塞丢帧。
    let evicted = backlog.push(make_frame(11, FrameFlags::NONE, 128, now), now);
    assert_eq!(evicted, vec![12]);
    assert!(!backlog.is_reference_chain_broken());
    assert_eq!(backlog.metrics().gop_chain_incidents, 0);
    assert_eq!(backlog.metrics().dropped_backlog_frames, 0);
    assert_eq!(backlog.len(), 1);

    // 队列已有待发运动帧时，新的 `LOSSLESS_STILL` 直接让路。
    let rejected = backlog.push(make_frame(12, FrameFlags::LOSSLESS_STILL, 64, now), now);
    assert_eq!(rejected, vec![12]);
    assert_eq!(backlog.len(), 1);

    // 清空后验证真 IDR 淘汰 `LOSSLESS_STILL` 同样不标断链。
    let _ = backlog.pop_next(now);
    assert!(
        backlog
            .push(make_frame(12, FrameFlags::LOSSLESS_STILL, 64, now), now)
            .is_empty()
    );
    let evicted = backlog.push(make_frame(12, FrameFlags::KEY_FRAME, 256, now), now);
    assert_eq!(evicted, vec![12]);
    assert!(!backlog.is_reference_chain_broken());
    assert_eq!(backlog.metrics().gop_chain_incidents, 0);
    assert_eq!(backlog.metrics().dropped_backlog_frames, 0);
}

#[test]
fn backlog_expiring_lossless_still_does_not_break_reference_chain() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig {
        max_pending_frames: 4,
        frame_timeout: Duration::from_millis(50),
        keyframe_timeout_multiplier: 2,
    });
    let t0 = Instant::now();
    assert!(
        backlog
            .push(make_frame(20, FrameFlags::LOSSLESS_STILL, 64, t0), t0)
            .is_empty()
    );

    let expired = backlog.prune_expired(t0 + Duration::from_millis(200));
    assert_eq!(expired, vec![20]);
    assert!(backlog.is_empty());
    assert!(!backlog.is_reference_chain_broken());
    assert_eq!(backlog.metrics().gop_chain_incidents, 0);
    assert_eq!(backlog.metrics().dropped_expired_frames, 0);
}

#[tokio::test]
async fn incoming_queue_does_not_advance_motion_watermark_for_lossless_still() {
    let queue = IncomingVideoQueue::new();
    let kf = IncomingVideoFrame {
        header: VideoFrameHeader::new(
            10,
            1000,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            4,
        ),
        payload: vec![1, 2, 3, 4],
    };
    queue.push(kf);
    assert!(
        matches!(queue.pop_event().await, Some(VideoRecvEvent::Frame(f)) if f.header.frame_seq == 10)
    );

    let still = IncomingVideoFrame {
        header: VideoFrameHeader::new(
            11,
            1500,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::LOSSLESS_STILL)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            4,
        ),
        payload: vec![0x01, 0, 0, 0],
    };
    queue.push_lossless_still(still);
    let popped_still = queue.pop_event().await.expect("应弹出无损静帧");
    assert!(matches!(popped_still, VideoRecvEvent::Frame(f) if f.header.frame_seq == 11));

    // 同序号的后续新运动帧必须正常交付，不能因静帧被误判迟到丢弃。
    let motion_11 = IncomingVideoFrame {
        header: VideoFrameHeader::new(
            11,
            2000,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
            4,
        ),
        payload: vec![9, 9, 9, 9],
    };
    queue.push(motion_11);
    let popped_motion = queue.pop_event().await.expect("同序号新运动帧必须正常交付");
    assert!(
        matches!(popped_motion, VideoRecvEvent::Frame(f) if f.header.frame_seq == 11 && f.payload == [9, 9, 9, 9])
    );

    // 迟到的旧静帧（seq <= 11）必须被直接丢弃。
    let stale_still = IncomingVideoFrame {
        header: VideoFrameHeader::new(
            11,
            2100,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::LOSSLESS_STILL)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            4,
        ),
        payload: vec![0x01, 7, 7, 7],
    };
    queue.push_lossless_still(stale_still);
    queue.close();
    assert!(queue.pop_event().await.is_none());
}

#[tokio::test]
async fn receiver_suppresses_stream_reset_for_preempted_lossless_still_stream() {
    let alpn = b"nndesk-test-still";
    let server = Endpoint::builder(Minimal)
        .alpns(vec![alpn.to_vec()])
        .bind()
        .await
        .expect("bind server");
    let client = Endpoint::builder(Minimal)
        .bind()
        .await
        .expect("bind client");
    let server_addr = server.addr();

    let server_task = tokio::spawn(async move {
        let incoming = server.accept().await.expect("accept");
        let conn = incoming.await.expect("handshake");
        let recv = conn.accept_uni().await.expect("accept uni");
        let queue = IncomingVideoQueue::new();
        let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
            VideoQueueConfig::default(),
        )));
        let outcome = read_video_gop_stream(recv, Arc::clone(&queue), Arc::clone(&backlog)).await;
        let resets = backlog.lock().unwrap().metrics().received_reset_streams;
        (outcome, resets, queue.take_stream_reset())
    });

    let conn = client.connect(server_addr, alpn).await.expect("connect");
    let mut send = conn.open_uni().await.expect("open uni");
    let header = VideoFrameHeader::new(
        15,
        123_456,
        0,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::LOSSLESS_STILL)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        1024,
    );
    send.write_all(&header.to_bytes().unwrap())
        .await
        .expect("write header");
    send.write_all(&[0x01u8; 64])
        .await
        .expect("write partial payload");
    send.reset(VarInt::from_u32(STILL_REFINEMENT_RESET_ERROR_CODE))
        .expect("reset stream");

    let (outcome, received_resets, queued_reset) = server_task.await.expect("server join");
    assert_eq!(outcome, VideoGopStreamOutcome::Completed);
    assert_eq!(received_resets, 0, "LOSSLESS_STILL 半帧 Reset 不得计入断链");
    assert!(
        queued_reset.is_none(),
        "LOSSLESS_STILL 半帧 Reset 不得投递 StreamReset"
    );

    client.close().await;
}

#[tokio::test]
async fn receiver_suppresses_stream_reset_for_mid_header_aborted_lossless_still() {
    let alpn = b"nndesk-test-still-hdr";
    let server = Endpoint::builder(Minimal)
        .alpns(vec![alpn.to_vec()])
        .bind()
        .await
        .expect("bind server");
    let client = Endpoint::builder(Minimal)
        .bind()
        .await
        .expect("bind client");
    let server_addr = server.addr();

    let server_task = tokio::spawn(async move {
        let incoming = server.accept().await.expect("accept");
        let conn = incoming.await.expect("handshake");
        let recv = conn.accept_uni().await.expect("accept uni");
        let queue = IncomingVideoQueue::new();
        let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
            VideoQueueConfig::default(),
        )));
        let outcome = read_video_gop_stream(recv, Arc::clone(&queue), Arc::clone(&backlog)).await;
        let resets = backlog.lock().unwrap().metrics().received_reset_streams;
        (outcome, resets, queue.take_stream_reset())
    });

    let conn = client.connect(server_addr, alpn).await.expect("connect");
    let mut send = conn.open_uni().await.expect("open uni");
    let header = VideoFrameHeader::new(
        16,
        123_456,
        0,
        WireVideoCodec::H264,
        FrameFlags::empty()
            .with(FrameFlags::LOSSLESS_STILL)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        512,
    );
    // 写入前 20 字节（已含 codec 与 LOSSLESS_STILL 标志）后用专用错误码 Reset，即使乱序先到也不误报。
    send.write_all(&header.to_bytes().unwrap()[..20])
        .await
        .expect("write partial header");
    send.reset(VarInt::from_u32(STILL_REFINEMENT_RESET_ERROR_CODE))
        .expect("reset stream");

    let (outcome, received_resets, queued_reset) = server_task.await.expect("server join");
    assert_eq!(outcome, VideoGopStreamOutcome::Completed);
    assert_eq!(
        received_resets, 0,
        "LOSSLESS_STILL 帧头半截 Reset 不得计入断链"
    );
    assert!(
        queued_reset.is_none(),
        "LOSSLESS_STILL 帧头半截 Reset 不得投递 StreamReset"
    );

    client.close().await;
}

#[tokio::test]
async fn receiver_suppresses_generic_reset_after_reading_lossless_still_header() {
    let alpn = b"nndesk-test-still-gen";
    let server = Endpoint::builder(Minimal)
        .alpns(vec![alpn.to_vec()])
        .bind()
        .await
        .expect("bind server");
    let client = Endpoint::builder(Minimal)
        .bind()
        .await
        .expect("bind client");
    let server_addr = server.addr();

    let server_task = tokio::spawn(async move {
        let incoming = server.accept().await.expect("accept");
        let conn = incoming.await.expect("handshake");
        let recv = conn.accept_uni().await.expect("accept uni");
        let queue = IncomingVideoQueue::new();
        let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
            VideoQueueConfig::default(),
        )));
        let outcome = read_video_gop_stream(recv, Arc::clone(&queue), Arc::clone(&backlog)).await;
        let resets = backlog.lock().unwrap().metrics().received_reset_streams;
        (outcome, resets, queue.take_stream_reset())
    });

    let conn = client.connect(server_addr, alpn).await.expect("connect");
    let mut send = conn.open_uni().await.expect("open uni");
    let header = VideoFrameHeader::new(
        17,
        222_333,
        0,
        WireVideoCodec::Hevc,
        FrameFlags::empty()
            .with(FrameFlags::LOSSLESS_STILL)
            .with(FrameFlags::END_OF_ACCESS_UNIT),
        512,
    );
    send.write_all(&header.to_bytes().unwrap())
        .await
        .expect("write header");
    send.write_all(&[0x01u8; 64])
        .await
        .expect("write partial payload");
    // 等待本地回环对端完成帧头读取后再以通用 0x1002 重置载荷，验证 `read_video_gop_stream` 静默抑制。
    tokio::time::sleep(Duration::from_millis(80)).await;
    send.reset(VarInt::from_u32(VIDEO_RESET_ERROR_CODE))
        .expect("reset stream");

    let (outcome, received_resets, queued_reset) = server_task.await.expect("server join");
    assert_eq!(outcome, VideoGopStreamOutcome::Completed);
    assert_eq!(received_resets, 0);
    assert!(queued_reset.is_none());
    client.close().await;
}
