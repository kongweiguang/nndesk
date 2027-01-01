//! Issue #73 `BitrateChoice::from_stream_profile` 无损往返还原回归测试。
//!
//! @author kongweiguang

use nndesk_domain::StreamProfile;
use nndesk_ui::session::control_center_quality::BitrateChoice;

#[test]
fn bitrate_choice_roundtrips_all_presets_and_custom_values_losslessly() {
    let cases = [
        BitrateChoice::Auto,
        BitrateChoice::Preset(BitrateChoice::HD_KBPS),
        BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
        BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
        BitrateChoice::Custom(1_000),
        BitrateChoice::Custom(22_000),
        BitrateChoice::Custom(45_000),
        BitrateChoice::Custom(120_000),
        BitrateChoice::Custom(500_000),
    ];

    for expected in cases {
        let mut profile = StreamProfile::balanced();
        expected.apply_to_profile(&mut profile);
        let restored = BitrateChoice::from_stream_profile(&profile);
        assert_eq!(restored, expected, "profile={profile:?}");
    }
}
