//! Plane 2 按 `display_id` 聚合多路并发订阅会话（或多发送槽位）编码背压状态的共享协调器。
//!
//! 聚合不变量：对任意 `display_id`，当且仅当至少存在 1 个活跃订阅槽位且**全部活跃槽位**的待发滞留均严格大于
//! `threshold`（默认 `25ms`）时，`token_for_display(display_id).is_backpressured()` 才置为 `true`，
//! 防止单路慢速 Relay 卡死同机局域网 144fps 会话。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, RwLock as StdRwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nndesk_session_core::ports::transport::{
    DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD, VideoSendBackpressureToken,
};

#[derive(Default)]
struct DisplayBackpressureEntry {
    token: VideoSendBackpressureToken,
    active_slots: HashMap<u64, Duration>,
}

/// 按 `display_id` 聚合多路活跃发送槽位滞留水位的编码背压中心。
pub struct VideoDisplayBackpressureHub {
    threshold: Duration,
    next_slot_id: AtomicU64,
    displays: StdMutex<HashMap<u16, DisplayBackpressureEntry>>,
}

impl Default for VideoDisplayBackpressureHub {
    /// 以默认 `25ms` 滞留阈值创建空的背压聚合中心。
    fn default() -> Self {
        Self {
            threshold: DEFAULT_VIDEO_BACKPRESSURE_LAG_THRESHOLD,
            next_slot_id: AtomicU64::new(1),
            displays: StdMutex::new(HashMap::new()),
        }
    }
}

impl VideoDisplayBackpressureHub {
    /// 创建默认 `25ms` 阈值的共享多订阅者背压聚合中心。
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 以自定义滞留阈值创建背压聚合中心（供边界与灵敏度测试注入）。
    pub fn with_threshold(threshold: Duration) -> Arc<Self> {
        Arc::new(Self {
            threshold,
            next_slot_id: AtomicU64::new(1),
            displays: StdMutex::new(HashMap::new()),
        })
    }

    /// 获取指定屏幕 `display_id` 的跨层无锁背压采样令牌（可传给采集/编码管线跨线程高频采样）。
    pub fn token_for_display(&self, display_id: u16) -> VideoSendBackpressureToken {
        let mut map = self
            .displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.entry(display_id).or_default().token.clone()
    }

    /// 返回指定屏幕当前已注册的活跃发送订阅槽位数量。
    pub fn active_subscriber_count(&self, display_id: u16) -> usize {
        self.displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&display_id)
            .map_or(0, |entry| entry.active_slots.len())
    }

    /// 为指定屏幕注册一个活跃订阅发送槽位（初始滞留 `0ms`），返回带 `Drop` 自动注销语义的槽位句柄。
    pub fn register_subscriber(self: &Arc<Self>, display_id: u16) -> DisplaySlotBackpressureHandle {
        let slot_id = self.next_slot_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self
                .displays
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = map.entry(display_id).or_default();
            entry.active_slots.insert(slot_id, Duration::ZERO);
            Self::recompute_entry(entry, self.threshold);
        }
        DisplaySlotBackpressureHandle {
            hub: StdRwLock::new(Arc::clone(self)),
            display_id,
            slot_id: AtomicU64::new(slot_id),
            last_lag_us: AtomicU64::new(0),
        }
    }

    /// 更新指定屏幕下某活跃发送槽位的实时待发滞留时长，并立即重算该屏幕的多订阅者聚合背压状态。
    pub(crate) fn update_slot_lag(&self, display_id: u16, slot_id: u64, lag: Duration) {
        let mut map = self
            .displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = map.get_mut(&display_id) else {
            return;
        };
        if let Some(slot_lag) = entry.active_slots.get_mut(&slot_id) {
            *slot_lag = lag;
            Self::recompute_entry(entry, self.threshold);
        }
    }

    /// 在槽位退役、退订或会话关闭时注销该订阅槽位，并按剩余活跃订阅者立即重算背压令牌。
    pub(crate) fn unregister_slot(&self, display_id: u16, slot_id: u64) {
        let mut map = self
            .displays
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = map.get_mut(&display_id) else {
            return;
        };
        entry.active_slots.remove(&slot_id);
        Self::recompute_entry(entry, self.threshold);
    }

    /// 按“全部活跃订阅槽位均超阈值才置位”原则重算聚合令牌：取所有活跃槽位滞留最小值与阈值比较，空槽位清零。
    fn recompute_entry(entry: &DisplayBackpressureEntry, threshold: Duration) {
        if entry.active_slots.is_empty() {
            entry.token.clear();
            return;
        }
        let min_lag = entry
            .active_slots
            .values()
            .copied()
            .min()
            .unwrap_or(Duration::ZERO);
        entry.token.update_lag(min_lag, threshold);
    }
}

/// 单个活跃屏幕发送槽位的背压上报句柄（`Drop` 时自动从聚合中心注销并立即重算其余订阅者状态）。
pub struct DisplaySlotBackpressureHandle {
    hub: StdRwLock<Arc<VideoDisplayBackpressureHub>>,
    display_id: u16,
    slot_id: AtomicU64,
    last_lag_us: AtomicU64,
}

impl DisplaySlotBackpressureHandle {
    /// 上报本发送槽位当前的最新待发滞留时长，驱动所属 `display_id` 的多订阅者聚合令牌即时重算。
    pub fn report_lag(&self, lag: Duration) {
        let lag_us = u64::try_from(lag.as_micros()).unwrap_or(u64::MAX);
        self.last_lag_us.store(lag_us, Ordering::Release);
        let hub = self
            .hub
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let slot_id = self.slot_id.load(Ordering::Acquire);
        hub.update_slot_lag(self.display_id, slot_id, lag);
    }

    /// 将本槽位动态迁移绑定至新的共享 `VideoDisplayBackpressureHub`（保留当前滞留水位并在旧中心自动注销）。
    pub(crate) fn rebind_hub(&self, new_hub: Arc<VideoDisplayBackpressureHub>) {
        let mut guard = self
            .hub
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if Arc::ptr_eq(&*guard, &new_hub) {
            return;
        }
        let old_id = self.slot_id.load(Ordering::Acquire);
        guard.unregister_slot(self.display_id, old_id);
        let new_id = new_hub.next_slot_id.fetch_add(1, Ordering::Relaxed);
        let lag = Duration::from_micros(self.last_lag_us.load(Ordering::Acquire));
        {
            let mut map = new_hub
                .displays
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = map.entry(self.display_id).or_default();
            entry.active_slots.insert(new_id, lag);
            VideoDisplayBackpressureHub::recompute_entry(entry, new_hub.threshold);
        }
        self.slot_id.store(new_id, Ordering::Release);
        *guard = new_hub;
    }
}

impl Drop for DisplaySlotBackpressureHandle {
    /// 槽位退役或会话断开时自动注销，防止残留死槽位永久锁住聚合背压。
    fn drop(&mut self) {
        let hub = self
            .hub
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let slot_id = self.slot_id.load(Ordering::Acquire);
        hub.unregister_slot(self.display_id, slot_id);
    }
}
