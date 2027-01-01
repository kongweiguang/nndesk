//! 无头被控端主屏视频桥接循环取消语义回归测试。
//!
//! @author kongweiguang

use std::{sync::mpsc, time::Duration};

use nndesk_application::ports::media::EncodedFrame;
use nndesk_protocol::VideoFrameHeader;
use tokio_util::sync::CancellationToken;

use super::run_headless_primary_video_bridge_loop;

/// 构造可辨识帧序号与载荷的测试编码帧。
fn sample_frame(frame_seq: u64, tag: u8) -> EncodedFrame {
    EncodedFrame {
        header: VideoFrameHeader {
            frame_seq,
            capture_timestamp_us: frame_seq * 16_000,
            display_id: 0,
            codec: 1,
            flags: 0,
            payload_len: 1,
            encode_time_us: 100,
        },
        payload: vec![tag],
    }
}

/// 确定性复现 `recv_timeout` 等待期间触发取消：交付的在途尾帧不得被送入发送回调。
#[test]
fn headless_primary_video_bridge_discards_inflight_frame_after_cancel() {
    let cancel = CancellationToken::new();
    let _cancel_guard = cancel.clone().drop_guard();
    let (entered_tx, entered_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let (sent_tx, sent_rx) = mpsc::channel();

    let worker_cancel = cancel.clone();
    let bridge = std::thread::spawn(move || {
        run_headless_primary_video_bridge_loop(
            |_timeout| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(sample_frame(42, 0x2A))
            },
            worker_cancel,
            |frame| {
                sent_tx.send(frame.header.frame_seq).unwrap();
                Ok(())
            },
        );
    });

    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("无头主屏桥接线程未进入接收阻塞");
    cancel.cancel();
    release_tx.send(()).unwrap();

    bridge.join().expect("桥接线程应在取消后退出");
    assert!(
        sent_rx.try_recv().is_err(),
        "取消后从 recv_timeout 返回的在途尾帧不得继续发送"
    );
}
