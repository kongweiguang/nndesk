//! WebRTC 环回协商共用的帧与信令夹具。
//!
//! @author kongweiguang

use nndesk_protocol::{
    ControlMessage, FrameFlags, VideoFrameHeader, WebRtcSignalKind, WireVideoCodec,
};
use std::time::Duration;
use tokio::sync::mpsc;

/// 用确定的时间戳和屏幕编号区分各屏的关键帧参考链。
pub(crate) fn make_video_header(
    display_id: u16,
    seq: u64,
    key: bool,
    len: usize,
) -> VideoFrameHeader {
    let flags = if key {
        FrameFlags::empty().with(FrameFlags::KEY_FRAME)
    } else {
        FrameFlags::empty()
    };
    VideoFrameHeader::new(
        seq,
        seq * 16_666,
        display_id,
        WireVideoCodec::H264,
        flags,
        u32::try_from(len).expect("u32"),
    )
}

/// 按精确信令而非睡眠同步测试时序，区分恢复中继与终止协商。
pub(crate) async fn expect_fallback(signals: &mut mpsc::Receiver<ControlMessage>, expected: &str) {
    let signal = tokio::time::timeout(Duration::from_secs(4), signals.recv())
        .await
        .expect("fallback deadline");
    assert!(
        matches!(signal, Some(ControlMessage::WebRtcSignal {kind: WebRtcSignalKind::FallbackRelay, payload, ..}) if payload == expected)
    );
}
