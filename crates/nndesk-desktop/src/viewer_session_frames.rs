//! 主控端实时会话帧槽、单连接多屏独立分窗（`per_display_slots`）、光标形状与系统控制回执管理子模块：
//! - 主窗口与每个拆出的副屏窗口各自绑定独立的深度=1 `AtomicLatestFrameSlot<DecodedFrame>` 与 `Notify` 唤醒源，
//!   在同一条 `LiveViewerSession` 内按 `VideoFrameHeader.display_id` 零干扰分流渲染，绝不新建第二条连接。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    CursorPresentationUpdate, CursorShapeUpdate, CursorStreamScope, ViewerCursorCoordinator,
    ports::media::{DecodedFrame, PixelFormat},
};
use nndesk_media::AtomicLatestFrameSlot;
pub use nndesk_ui::bridge::ViewerCursorSnapshot;
use tokio::sync::Notify;

#[path = "viewer_session_frames/acks.rs"]
mod acks;

use super::LiveViewerSession;

impl LiveViewerSession {
    /// 在新连接代次时重置光标协调器：清空所有流状态、待迁移队列与形状缓存，
    /// 防止旧代次的呈现迁移在重连后污染新连接的单光标渲染裁决。
    ///
    /// 已呈现帧序号随 `ViewerCursorCoordinator::reset_for_connection` 一并清空（Wave 3A），
    /// 旧代次的帧号（如 50,000）绝不能提前满足新代次迁移的 `effective_from_frame_seq = 1` 门限。
    pub(crate) fn reset_cursor_coordinator_for_connection(
        &self,
        generation: nndesk_domain::SessionGeneration,
    ) {
        self.cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset_for_connection(generation.0);
        // 同步清空旧有的会话级光标形状缓存，避免旧代次位图经遗留路径泄漏到新连接。
        *self
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        // 清空各显示器光标脏版本号，新代次从零重新计数。
        self.per_display_cursor_revisions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        // P1-05/P1-04：连接代次重置同时清空已调和迁移记账、请求基线与已观察绑定，
        // 新连接从零开始接受新迁移。
        *self
            .cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = super::CursorModeReconciliationState::default();
    }

    /// 返回指定显示器的最新光标状态快照，供窗口泵轮询后推送给 UI 层。
    pub fn cursor_snapshot_for_display(&self, display_id: u16) -> ViewerCursorSnapshot {
        let coordinator = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        ViewerCursorSnapshot {
            capture_mode: coordinator.effective_capture_mode(display_id),
            confirmed_presentation: coordinator.confirmed_presentation(display_id),
            remote_visible: coordinator.remote_visibility(display_id),
            remote_position_norm: coordinator.remote_position_norm(display_id),
            active_shape: coordinator.current_shape(display_id),
            fallback_reason: coordinator.fallback_reason(display_id),
            generation: coordinator.connection_generation(),
        }
    }

    /// 返回光标协调器的只读引用守卫，供控制接收泵喂入现代/旧版光标消息。
    pub(crate) fn cursor_coordinator(&self) -> std::sync::MutexGuard<'_, ViewerCursorCoordinator> {
        self.cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// 移除指定显示器的全部光标迁移、位置、可见性与形状缓存（退订/切屏时调用）。
    pub fn clear_cursor_display(&self, display_id: u16) {
        self.cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_display(display_id);
    }

    /// 仅执行协调器提交并取回精确 `CommittedCursorPresentation`（不调用调和回调）。
    ///
    /// 生产提交与调和在协调器锁外解耦，异步回调可能延迟；本方法还原
    /// “提交已发生、调和回调尚未到达”的交错窗口，并由 `apply_cursor_presentation_update`
    /// 与回归测试共用。
    pub fn commit_cursor_presentation_update(
        &self,
        update: CursorPresentationUpdate,
    ) -> Option<nndesk_application::CommittedCursorPresentation> {
        let display_id = match &update.stream {
            CursorStreamScope::Display { display_id, .. } => *display_id,
            CursorStreamScope::AppWindow { stream_slot, .. } => *stream_slot,
        };
        // P1-01：使用 .._committed API，仅当本次调用真实提交迁移时返回 Some(committed)。
        let (accepted, committed) = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .on_presentation_changed_committed(update, None);
        if !accepted {
            return None;
        }
        self.bump_cursor_revision(display_id);
        self.notify_display_window(display_id);
        committed
    }

    /// 应用一条来自控制面的光标呈现迁移更新：协调器锁内提交并取回精确
    /// `CommittedCursorPresentation`，锁外递增脏版本、通知窗口并调用
    /// `reconcile_committed_cursor_presentation`。
    ///
    /// 控制泵与回归测试共用同一入口，确保提交/调和语义完全一致。
    /// 返回本次是否触发了会话级 `cursor_mode` 调和。
    pub fn apply_cursor_presentation_update(&self, update: CursorPresentationUpdate) -> bool {
        let Some(committed) = self.commit_cursor_presentation_update(update) else {
            return false;
        };
        if self.reconcile_committed_cursor_presentation(&committed) {
            // 模式被宿主回滚：唤醒所有窗口重新评估指针锁与原生光标显隐。
            self.notify_all_session_windows();
            return true;
        }
        false
    }

    /// 记录指定显示器最近一次已呈现的视频帧序号，并返回协调器是否因帧门限提交而产生状态变化。
    ///
    /// 设计约束：必须在 UI 真正绘制该帧后调用，确保排队的光标呈现迁移恰好在线缆帧边界提交。
    /// 帧序号直接推进 `ViewerCursorCoordinator` 内部水位（Wave 3A），与控制泵共享同一把锁，
    /// 彻底消除独立 mutex 导致的 lost-wakeup 竞态。
    ///
    /// P1-01：使用 Wave 5A 的 `on_frame_presented_committed`，当挂起的迁移在本次帧呈现
    /// 真正提升提交时返回精确的 `CommittedCursorPresentation`，与控制消息到达路径共用
    /// 同一个 `reconcile_committed_cursor_presentation` 调和入口——确保「等待未来帧」的
    /// 宿主回滚在帧真正到达时耐久调和 `profile.cursor_mode`，释放指针锁。
    pub fn record_frame_presented_for_display(
        &self,
        display_id: u16,
        presented_frame_seq: u64,
    ) -> bool {
        let committed = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .on_frame_presented_committed(display_id, presented_frame_seq);
        let Some(committed) = committed else {
            return false;
        };
        // 帧门限提交了呈现迁移：递增脏版本号驱动窗口立即重绘。
        self.bump_cursor_revision(display_id);
        self.notify_display_window(display_id);
        // P1-01：与控制消息到达路径共用同一个调和入口，确保帧到达路径也能耐久调和。
        if self.reconcile_committed_cursor_presentation(&committed) {
            self.notify_all_session_windows();
        }
        true
    }

    /// 递增指定显示器的光标脏版本号并返回新值。
    ///
    /// 每次接受 `CursorPresentationChanged` / `CursorState` / 旧版 `CursorShape` /
    /// 帧门限提交 / `PeerCapabilitiesExt` 更新时调用，驱动窗口泵零延迟重绘。
    pub fn bump_cursor_revision(&self, display_id: u16) -> u64 {
        let mut guard = self
            .per_display_cursor_revisions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let next = guard.get(&display_id).copied().unwrap_or(0).wrapping_add(1);
        guard.insert(display_id, next);
        next
    }

    /// 读取指定显示器当前的光标脏版本号（从未变化时返回 0）。
    pub fn cursor_revision_for_display(&self, display_id: u16) -> u64 {
        self.per_display_cursor_revisions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .copied()
            .unwrap_or(0)
    }

    /// 唤醒指定显示器关联的会话窗口（主窗或独立副屏窗），供光标状态变化时零延迟重绘。
    pub fn notify_display_window(&self, display_id: u16) {
        let active_display_id = self.orchestrator.snapshot().active_display_id;
        if active_display_id == Some(display_id) {
            self.ui_wakeup.notify_one();
        }
        if let Some(wakeup) = self
            .per_display_wakeups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .cloned()
        {
            wakeup.notify_one();
        }
    }

    /// 绑定主观察显示器的最新解码帧槽，并将新帧落槽回调接入 `ui_wakeup`。
    pub(crate) fn bind_latest_slot(&self, slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>) {
        let wakeup = Arc::clone(&self.ui_wakeup);
        slot.set_wakeup_callback(Some(Arc::new(move || {
            wakeup.notify_one();
        })));
        *self.latest_slot.lock().unwrap_or_else(|p| p.into_inner()) = slot;
        self.ui_wakeup.notify_one();
    }

    /// 为单连接拆出的副屏 `display_id` 准备或读取专属 `(帧槽, UI 唤醒句柄)`。
    pub fn ensure_display_slot(
        &self,
        display_id: u16,
    ) -> (Arc<AtomicLatestFrameSlot<DecodedFrame>>, Arc<Notify>) {
        let wakeup = {
            let mut wakeups = self
                .per_display_wakeups
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            Arc::clone(
                wakeups
                    .entry(display_id)
                    .or_insert_with(|| Arc::new(Notify::new())),
            )
        };
        let slot = {
            let mut slots = self
                .per_display_slots
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            Arc::clone(slots.entry(display_id).or_insert_with(|| {
                let s = Arc::new(AtomicLatestFrameSlot::new());
                let w = Arc::clone(&wakeup);
                s.set_wakeup_callback(Some(Arc::new(move || {
                    w.notify_one();
                })));
                s
            }))
        };
        (slot, wakeup)
    }

    /// 当独立副屏解码运行器启动或重建后，将其输出帧槽绑定到 `per_display_slots[display_id]` 并挂载专属唤醒器。
    pub(crate) fn bind_display_slot(
        &self,
        display_id: u16,
        slot: Arc<AtomicLatestFrameSlot<DecodedFrame>>,
    ) {
        let wakeup = {
            let mut wakeups = self
                .per_display_wakeups
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            Arc::clone(
                wakeups
                    .entry(display_id)
                    .or_insert_with(|| Arc::new(Notify::new())),
            )
        };
        let wakeup_cb = Arc::clone(&wakeup);
        slot.set_wakeup_callback(Some(Arc::new(move || {
            wakeup_cb.notify_one();
        })));
        self.per_display_slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, slot);
        wakeup.notify_one();
    }

    /// 返回主会话窗事件驱动 UI 渲染唤醒句柄。
    pub fn ui_wakeup(&self) -> Arc<Notify> {
        Arc::clone(&self.ui_wakeup)
    }

    /// 返回指定副屏窗口专属的事件驱动 UI 渲染唤醒句柄。
    pub fn display_ui_wakeup(&self, display_id: u16) -> Arc<Notify> {
        self.ensure_display_slot(display_id).1
    }

    /// 返回当前已拆分为独立副屏窗口的远端 `display_id` 升序列表。
    pub fn detached_display_ids(&self) -> Vec<u16> {
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .copied()
            .collect()
    }

    /// 判断指定 `display_id` 当前是否已被拆分为独立副屏窗口。
    pub fn is_display_detached(&self, display_id: u16) -> bool {
        self.detached_displays
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&display_id)
    }

    /// 零拷贝拉取主窗口最新一帧已解码 BGRA 画面供 GPUI 渲染接管。
    pub fn take_latest_decoded_frame_for_render(&self) -> Option<DecodedFrame> {
        let slot = self
            .latest_slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let frame = slot.take_latest()?;
        if frame.width > 0 && frame.height > 0 {
            self.actual_width.store(frame.width, Ordering::Relaxed);
            self.actual_height.store(frame.height, Ordering::Relaxed);
        }
        Some(frame)
    }

    /// 零拷贝拉取指定拆出副屏窗口的最新已解码 BGRA 画面。
    pub fn take_latest_decoded_frame_for_display(&self, display_id: u16) -> Option<DecodedFrame> {
        let slot = self
            .per_display_slots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .cloned()?;
        slot.take_latest()
    }

    /// 记录主画布最近一次渲染的 `Arc<RenderImage>` 句柄（按需截屏零拷贝读取）。
    pub fn record_rendered_image(&self, image: Arc<gpui::RenderImage>) {
        *self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(image);
    }

    /// 记录指定副屏画布最近一次渲染的 `Arc<RenderImage>` 句柄。
    pub fn record_rendered_image_for_display(
        &self,
        display_id: u16,
        image: Arc<gpui::RenderImage>,
    ) {
        self.per_display_rendered_images
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, image);
    }

    /// 非阻塞拉取主窗口最新一帧已解码画面并缓存末帧副本（供无窗口测试使用）。
    pub fn take_latest_decoded_frame(&self) -> Option<DecodedFrame> {
        let frame = self.take_latest_decoded_frame_for_render()?;
        *self
            .last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(frame.clone());
        Some(frame)
    }

    /// 返回主窗口或指定副屏最近一帧画面快照（用于控制中心“截屏”导出真实 PNG）。
    pub fn last_frame_snapshot_for(
        &self,
        secondary_display_id: Option<u16>,
    ) -> Option<DecodedFrame> {
        if let Some(display_id) = secondary_display_id {
            let image_opt = self
                .per_display_rendered_images
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&display_id)
                .cloned();
            if let Some(frame) = image_opt.and_then(|img| decode_render_image_to_frame(&img)) {
                return Some(frame);
            }
        }
        self.last_frame_snapshot()
    }

    /// 返回主窗口最近一帧画面快照。
    pub fn last_frame_snapshot(&self) -> Option<DecodedFrame> {
        let rendered_image = self
            .last_rendered_image
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(frame) = rendered_image.and_then(|img| decode_render_image_to_frame(&img)) {
            return Some(frame);
        }
        self.last_rendered_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 读取远端最近下发的光标形状增量快照。
    pub fn latest_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 记录远端下发的光标形状增量、递增单调版本号并唤醒主窗口及所有独立副屏窗口。
    pub fn record_cursor_shape(&self, shape: CursorShapeUpdate) {
        *self
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(shape.clone());
        *self
            .pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(shape);
        self.cursor_shape_seq.fetch_add(1, Ordering::AcqRel);
        self.notify_all_session_windows();
    }

    /// 消费一次尚未推入主窗口渲染层的最新光标形状更新（单窗口兼容入口）。
    pub fn take_pending_cursor_shape(&self) -> Option<CursorShapeUpdate> {
        self.pending_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// 无损按单调版本号拉取最新光标形状更新（供主窗与全部独立副屏窗各自独立消费，互不窃取）。
    pub fn cursor_shape_since(&self, last_seen_seq: u64) -> Option<(u64, CursorShapeUpdate)> {
        let cur = self.cursor_shape_seq.load(Ordering::Acquire);
        if cur <= last_seen_seq {
            return None;
        }
        let shape = self
            .latest_cursor_shape
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        Some((cur, shape))
    }

    /// 读取当前会话的 UI 外壳单调修订号（P1 零冗余快照同步门控依据）。
    pub fn chrome_revision(&self) -> u64 {
        self.chrome_revision.load(Ordering::Acquire)
    }

    /// 原子消费一次显式 UI 快照强制刷新请求（如端口映射徽章变更、流协商更新或显示器拓扑刷新）。
    pub fn take_force_ui_refresh(&self) -> bool {
        self.force_ui_refresh.swap(false, Ordering::AcqRel)
    }

    /// 标记需要立即同步会话快照并唤醒主窗口与所有已拆出副屏窗口的 UI 渲染协程（0ms 响应）。
    pub fn notify_all_session_windows(&self) {
        self.chrome_revision.fetch_add(1, Ordering::AcqRel);
        self.force_ui_refresh.store(true, Ordering::Release);
        self.ui_wakeup.notify_one();
        let wakeups: Vec<Arc<Notify>> = self
            .per_display_wakeups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect();
        for w in wakeups {
            w.notify_one();
        }
    }

}

/// 从 GPUI `RenderImage` 按需导出 `DecodedFrame` 像素快照。
fn decode_render_image_to_frame(image: &gpui::RenderImage) -> Option<DecodedFrame> {
    let bytes = image.as_bytes(0)?;
    let sz = image.size(0);
    let width = u32::try_from(sz.width.0).unwrap_or(0);
    let height = u32::try_from(sz.height.0).unwrap_or(0);
    if width == 0 || height == 0 {
        return None;
    }
    Some(DecodedFrame {
        frame_seq: 0,
        capture_timestamp_us: 0,
        decode_time_us: 0,
        width,
        height,
        stride: width.saturating_mul(4),
        pixel_format: PixelFormat::Bgra8,
        data: bytes.to_vec(),
    })
}
