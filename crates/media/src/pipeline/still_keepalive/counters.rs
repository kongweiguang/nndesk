//! 被控端媒体管线原子统计计数器与运行期显示恢复事件发布状态机。
//!
//! @author kongweiguang

use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering},
};

use tracing::{info, warn};

/// 被控端媒体管线实时统计快照（供 CPU 与 VRAM 两条管线共享）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostMediaStats {
    pub encoded_frames: u64,
    pub keyframes: u64,
    pub keepalive_frames: u64,
    pub unchanged_polls: u64,
    pub access_lost_events: u64,
    pub dropped_encoded_packets: u64,
    pub last_encode_time_us: u32,
}

/// 跨线程共享的被控端媒体计数器与运行期显示恢复事件槽。
pub(crate) struct SharedHostCounters {
    pub(crate) encoded_frames: AtomicU64,
    pub(crate) keyframes: AtomicU64,
    pub(crate) keepalive_frames: AtomicU64,
    pub(crate) unchanged_polls: AtomicU64,
    pub(crate) access_lost_events: AtomicU64,
    pub(crate) dropped_encoded_packets: AtomicU64,
    pub(crate) last_encode_time_us: AtomicU32,
    pub(crate) next_frame_seq: AtomicU64,
    pub(crate) in_keepalive: AtomicBool,
    pub(crate) consecutive_access_lost_polls: AtomicU64,
    pub(crate) captured_dims_packed: AtomicU64,
    pub(crate) runner_instance_id: AtomicU64,
    pub(crate) recovery_generation: AtomicU64,
    pub(crate) runtime_display_recovery:
        Mutex<Option<crate::pipeline::RuntimeDisplayRecoveryEvent>>,
}

impl SharedHostCounters {
    /// 创建初始化完成的原子计数器集合，并记录起始帧序号供热重建续接。
    pub(crate) fn new(initial_frame_seq: u64) -> Self {
        Self {
            encoded_frames: AtomicU64::new(0),
            keyframes: AtomicU64::new(0),
            keepalive_frames: AtomicU64::new(0),
            unchanged_polls: AtomicU64::new(0),
            access_lost_events: AtomicU64::new(0),
            dropped_encoded_packets: AtomicU64::new(0),
            last_encode_time_us: AtomicU32::new(0),
            next_frame_seq: AtomicU64::new(initial_frame_seq.max(1)),
            in_keepalive: AtomicBool::new(false),
            consecutive_access_lost_polls: AtomicU64::new(0),
            captured_dims_packed: AtomicU64::new(0),
            runner_instance_id: AtomicU64::new(0),
            recovery_generation: AtomicU64::new(0),
            runtime_display_recovery: Mutex::new(None),
        }
    }

    /// 绑定所属 `HostMediaRunner` 实例 ID。
    pub fn set_runner_instance_id(&self, instance_id: u64) {
        self.runner_instance_id
            .store(instance_id, Ordering::Release);
    }

    /// 读取已绑定的实例 ID。
    pub fn runner_instance_id(&self) -> u64 {
        self.runner_instance_id.load(Ordering::Acquire)
    }

    fn record_runtime_display_recovery_locked(
        &self,
        guard: &mut Option<crate::pipeline::RuntimeDisplayRecoveryEvent>,
        previous_display_id: u16,
        recovered_display_id: u16,
        device_name: &str,
    ) -> u64 {
        let trimmed = device_name.trim();
        if trimmed.is_empty() || previous_display_id == recovered_display_id {
            return 0;
        }
        let runner_instance_id = self.runner_instance_id.load(Ordering::Acquire);
        let (origin_previous_id, prior_display_ids) = match guard.as_ref() {
            Some(existing)
                if existing.runner_instance_id == runner_instance_id
                    && existing.recovered_display_id == previous_display_id
                    && existing.device_name.eq_ignore_ascii_case(trimmed) =>
            {
                let mut prior = existing.prior_display_ids.clone();
                if !prior.contains(&previous_display_id) {
                    prior.push(previous_display_id);
                }
                (existing.previous_display_id, prior)
            }
            _ => (previous_display_id, vec![previous_display_id]),
        };
        let recovery_generation = self.recovery_generation.fetch_add(1, Ordering::AcqRel) + 1;
        *guard = Some(crate::pipeline::RuntimeDisplayRecoveryEvent {
            previous_display_id: origin_previous_id,
            prior_display_ids,
            recovered_display_id,
            device_name: trimmed.to_owned(),
            runner_instance_id,
            recovery_generation,
        });
        recovery_generation
    }

    /// 记录一次按设备名透明恢复后的合法重编号事件。
    pub fn record_runtime_display_recovery(
        &self,
        previous_display_id: u16,
        recovered_display_id: u16,
        device_name: impl Into<String>,
    ) -> u64 {
        let name = device_name.into();
        let mut guard = self
            .runtime_display_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.record_runtime_display_recovery_locked(
            &mut guard,
            previous_display_id,
            recovered_display_id,
            &name,
        )
    }

    /// 单锁原子发布恢复事件、`recovery_generation` 与新 `active_display_id`。
    pub fn publish_runtime_display_recovery(
        &self,
        active_display_id: &AtomicU16,
        previous_display_id: u16,
        recovered_display_id: u16,
        device_name: impl Into<String>,
    ) -> u64 {
        let name = device_name.into();
        let mut guard = self
            .runtime_display_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let recovery_generation = self.record_runtime_display_recovery_locked(
            &mut guard,
            previous_display_id,
            recovered_display_id,
            &name,
        );
        active_display_id.store(recovered_display_id, Ordering::Release);
        recovery_generation
    }

    /// 单锁清除待消费恢复事件并发布新的权威 `active_display_id`。
    pub fn clear_runtime_display_recovery_and_store_active_display(
        &self,
        active_display_id: &AtomicU16,
        new_display_id: u16,
    ) -> bool {
        let mut guard = self
            .runtime_display_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cleared = guard.take().is_some();
        if cleared {
            self.recovery_generation.fetch_add(1, Ordering::AcqRel);
        }
        active_display_id.store(new_display_id, Ordering::Release);
        cleared
    }

    /// 单锁一致读取 `(恢复事件, recovery_generation, active_display_id)` 三元组。
    pub fn snapshot_runtime_display_recovery(
        &self,
        active_display_id: &AtomicU16,
    ) -> (
        Option<crate::pipeline::RuntimeDisplayRecoveryEvent>,
        u64,
        u16,
    ) {
        let guard = self
            .runtime_display_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        (
            guard.clone(),
            self.recovery_generation.load(Ordering::Acquire),
            active_display_id.load(Ordering::Acquire),
        )
    }

    /// 读取当前运行期显示恢复代次。
    pub fn runtime_recovery_generation(&self) -> u64 {
        self.recovery_generation.load(Ordering::Acquire)
    }

    /// 仅当代次一致时清空待消费恢复事件。
    pub fn clear_runtime_display_recovery_if_generation(&self, expected_generation: u64) -> bool {
        let mut guard = self
            .runtime_display_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if guard
            .as_ref()
            .is_some_and(|event| event.recovery_generation == expected_generation)
        {
            *guard = None;
            return true;
        }
        false
    }

    /// 无副作用查看待消费恢复事件。
    pub fn peek_runtime_display_recovery(
        &self,
    ) -> Option<crate::pipeline::RuntimeDisplayRecoveryEvent> {
        self.runtime_display_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 原子取出并清空待消费恢复事件。
    pub fn take_runtime_display_recovery(
        &self,
    ) -> Option<crate::pipeline::RuntimeDisplayRecoveryEvent> {
        self.runtime_display_recovery
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 记录一次采集访问丢失并按节流输出告警。
    pub(crate) fn record_capture_access_lost(&self) -> u64 {
        self.access_lost_events.fetch_add(1, Ordering::Relaxed);
        let streak = self
            .consecutive_access_lost_polls
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if streak == 1 || streak.is_multiple_of(25) {
            warn!(
                consecutive_access_lost_polls = streak,
                "被控端屏幕采集处于 AccessLost 延迟恢复等待，将持续重试直至桌面恢复"
            );
        }
        streak
    }

    /// 记录一次正常采集轮询，若此前处于延迟恢复态则清零并记录恢复日志。
    pub(crate) fn record_capture_healthy(&self) {
        let previous = self.consecutive_access_lost_polls.swap(0, Ordering::AcqRel);
        if previous > 0 {
            info!(
                previous_lost_polls = previous,
                "被控端屏幕采集已从 AccessLost 延迟恢复等待中恢复"
            );
        }
    }

    /// 原子写入最近一帧真实采集的 `(display_id, width, height)`。
    pub(crate) fn set_captured_dimensions(&self, display_id: u16, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let packed = (u64::from(display_id) << 48)
            | (u64::from(width & 0x00FF_FFFF) << 24)
            | u64::from(height & 0x00FF_FFFF);
        self.captured_dims_packed.store(packed, Ordering::Release);
    }

    /// 清除最近采集尺寸记录。
    pub(crate) fn clear_captured_dimensions(&self) {
        self.captured_dims_packed.store(0, Ordering::Release);
    }

    /// 无锁读取最近一帧真实采集的 `(display_id, width, height)`。
    pub(crate) fn captured_dimensions(&self) -> Option<(u16, u32, u32)> {
        let packed = self.captured_dims_packed.load(Ordering::Acquire);
        if packed == 0 {
            return None;
        }
        let display_id = (packed >> 48) as u16;
        let width = ((packed >> 24) & 0x00FF_FFFF) as u32;
        let height = (packed & 0x00FF_FFFF) as u32;
        (width > 0 && height > 0).then_some((display_id, width, height))
    }

    /// 导出只读统计快照。
    pub(crate) fn snapshot(&self) -> HostMediaStats {
        HostMediaStats {
            encoded_frames: self.encoded_frames.load(Ordering::Relaxed),
            keyframes: self.keyframes.load(Ordering::Relaxed),
            keepalive_frames: self.keepalive_frames.load(Ordering::Relaxed),
            unchanged_polls: self.unchanged_polls.load(Ordering::Relaxed),
            access_lost_events: self.access_lost_events.load(Ordering::Relaxed),
            dropped_encoded_packets: self.dropped_encoded_packets.load(Ordering::Relaxed),
            last_encode_time_us: self.last_encode_time_us.load(Ordering::Relaxed),
        }
    }
}
