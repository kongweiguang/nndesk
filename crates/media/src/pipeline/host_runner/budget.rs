//! 跨媒体线程与发送 bridge 共享的预算代次门控（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

/// 按 gate 标识分片的短锁，避免公开构造字面量增加字段，同时界定暂停与提交的原子临界区。
static BUDGET_TRANSITION_LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];

/// 跨媒体线程与发送 bridge 共享的预算代次门控；序号水位用于隔离快速暂停/恢复前的旧帧。
#[derive(Clone)]
pub struct HostBudgetGate {
    pub paused: Arc<AtomicBool>,
    pub generation: Arc<AtomicU64>,
    pub min_active_seq: Arc<AtomicU64>,
}

impl HostBudgetGate {
    /// 读取当前是否暂停，供编码提交前做最后一道失败关闭检查。
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// 读取当前预算代次，供编码前后比较是否跨越暂停/恢复边界。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// 按 paused Arc 的稳定标识选择短锁；同一 runner 的控制面与编码面必然落到同一分片。
    fn transition_lock(&self) -> &'static Mutex<()> {
        let identity = Arc::as_ptr(&self.paused) as usize;
        &BUDGET_TRANSITION_LOCKS[(identity >> 4) % BUDGET_TRANSITION_LOCKS.len()]
    }

    /// 在短锁内验证代次并执行非阻塞提交，暂停转换无法穿插进序号预留和 try_send 之间。
    /// Payload 克隆与编码准备必须由调用方放在闭包外；此方法公开以便集成回归直接验证返回值。
    pub fn commit_if_generation<R>(
        &self,
        expected_generation: u64,
        dispatch: impl FnOnce() -> R,
    ) -> Option<R> {
        let _transition = self
            .transition_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if self.is_paused() || self.generation() != expected_generation {
            return None;
        }
        Some(dispatch())
    }

    /// 在转换短锁内更新暂停、代次和序号水位；序号读取及恢复 IDR 回调也处于同一临界区。
    pub fn set_paused(
        &self,
        paused: bool,
        next_frame_seq: impl FnOnce() -> u64,
        on_resume: impl FnOnce(),
    ) {
        let _transition = self
            .transition_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let was_paused = self.is_paused();
        if was_paused == paused {
            return;
        }
        self.min_active_seq
            .store(next_frame_seq(), Ordering::Release);
        if paused {
            self.generation.fetch_add(1, Ordering::AcqRel);
        }
        self.paused.store(paused, Ordering::Release);
        if was_paused && !paused {
            on_resume();
        }
    }

    /// 双读代次与序号水位，避免 bridge 在暂停/恢复写入之间取得撕裂快照而漏放恢复 IDR。
    pub fn snapshot(&self) -> (bool, u64, u64) {
        loop {
            let generation_before = self.generation.load(Ordering::Acquire);
            let min_before = self.min_active_seq.load(Ordering::Acquire);
            let paused = self.paused.load(Ordering::Acquire);
            let min_after = self.min_active_seq.load(Ordering::Acquire);
            let generation_after = self.generation.load(Ordering::Acquire);
            if generation_before == generation_after && min_before == min_after {
                return (paused, generation_after, min_after);
            }
        }
    }
}

/// 单个发送 bridge 的预算代次游标；恢复后必须等序号达标的 IDR 才允许重新分流。
pub struct HostBudgetGateCursor {
    last_seen_gen: u64,
    awaiting_resume_idr: bool,
}

impl HostBudgetGateCursor {
    /// 新 bridge 从首帧 IDR 开始放行，避免启动队列中的旧 P 帧先进入 WebRTC/Iroh。
    pub fn new(gate: &HostBudgetGate) -> Self {
        Self {
            last_seen_gen: gate.generation.load(Ordering::Acquire),
            awaiting_resume_idr: true,
        }
    }

    /// 暂停帧、旧代次序号和恢复前非 IDR 全部消费丢弃；只有新代次 IDR 能打开分流。
    pub fn should_forward(
        &mut self,
        gate: &HostBudgetGate,
        frame_seq: u64,
        is_keyframe: bool,
    ) -> bool {
        let (paused, generation, min_active_seq) = gate.snapshot();
        if paused {
            return false;
        }
        if generation != self.last_seen_gen {
            self.last_seen_gen = generation;
            self.awaiting_resume_idr = true;
        }
        if frame_seq < min_active_seq {
            return false;
        }
        if self.awaiting_resume_idr {
            if !is_keyframe {
                return false;
            }
            self.awaiting_resume_idr = false;
        }
        true
    }
}
