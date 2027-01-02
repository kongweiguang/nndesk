//! 远端显示器分辨率、缩放与虚拟屏申请动作（自 `actions_display.rs` 拆离）。
//!
//! @author kongweiguang


use gpui_kit::{Context, Window};
use nndesk_application::ports::media::VirtualDisplaySpec;


use crate::session::{
    RemoteSessionView, ResolutionPreset,
    capabilities::{BannerTone, SessionFeature},
    capture_policy::can_restore_physical_displays,
    display_resolution_model::DisplayResolutionMode,
};

impl RemoteSessionView {
    pub(crate) fn apply_remote_display_mode(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) {
        if self.send_display_mode_request(display_id, width, height, refresh_hz, cx) {
            self.record_pending_resolution_mode(
                display_id,
                DisplayResolutionMode::Custom { width, height },
                cx,
            );
        }
    }

    /// 下发远端显示器分辨率与刷新率切换请求，启动 8 秒 Ack 超时守护并返回是否成功发出。
    ///
    /// 设计原因：仅在桥接发送成功时才返回 `true` 供上层推进菜单选中模式，避免发送失败时 UI 乐观伪造勾选态。
    pub(super) fn send_display_mode_request(
        &mut self,
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
        cx: &mut Context<Self>,
    ) -> bool {
        match self
            .bridge
            .set_display_mode(display_id, width, height, refresh_hz)
        {
            Ok(()) => {
                self.with_control_ack(|ack| ack.begin_display_mode());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::tf(
                        "session.actions.switching_resolution",
                        &[
                            ("width", &width.to_string()),
                            ("height", &height.to_string()),
                        ],
                    ),
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                false
            }
        }
    }

    /// 调整远端指定显示器的系统 DPI 缩放比例（`100% – 300%`）。
    pub(crate) fn apply_remote_display_scale(
        &mut self,
        display_id: u16,
        scale_percent: u16,
        cx: &mut Context<Self>,
    ) {
        if !self.require_display_feature(
            SessionFeature::DisplayScaleSwitch,
            crate::i18n::t("session.actions.display_scale_unsupported"),
            cx,
        ) {
            return;
        }
        match self.bridge.set_display_scale(display_id, scale_percent) {
            Ok(()) => {
                self.with_control_ack(|ack| ack.begin_display_scale());
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::tf(
                        "session.actions.adjusting_scale",
                        &[("percent", &scale_percent.to_string())],
                    ),
                    cx,
                );
            }
            Err(err) => self.show_error_banner(err, cx),
        }
    }

    /// 独占屏与扩展屏可能收到同类回执，不能并发覆盖在途槽位。
    pub(crate) fn request_virtual_display(
        &mut self,
        spec: VirtualDisplaySpec,
        pending_preset: Option<ResolutionPreset>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(window) = window {
            self.close_control_center_with_focus(window, cx);
        } else {
            self.close_control_center(cx);
        }
        if !self.require_display_feature(
            SessionFeature::VirtualDisplay,
            crate::i18n::t("session.actions.exclusive_virtual_unsupported"),
            cx,
        ) || self.virtual_display_busy(cx)
        {
            return false;
        }
        match self.bridge.request_virtual_display(spec) {
            Ok(()) => {
                let active_id = self.snapshot.active_display_id.unwrap_or(0);
                let target_mode = if spec.width == self.local_display_spec.width
                    && spec.height == self.local_display_spec.height
                {
                    DisplayResolutionMode::FollowLocal
                } else {
                    DisplayResolutionMode::Custom {
                        width: spec.width,
                        height: spec.height,
                    }
                };
                self.record_pending_resolution_mode(active_id, target_mode, cx);
                self.with_control_ack(|ack| ack.begin_virtual_display());
                self.pending_virtual_display_preset = pending_preset;
                self.schedule_pending_ack_timeout_check(cx);
                self.show_banner_with_tone(
                    BannerTone::Info,
                    crate::i18n::tf(
                        "session.actions.requesting_exclusive_virtual",
                        &[
                            ("width", &spec.width.to_string()),
                            ("height", &spec.height.to_string()),
                            ("hz", &spec.refresh_hz.to_string()),
                        ],
                    ),
                    cx,
                );
                true
            }
            Err(err) => {
                self.show_error_banner(err, cx);
                false
            }
        }
    }

    /// 恢复物理拓扑允许打断挂载，发送成功后取消旧等待，已确认映射留待恢复回执清理。
    ///
    /// 设计约束：即便虚拟屏驱动能力探测异常返回不可用，只要当前拓扑中存在虚拟屏（`has_virtual == true`）
    /// 就必须放行恢复物理屏兜底分支，防止用户被困在虚拟屏状态。
    pub(crate) fn restore_physical_displays(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_control_center_with_focus(window, cx);
        let has_virtual = self.snapshot.displays.iter().any(|d| d.is_virtual);
        let decision = self.feature_capability(SessionFeature::VirtualDisplay);
        if !can_restore_physical_displays(decision.enabled, has_virtual) {
            self.show_error_banner(
                decision.disabled_reason.unwrap_or_else(|| {
                    crate::i18n::t("session.actions.virtual_display_mgmt_unsupported").to_owned()
                }),
                cx,
            );
            return;
        }
        self.send_display_restore(
            crate::i18n::t("session.actions.restoring_physical_displays"),
            cx,
        );
    }
}
