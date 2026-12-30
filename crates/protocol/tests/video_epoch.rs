//! 原生主控与 Web 共享的路由前导兼容性检查。
//! @author kongweiguang

use std::num::NonZeroU16;

use nndesk_protocol::frame::{
    VideoFrameHeader, decode_video_epoch_prefix, video_epoch_prefix, video_generation_from_prefix,
    video_wire_epoch,
};

/// 固定旧版的完整 28 字节布局；魔数、非零代次与尾部填充缺一不可。
#[test]
fn prefix_keeps_wire_layout_and_cannot_be_a_video_header() {
    let mut expected = [0xff; 28];
    expected[..14].copy_from_slice(b"NNDeskEpoch1\x01\x02");
    assert_eq!(video_epoch_prefix(NonZeroU16::new(258).unwrap()), expected);
    assert_eq!(decode_video_epoch_prefix(&expected), Some(258));
    assert!(VideoFrameHeader::decode(&expected).is_err());
    for index in (0..12).chain(14..28) {
        let mut bad = expected;
        bad[index] ^= 1;
        assert_eq!(decode_video_epoch_prefix(&bad), None);
    }
    expected[12..14].fill(0);
    assert_eq!(decode_video_epoch_prefix(&expected), None);
}

/// 对齐新旧首条路径，检查半环边界、回绕和内部计数器的溢出保护。
#[test]
fn generation_only_advances_on_forward_nonzero_epochs() {
    assert_eq!(video_generation_from_prefix(0, 1, true), Some(1));
    assert_eq!(video_generation_from_prefix(0, 2, false), Some(1));
    assert_eq!(video_generation_from_prefix(0, 32_768, false), Some(32_767));
    assert_eq!(video_generation_from_prefix(0, 32_769, false), None);
    for legacy in [false, true] {
        let last = u64::from(u16::MAX) - 1 + u64::from(legacy);
        assert_eq!(video_generation_from_prefix(last, 0, legacy), None);
        assert_eq!(
            video_generation_from_prefix(last, u16::MAX, legacy),
            Some(last)
        );
        assert_eq!(
            video_generation_from_prefix(last, 1, legacy),
            Some(last + 1)
        );
        assert_eq!(
            video_generation_from_prefix(last + 1, u16::MAX, legacy),
            None
        );
    }
    assert_eq!(video_wire_epoch(u64::MAX), 1);
    assert_eq!(video_generation_from_prefix(u64::MAX, 2, false), None);
}
