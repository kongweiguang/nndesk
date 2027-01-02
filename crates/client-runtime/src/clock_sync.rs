//! 主控端进程级单调时钟基准、32 样本最小 RTT 抗抖动对钟滤波器与多源编码耗时无污染解耦跟踪器。
//!
//! 设计约束：进程启动以 `Instant` 锚定 `UNIX_EPOCH` 消除 NTP 墙钟回拨/跳变；`ClockSyncFilter` 保留最近 32 个
//! 有效样本并取最小 RTT 对应的 `offset_us` 免疫 Plane 0 队头阻塞与 Wi-Fi AWDL 离信道误差；`EncodeTimingTracker`
//! 物理隔离帧头 `header.encode_time_us`、`TelemetryPong.host_encode_us` 兜底与时钟差估算，杜绝迟到包覆写。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// 抗抖动时钟同步滑动窗口样本容量（500ms 采样周期下约覆盖 16 秒，兼顾抗突发抖动与跟踪晶振漂移）。
pub const CLOCK_SYNC_WINDOW_CAP: usize = 32;

/// 单次应用层 `Ping/Pong` 采纳的最大合法往返延迟（10 秒），过滤休眠唤醒后的离群废样本。
pub const MAX_VALID_PING_RTT_US: u64 = 10_000_000;

/// 无帧头精确编码耗时且无 `TelemetryPong` 时，跨机单向延迟回退估算的最大合法窗口（500 毫秒）。
pub const MAX_CLOCK_ESTIMATED_CAPTURE_TO_RX_US: i64 = 500_000;

/// 由单调 `Instant` 锚定初始 `UNIX_EPOCH` 墙钟的微秒时钟源，免疫运行期系统时间回拨或阶跃跳变。
#[derive(Clone, Copy, Debug)]
pub struct MonotonicUnixClock {
    base_instant: Instant,
    base_unix_us: u64,
}

impl MonotonicUnixClock {
    /// 采样当前系统墙钟与单调 `Instant` 建立锚定基准（每进程首次调用初始化一次）。
    pub fn capture_system_anchor() -> Self {
        let base_instant = Instant::now();
        let base_unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|dur| dur.as_micros().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(1_700_000_000_000_000);
        Self {
            base_instant,
            base_unix_us,
        }
    }

    /// 使用指定锚点构造确定性单调时钟，供外置回归测试无 `sleep` 验证单调推进与边界行为。
    pub const fn from_anchor(base_instant: Instant, base_unix_us: u64) -> Self {
        Self {
            base_instant,
            base_unix_us,
        }
    }

    /// 将给定单调 `Instant` 转换为锚定后的单调 UNIX 微秒时间戳（早于基准点钳制在 `base_unix_us`）。
    pub fn at_instant(&self, now: Instant) -> u64 {
        let elapsed_us = now
            .saturating_duration_since(self.base_instant)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        self.base_unix_us.saturating_add(elapsed_us)
    }

    /// 读取当前时刻的单调 UNIX 微秒时间戳。
    pub fn now_us(&self) -> u64 {
        self.at_instant(Instant::now())
    }
}

/// 返回进程级全局锚定的单调 UNIX 微秒时间戳，替代裸 `SystemTime::now()` 以消除 NTP 校时污染。
pub fn monotonic_unix_us() -> u64 {
    static PROCESS_CLOCK: OnceLock<MonotonicUnixClock> = OnceLock::new();
    PROCESS_CLOCK
        .get_or_init(MonotonicUnixClock::capture_system_anchor)
        .now_us()
}

/// 保留最近 32 个有效 `Ping/Pong` 样本并选取最小 RTT 对应偏差（`host_us - local_us`）的对钟滤波器。
#[derive(Debug)]
pub struct ClockSyncFilter {
    last_rtt_us: AtomicU64,
    min_rtt_us: AtomicU64,
    offset_us: AtomicI64,
    synced: AtomicBool,
    samples: Mutex<VecDeque<(u64, i64)>>,
}

impl Default for ClockSyncFilter {
    /// 创建尚未完成对钟的空白 `ClockSyncFilter`。
    fn default() -> Self {
        Self::new()
    }
}

impl ClockSyncFilter {
    /// 创建容量为 `CLOCK_SYNC_WINDOW_CAP`（32）的抗抖动时钟同步滤波器。
    pub fn new() -> Self {
        Self {
            last_rtt_us: AtomicU64::new(0),
            min_rtt_us: AtomicU64::new(0),
            offset_us: AtomicI64::new(0),
            synced: AtomicBool::new(false),
            samples: Mutex::new(VecDeque::with_capacity(CLOCK_SYNC_WINDOW_CAP)),
        }
    }

    /// 录入一次 `Pong` 往返样本并返回校验通过的当次 `rtt_us`；拒绝倒流与超界离群样本以防 `0` RTT 污染窗口。
    pub fn record_pong(&self, client_ts_us: u64, host_rx_us: u64, local_rx_us: u64) -> Option<u64> {
        if client_ts_us == 0 || local_rx_us < client_ts_us {
            return None;
        }
        let rtt_us = local_rx_us - client_ts_us;
        if rtt_us > MAX_VALID_PING_RTT_US {
            return None;
        }
        self.last_rtt_us.store(rtt_us, Ordering::Relaxed);
        if host_rx_us > 0 {
            let midpoint = client_ts_us.saturating_add(rtt_us / 2);
            let sample_offset = (i128::from(host_rx_us) - i128::from(midpoint))
                .clamp(i128::from(i64::MIN), i128::from(i64::MAX))
                as i64;
            let mut guard = self.samples.lock().unwrap_or_else(|p| p.into_inner());
            if guard.len() >= CLOCK_SYNC_WINDOW_CAP {
                guard.pop_front();
            }
            guard.push_back((rtt_us, sample_offset));
            let mut best: Option<(u64, i64)> = None;
            for &(r, off) in guard.iter() {
                if best.is_none_or(|(best_r, _)| r <= best_r) {
                    best = Some((r, off));
                }
            }
            if let Some((best_r, best_off)) = best {
                self.min_rtt_us.store(best_r, Ordering::Relaxed);
                self.offset_us.store(best_off, Ordering::Release);
                self.synced.store(true, Ordering::Release);
            }
        }
        Some(rtt_us)
    }

    /// 返回是否已采集到至少 1 个含有效 `host_rx_us` 的对钟样本。
    pub fn is_synced(&self) -> bool {
        self.synced.load(Ordering::Acquire)
    }

    /// 返回经最小 RTT 滤波后的跨机时钟偏差（`host_clock_us - local_clock_us`）；未对钟返回 `None`。
    pub fn clock_offset_us(&self) -> Option<i64> {
        self.is_synced()
            .then(|| self.offset_us.load(Ordering::Acquire))
    }

    /// 返回最近一次合法 `Ping/Pong` 测得的往返微秒延迟（未采样或路径刚切换清零后为 `0`）。
    pub fn last_rtt_us(&self) -> u64 {
        self.last_rtt_us.load(Ordering::Relaxed)
    }

    /// 返回当前 32 样本窗口内的最小往返微秒延迟；未对钟返回 `None`。
    pub fn window_min_rtt_us(&self) -> Option<u64> {
        self.is_synced()
            .then(|| self.min_rtt_us.load(Ordering::Relaxed))
    }

    /// 返回当前滑动窗口内缓存的有效对钟样本数量（`0..=32`）。
    pub fn sample_count(&self) -> usize {
        self.samples.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// 传输路径切换时清零旧路径瞬时 RTT，保留已校准的两机物理时钟偏差。
    pub fn clear_last_rtt(&self) {
        self.last_rtt_us.store(0, Ordering::Relaxed);
    }

    /// 将被控端时间戳映射为主控端本地单调时间轴（`local_us = host_us - offset_us`）。
    pub fn host_to_local_us(&self, host_us: u64) -> Option<u64> {
        u64::try_from(i128::from(host_us) - i128::from(self.clock_offset_us()?)).ok()
    }

    /// 将主控端本地单调时间戳映射为被控端时间轴（`host_us = local_us + offset_us`）。
    pub fn local_to_host_us(&self, local_us: u64) -> Option<u64> {
        u64::try_from(i128::from(local_us) + i128::from(self.clock_offset_us()?)).ok()
    }
}

/// 主控端多源编码耗时无锁优先级解耦跟踪器：按 `帧头 > TelemetryPong 兜底 > 已对钟估算` 输出。
#[derive(Debug, Default)]
pub struct EncodeTimingTracker {
    frame_header_encode_us: AtomicU32,
    pong_fallback_encode_us: AtomicU32,
    clock_estimated_encode_us: AtomicU32,
}

impl EncodeTimingTracker {
    /// 创建空白编码耗时解耦跟踪器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 收到 Plane 2 视频帧时更新权威帧头槽位；帧头为 `0` 时清空权威槽并仅在已对钟下更新回退估算槽。
    pub fn on_video_frame(
        &self,
        header_encode_us: u32,
        capture_timestamp_us: u64,
        local_rx_us: u64,
        clock_sync: &ClockSyncFilter,
    ) {
        if header_encode_us > 0 {
            self.frame_header_encode_us
                .store(header_encode_us, Ordering::Release);
            return;
        }
        self.frame_header_encode_us.store(0, Ordering::Release);
        if capture_timestamp_us > 0
            && let Some(host_now_us) = clock_sync.local_to_host_us(local_rx_us)
        {
            let capture_to_rx = i128::from(host_now_us) - i128::from(capture_timestamp_us);
            if (0..=i128::from(MAX_CLOCK_ESTIMATED_CAPTURE_TO_RX_US)).contains(&capture_to_rx) {
                let rtt_ref = clock_sync
                    .window_min_rtt_us()
                    .unwrap_or_else(|| clock_sync.last_rtt_us());
                let est =
                    (capture_to_rx - i128::from(rtt_ref / 2)).clamp(0, i128::from(u32::MAX)) as u32;
                self.clock_estimated_encode_us.store(est, Ordering::Release);
            }
        }
    }

    /// 收到 Plane 1 `TelemetryPong` 时仅写入独立兜底槽位，绝不覆盖有效帧头槽位。
    pub fn on_telemetry_pong(&self, host_encode_us: u32) {
        if host_encode_us > 0 {
            self.pong_fallback_encode_us
                .store(host_encode_us, Ordering::Release);
        }
    }

    /// 按 `帧头精确值 > TelemetryPong 兜底值 > 已对钟时钟差估算值` 严格优先级读取当前有效编码耗时。
    pub fn effective_encode_us(&self) -> u32 {
        let header_us = self.frame_header_encode_us.load(Ordering::Acquire);
        if header_us > 0 {
            return header_us;
        }
        let pong_us = self.pong_fallback_encode_us.load(Ordering::Acquire);
        if pong_us > 0 {
            return pong_us;
        }
        self.clock_estimated_encode_us.load(Ordering::Acquire)
    }
}
