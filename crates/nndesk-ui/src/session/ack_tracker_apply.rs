//! `SystemControlAckTracker::apply_ack` 的全量协议 `SystemControlKind` 真实回执提交分支。
//!
//! 拆离自 `session/ack_tracker.rs` 以保持单文件 `<500` 行高内聚，覆盖 v3 新增的多虚拟屏槽位、
//! 单连接多屏订阅、安全中转、音频端点切换与 4:4:4/HDR 硬件互斥通知。
//!
//! @author kongweiguang

use nndesk_application::{RemotePowerAction, SystemControlKind};
use nndesk_domain::PrivacyScreenMode;

use crate::{
    bridge::SystemControlAck,
    session::ack_tracker::{AckOutcome, BannerTone, SystemControlAckTracker},
};

impl SystemControlAckTracker {
    /// 消费一条来自被控端的 `ControlMessage::SystemControlAck` 回执，按 `accepted` 真值提交或丢弃挂起态。
    pub fn apply_ack(&mut self, ack: &SystemControlAck) -> AckOutcome {
        let custom_detail = ack
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match ack.action {
            SystemControlKind::PrivacyScreen => {
                let target = self.pending_privacy_screen.take().map(|op| op.target);
                if ack.accepted {
                    let fallback = if self.privacy_screen_enabled {
                        PrivacyScreenMode::Off
                    } else {
                        PrivacyScreenMode::BlackoutCurtain
                    };
                    let committed = target.unwrap_or(fallback);
                    self.privacy_mode = committed;
                    self.privacy_screen_enabled = committed != PrivacyScreenMode::Off;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        match committed {
                            PrivacyScreenMode::Off => "被控端防窥模式已关闭",
                            PrivacyScreenMode::BlackoutCurtain => "被控端隐私屏保已开启",
                            PrivacyScreenMode::MonitorPowerOff => "已关闭被控端物理显示屏",
                        }
                        .to_owned()
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("被控端防窥模式操作失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换防窥模式".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::LockRemoteInput => {
                let target = self.pending_remote_input_lock.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.remote_input_locked);
                    self.remote_input_locked = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已锁定远端键鼠".to_owned()
                        } else {
                            "已解锁远端键鼠".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("锁定远端键鼠失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换键鼠锁定".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MuteHostAudio => {
                let target = self.pending_host_mute.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.host_muted);
                    self.host_muted = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "已静音被控端外放".to_owned()
                        } else {
                            "已取消被控端静音".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("被控端静音切换失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝切换静音状态".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::MicPassthrough => {
                let target = self.pending_mic_passthrough.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.mic_passthrough_enabled);
                    self.mic_passthrough_enabled = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "麦克风透传已开启".to_owned()
                        } else {
                            "麦克风透传已关闭".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("麦克风透传切换失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝麦克风透传".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::HardwareCodec => {
                let target = self.pending_hardware_codec.take().map(|op| op.target);
                if ack.accepted {
                    let committed = target.unwrap_or(!self.hardware_codec_enabled);
                    self.hardware_codec_enabled = committed;
                    let msg = custom_detail.map(str::to_owned).unwrap_or_else(|| {
                        if committed {
                            "本次会话已启用硬件编解码".to_owned()
                        } else {
                            "本次会话已切换为软件编解码".to_owned()
                        }
                    });
                    AckOutcome::simple(BannerTone::Success, msg)
                } else {
                    let msg = custom_detail
                        .map(|d| format!("切换硬件编解码失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持切换硬件编解码".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::VirtualDisplay | SystemControlKind::AttachVirtualDisplay => {
                self.pending_virtual_display = None;
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("虚拟显示器已启用").to_owned(),
                        virtual_display_accepted: true,
                        displays_restored: false,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("启用虚拟屏失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝创建虚拟显示器".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DetachVirtualDisplay => {
                self.pending_virtual_display = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("已单独销毁选中的虚拟显示器"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("销毁虚拟显示器失败：{d}"))
                        .unwrap_or_else(|| "被控端未能销毁目标虚拟显示器".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::RestoreDisplays => {
                self.pending_restore_displays = None;
                if ack.accepted {
                    AckOutcome {
                        tone: BannerTone::Success,
                        message: custom_detail.unwrap_or("已恢复物理显示器拓扑").to_owned(),
                        virtual_display_accepted: false,
                        displays_restored: true,
                    }
                } else {
                    let msg = custom_detail
                        .map(|d| format!("恢复物理显示器失败：{d}"))
                        .unwrap_or_else(|| "被控端未能恢复物理显示器拓扑".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::SubscribeDisplay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "已订阅独立副屏画面流"
                } else {
                    "订阅副屏画面流失败"
                }),
            ),
            SystemControlKind::UnsubscribeDisplay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Info
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "副屏已合并回主窗口"
                } else {
                    "取消订阅副屏失败"
                }),
            ),
            SystemControlKind::DisplayMode => {
                self.pending_display_mode = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("远端显示器分辨率已切换"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("切换远端分辨率失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝切换目标分辨率".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::DisplayScale => {
                self.pending_display_scale = None;
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("远端显示器缩放比例已生效"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("修改远端缩放失败：{d}"))
                        .unwrap_or_else(|| "被控端不支持或拒绝修改缩放比例".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::ForceRelay => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "安全中转连接策略已生效"
                } else {
                    "切换安全中转连接失败"
                }),
            ),
            SystemControlKind::SelectAudioOutputDevice => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "音频输出设备已切换"
                } else {
                    "切换音频输出设备失败"
                }),
            ),
            SystemControlKind::SelectAudioInputDevice => AckOutcome::simple(
                if ack.accepted {
                    BannerTone::Success
                } else {
                    BannerTone::Error
                },
                custom_detail.unwrap_or(if ack.accepted {
                    "麦克风输入设备已切换"
                } else {
                    "切换麦克风输入设备失败"
                }),
            ),
            SystemControlKind::ColorFormatMutualExclusion => AckOutcome::simple(
                BannerTone::Info,
                custom_detail.unwrap_or("真彩 4:4:4 与 HDR 硬件互斥，已为您自动协调色彩位深"),
            ),
            SystemControlKind::LaunchApp => {
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail.unwrap_or("已在远端启动应用"),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("远端启动应用失败：{d}"))
                        .unwrap_or_else(|| "被控端拒绝启动指定应用".to_owned());
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
            SystemControlKind::PowerAction(power) => {
                let action_label = match power {
                    RemotePowerAction::LockScreen => "远端锁屏",
                    RemotePowerAction::SignOut => "注销远端会话",
                    RemotePowerAction::Restart => "重启远端设备",
                    RemotePowerAction::Shutdown => "关闭远端设备",
                    RemotePowerAction::SendCtrlAltDel => "发送 Ctrl+Alt+Del",
                };
                if ack.accepted {
                    AckOutcome::simple(
                        BannerTone::Success,
                        custom_detail
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("被控端已执行：{action_label}")),
                    )
                } else {
                    let msg = custom_detail
                        .map(|d| format!("{action_label}失败：{d}"))
                        .unwrap_or_else(|| format!("被控端拒绝执行：{action_label}"));
                    AckOutcome::simple(BannerTone::Error, msg)
                }
            }
        }
    }
}
