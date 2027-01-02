//! `LiveViewerSession` 系统控制回执、显示模式、应用目录与静音状态子模块。
//!
//! @author kongweiguang

use std::sync::atomic::Ordering;

use nndesk_session_core::{DisplayModeDescriptor, InstalledAppDescriptor};
use nndesk_ui::{AckOutcome, SystemControlAck, TrackedSystemControlAck};
use tokio::sync::oneshot;

use super::super::{LiveViewerSession, MAX_PENDING_CONTROL_ACKS};

impl LiveViewerSession {
    /// 安全动作由会话级状态机统一单次消费，不再进入多窗口共享的无序号回执队列。
    const fn is_security_control_action(action: nndesk_session_core::SystemControlKind) -> bool {
        matches!(
            action,
            nndesk_session_core::SystemControlKind::PrivacyScreen
                | nndesk_session_core::SystemControlKind::LockRemoteInput
        )
    }

    /// 发布一条已由会话唯一消费的安全回执结果：空文案表示重复或过期回执，不污染反馈队列。
    fn publish_security_feedback(&self, outcome: AckOutcome) {
        if outcome.message.is_empty() {
            return;
        }
        let mut guard = self
            .security_feedback
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let seq = self.security_feedback_seq.load(Ordering::Relaxed) + 1;
        if guard.len() >= MAX_PENDING_CONTROL_ACKS {
            guard.pop_front();
        }
        guard.push_back((seq, outcome));
        self.security_feedback_seq.store(seq, Ordering::Release);
    }

    /// 处理被控端旧版无序号回执：安全动作在会话级单次消费，其余动作继续进入有界窗口队列。
    pub fn push_system_control_ack(&self, ack: SystemControlAck) {
        if !ack.accepted
            && matches!(
                ack.action,
                nndesk_session_core::SystemControlKind::VirtualDisplay
                    | nndesk_session_core::SystemControlKind::AttachVirtualDisplay
                    | nndesk_session_core::SystemControlKind::DetachVirtualDisplay
            )
        {
            let detail = ack
                .detail
                .as_deref()
                .unwrap_or("虚拟显示器操作被拒绝或失败");
            self.record_virtual_display_error(detail);
        }
        if Self::is_security_control_action(ack.action) {
            let outcome = self
                .control_ack_tracker
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .apply_ack(&ack);
            self.publish_security_feedback(outcome);
            self.notify_all_session_windows();
            return;
        }
        self.push_system_control_ack_entry(ack);
    }

    /// 处理带序号回执：由会话共享状态机按序号单次提交权威状态与恢复责任，再发布不可变反馈。
    pub fn push_tracked_system_control_ack(&self, ack: TrackedSystemControlAck) {
        if !ack.accepted
            && matches!(
                ack.action,
                nndesk_session_core::SystemControlKind::VirtualDisplay
                    | nndesk_session_core::SystemControlKind::AttachVirtualDisplay
                    | nndesk_session_core::SystemControlKind::DetachVirtualDisplay
            )
        {
            let detail = ack
                .detail
                .as_deref()
                .unwrap_or("虚拟显示器操作被拒绝或失败");
            self.record_virtual_display_error(detail);
        }
        let outcome = self
            .control_ack_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_tracked_ack(&ack);
        self.publish_security_feedback(outcome);
        self.notify_all_session_windows();
    }

    /// 本地发送失败立即按原 `request_seq` 走权威失败回执，撤销在途挂起而不等待 8 秒超时。
    pub fn push_local_tracked_send_failure(
        &self,
        action: nndesk_session_core::SystemControlKind,
        request_seq: u64,
        detail: &str,
    ) {
        let outcome = self
            .control_ack_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply_local_tracked_send_failure(action, request_seq, detail);
        self.publish_security_feedback(outcome);
        self.notify_all_session_windows();
    }

    /// 新会话代次/重连时在会话级统一重置安全状态机与回执队列，避免各窗口各自重置造成竞态。
    pub fn reset_security_control_session(&self) {
        self.control_ack_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset_for_new_session();
        self.security_feedback
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self
            .last_virtual_display_error
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.notify_all_session_windows();
    }

    /// 无损读取 `after_seq` 之后会话唯一消费的安全回执反馈，供任意窗口展示同一不可变结果。
    pub fn security_feedback_since(&self, after_seq: u64) -> (u64, Vec<AckOutcome>) {
        let guard = self
            .security_feedback
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut newest = after_seq;
        let mut out = Vec::new();
        for (seq, outcome) in guard.iter() {
            if *seq > after_seq {
                newest = newest.max(*seq);
                out.push(outcome.clone());
            }
        }
        (newest, out)
    }

    /// 返回会话级安全反馈最新序号，供桥接窗口初始化本地游标。
    pub fn latest_security_feedback_seq(&self) -> u64 {
        self.security_feedback_seq.load(Ordering::Acquire)
    }

    /// 序列化非安全旧版回执入队，保持序号分配与队列发布原子性。
    fn push_system_control_ack_entry(&self, ack: SystemControlAck) {
        let mut guard = self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let seq = self.ack_next_seq.load(Ordering::Relaxed) + 1;
        if guard.len() >= MAX_PENDING_CONTROL_ACKS {
            guard.pop_front();
        }
        guard.push_back((seq, ack));
        self.ack_next_seq.store(seq, Ordering::Release);
        drop(guard);
        self.notify_all_session_windows();
    }

    /// 返回当前已入队的最新 `SystemControlAck` 单调序号（供多窗独立游标初始化与快速判脏）。
    pub fn latest_system_control_ack_seq(&self) -> u64 {
        self.ack_next_seq.load(Ordering::Acquire)
    }

    /// 无损拉取所有序号大于 `after_seq` 的 `SystemControlAck` 回执（主窗与各副屏窗互不抢占）。
    pub fn system_control_acks_since(&self, after_seq: u64) -> (u64, Vec<SystemControlAck>) {
        let guard = self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut newest = after_seq;
        let mut out = Vec::new();
        for (seq, ack) in guard.iter() {
            if *seq > after_seq {
                newest = newest.max(*seq);
                out.push(ack.clone());
            }
        }
        (newest, out)
    }

    /// 兼容旧接口：带序号回执已由会话级状态机单次消费并从窗口队列剥离，窗口侧不再二次消费。
    pub fn tracked_system_control_acks_since(
        &self,
        after_seq: u64,
    ) -> (u64, Vec<TrackedSystemControlAck>) {
        (after_seq, Vec::new())
    }

    /// 原子排空自上次轮询以来收到的全部 `SystemControlAck` 回执（单窗口兼容与测试入口）。
    pub fn drain_system_control_acks(&self) -> Vec<SystemControlAck> {
        self.system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .map(|(_, ack)| ack)
            .collect()
    }

    /// 兼容旧接口：带序号回执不落入多窗共享队列，返回空集防止调用方绕过单次消费语义。
    pub fn drain_tracked_system_control_acks(&self) -> Vec<TrackedSystemControlAck> {
        Vec::new()
    }

    /// 检查当前是否存在尚未被 UI 消费的 `SystemControlAck` 回执。
    pub fn has_pending_system_control_acks(&self) -> bool {
        !self
            .system_control_acks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
            || !self
                .security_feedback
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
    }

    /// 写入被控端返回的指定显示器可选分辨率档位缓存。
    pub fn update_display_modes(&self, display_id: u16, modes: Vec<DisplayModeDescriptor>) {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(display_id, modes);
    }

    /// 读取已缓存的指定远端显示器可选分辨率与刷新率列表。
    pub fn available_display_modes(&self, display_id: u16) -> Vec<DisplayModeDescriptor> {
        self.display_modes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .cloned()
            .unwrap_or_default()
    }

    /// 旧端响应也更新统一缓存，兼容既有一次性等待接口。
    pub fn update_installed_apps(&self, apps: Vec<InstalledAppDescriptor>) {
        self.catalog.publish(apps);
        self.notify_app_waiters();
    }

    /// 保留英文名、运行态和窗口标题，旧调用者只看到投影。
    pub fn update_apps_catalog_v2(&self, apps: Vec<nndesk_session_core::AppCatalogEntryV2>) {
        self.catalog.publish(apps);
        self.notify_app_waiters();
    }

    /// 直接读取完整目录，避免从旧视图反推运行状态。
    pub fn cached_apps_catalog_v2(
        &self,
    ) -> Vec<nndesk_session_core::ports::system::RemoteAppCatalogEntry> {
        self.catalog.cached()
    }

    /// 两种响应都能唤醒旧接口，已取消的订阅不影响其他消费者。
    fn notify_app_waiters(&self) {
        let waiters: Vec<_> = self
            .installed_apps_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
            .collect();
        for tx in waiters {
            let _ = tx.send(self.cached_installed_apps());
        }
    }

    /// 在旧接口边界降维，避免同时维护两份可能失配的缓存。
    pub fn cached_installed_apps(&self) -> Vec<InstalledAppDescriptor> {
        self.catalog.cached().into_iter().map(Into::into).collect()
    }

    /// 注册一次等待下一条 `ControlMessage::InstalledAppsList` 到达的单次通知接收端。
    pub fn register_installed_apps_waiter(&self) -> oneshot::Receiver<Vec<InstalledAppDescriptor>> {
        let (tx, rx) = oneshot::channel();
        self.installed_apps_waiters
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(tx);
        rx
    }

    /// 登记一次远端静音/取消静音在途请求并乐观更新本地展示态。
    pub(crate) fn begin_host_mute_request(&self, muted: bool) {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tracker.pending.push_back(muted);
        self.host_muted.store(muted, Ordering::Relaxed);
    }

    /// 应用远端 `MuteHostAudio` 权威回执，失败时精确回滚至上次确认态。
    pub fn apply_host_mute_ack(&self, accepted: bool) -> bool {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let requested = tracker.pending.pop_front();
        if accepted {
            tracker.confirmed =
                requested.unwrap_or_else(|| self.host_muted.load(Ordering::Relaxed));
        }
        let effective = tracker.pending.back().copied().unwrap_or(tracker.confirmed);
        self.host_muted.store(effective, Ordering::Relaxed);
        effective
    }

    /// 重置远端静音状态与在途请求队列。
    pub(crate) fn reset_host_mute_state(&self) {
        let mut tracker = self
            .host_mute_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tracker.confirmed = false;
        tracker.pending.clear();
        self.host_muted.store(false, Ordering::Relaxed);
    }

    /// 读取当前会话对外展示的对端设备名称（线程安全只读快照）。
    pub fn device_name(&self) -> String {
        self.device_name
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 更新当前会话对外展示的设备名称；当名称实际发生变化时返回 `true`。
    pub fn update_device_name(&self, next: String) -> bool {
        let cleaned: String = next.trim().chars().take(64).collect();
        if cleaned.is_empty() {
            return false;
        }
        let mut guard = self.device_name.write().unwrap_or_else(|p| p.into_inner());
        if *guard == cleaned {
            return false;
        }
        *guard = cleaned;
        true
    }

    /// 注册收到远端真实计算机名（`HostInfo.host_name`）时的自愈钩子。
    pub fn set_on_remote_host_name(&self, hook: super::super::RemoteHostNameHook) {
        *self
            .on_remote_host_name
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(hook);
    }

    /// 处理远端下发的 `HostInfo.host_name`：若当前会话标题仍为占位名或短码则即时自愈，并触发外部设备簿自愈钩子。
    pub(crate) fn notify_remote_host_name(
        &self,
        remote_os: Option<nndesk_proto::DeviceOs>,
        raw_host_name: &str,
    ) {
        let trimmed = raw_host_name.trim();
        if nndesk_session_core::is_placeholder_device_name(trimmed) {
            return;
        }
        let clean_name: String = trimmed.chars().take(64).collect();
        let target_endpoint = self.orchestrator.snapshot().target_endpoint;
        let cur = self.device_name();
        if (nndesk_session_core::is_placeholder_device_name(&cur)
            || cur == target_endpoint.short_label())
            && self.update_device_name(clean_name.clone())
        {
            self.notify_all_session_windows();
        }
        let hook = self
            .on_remote_host_name
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(cb) = hook {
            cb(target_endpoint, remote_os, clean_name);
        }
    }

    /// 判定当前平台是否应默认启用零拷贝 `latest_surface_slot` 直通呈现路径。
    ///
    /// 设计原因与约束：
    /// - macOS 上锁定版 `gpui = "=0.3.0"` 原生支持 `window.paint_surface(bounds, CFRetained<CVPixelBuffer>)`
    ///   （Metal `CVMetalTextureCache` 零拷贝上屏），可直接启用；
    /// - Windows 上 `gpui_renderer_d3d11-0.3.0/src/directx_renderer.rs:1192` 已占用宿主窗口的
    ///   `CreateTargetForHwnd(hwnd, false)` 且 `draw_surfaces` 为空操作，`RemoteSessionView::canvas_bounds`
    ///   尚未对外暴露；在子 HWND 或 `canvas_bounds` 接通前安全保持 `false`（自动走池化 BGRA `RenderImage`），
    ///   杜绝无视口或目标冲突导致的黑屏丢帧。
    pub(crate) const fn should_enable_zero_copy_surface_slot() -> bool {
        cfg!(target_os = "macos")
    }

    /// 全局按 `(SessionId, Option<display_id>)` 隔离的零拷贝解码表面帧槽注册表。
    fn surface_slot_registry() -> &'static std::sync::Mutex<SurfaceSlotMap> {
        static REGISTRY: std::sync::OnceLock<std::sync::Mutex<SurfaceSlotMap>> =
            std::sync::OnceLock::new();
        REGISTRY.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
    }

    /// 为指定 `(session_id, secondary_display_id)` 登记零拷贝 `DecodedSurface` 最新帧槽。
    pub(crate) fn bind_surface_slot(
        session_id: nndesk_proto::SessionId,
        secondary_display_id: Option<u16>,
        slot: std::sync::Arc<
            nndesk_media::AtomicLatestFrameSlot<nndesk_media::frame_pool::DecodedSurface>,
        >,
    ) {
        Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((session_id, secondary_display_id), slot);
    }

    /// 非阻塞拉取指定 `(session_id, secondary_display_id)` 最新一帧零拷贝解码表面。
    pub(crate) fn take_latest_surface(
        session_id: nndesk_proto::SessionId,
        secondary_display_id: Option<u16>,
    ) -> Option<nndesk_media::frame_pool::DecodedSurface> {
        let slot = Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(session_id, secondary_display_id))
            .cloned()?;
        slot.take_latest()
    }

    /// 在窗口关闭或流退订时注销对应零拷贝解码表面帧槽。
    pub(crate) fn remove_surface_slot(
        session_id: nndesk_proto::SessionId,
        secondary_display_id: Option<u16>,
    ) {
        Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(session_id, secondary_display_id));
    }

    /// 窗口关闭主会话时清理该会话下的全部零拷贝解码表面帧槽。
    pub(crate) fn remove_all_surface_slots_for_session(session_id: nndesk_proto::SessionId) {
        Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(sid, _), _| *sid != session_id);
    }

    /// 绑定主会话窗口的零拷贝 `DecodedSurface` 最新帧槽并接入 `ui_wakeup` 唤醒源。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn bind_latest_surface_slot(
        &self,
        slot: std::sync::Arc<
            nndesk_media::AtomicLatestFrameSlot<nndesk_media::frame_pool::DecodedSurface>,
        >,
    ) {
        let wakeup = std::sync::Arc::clone(&self.ui_wakeup);
        slot.set_wakeup_callback(Some(std::sync::Arc::new(move || {
            wakeup.notify_one();
        })));
        Self::bind_surface_slot(self.session_id(), None, slot);
        self.ui_wakeup.notify_one();
    }

    /// 绑定独立副屏窗口的零拷贝 `DecodedSurface` 最新帧槽并接入专属唤醒源。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn bind_display_surface_slot(
        &self,
        display_id: u16,
        slot: std::sync::Arc<
            nndesk_media::AtomicLatestFrameSlot<nndesk_media::frame_pool::DecodedSurface>,
        >,
    ) {
        let wakeup = self.ensure_display_slot(display_id).1;
        let wakeup_cb = std::sync::Arc::clone(&wakeup);
        slot.set_wakeup_callback(Some(std::sync::Arc::new(move || {
            wakeup_cb.notify_one();
        })));
        Self::bind_surface_slot(self.session_id(), Some(display_id), slot);
        wakeup.notify_one();
    }
}

type SurfaceSlotMap = std::collections::HashMap<
    (nndesk_proto::SessionId, Option<u16>),
    std::sync::Arc<nndesk_media::AtomicLatestFrameSlot<nndesk_media::frame_pool::DecodedSurface>>,
>;
