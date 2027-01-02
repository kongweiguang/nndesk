//! `SystemControlAckTracker` 显示拓扑、音频端点、中转、应用拉起与电源指令回执处理分支。
//!
//! 拆离自 `session/ack_tracker/apply.rs` 以保持单文件 `<= 500` 行高内聚，
//! 所有分支共享统一的 `custom_detail` 解析与显式失败反馈语义。
//!
//! @author kongweiguang

use crate::{
    bridge::SystemControlAck,
    session::ack_tracker::{AckOutcome, BannerTone, SystemControlAckTracker},
};
use nndesk_session_core::{RemotePowerAction, SystemControlKind};

impl SystemControlAckTracker {
    /// 处理虚拟显示、拓扑恢复、订阅、显示参数、音频端点、中转、应用启动、提权与电源指令回执。
    pub(super) fn apply_display_or_misc_ack(
        &mut self,
        ack: &SystemControlAck,
        custom_detail: Option<&str>,
    ) -> AckOutcome {
        match ack.action {
            SystemControlKind::VirtualDisplay | SystemControlKind::AttachVirtualDisplay => {
                if self.pending_virtual_display.is_none()
                    || self.pending_attach.as_ref().is_some_and(|op| op.accepted)
                {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                if ack.accepted
                    && let Some(attach) = &mut self.pending_attach
                {
                    attach.accepted = true;
                    return AckOutcome {
                        tone: BannerTone::Info,
                        message: super::waiting_for_virtual_topology_message().to_owned(),
                        virtual_display_accepted: true,
                        displays_restored: false,
                    };
                }
                self.clear_virtual_display();
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail
                            .unwrap_or_else(|| crate::i18n::t("session.ack.virtual_enabled"))
                            .to_owned(),
                        virtual_display_accepted: true,
                        displays_restored: false,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.virtual_enable_failed_detail",
                                &[("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.virtual_enable_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DetachVirtualDisplay => {
                if self.pending_attach.is_some() || self.pending_virtual_display.is_none() {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                self.pending_virtual_display = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail
                            .unwrap_or_else(|| crate::i18n::t("session.ack.virtual_detached")),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.virtual_detach_failed_detail",
                                &[("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.virtual_detach_failed_default").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::RestoreDisplays => {
                if self.pending_restore_displays.take().is_none() {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail
                            .unwrap_or_else(|| crate::i18n::t("session.ack.displays_restored"))
                            .to_owned(),
                        virtual_display_accepted: false,
                        displays_restored: true,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.displays_restore_failed_detail",
                                &[("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.displays_restore_failed_default").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::SubscribeDisplay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or_else(|| {
                    if ack.accepted {
                        crate::i18n::t("session.ack.subscribe_display_ok")
                    } else {
                        crate::i18n::t("session.ack.subscribe_display_failed")
                    }
                }),
            ),
            SystemControlKind::UnsubscribeDisplay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Info
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or_else(|| {
                    if ack.accepted {
                        crate::i18n::t("session.ack.unsubscribe_display_ok")
                    } else {
                        crate::i18n::t("session.ack.unsubscribe_display_failed")
                    }
                }),
            ),
            SystemControlKind::DisplayMode => {
                self.pending_display_mode = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail
                            .unwrap_or_else(|| crate::i18n::t("session.ack.display_mode_ok")),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.display_mode_failed_detail",
                                &[("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.display_mode_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DisplayScale => {
                self.pending_display_scale = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail
                            .unwrap_or_else(|| crate::i18n::t("session.ack.display_scale_ok")),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.display_scale_failed_detail",
                                &[("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.display_scale_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::ForceRelay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or_else(|| {
                    if ack.accepted {
                        crate::i18n::t("session.ack.force_relay_ok")
                    } else {
                        crate::i18n::t("session.ack.force_relay_failed")
                    }
                }),
            ),
            SystemControlKind::SelectAudioOutputDevice => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or_else(|| {
                    if ack.accepted {
                        crate::i18n::t("session.ack.audio_output_ok")
                    } else {
                        crate::i18n::t("session.ack.audio_output_failed")
                    }
                }),
            ),
            SystemControlKind::SelectAudioInputDevice => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or_else(|| {
                    if ack.accepted {
                        crate::i18n::t("session.ack.audio_input_ok")
                    } else {
                        crate::i18n::t("session.ack.audio_input_failed")
                    }
                }),
            ),
            SystemControlKind::ColorFormatMutualExclusion => AckOutcome::simple(
                BannerTone::Info,
                custom_detail.unwrap_or_else(|| crate::i18n::t("session.ack.color_mutex_note")),
            ),
            SystemControlKind::LaunchApp => {
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail
                            .unwrap_or_else(|| crate::i18n::t("session.ack.launch_app_ok")),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.launch_app_failed_detail",
                                &[("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.launch_app_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::InputElevationRequired
            | SystemControlKind::EnableHostService
            | SystemControlKind::HostServiceTakeover => self.apply_input_elevation_ack(ack, false),
            SystemControlKind::PowerAction(power) => {
                let action_label = match power {
                    RemotePowerAction::LockScreen => crate::i18n::t("session.ack.power_lock"),
                    RemotePowerAction::SignOut => crate::i18n::t("session.ack.power_signout"),
                    RemotePowerAction::Restart => crate::i18n::t("session.ack.power_restart"),
                    RemotePowerAction::Shutdown => crate::i18n::t("session.ack.power_shutdown"),
                    RemotePowerAction::SendCtrlAltDel => crate::i18n::t("session.ack.power_cad"),
                };
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.map(str::to_owned).unwrap_or_else(|| {
                            crate::i18n::tf(
                                "session.ack.power_executed",
                                &[("action", action_label)],
                            )
                        }),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf(
                                "session.ack.power_failed_detail",
                                &[("action", action_label), ("detail", d)],
                            )
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::tf(
                                "session.ack.power_rejected",
                                &[("action", action_label)],
                            )
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            _ => AckOutcome::simple(BannerTone::Info, ""),
        }
    }
}
