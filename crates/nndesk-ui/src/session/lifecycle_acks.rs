//! 远程会话系统控制回执消费与应用（自 `session/lifecycle.rs` 拆离）。
//!
//! @author kongweiguang

use std::time::Instant;

use gpui_kit::Context;
use nndesk_session_core::SystemControlKind;

use crate::{
    bridge::SystemControlAck,
    session::{
        RemoteSessionView, ResolutionPreset,
        capabilities::SYSTEM_CONTROL_ACK_TIMEOUT,
        display_resolution_model::{
            commit_resolution_transition, rollback_resolution_transition,
            rollback_resolution_transition_if_expired,
        },
        topbar_tabs::reconcile_session_slots,
        uipi_elevation_model::UipiBannerState,
    },
};

/// 从当前协商原因列表中筛出此前未展示且本次重复出现的有效原因，保持首次出现顺序。
impl RemoteSessionView {
    pub fn apply_system_control_ack(&mut self, ack: SystemControlAck, cx: &mut Context<Self>) {
        let before = self.control_ack_snapshot();
        let exclusive_ack = matches!(ack.action, SystemControlKind::VirtualDisplay)
            && before.pending_virtual_display.is_some()
            && before.pending_attach.is_none();
        let outcome = if matches!(
            ack.action,
            SystemControlKind::InputElevationRequired
                | SystemControlKind::EnableHostService
                | SystemControlKind::HostServiceTakeover
        ) {
            let mut banner = UipiBannerState {
                warning_active: self.uac_secure_desktop_warning,
                dismissed: self.uac_warning_dismissed,
            };
            if banner.apply_ack(&ack) {
                self.uac_secure_desktop_warning = banner.warning_active;
                self.uac_warning_dismissed = banner.dismissed;
                cx.notify();
            }
            self.uipi_elevation.consume_ack(&ack)
        } else {
            self.with_control_ack(|state| state.apply_ack(&ack))
        };
        if exclusive_ack || matches!(ack.action, SystemControlKind::DisplayMode) {
            if ack.accepted {
                let active_id = self.snapshot.active_display_id.unwrap_or(0);
                commit_resolution_transition(
                    &mut self.display_resolution_modes,
                    &mut self.pending_resolution_transition,
                    active_id,
                );
            } else {
                let _ = rollback_resolution_transition(
                    &mut self.display_resolution_modes,
                    &mut self.adaptive_window_resolution,
                    &mut self.last_adaptive_target,
                    &mut self.pending_resolution_transition,
                );
            }
        }
        if outcome.virtual_display_accepted {
            // 与后台 ACK 生产者共用同一 tracker 互斥锁，仅原子更新虚拟屏槽位相关字段，
            // 绝不再用旧快照整份写回而覆盖并发的安全模式/输入锁权威状态。
            let attached = {
                let mut state = self.control_ack.lock().unwrap_or_else(|p| p.into_inner());
                reconcile_session_slots(
                    &self.snapshot.displays,
                    &mut self.virtual_display_slots,
                    &mut state,
                )
            };
            if attached {
                self.show_banner_note(
                    crate::i18n::t("session.lifecycle.virtual_display_created"),
                    cx,
                );
                return;
            }
            if let Some(preset) = self.pending_virtual_display_preset.take() {
                self.resolution_preset = preset;
            }
        } else if matches!(
            ack.action,
            SystemControlKind::VirtualDisplay
                | SystemControlKind::AttachVirtualDisplay
                | SystemControlKind::DetachVirtualDisplay
        ) {
            self.pending_virtual_display_preset = None;
        }
        if outcome.displays_restored {
            self.resolution_preset = ResolutionPreset::Auto;
            self.pending_virtual_display_preset = None;
            self.virtual_display_slots.clear();
            self.adaptive_window_resolution = false;
            self.last_adaptive_target = None;
            self.pending_resolution_transition = None;
            self.display_resolution_modes.clear();
            self.refresh_baseline_on_next_snapshot = true;
        }
        if !outcome.message.trim().is_empty() {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        } else {
            cx.notify();
        }
    }

    /// 批量拉取并应用桥接队列中待处理的 `SystemControlAck` 回执，巡检 8 秒分辨率回滚与 30 秒提权超时。
    pub fn drain_and_apply_system_control_acks(&mut self, cx: &mut Context<Self>) {
        let tracked_protocol = self.bridge.supports_tracked_system_control();
        self.with_control_ack(|state| state.set_tracked_protocol(tracked_protocol));
        let polled_acks = self.bridge.poll_system_control_acks();
        for ack in polled_acks {
            self.apply_system_control_ack(ack, cx);
        }
        // 安全回执已由会话级状态机唯一提交；窗口仅读取不可变反馈结果，不再二次 apply。
        for outcome in self.bridge.poll_security_control_feedback() {
            if !outcome.message.trim().is_empty() {
                self.show_banner_with_tone(outcome.tone, outcome.message, cx);
            }
        }
        self.expire_stale_pending_acks(cx);
        let now = Instant::now();
        if rollback_resolution_transition_if_expired(
            &mut self.display_resolution_modes,
            &mut self.adaptive_window_resolution,
            &mut self.last_adaptive_target,
            &mut self.pending_resolution_transition,
            now,
            SYSTEM_CONTROL_ACK_TIMEOUT,
        ) {
            cx.notify();
        }
        if let Some(outcome) = self.uipi_elevation.expire_if_timed_out(now) {
            self.show_banner_with_tone(outcome.tone, outcome.message, cx);
        }
    }
}
