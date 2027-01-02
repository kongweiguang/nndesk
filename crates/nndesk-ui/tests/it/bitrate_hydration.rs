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

    // 显式验证相同 45 Mbps 码率下 bitrate_mode 精确区分 Auto 与 Custom（零魔法数字猜测）。
    let mut auto_45m = StreamProfile::balanced();
    BitrateChoice::Auto.apply_to_profile(&mut auto_45m);
    let mut custom_45m = StreamProfile::balanced();
    BitrateChoice::Custom(45_000).apply_to_profile(&mut custom_45m);
    assert_eq!(auto_45m.max_bitrate_kbps, custom_45m.max_bitrate_kbps);
    assert_eq!(
        BitrateChoice::from_stream_profile(&auto_45m),
        BitrateChoice::Auto
    );
    assert_eq!(
        BitrateChoice::from_stream_profile(&custom_45m),
        BitrateChoice::Custom(45_000)
    );
}
