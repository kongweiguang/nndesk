//! 会话窗口 P1 事件驱动帧/光标/快照泵与关窗回收协程（`windowing_sessions` 子模块）。
//!
//! @author kongweiguang

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{AnyWindowHandle, App, Entity};
use nndesk_core::{ControlMessage, RemotePowerAction, ShutdownDeadline};
use nndesk_proto::SessionId;
use nndesk_ui::RemoteSessionView;

use super::super::WindowRegistry;
use crate::{
    runtime::DesktopRuntime,
    viewer_session::{
        LiveViewerSession, SNAPSHOT_POLL_INTERVAL_MS, SnapshotSyncInput,
        should_sync_snapshot_for_event,
    },
    win_window_ops::SessionWindowTarget,
};

/// 启动单会话窗口的事件驱动帧/光标/快照泵所需上下文。
pub(super) struct SessionPumpArgs {
    pub(super) entity: Entity<RemoteSessionView>,
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) session_id: SessionId,
    pub(super) secondary_display_id: Option<u16>,
    pub(super) win_target: SessionWindowTarget,
    pub(super) closed_for_pump: Rc<Cell<bool>>,
    pub(super) reg_for_cleanup: Rc<RefCell<WindowRegistry>>,
    pub(super) rt_for_pump: Arc<DesktopRuntime>,
}

/// 为主/副屏远程会话窗口派生 P1 零冗余快照同步泵与优雅关窗回收协程。
pub(super) fn spawn_session_window_pump(args: SessionPumpArgs, cx: &mut App) {
    let SessionPumpArgs {
        entity,
        session,
        session_id,
        secondary_display_id,
        win_target,
        closed_for_pump,
        reg_for_cleanup,
        rt_for_pump,
    } = args;
    #[cfg(not(target_os = "windows"))]
    let _ = &win_target;
    let weak_view = entity.downgrade();
    let session_for_pump = Arc::clone(&session);
    let ui_wakeup = match secondary_display_id {
        Some(did) => session_for_pump.display_ui_wakeup(did),
        None => session_for_pump.ui_wakeup(),
    };
    cx.spawn(async move |app| {
        let mut last_snapshot_at = std::time::Instant::now()
            .checked_sub(Duration::from_millis(SNAPSHOT_POLL_INTERVAL_MS))
            .unwrap_or_else(std::time::Instant::now);
        let mut last_seen_cursor_seq = 0u64;
        let mut last_seen_ack_seq = session_for_pump.latest_system_control_ack_seq();
        // 本窗口上次同步的光标脏版本号：变化时立即重绘，静态桌面下无需等待视频帧。
        let cursor_display_id = secondary_display_id
            .or_else(|| session_for_pump.snapshot().active_display_id)
            .unwrap_or(0);
        let mut last_cursor_revision =
            session_for_pump.cursor_revision_for_display(cursor_display_id);
        // 仅在 `(generation, uac_warning)` 变化时同步至视图，避免被动恢复已复位 UI 后被陈旧 `true` 再次弹回横幅。
        let mut last_synced_uac_warning: Option<(nndesk_proto::SessionGeneration, bool)> = None;
        // P1：记录上次已应用的 chrome 修订号与会话代次，稳态视频帧到达时跳过快照克隆与整树 `cx.notify()`。
        let mut last_synced_chrome_revision = 0u64;
        let mut last_synced_generation: Option<nndesk_proto::SessionGeneration> = None;
        let mut last_primary_surface_display_id: Option<u16> = None;
        let mut native_surface = crate::windowing::surface::WindowNativeSurfaceState::default();
        loop {
            let notified = ui_wakeup.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let surface_display_id = secondary_display_id
                .or_else(|| session_for_pump.orchestrator.snapshot().active_display_id)
                .unwrap_or(0);
            // P1-G：主窗口切换显示器时清空旧显示器残留帧与保留表面，但保留表面槽注册，
            // 确保仍在运行的同一 `ViewerMediaRunner` 可继续向主窗口投递新显示器画面。
            if secondary_display_id.is_none() {
                if let Some(prev) = last_primary_surface_display_id
                    && prev != surface_display_id
                {
                    crate::windowing::surface::clear_surface_slot(session_id, None);
                    session_for_pump.clear_retained_surface(None);
                    let _ = native_surface.hide_native();
                }
                last_primary_surface_display_id = Some(surface_display_id);
            }
            let mut native_presented_seq: Option<u64> = None;
            let mut native_surface_transition: Option<(bool, (u32, u32), u64)> = None;
            let mut defer_hide_native_after_cpu_upload = false;
            #[cfg(target_os = "macos")]
            let mut pending_mac_surface: Option<
                nndesk_media::frame_pool::MacPixelBufferSurface,
            > = None;
            let latest_frame = match crate::windowing::surface::take_latest_surface(
                session_id,
                secondary_display_id,
            ) {
                Some(surface) => {
                    let was_native_active = native_surface.is_native_active();
                    match native_surface.dispatch_surface(
                        surface,
                        #[cfg(target_os = "windows")]
                        win_target.win32_hwnd,
                        #[cfg(target_os = "windows")]
                        None,
                    ) {
                        crate::windowing::surface::SurfaceDispatchOutcome::FallbackCpu(frame) => {
                            if was_native_active {
                                defer_hide_native_after_cpu_upload = true;
                                native_surface_transition = Some((false, (0, 0), frame.frame_seq));
                            }
                            if secondary_display_id.is_none() && frame.width > 0 && frame.height > 0
                            {
                                session_for_pump
                                    .actual_width
                                    .store(frame.width, std::sync::atomic::Ordering::Relaxed);
                                session_for_pump
                                    .actual_height
                                    .store(frame.height, std::sync::atomic::Ordering::Relaxed);
                            }
                            Some(frame)
                        }
                        crate::windowing::surface::SurfaceDispatchOutcome::PresentedNative {
                            frame_seq,
                            resolution,
                            state_changed,
                            #[cfg(target_os = "windows")]
                            surface,
                        } => {
                            native_presented_seq = Some(frame_seq);
                            #[cfg(target_os = "windows")]
                            session_for_pump
                                .record_presented_win_surface(secondary_display_id, surface);
                            if secondary_display_id.is_none()
                                && resolution.0 > 0
                                && resolution.1 > 0
                            {
                                session_for_pump
                                    .actual_width
                                    .store(resolution.0, std::sync::atomic::Ordering::Relaxed);
                                session_for_pump
                                    .actual_height
                                    .store(resolution.1, std::sync::atomic::Ordering::Relaxed);
                            }
                            if state_changed {
                                native_surface_transition = Some((true, resolution, frame_seq));
                            }
                            None
                        }
                        #[cfg(target_os = "macos")]
                        crate::windowing::surface::SurfaceDispatchOutcome::PresentedMac(mac) => {
                            native_presented_seq = Some(mac.frame_seq);
                            session_for_pump
                                .record_presented_mac_surface(secondary_display_id, mac.clone());
                            if secondary_display_id.is_none() && mac.width > 0 && mac.height > 0 {
                                session_for_pump
                                    .actual_width
                                    .store(mac.width, std::sync::atomic::Ordering::Relaxed);
                                session_for_pump
                                    .actual_height
                                    .store(mac.height, std::sync::atomic::Ordering::Relaxed);
                            }
                            pending_mac_surface = Some(mac);
                            None
                        }
                        crate::windowing::surface::SurfaceDispatchOutcome::SkippedNative {
                            state_changed,
                        } => {
                            if native_surface.record_skipped_native() {
                                crate::windowing::surface::disable_surface_slot(
                                    session_id,
                                    secondary_display_id,
                                );
                            }
                            if state_changed {
                                native_surface_transition = Some((false, (0, 0), 0));
                            }
                            None
                        }
                    }
                }
                None => match secondary_display_id {
                    Some(did) => session_for_pump.take_latest_decoded_frame_for_display(did),
                    None => session_for_pump.take_latest_decoded_frame_for_render(),
                },
            };
            if !defer_hide_native_after_cpu_upload
                && let Some((active, resolution, seq)) = native_surface_transition
            {
                let _ = weak_view.update(app, |view, cx| {
                    view.set_native_surface_active(active, resolution, seq, cx);
                });
            }
            #[cfg(target_os = "macos")]
            if let Some(mac) = pending_mac_surface {
                let _ = weak_view.update(app, |view, cx| {
                    view.push_mac_pixel_buffer(
                        mac.pixel_buffer,
                        mac.width,
                        mac.height,
                        mac.frame_seq,
                        cx,
                    );
                });
            }
            if let Some(seq) = native_presented_seq
                && session_for_pump.record_frame_presented_for_display(surface_display_id, seq)
            {
                let _ = weak_view.update(app, |_, cx| cx.notify());
            }
            let pending_cursor = match session_for_pump.cursor_shape_since(last_seen_cursor_seq) {
                Some((seq, shape)) => {
                    last_seen_cursor_seq = seq;
                    Some(shape)
                }
                None => None,
            };
            let latest_ack_seq = session_for_pump.latest_system_control_ack_seq();
            let has_pending_acks = latest_ack_seq > last_seen_ack_seq;
            let force_refresh = session_for_pump.take_force_ui_refresh();
            // 光标脏版本号变化（位置/可见性/形状/呈现迁移/能力更新）必须立即触发重绘，
            // 即使当前没有新视频帧到达（静态桌面场景）。
            let active_cursor_display = secondary_display_id
                .or_else(|| session_for_pump.snapshot().active_display_id)
                .unwrap_or(0);
            let current_cursor_revision =
                session_for_pump.cursor_revision_for_display(active_cursor_display);
            let cursor_dirty = current_cursor_revision != last_cursor_revision;
            if cursor_dirty {
                last_cursor_revision = current_cursor_revision;
            }
            // P1：稳态视频帧不再每帧克隆 `ViewerSessionSnapshot` 或触发整棵 GPUI 树重排；
            // 仅在强制刷新、`chrome_revision` 变更、代次变更或轮询周期到达时先同步快照。
            let current_chrome_revision = session_for_pump.chrome_revision();
            let current_generation = session_for_pump.orchestrator.snapshot().generation;
            let should_sync_snapshot = should_sync_snapshot_for_event(SnapshotSyncInput {
                force_refresh,
                chrome_revision: current_chrome_revision,
                last_synced_chrome_revision,
                current_generation,
                last_synced_generation,
                elapsed_since_last_snapshot_ms: last_snapshot_at.elapsed().as_millis() as u64,
            });
            if latest_frame.is_none()
                && pending_cursor.is_none()
                && !has_pending_acks
                && !should_sync_snapshot
                && !cursor_dirty
            {
                let wait_for = Duration::from_millis(SNAPSHOT_POLL_INTERVAL_MS)
                    .saturating_sub(last_snapshot_at.elapsed())
                    .clamp(Duration::from_millis(16), Duration::from_millis(120));
                tokio::select! {
                    biased;
                    _ = notified => {}
                    _ = app.background_executor().timer(wait_for) => {}
                }
                continue;
            }
            // 仅用会话级单调序号驱动窗口唤醒与泵送节奏；真正的回执载荷统一由
            // 该窗口专属 `DesktopSessionBridge` 游标在 `drain_and_apply_system_control_acks` 内消费，
            // 避免窗口泵与渲染轮询各自直读同一队列导致同一条 ACK 被重复提交。
            let drain_pending_acks = if has_pending_acks {
                last_seen_ack_seq = latest_ack_seq;
                true
            } else {
                false
            };
            let next_snapshot = if should_sync_snapshot {
                last_snapshot_at = std::time::Instant::now();
                last_synced_chrome_revision = current_chrome_revision;
                last_synced_generation = Some(current_generation);
                let mut s = session_for_pump.snapshot();
                if let Some(did) = secondary_display_id {
                    s.active_display_id = Some(did);
                }
                Some(s)
            } else {
                None
            };
            let uac_warning = session_for_pump.uac_warning();
            let session_for_img = Arc::clone(&session_for_pump);
            let hide_native_after_update = Cell::new(false);
            let alive = weak_view
                .update(app, |view, cx| {
                    // 必须先应用快照再推入新解码帧：进入新流 `Streaming` 时快照会清空旧代残帧，
                    // 若先推帧再清空会把刚到位的首帧擦掉并触发假等待。
                    if let Some(snap) = next_snapshot {
                        let uac_sync_key = (snap.generation, uac_warning);
                        view.apply_snapshot(snap, cx);
                        if last_synced_uac_warning != Some(uac_sync_key) {
                            view.set_uac_secure_desktop_warning(uac_warning, cx);
                            last_synced_uac_warning = Some(uac_sync_key);
                        }
                    }
                    if let Some(frame) = latest_frame {
                        let presented_seq = frame.frame_seq;
                        if let Some(rendered_img) = view.push_decoded_frame_owned(frame, cx) {
                            // P1-G：仅在 `RenderImage` 上传回调完成后才切离原生硬件视频层，避免 `LOSSLESS_STILL` 黑屏闪断。
                            if defer_hide_native_after_cpu_upload {
                                hide_native_after_update.set(true);
                                view.set_native_surface_active(false, (0, 0), presented_seq, cx);
                            }
                            match secondary_display_id {
                                Some(did) => {
                                    session_for_img.record_rendered_image_with_seq(
                                        Some(did),
                                        presented_seq,
                                        rendered_img,
                                    );
                                    // 帧真正上屏后通知协调器提交到期的光标呈现迁移。
                                    if session_for_img
                                        .record_frame_presented_for_display(did, presented_seq)
                                    {
                                        cx.notify();
                                    }
                                }
                                None => {
                                    session_for_img.record_rendered_image_with_seq(
                                        None,
                                        presented_seq,
                                        rendered_img,
                                    );
                                    let active_id =
                                        session_for_img.snapshot().active_display_id.unwrap_or(0);
                                    if session_for_img.record_frame_presented_for_display(
                                        active_id,
                                        presented_seq,
                                    ) {
                                        cx.notify();
                                    }
                                }
                            }
                        }
                    }
                    if let Some(cursor_shape) = pending_cursor {
                        view.push_cursor_shape(&cursor_shape, cx);
                    }
                    if cursor_dirty {
                        // 光标状态变化：同步最新快照并立即重绘，静态桌面下零延迟响应。
                        view.sync_cursor_snapshot_from_bridge(cx);
                        view.sync_local_cursor_visibility();
                        cx.notify();
                    }
                    if drain_pending_acks {
                        view.drain_and_apply_system_control_acks(cx);
                    }
                    if force_refresh {
                        cx.notify();
                    }
                })
                .is_ok();
            if hide_native_after_update.get() {
                let _ = native_surface.hide_native();
            }
            if !alive {
                closed_for_pump.set(true);
                let _ = native_surface.hide_native();
                if let Some(did) = secondary_display_id {
                    crate::windowing::surface::remove_surface_slot(session_id, Some(did));
                    reg_for_cleanup
                        .borrow_mut()
                        .secondary_sessions
                        .remove(&(session_id, did));
                    let session_cleanup = Arc::clone(&session_for_pump);
                    let rt_handle = session_cleanup.runtime.clone();
                    rt_handle.spawn(async move {
                        let _ = session_cleanup.unsubscribe_detached_display(did).await;
                    });
                } else {
                    crate::windowing::surface::remove_all_surface_slots_for_session(session_id);
                    let orphan_secondaries: Vec<AnyWindowHandle> = {
                        let mut guard = reg_for_cleanup.borrow_mut();
                        guard.sessions.remove(&session_id);
                        // 主窗销毁时同步撤销全部在途副屏开窗令牌，防止异步副屏窗落地后变成孤儿窗。
                        guard.cancel_secondary_opens_for_session(session_id);
                        let keys: Vec<(SessionId, u16)> = guard
                            .secondary_sessions
                            .keys()
                            .filter(|(sid, _)| *sid == session_id)
                            .copied()
                            .collect();
                        keys.into_iter()
                            .filter_map(|k| guard.secondary_sessions.remove(&k).map(|(h, _)| h))
                            .collect()
                    };
                    app.update(|cx| {
                        for h in orphan_secondaries {
                            let _ = h.update(cx, |_, window, _| window.remove_window());
                        }
                    });
                    let session_cleanup = Arc::clone(&session_for_pump);
                    let rt_cleanup = Arc::clone(&rt_for_pump);
                    rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                    let rt_handle = session_cleanup.runtime.clone();
                    rt_handle.spawn(async move {
                        if session_cleanup.take_lock_on_disconnect()
                            && let Some(transport) = session_cleanup.active_transport()
                        {
                            let _ = tokio::time::timeout(Duration::from_millis(250), async {
                                let _ = transport
                                    .send_control(&ControlMessage::PowerAction(
                                        RemotePowerAction::LockScreen,
                                    ))
                                    .await;
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            })
                            .await;
                        }
                        let _ = session_cleanup
                            .disconnect_and_stop(
                                "session window closed",
                                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
                            )
                            .await;
                        rt_cleanup.remove_viewer_session(session_cleanup.session_id());
                        rt_cleanup
                            .reclaim_idle_file_transport(session_cleanup.effective_device_id());
                    });
                }
                break;
            }
        }
    })
    .detach();
}
