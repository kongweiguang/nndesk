//! 主控端单调时钟基准、32 样本最小 RTT 对钟滤波器与多源编码耗时无污染解耦外置回归测试。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use nndesk_desktop::{
    shared_peer::now_unix_us,
    viewer_clock_sync::{
        CLOCK_SYNC_WINDOW_CAP, ClockSyncFilter, EncodeTimingTracker, MAX_VALID_PING_RTT_US,
        MonotonicUnixClock, monotonic_unix_us,
    },
};

/// 验证锚定式 `MonotonicUnixClock` 严格随单调 `Instant` 推进，且进程级 `now_unix_us` 永不因墙钟抖动倒退。
#[test]
fn monotonic_unix_clock_advances_deterministically_without_wall_clock_regression() {
    let t0 = Instant::now();
    let base_us = 1_735_000_000_000_000_u64;
    let clock = MonotonicUnixClock::from_anchor(t0, base_us);

    assert_eq!(clock.at_instant(t0), base_us);
    assert_eq!(
        clock.at_instant(t0 + Duration::from_micros(1_250)),
        base_us + 1_250
    );
    assert_eq!(
        clock.at_instant(t0 + Duration::from_millis(500)),
        base_us + 500_000
    );
    if let Some(earlier) = t0.checked_sub(Duration::from_millis(200)) {
        assert_eq!(
            clock.at_instant(earlier),
            base_us,
            "早于基准点的采样必须钳制在锚点，不得下溢或倒退"
        );
    }

    let mut prev = monotonic_unix_us();
    assert!(prev > 0);
    for _ in 0..64 {
        let next = now_unix_us();
        assert!(next >= prev, "进程级单调时钟严禁倒退");
        prev = next;
    }
}

/// 验证当外部非单调时间戳发生负向回拨（`local_rx_us < client_ts_us`）或超界休眠尖峰时，
/// `ClockSyncFilter` 直接拒绝废样本，绝不将其截断为 `rtt_us = 0` 污染最小 RTT 窗口。
#[test]
fn clock_sync_filter_rejects_wall_clock_rollback_and_extreme_outliers() {
    let filter = ClockSyncFilter::new();
    assert!(!filter.is_synced());
    assert_eq!(filter.clock_offset_us(), None);

    // 1. 零时间戳与时间倒流（原实现 saturating_sub 会算出 rtt=0 霸占最小 RTT 槽位）必须拒绝。
    assert_eq!(filter.record_pong(0, 1_000_000, 1_002_000), None);
    assert_eq!(filter.record_pong(5_000_000, 5_100_000, 4_850_000), None);
    assert!(!filter.is_synced());
    assert_eq!(filter.sample_count(), 0);

    // 2. 注入 1 条正常局域网 2ms 往返样本（真实被控端时钟快 +80_000us）。
    assert_eq!(
        filter.record_pong(10_000_000, 10_081_000, 10_002_000),
        Some(2_000)
    );
    assert!(filter.is_synced());
    assert_eq!(filter.clock_offset_us(), Some(80_000));

    // 3. 休眠唤醒后超过 10s 上限的离群样本与后续倒流废样本均不得污染既有校准结果。
    assert_eq!(
        filter.record_pong(
            20_000_000,
            25_000_000,
            20_000_000 + MAX_VALID_PING_RTT_US + 1
        ),
        None
    );
    assert_eq!(filter.record_pong(30_000_000, 29_000_000, 29_900_000), None);
    assert_eq!(filter.clock_offset_us(), Some(80_000));
    assert_eq!(filter.window_min_rtt_us(), Some(2_000));
    assert_eq!(filter.sample_count(), 1);
}

/// 验证 32 样本滑动窗口最小 RTT 滤波：
/// - 面对单次 Plane 0 大剪贴板队头阻塞（+240ms）与 macOS Wi-Fi AWDL 周期性单向离信道（+90ms），
///   `clock_offset_us` 保持零污染；
/// - 当 32 个新样本滑过窗口淘汰最老样本后，又能平滑跟随新的晶振漂移基准。
#[test]
fn clock_sync_filter_resists_asymmetric_awdl_and_hol_spikes_across_32_sample_window() {
    let filter = ClockSyncFilter::new();
    let true_offset_us: i64 = 150_000; // 被控端时钟领先 +150ms
    let one_way_min_us: u64 = 1_000; // 对称最小单向延迟 1ms（最小 RTT = 2ms）

    // 第 1 个干净样本：RTT = 2_000us，中心点精确命中 true_offset_us = +150_000us。
    let t_send_0 = 1_000_000_u64;
    let host_rx_0 = (t_send_0 + one_way_min_us) as i64 + true_offset_us;
    assert_eq!(
        filter.record_pong(t_send_0, host_rx_0 as u64, t_send_0 + 2 * one_way_min_us),
        Some(2_000)
    );
    assert_eq!(filter.clock_offset_us(), Some(true_offset_us));

    // 连续注入 31 次严重单向排队尖峰（交替模拟 90ms AWDL 去程挂起与 240ms Plane 0 队头阻塞）。
    // 若无最小 RTT 滤波，单向去程挂起 D 会把 offset 直接污染 +D/2（+45_000us / +120_000us）！
    for i in 1..CLOCK_SYNC_WINDOW_CAP {
        let t_send = t_send_0 + (i as u64) * 500_000;
        let asymmetric_up_stall_us = if i % 2 == 0 { 90_000_u64 } else { 240_000_u64 };
        let host_rx = (t_send + one_way_min_us + asymmetric_up_stall_us) as i64 + true_offset_us;
        let local_rx = t_send + 2 * one_way_min_us + asymmetric_up_stall_us;
        let rtt = filter
            .record_pong(t_send, host_rx as u64, local_rx)
            .expect("valid sample");
        assert_eq!(rtt, 2_000 + asymmetric_up_stall_us);
        assert_eq!(
            filter.clock_offset_us(),
            Some(true_offset_us),
            "第 {i} 次非对称尖峰不得污染最小 RTT 对钟结果"
        );
    }
    assert_eq!(filter.sample_count(), CLOCK_SYNC_WINDOW_CAP);
    assert_eq!(filter.host_to_local_us(2_150_000), Some(2_000_000));
    assert_eq!(filter.local_to_host_us(2_000_000), Some(2_150_000));

    // 当两机发生晶振慢漂移（新真实偏差变为 +150_400us，网络切换到稳定的 4_000us RTT 路径），
    // 第 33 个样本推入后淘汰最老的 2_000us 样本，并在出现新的 4_000us 低延迟样本后平滑跟进新偏差。
    let drifted_offset_us: i64 = 150_400;
    let t_send_32 = t_send_0 + 32 * 500_000;
    let host_rx_32 = (t_send_32 + 2_000) as i64 + drifted_offset_us;
    filter.record_pong(t_send_32, host_rx_32 as u64, t_send_32 + 4_000);
    assert_eq!(filter.sample_count(), CLOCK_SYNC_WINDOW_CAP);
    assert_eq!(filter.window_min_rtt_us(), Some(4_000));
    assert_eq!(filter.clock_offset_us(), Some(drifted_offset_us));
}

/// 验证视频帧头 `header.encode_time_us` 与 `TelemetryPong.host_encode_us` 彻底解耦：
/// 1. 帧头携带有效编码耗时（`> 0`）时绝对优先，迟到或静屏滞留的 `TelemetryPong` 绝不覆盖；
/// 2. 帧头 `encode_time_us == 0` 时按序降级到 `TelemetryPong.host_encode_us`，再降级到已对钟时钟差估算；
/// 3. 尚未完成跨机对钟时，绝不拿两台机器未校准的原始时钟相减捏造伪编码耗时。
#[test]
fn encode_timing_tracker_prioritizes_frame_header_and_isolates_late_telemetry_pong() {
    let clock_sync = ClockSyncFilter::new();
    let tracker = EncodeTimingTracker::new();
    assert_eq!(tracker.effective_encode_us(), 0);

    // 1. 未对钟且帧头 encode_time_us == 0：即使两机原始时间戳差 180ms（落在 0..500ms 区间），也不得算出假耗时。
    tracker.on_video_frame(0, 1_000_000, 1_180_000, &clock_sync);
    assert_eq!(tracker.effective_encode_us(), 0);

    // 2. 现代 v3 视频帧头携带精确 P 帧编码耗时 1_850us，随后迟到的 TelemetryPong 携带旧 IDR 26_400us。
    tracker.on_video_frame(1_850, 1_016_000, 1_020_000, &clock_sync);
    assert_eq!(tracker.effective_encode_us(), 1_850);

    tracker.on_telemetry_pong(26_400);
    assert_eq!(
        tracker.effective_encode_us(),
        1_850,
        "迟到的 TelemetryPong 严禁覆盖帧头精确携带的 encode_time_us"
    );

    // 下一帧精确耗时更新依然实时生效。
    tracker.on_video_frame(2_150, 1_032_000, 1_036_000, &clock_sync);
    assert_eq!(tracker.effective_encode_us(), 2_150);

    // 3. 若流切换为不带帧头编码耗时的路径（header_encode_us == 0），自动无缝回退至 TelemetryPong 兜底槽位。
    tracker.on_video_frame(0, 1_048_000, 1_052_000, &clock_sync);
    assert_eq!(tracker.effective_encode_us(), 26_400);

    // 4. 在既无帧头耗时又无 TelemetryPong 的兼容路径上，完成对钟后能准确回退估算单帧编码耗时。
    let clock_only_tracker = EncodeTimingTracker::new();
    // 对钟：offset = -50_000us（被控端时钟慢 50ms），RTT = 4_000us（单向 2_000us）。
    clock_sync.record_pong(2_000_000, 1_952_000, 2_004_000);
    assert_eq!(clock_sync.clock_offset_us(), Some(-50_000));

    // 被控端在 host_ts = 2_950_000 采集，编码耗时 3_400us，单向传输 2_000us ->
    // 到达主控端时对应的被控端时间轴为 2_955_400，主控端本地时间轴为 2_955_400 - (-50_000) = 3_005_400。
    clock_only_tracker.on_video_frame(0, 2_950_000, 3_005_400, &clock_sync);
    assert_eq!(clock_only_tracker.effective_encode_us(), 3_400);
}
