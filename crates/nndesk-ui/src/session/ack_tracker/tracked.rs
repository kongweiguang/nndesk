//! 带 `request_seq` 关联的系统控制回执与输入提权回执应用（自 `ack_tracker_apply.rs` 拆离）。
//!
//! @author kongweiguang

//! @author kongweiguang

use nndesk_session_core::SystemControlKind;

use crate::{
    bridge::SystemControlAck,
    session::ack_tracker::{
        AckOutcome, BannerTone, SystemControlAckTracker, TrackedSystemControlAck,
    },
};

/// 将实际生效防窥模式转换为面向用户的中文标签，用于诚实展示被控端降级后的状态。
use super::apply::privacy_mode_label;

impl SystemControlAckTracker {
    pub fn apply_tracked_ack(&mut self, ack: &TrackedSystemControlAck) -> AckOutcome {
        let custom_detail = ack
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match ack.action {
            SystemControlKind::PrivacyScreen => {
                // `request_seq == 0` 约定为被控端主动权威状态推送（紧急退出/资源恢复完成）。
                if ack.request_seq == 0 {
                    self.commit_privacy_mode(ack.effective_privacy_mode);
                    self.privacy_recovery_pending = ack.recovery_pending;
                    self.legacy_privacy_uncertain = false;
                    self.privacy_outcome_unknown = false;
                    self.privacy_reconcile_seq = None;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        crate::i18n::tf(
                            "session.ack.privacy_synced",
                            &[("mode", privacy_mode_label(ack.effective_privacy_mode))],
                        )
                    });
                    return AckOutcome::simple(BannerTone::Info, msg);
                }
                let Some(op) = self.pending_privacy_screen else {
                    if self.privacy_reconcile_seq == Some(ack.request_seq) {
                        self.commit_privacy_mode(ack.effective_privacy_mode);
                        self.privacy_recovery_pending = ack.recovery_pending;
                        self.legacy_privacy_uncertain = false;
                        self.privacy_outcome_unknown = false;
                        self.privacy_reconcile_seq = None;
                        let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                            crate::i18n::tf(
                                "session.ack.privacy_reconciled",
                                &[("mode", privacy_mode_label(ack.effective_privacy_mode))],
                            )
                        });
                        return AckOutcome::simple(BannerTone::Info, msg);
                    }
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if !op.tracked || op.request_seq != ack.request_seq {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                self.pending_privacy_screen = None;
                self.legacy_privacy_uncertain = false;
                self.privacy_outcome_unknown = false;
                self.privacy_reconcile_seq = None;
                // 无论受理与否，都以被控端账本回传的实际模式为准，绝不展示请求目标造成假成功。
                self.commit_privacy_mode(ack.effective_privacy_mode);
                self.privacy_recovery_pending = ack.recovery_pending;
                if !ack.accepted {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf("session.ack.privacy_failed_detail", &[("detail", d)])
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.privacy_rejected").to_owned()
                        });
                    return AckOutcome::simple(BannerTone::Error, msg);
                }
                if ack.recovery_pending {
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        crate::i18n::tf(
                            "session.ack.privacy_recovery_pending",
                            &[("mode", privacy_mode_label(ack.effective_privacy_mode))],
                        )
                    });
                    return AckOutcome::simple(BannerTone::Error, msg);
                }
                let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                    crate::i18n::tf(
                        "session.ack.privacy_effective",
                        &[("mode", privacy_mode_label(ack.effective_privacy_mode))],
                    )
                });
                AckOutcome::simple(BannerTone::Success, msg)
            }
            SystemControlKind::LockRemoteInput => {
                // `request_seq == 0` 主动权威状态推送，不消费任何在途请求。
                if ack.request_seq == 0 {
                    self.remote_input_locked = ack.input_locked;
                    self.input_lock_recovery_pending = ack.recovery_pending;
                    self.legacy_input_lock_uncertain = false;
                    self.input_lock_outcome_unknown = false;
                    self.input_lock_reconcile_seq = None;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if ack.input_locked {
                            crate::i18n::t("session.ack.input_lock_synced_locked")
                        } else {
                            crate::i18n::t("session.ack.input_lock_synced_unlocked")
                        }
                        .to_owned()
                    });
                    return AckOutcome::simple(BannerTone::Info, msg);
                }
                let Some(op) = self.pending_remote_input_lock else {
                    if self.input_lock_reconcile_seq == Some(ack.request_seq) {
                        self.remote_input_locked = ack.input_locked;
                        self.input_lock_recovery_pending = ack.recovery_pending;
                        self.legacy_input_lock_uncertain = false;
                        self.input_lock_outcome_unknown = false;
                        self.input_lock_reconcile_seq = None;
                        let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                            if ack.input_locked {
                                crate::i18n::t("session.ack.input_lock_reconciled_locked")
                            } else {
                                crate::i18n::t("session.ack.input_lock_reconciled_unlocked")
                            }
                            .to_owned()
                        });
                        return AckOutcome::simple(BannerTone::Info, msg);
                    }
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if !op.tracked || op.request_seq != ack.request_seq {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                self.pending_remote_input_lock = None;
                self.legacy_input_lock_uncertain = false;
                self.input_lock_outcome_unknown = false;
                self.input_lock_reconcile_seq = None;
                self.remote_input_locked = ack.input_locked;
                self.input_lock_recovery_pending = ack.recovery_pending;
                if !ack.accepted {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.input_lock_failed_detail",
                                &[("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.input_lock_rejected").to_owned()
                        });
                    return AckOutcome::simple(BannerTone::Error, msg);
                }
                if ack.recovery_pending {
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        crate::i18n::t("session.ack.input_lock_recovery_pending").to_owned()
                    });
                    return AckOutcome::simple(BannerTone::Error, msg);
                }
                let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                    if ack.input_locked {
                        crate::i18n::t("session.ack.input_locked")
                    } else {
                        crate::i18n::t("session.ack.input_unlocked")
                    }
                    .to_owned()
                });
                AckOutcome::simple(BannerTone::Success, msg)
            }
            _ => AckOutcome::simple(BannerTone::Info, ""),
        }
    }

    /// 区分被动 UIPI 拦截/恢复探测与用户主动点击「启用高权限控制」触发的 `InputElevationRequired` 回执。
    ///
    /// 设计原因与约束：委托 `uipi_elevation_model::evaluate_input_elevation_outcome` 单一真值，
    /// 确保被动 `SendInput / UIPI` 阻断探测包无论何时到达均保持空消息静默，主动提权回执给出清晰中文反馈。
    pub fn apply_input_elevation_ack(
        &mut self,
        ack: &SystemControlAck,
        was_explicitly_requested: bool,
    ) -> AckOutcome {
        crate::session::uipi_elevation_model::evaluate_input_elevation_outcome(
            ack,
            was_explicitly_requested,
        )
    }
}
