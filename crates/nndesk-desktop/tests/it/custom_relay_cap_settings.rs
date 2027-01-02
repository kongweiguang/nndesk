//! 桌面端自建私有中继码率上限设置校验、持久化与服务配置同步回归测试。
//!
//! @author kongweiguang

use std::time::Duration;

use nndesk_application::{
    ShutdownDeadline,
    ports::storage::{
        DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS, MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS,
        MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS, SettingsStore,
    },
};
use nndesk_desktop::runtime::DesktopRuntime;
use nndesk_infrastructure::DataDirLayout;
use tempfile::TempDir;

/// 验证非 GUI 线程保存 `custom_relay_cap_bitrate_kbps` 会执行区间校验、持久化并更新内存缓存。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_save_settings_validates_and_persists_custom_relay_cap() {
    let temp = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(temp.path().to_path_buf()).expect("layout");
    let rt = DesktopRuntime::start(tokio::runtime::Handle::current(), layout, true)
        .await
        .expect("start desktop runtime");
    let bridge = rt.ui_bridge();

    let initial = rt.cached_settings();
    assert_eq!(
        initial.custom_relay_cap_bitrate_kbps,
        DEFAULT_CUSTOM_RELAY_CAP_BITRATE_KBPS
    );

    // 越界值必须在落盘前被拒绝且原值不受影响。
    let mut too_low = initial.clone();
    too_low.custom_relay_cap_bitrate_kbps = MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS - 1;
    assert!(bridge.save_settings(too_low, initial.revision).is_err());

    let mut too_high = initial.clone();
    too_high.custom_relay_cap_bitrate_kbps = MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS + 1;
    assert!(bridge.save_settings(too_high, initial.revision).is_err());

    // 合法更新应写入磁盘并同步内存缓存。
    let mut next = initial.clone();
    next.custom_relay_cap_bitrate_kbps = 24_000;
    let saved = bridge
        .save_settings(next, initial.revision)
        .expect("save valid custom relay cap");
    assert_eq!(saved.custom_relay_cap_bitrate_kbps, 24_000);
    assert_eq!(rt.cached_settings().custom_relay_cap_bitrate_kbps, 24_000);
    assert_eq!(
        rt.settings_store
            .load()
            .await
            .expect("reload settings")
            .custom_relay_cap_bitrate_kbps,
        24_000
    );

    drop(bridge);
    rt.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown desktop runtime");
}
