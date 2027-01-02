//! Wave B 静止无损补帧（`FEAT_STILL_REFINEMENT` / `FrameFlags::LOSSLESS_STILL`）协议层回归测试。
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;
use nndesk_protocol::{
    FEAT_STILL_REFINEMENT, FrameFlags, KNOWN_FEATURE_BITS, LOSSLESS_STILL_SUBFORMAT_RGB24_PNG,
    MAX_LOSSLESS_STILL_BYTES, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader, WireVideoCodec,
};

#[test]
fn feat_still_refinement_is_isolated_from_known_feature_bits() {
    assert_eq!(FEAT_STILL_REFINEMENT, 1 << 23);
    assert_eq!(
        KNOWN_FEATURE_BITS & FEAT_STILL_REFINEMENT,
        0,
        "FEAT_STILL_REFINEMENT 严禁并入 KNOWN_FEATURE_BITS"
    );
    assert_eq!(LOSSLESS_STILL_SUBFORMAT_RGB24_PNG, 0x01);
    assert_eq!(MAX_LOSSLESS_STILL_BYTES, 3 * 1024 * 1024 / 2);
}

#[test]
fn lossless_still_flag_roundtrips_and_keeps_active_codec() {
    assert_eq!(FrameFlags::LOSSLESS_STILL, 1 << 5);
    let flags = FrameFlags::empty()
        .with(FrameFlags::END_OF_ACCESS_UNIT)
        .with(FrameFlags::LOSSLESS_STILL);
    assert!(flags.is_lossless_still());
    assert!(!flags.is_key_frame());

    let header = VideoFrameHeader::new(
        42,
        1_234_567,
        0,
        WireVideoCodec::Hevc,
        flags,
        MAX_LOSSLESS_STILL_BYTES as u32,
    );
    let wire: [u8; VIDEO_FRAME_HEADER_SIZE] = header.to_bytes().expect("合法无损静帧头应成功编码");
    let decoded = VideoFrameHeader::decode(&wire).expect("合法无损静帧头应成功解码");
    assert_eq!(decoded, header);
    assert_eq!(decoded.codec_kind().unwrap(), VideoCodecKind::Hevc);
    assert!(decoded.frame_flags().unwrap().is_lossless_still());
}

#[test]
fn lossless_still_rejects_keyframe_combination_and_oversized_payload() {
    let invalid_combo = VideoFrameHeader {
        frame_seq: 1,
        capture_timestamp_us: 10,
        display_id: 0,
        codec: WireVideoCodec::H264 as u8,
        flags: FrameFlags::LOSSLESS_STILL | FrameFlags::KEY_FRAME | FrameFlags::END_OF_ACCESS_UNIT,
        payload_len: 128,
        encode_time_us: 0,
    };
    assert!(
        invalid_combo.validate().is_err(),
        "LOSSLESS_STILL 绝不允许同时置位 KEY_FRAME"
    );

    let oversized = VideoFrameHeader {
        frame_seq: 2,
        capture_timestamp_us: 10,
        display_id: 0,
        codec: WireVideoCodec::H264 as u8,
        flags: FrameFlags::LOSSLESS_STILL | FrameFlags::END_OF_ACCESS_UNIT,
        payload_len: (MAX_LOSSLESS_STILL_BYTES + 1) as u32,
        encode_time_us: 0,
    };
    assert!(
        oversized.validate().is_err(),
        "LOSSLESS_STILL 载荷超 1.5 MiB 必须被线缆校验拒绝"
    );
}
