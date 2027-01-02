//! `SystemControlAckTracker::apply_ack` 的全量协议 `SystemControlKind` 真实回执提交分支。
//!
//! 拆离自 `session/ack_tracker.rs` 以保持单文件 `<500` 行高内聚，覆盖 v3 新增的多虚拟屏槽位、
//! 单连接多屏订阅、安全中转、音频端点切换与 4:4:4/HDR 硬件互斥通知。
//!
//! @author kongweiguang

use crate::{
    bridge::SystemControlAck,
    session::ack_tracker::{AckOutcome, BannerTone, SystemControlAckTracker},
};
use nndesk_application::{RemotePowerAction, SystemControlKind};
use nndesk_domain::PrivacyScreenMode;
/// 将实际生效防窥模式转换为面向用户的中文标签，用于诚实展示被控端降级后的状态。
pub(super) fn privacy_mode_label(mode: PrivacyScreenMode) -> &'static str {
    match mode {
        PrivacyScreenMode::Off => crate::i18n::t("session.ack.privacy_off"),
        PrivacyScreenMode::BlackoutCurtain => crate::i18n::t("session.ack.privacy_curtain"),
        PrivacyScreenMode::MonitorPowerOff => crate::i18n::t("session.ack.privacy_poweroff"),
    }
}
impl SystemControlAckTracker {
    /// 本地发送失败：在同一状态机锁内按原请求序号撤销 pending 并生成错误反馈，
    /// 绝不改动上次权威已提交状态，也不覆盖更新请求的挂起槽。
    pub fn apply_local_tracked_send_failure(
        &mut self,
        action: SystemControlKind,
        request_seq: u64,
        detail: &str,
    ) -> AckOutcome {
        let withdrawn = match action {
            SystemControlKind::PrivacyScreen => {
                self.withdraw_pending_privacy_request(Some(request_seq))
            }
            SystemControlKind::LockRemoteInput => {
                self.withdraw_pending_input_lock_request(Some(request_seq))
            }
            _ => false,
        };
        if !withdrawn {
            return AckOutcome::simple(BannerTone::Info, "");
        }
        let label = match action {
            SystemControlKind::PrivacyScreen => crate::i18n::t("session.ack.label_privacy"),
            SystemControlKind::LockRemoteInput => crate::i18n::t("session.ack.label_input_lock"),
            _ => crate::i18n::t("session.ack.label_system_control"),
        };
        AckOutcome::simple(
            BannerTone::Error,
            crate::i18n::tf(
                "session.ack.send_failed",
                &[("label", label), ("detail", detail)],
            ),
        )
    }
    /// 挂载和独占屏共用回执类型。挂载确认后只等拓扑，重复回执或迟到的拔除结果不再改变本次等待。
    pub fn apply_ack(&mut self, ack: &SystemControlAck) -> AckOutcome {
        let custom_detail = ack
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match ack.action {
            SystemControlKind::PrivacyScreen => {
                let Some(op) = self.pending_privacy_screen else {
                    // 无挂起请求的重复/迟到回执（无论成功或拒绝）一律静默忽略：
                    // 绝不靠当前状态反推目标而翻转已提交模式，也不重复刷错误横幅。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if op.tracked {
                    // 已按新协议发出带序号请求，必须等 `SystemControlAckTracked` 匹配序号，
                    // 不能把旧端无序号 ACK 当作本次结果提交。
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                self.pending_privacy_screen = None;
                self.privacy_outcome_unknown = false;
                self.privacy_reconcile_seq = None;
                if op.legacy_uncertain_retry {
                    return AckOutcome::simple(
                        BannerTone::Error,
                        crate::i18n::t("session.ack.legacy_privacy_uncertain"),
                    );
                }
                if ack.accepted {
                    self.commit_privacy_mode(op.target);
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        match op.target {
                            PrivacyScreenMode::Off => crate::i18n::t("session.ack.privacy_off"),
                            PrivacyScreenMode::BlackoutCurtain => {
                                crate::i18n::t("session.ack.privacy_curtain_on")
                            }
                            PrivacyScreenMode::MonitorPowerOff => {
                                crate::i18n::t("session.ack.privacy_poweroff_on")
                            }
                        }
                        .to_owned()
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf("session.ack.privacy_failed_detail", &[("detail", d)])
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.privacy_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::LockRemoteInput => {
                let Some(op) = self.pending_remote_input_lock else {
                    // 无挂起请求的重复/迟到回执不得按当前态取反，静默忽略。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if op.tracked {
                    return AckOutcome::simple(BannerTone::Info, "");
                }
                self.pending_remote_input_lock = None;
                self.input_lock_outcome_unknown = false;
                self.input_lock_reconcile_seq = None;
                if op.legacy_uncertain_retry {
                    return AckOutcome::simple(
                        BannerTone::Error,
                        crate::i18n::t("session.ack.legacy_input_lock_uncertain"),
                    );
                }
                if ack.accepted {
                    self.remote_input_locked = op.target;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if op.target {
                            crate::i18n::t("session.ack.input_locked")
                        } else {
                            crate::i18n::t("session.ack.input_unlocked")
                        }
                        .to_owned()
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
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
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MuteHostAudio => {
                let target = self.pending_host_mute.take().map(|op| op.target);
                let Some(committed) = target else {
                    // 无挂起请求的重复/迟到回执不得翻转静音状态，静默忽略。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if ack.accepted {
                    self.host_muted = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            crate::i18n::t("session.ack.host_muted")
                        } else {
                            crate::i18n::t("session.ack.host_unmuted")
                        }
                        .to_owned()
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf("session.ack.host_mute_failed_detail", &[("detail", d)])
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.host_mute_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MicPassthrough => {
                let target = self.pending_mic_passthrough.take().map(|op| op.target);
                if ack.accepted {
                    if let Some(committed) = target {
                        self.mic_passthrough_enabled = committed;
                        if committed {
                            self.voice_intercom_enabled = false;
                            self.pending_voice_intercom = None;
                        }
                        let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                            if committed {
                                crate::i18n::t("session.ack.mic_on")
                            } else {
                                crate::i18n::t("session.ack.mic_off")
                            }
                            .to_owned()
                        });
                        AckOutcome::simple(BannerTone::Success, msg)
                    } else {
                        // 无 pending 时收到后台关麦确认或迟到的成功回执：绝不盲翻转开关，
                        // 且在无附带 detail 时返回空串静默忽略，避免覆盖用户刚看到的掉麦/失败红色告警横幅
                        let msg = custom_detail.map(str::to_owned).unwrap_or_default();
                        AckOutcome::simple(BannerTone::Info, msg)
                    }
                } else if target.is_none() {
                    // 无 pending 的主动故障回执（如运行期本地 USB 麦拔出或上行中断）：强制归位关麦，避免开关永久卡死
                    self.mic_passthrough_enabled = false;
                    let msg = custom_detail
                        .map(|d| {
                            if d.contains("虚拟麦克风") {
                                d.to_owned()
                            } else {
                                crate::i18n::tf(
                                    "session.ack.mic_interrupted_detail",
                                    &[("detail", d)],
                                )
                            }
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.mic_interrupted_default").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| crate::i18n::tf("session.ack.mic_failed_detail", &[("detail", d)]))
                        .unwrap_or_else(|| crate::i18n::t("session.ack.mic_rejected").to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::VoiceIntercom => {
                let target = self.pending_voice_intercom.take().map(|op| op.target);
                if ack.accepted {
                    if let Some(committed) = target {
                        self.voice_intercom_enabled = committed;
                        if committed {
                            self.mic_passthrough_enabled = false;
                            self.pending_mic_passthrough = None;
                        }
                        let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                            if committed {
                                crate::i18n::t("session.ack.intercom_on")
                            } else {
                                crate::i18n::t("session.ack.intercom_off")
                            }
                            .to_owned()
                        });
                        AckOutcome::simple(BannerTone::Success, msg)
                    } else {
                        // 无 pending 时收到后台关对讲确认或迟到的成功回执：绝不盲翻转开关，
                        // 且在无附带 detail 时返回空串静默忽略，避免覆盖用户刚看到的掉麦/失败红色告警横幅
                        let msg = custom_detail.map(str::to_owned).unwrap_or_default();
                        AckOutcome::simple(BannerTone::Info, msg)
                    }
                } else if target.is_none() {
                    // 无 pending 的主动故障回执（如运行期本地麦拔出或上行中断）：强制归位关对讲，避免开关永久卡死
                    self.voice_intercom_enabled = false;
                    let msg = custom_detail
                        .map(|d| {
                            if d.contains("语音对讲") {
                                d.to_owned()
                            } else {
                                crate::i18n::tf(
                                    "session.ack.intercom_interrupted_detail",
                                    &[("detail", d)],
                                )
                            }
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.intercom_interrupted_default").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf("session.ack.intercom_failed_detail", &[("detail", d)])
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.intercom_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::HardwareCodec => {
                let target = self.pending_hardware_codec.take().map(|op| op.target);
                let Some(committed) = target else {
                    // 无挂起请求的重复/迟到回执不得翻转编解码偏好，静默忽略。
                    return AckOutcome::simple(BannerTone::Info, "");
                };
                if ack.accepted {
                    self.hardware_codec_enabled = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            crate::i18n::t("session.ack.hw_codec_on")
                        } else {
                            crate::i18n::t("session.ack.hw_codec_off")
                        }
                        .to_owned()
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| {
                            crate::i18n::tf("session.ack.hw_codec_failed_detail", &[("detail", d)])
                        })
                        .unwrap_or_else(|| {
                            crate::i18n::t("session.ack.hw_codec_rejected").to_owned()
                        });
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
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
        }
    }
}
