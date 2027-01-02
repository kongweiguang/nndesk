//! 光标最新状态邮箱：位置更新可合并，形状与可见性脏标记在消费者确认前不得丢失。
//!
//! @author kongweiguang

mod mode;

use std::sync::{Arc, Mutex, MutexGuard};

use crossbeam_channel::Sender;
use nndesk_application::ports::media::{CursorInfo, CursorObservation, normalize_cursor_coord};
use nndesk_domain::CursorCaptureMode;
use nndesk_protocol::CursorBitmap;
use tokio::sync::Notify;

pub(crate) use self::mode::{CursorModeControl, apply_cursor_capture_mode};
use crate::input::CursorStateTracker;
pub use crate::pipeline::cursor_boundary_feed::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary,
};

/// 邮箱内互斥保护的最新状态；位图只在尚未交付时附着到增量，避免位置更新重复传输像素。
#[derive(Debug, Default)]
struct CursorMailboxState {
    latest: Option<CursorObservation>,
    cached_shape: Option<(u64, Arc<CursorBitmap>)>,
    delivered_shape_id: Option<u64>,
    delivered_visibility: Option<bool>,
    pending_shape_change: bool,
    pending_visibility_change: bool,
    publish_seq: u64,
    delivered_seq: u64,
}

/// 跨采集线程与异步宿主泵共享的锁安全光标最新状态邮箱。
///
/// 位置更新只保留最新槽；形状和可见性分别保留脏标记，旧版有界通道即使满也不会影响此邮箱。
#[derive(Debug)]
pub struct CursorMailbox {
    state: Mutex<CursorMailboxState>,
    notify: Arc<Notify>,
}

impl Default for CursorMailbox {
    /// 创建带异步唤醒器的空邮箱。
    fn default() -> Self {
        Self::new()
    }
}

impl CursorMailbox {
    /// 创建空邮箱；`Notify` 使用单个许可保存唤醒，避免消费者尚未 await 时丢失通知。
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CursorMailboxState::default()),
            notify: Arc::new(Notify::new()),
        }
    }

    /// 恢复互斥锁中毒状态，媒体热路径不因调用方 panic 而永久拒绝服务。
    fn lock_state(&self) -> MutexGuard<'_, CursorMailboxState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 发布最新观察并返回单调发布序号；形状与可见性脏标记在 `take_pending` 前持续保留。
    pub fn publish(&self, observation: CursorObservation) -> u64 {
        let seq = {
            let mut state = self.lock_state();
            state.publish_seq = state.publish_seq.saturating_add(1);
            let seq = state.publish_seq;
            let previous = state.latest.take();
            let previous_shape_id = previous.as_ref().map_or(0, |obs| obs.shape_id);
            let mut merged = observation;
            let has_explicit_shape = merged.shape.is_some();
            let has_shape_identity = has_explicit_shape || merged.shape_id != 0;

            if has_explicit_shape {
                let shape_id = merged.shape_id;
                if let Some(shape) = &merged.shape {
                    state.cached_shape = Some((shape_id, Arc::clone(shape)));
                }
            } else if merged.shape_id == 0 {
                // 旧 `CursorInfo` 的纯位置更新没有 shape_id，0 在此处仅表示“沿用当前身份”。
                merged.shape_id = previous_shape_id;
            }

            if has_shape_identity && state.delivered_shape_id != Some(merged.shape_id) {
                state.pending_shape_change = true;
            }
            if state.delivered_visibility != Some(merged.visible) {
                state.pending_visibility_change = true;
            }

            // 不在最新槽提前附着缓存位图；只有待交付形状或 handshake snapshot 才展开像素。
            if !has_explicit_shape {
                merged.shape = None;
            }
            state.latest = Some(merged);
            seq
        };
        self.notify.notify_one();
        seq
    }

    /// 将旧版 `CursorInfo` 归一化后发布，供三条宿主管线统一入口使用。
    pub fn publish_cursor_info(
        &self,
        info: CursorInfo,
        frame_width: u32,
        frame_height: u32,
        capture_mode: CursorCaptureMode,
    ) -> u64 {
        self.publish(cursor_observation_from_info(
            info,
            frame_width,
            frame_height,
            Some(capture_mode),
        ))
    }

    /// 取出并确认最新脏状态；未交付的最新形状会附带完整位图，位置帧则不重复附带已交付形状。
    pub fn take_pending(&self) -> Option<CursorObservation> {
        let mut state = self.lock_state();
        // 位图尚未就绪只影响形状附着，不得让同一 publish_seq 被重复消耗。
        if state.publish_seq <= state.delivered_seq {
            return None;
        }
        let mut observation = state.latest.clone()?;
        let shape_undelivered = state.delivered_shape_id != Some(observation.shape_id)
            && (observation.shape.is_some() || observation.shape_id != 0);
        if state.pending_shape_change || shape_undelivered {
            if observation.shape.is_none()
                && let Some((shape_id, shape)) = &state.cached_shape
                && *shape_id == observation.shape_id
            {
                observation.shape = Some(Arc::clone(shape));
            }
            if observation.shape.is_some() {
                // 没有位图时只交付身份变化，脏标记继续保留，避免把未交付形状误记为已确认。
                state.delivered_shape_id = Some(observation.shape_id);
                state.pending_shape_change = false;
            }
        } else {
            observation.shape = None;
        }
        state.delivered_visibility = Some(observation.visible);
        state.pending_visibility_change = false;
        state.delivered_seq = state.publish_seq;
        if let Some(latest) = &mut state.latest {
            latest.shape = None;
        }
        Some(observation)
    }

    /// 返回包含缓存位图的完整当前状态，供首次握手、重连或运行器替换使用，不改变确认游标。
    pub fn snapshot(&self) -> Option<CursorObservation> {
        let state = self.lock_state();
        let mut observation = state.latest.clone()?;
        if let Some((shape_id, shape)) = &state.cached_shape
            && *shape_id == observation.shape_id
        {
            observation.shape = Some(Arc::clone(shape));
        }
        Some(observation)
    }

    /// 清空旧显示器或旧后端状态；序号保持单调并推进一次，唤醒等待者重新建立快照。
    pub fn reset(&self) {
        {
            let mut state = self.lock_state();
            state.latest = None;
            state.cached_shape = None;
            state.delivered_shape_id = None;
            state.delivered_visibility = None;
            state.pending_shape_change = false;
            state.pending_visibility_change = false;
            state.publish_seq = state.publish_seq.saturating_add(1);
            state.delivered_seq = state.publish_seq;
        }
        self.notify.notify_one();
    }

    /// 返回最新发布序号，供异步消费者作为等待游标。
    pub fn publish_seq(&self) -> u64 {
        self.lock_state().publish_seq
    }

    /// 返回最近一次成功消耗的发布序号；未就绪位图不阻塞后续新发布。
    pub fn delivered_seq(&self) -> u64 {
        self.lock_state().delivered_seq
    }

    /// 兼容旧调用方的确认序号别名，语义与 `delivered_seq` 完全一致。
    pub fn acked_seq(&self) -> u64 {
        self.delivered_seq()
    }

    /// 查询是否存在尚未交付的形状变化。
    pub fn has_pending_shape_change(&self) -> bool {
        self.lock_state().pending_shape_change
    }

    /// 查询是否存在尚未交付的可见性变化。
    pub fn has_pending_visibility_change(&self) -> bool {
        self.lock_state().pending_visibility_change
    }

    /// 克隆异步唤醒器，供需要自定义 select 的宿主泵使用。
    pub fn notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    /// 等待发布序号离开 `observed_seq`；每次唤醒后重新读锁内序号，合并唤醒不会造成状态丢失。
    pub async fn wait_for_update(&self, observed_seq: u64) {
        loop {
            let notified = self.notify.notified();
            if self.publish_seq() != observed_seq {
                return;
            }
            notified.await;
        }
    }
}

/// 将旧版像素坐标与可选形状转换为协议层归一化观察；空尺寸隐藏更新保留 shape_id 但不构造位图。
pub fn cursor_observation_from_info(
    info: CursorInfo,
    frame_width: u32,
    frame_height: u32,
    capture_mode: Option<CursorCaptureMode>,
) -> CursorObservation {
    let (shape_id, shape) = match info.shape_update {
        Some(update) if update.width > 0 && update.height > 0 => {
            let shape_id = update.shape_id;
            let shape = Arc::new(CursorBitmap {
                width: update.width,
                height: update.height,
                hotspot_x: update.hotspot_x,
                hotspot_y: update.hotspot_y,
                rgba_pixels: update.rgba_pixels,
            });
            (shape_id, Some(shape))
        }
        Some(update) => (update.shape_id, None),
        None => (0, None),
    };
    CursorObservation {
        x_norm: normalize_cursor_coord(info.x, frame_width),
        y_norm: normalize_cursor_coord(info.y, frame_height),
        visible: info.visible,
        shape_id,
        shape,
        capture_mode,
    }
}

/// 先写入无损最新状态邮箱、再尝试旧版有界通道，确保背压只影响兼容通道而不丢失形状或可见性脏标记。
pub(crate) fn dispatch_cursor_observation(
    mailbox: &CursorMailbox,
    tracker: &mut CursorStateTracker,
    legacy_tx: &Sender<CursorInfo>,
    info: CursorInfo,
    frame_width: u32,
    frame_height: u32,
    capture_mode: CursorCaptureMode,
) {
    mailbox.publish_cursor_info(info.clone(), frame_width, frame_height, capture_mode);
    if let Some(delta) = tracker.filter_delta(info) {
        let _ = legacy_tx.try_send(delta);
    }
}
