//! Issue #73 按设备分层本机媒体偏好回归测试：
//! 覆盖音量/硬解读写与全局兜底、LRU 256 条上限淘汰、删设备联动清理、
//! 全局硬解关闭不覆写单设备记忆值以及原子持久化往返。
//!
//! @author kongweiguang

use nndesk_desktop::session_device_prefs::{
    MAX_DEVICE_MEDIA_PREFS, SessionDevicePrefsStore, clamp_audio_volume,
    effective_prefer_hardware_codec,
};
use nndesk_domain::{DeviceId, EndpointIdentity, StreamProfile};
use tempfile::TempDir;

#[test]
fn effective_hardware_codec_does_not_clobber_device_pref() {
    // 全局关闭或环境禁用时，当次生效为软解，但单设备记忆值不变。
    assert!(!effective_prefer_hardware_codec(false, true, Some(true)));
    assert!(!effective_prefer_hardware_codec(true, false, Some(true)));
    assert!(!effective_prefer_hardware_codec(true, true, Some(false)));
    assert!(effective_prefer_hardware_codec(true, true, Some(true)));
    assert!(effective_prefer_hardware_codec(true, true, None));
}

#[test]
fn prefs_store_roundtrips_volume_hw_codec_and_desired_profile() {
    let dir = TempDir::new().expect("temp dir");
    let mut store = SessionDevicePrefsStore::default();
    let dev_id = DeviceId::new();
    let ep = EndpointIdentity::parse("a".repeat(64)).expect("ep");
    let other_ep = EndpointIdentity::parse("b".repeat(64)).expect("other ep");

    store.set_audio_volume(Some(dev_id), Some(&ep), 0.35);
    store.set_prefer_hardware_codec(Some(dev_id), Some(&ep), false);
    let mut desired = StreamProfile::office_true_color();
    desired.max_bitrate_kbps = 25_000;
    store.set_last_desired_profile(desired.clone());
    store.save(dir.path()).expect("save prefs");

    let reloaded = SessionDevicePrefsStore::load(dir.path());
    assert!((reloaded.resolve_audio_volume(Some(dev_id), Some(&ep)) - 0.35).abs() < 1e-6);
    assert_eq!(
        reloaded.resolve_prefer_hardware_codec(Some(dev_id), Some(&ep)),
        Some(false)
    );
    // 未知设备走全局兜底。
    assert!((reloaded.resolve_audio_volume(None, Some(&other_ep)) - 0.35).abs() < 1e-6);
    assert_eq!(
        reloaded.resolve_prefer_hardware_codec(None, Some(&other_ep)),
        Some(false)
    );
    assert_eq!(reloaded.resolve_last_desired_profile(), Some(desired));
}

#[test]
fn prefs_store_enforces_256_lru_limit_and_delete_cleanup() {
    let mut store = SessionDevicePrefsStore::default();
    let first_id = DeviceId::new();
    let first_ep = EndpointIdentity::parse(format!("{:064x}", 1)).expect("first ep");
    store.set_audio_volume(Some(first_id), Some(&first_ep), 0.25);

    for idx in 2..=(MAX_DEVICE_MEDIA_PREFS + 10) {
        let id = DeviceId::new();
        let ep = EndpointIdentity::parse(format!("{idx:064x}")).expect("ep");
        store.set_audio_volume(Some(id), Some(&ep), 0.5);
    }
    assert_eq!(store.by_device_id.len(), MAX_DEVICE_MEDIA_PREFS);
    assert_eq!(store.by_endpoint_hash.len(), MAX_DEVICE_MEDIA_PREFS);

    let target_id = DeviceId::new();
    let target_ep = EndpointIdentity::parse("f".repeat(64)).expect("target ep");
    store.set_audio_volume(Some(target_id), Some(&target_ep), 0.42);
    assert!(store.remove_device(target_id, Some(&target_ep)));
    assert!(!store.by_device_id.contains_key(&target_id.to_string()));
}

#[test]
fn clamp_audio_volume_sanitizes_bounds_and_nan() {
    assert_eq!(clamp_audio_volume(f32::NAN), 1.0);
    assert_eq!(clamp_audio_volume(f32::INFINITY), 1.0);
    assert_eq!(clamp_audio_volume(-0.2), 0.0);
    assert_eq!(clamp_audio_volume(1.8), 1.0);
    assert!((clamp_audio_volume(0.6) - 0.6).abs() < 1e-6);
}
