//! 常用领域与协议测试夹具构造器，减少测试中重复拼装样板结构体的行数。
//!
//! @author kongweiguang

use nndesk_proto::{
    DatagramPacket, DeviceOs, EndpointIdentity, FrameFlags, VideoFrameHeader, WireVideoCodec,
};

/// 构造合法的 64 位小写十六进制测试 `EndpointIdentity`（按 `seed` 字节填充）。
pub fn sample_endpoint_id(seed: u8) -> EndpointIdentity {
    let hex = format!("{seed:02x}").repeat(32);
    EndpointIdentity::parse(hex).unwrap_or_else(|_| unreachable!())
}

/// 构造标准 H.264 关键帧或 P 帧的 28B `VideoFrameHeader`。
pub fn sample_video_header(
    display_id: u16,
    frame_seq: u64,
    is_keyframe: bool,
    payload_len: u32,
) -> VideoFrameHeader {
    let flags = if is_keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    VideoFrameHeader::new(
        frame_seq,
        frame_seq.saturating_mul(16_666),
        display_id,
        WireVideoCodec::H264,
        flags,
        payload_len,
    )
    .with_encode_time_us(1_250)
}

/// 构造标准绝对坐标鼠标移动 Datagram。
pub fn sample_mouse_move(seq: u32, display_id: u16, x_norm: u16, y_norm: u16) -> DatagramPacket {
    DatagramPacket::MouseMove {
        seq,
        display_id,
        x_norm,
        y_norm,
    }
}

/// 返回示例操作系统枚举（便于表驱动测试复用）。
pub const ALL_SAMPLE_OS: [DeviceOs; 4] = [
    DeviceOs::Windows,
    DeviceOs::MacOs,
    DeviceOs::Linux,
    DeviceOs::Unknown,
];
