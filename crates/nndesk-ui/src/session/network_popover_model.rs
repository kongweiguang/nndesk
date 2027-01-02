//! 网络链路详情浮层展示模型（自 `network_stats_model.rs` 拆离）。
//!
//! @author kongweiguang

use nndesk_application::StreamNegotiation;
use nndesk_domain::{
    DeviceOs, P2pUpgradePhase, TelemetrySnapshot, TransportPathKind,
};

use crate::session::telemetry_hud::{
    FrameDelaySeverity, classify_frame_delay_severity, compute_frame_delay_ms,
};

/// 顶栏信号强度语义等级（按真实路径、RTT 与丢包率统一判定）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalQualityTone {
    /// 正在建立传输路径。
    Connecting,
    /// 直连低延迟且无明显丢包（3 格）。
    Good,
    /// 中继路径、延迟偏高（`>= 45ms`）或轻度丢包（`>= 0.5%`）（2 格）。
    Fair,
    /// 高延迟（`>= 120ms`）或明显丢包（`>= 3.0%`）（1 格）。
    Poor,
}

use super::network_popover::model::*;

/// 顶栏「网络与画面详情」浮层的纯只读展示模型，无 GPUI 依赖以便外置回归测试完整验证。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkPopoverModel {
    pub signal: SignalQualitySummary,
    pub rtt_label: String,
    pub frame_delay_label: String,
    pub frame_delay_severity: FrameDelaySeverity,
    pub fps_label: String,
    pub bandwidth_label: String,
    pub loss_label: String,
    pub loss_severity: MetricSeverity,
    pub channel_label: &'static str,
    pub channel_is_relay: bool,
    pub p2p_upgrade_action: Option<P2pUpgradeActionModel>,
    channel_phase_suffix: &'static str,
    pub remote_addr_row_label: &'static str,
    pub remote_ip_label: String,
    pub local_ip_label: String,
    pub client_version_label: String,
    pub local_os_label: String,
    pub remote_os_label: &'static str,
    pub resolution_label: String,
    pub codec_accel_label: &'static str,
    pub codec_mode_label: String,
    pub capture_method_label: String,
}

/// 构造 `NetworkPopoverModel` 的结构化只读输入包，避免长参数列表并保持调用点自解释。
#[derive(Clone, Copy, Debug)]
pub struct NetworkPopoverInput<'a> {
    pub telemetry: &'a TelemetrySnapshot,
    pub force_relay: bool,
    pub negotiated: Option<&'a StreamNegotiation>,
    pub effective_res: (u32, u32),
    pub remote_os: Option<DeviceOs>,
    pub hardware_codec_enabled: bool,
    pub local_os: DeviceOs,
    pub local_arch: &'a str,
    pub client_version: &'a str,
}

impl NetworkPopoverModel {
    /// 从同一份遥测和策略生成操作入口与诊断摘要，避免迟到的阶段覆盖当前路径。
    pub fn build(input: NetworkPopoverInput<'_>) -> Self {
        Self::build_with_pending(input, false)
    }

    /// 当前窗口受理手动操作后立即锁定按钮，不等待下一次遥测。
    pub(super) fn build_with_pending(
        input: NetworkPopoverInput<'_>,
        optimistic_probing: bool,
    ) -> Self {
        let NetworkPopoverInput {
            telemetry,
            force_relay,
            negotiated,
            effective_res,
            remote_os,
            hardware_codec_enabled,
            local_os,
            local_arch,
            client_version,
        } = input;
        let signal = evaluate_signal_quality(telemetry);
        let is_connecting = telemetry.path_kind == TransportPathKind::Connecting;
        let rtt_label = if is_connecting {
            "--".to_owned()
        } else {
            format!("{} ms", telemetry.rtt_ms)
        };
        let frame_ms = compute_frame_delay_ms(telemetry);
        let frame_delay_severity = if is_connecting {
            FrameDelaySeverity::Normal
        } else {
            classify_frame_delay_severity(frame_ms)
        };
        let loss_pct = telemetry.packet_loss_pct.max(0.0);
        let loss_severity = if is_connecting {
            MetricSeverity::Normal
        } else if loss_pct >= 5.0 {
            MetricSeverity::Critical
        } else if loss_pct >= 2.0 {
            MetricSeverity::Warning
        } else {
            MetricSeverity::Normal
        };
        let clean_ip = |opt: &Option<String>| {
            opt.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "--".to_owned())
        };
        let version_trimmed = client_version.trim().trim_start_matches('v');
        let client_version_label = if version_trimmed.is_empty() {
            "--".to_owned()
        } else {
            format!("v{version_trimmed}")
        };
        let channel_is_relay = telemetry.path_kind == TransportPathKind::Relay;

        Self {
            signal,
            rtt_label,
            frame_delay_label: if is_connecting {
                "--".to_owned()
            } else {
                format!("{frame_ms:.1} ms")
            },
            frame_delay_severity,
            fps_label: if is_connecting {
                "--".to_owned()
            } else {
                format!("{:.0} fps", telemetry.fps.max(0.0))
            },
            bandwidth_label: if is_connecting {
                "--".to_owned()
            } else {
                format_bandwidth_label(telemetry.bitrate_kbps)
            },
            loss_label: if is_connecting {
                "--".to_owned()
            } else {
                format!("{loss_pct:.1}%")
            },
            loss_severity,
            channel_label: format_encrypted_channel_label(telemetry.path_kind),
            channel_is_relay,
            p2p_upgrade_action: P2pUpgradeActionModel::for_path(
                telemetry,
                force_relay,
                optimistic_probing,
            ),
            channel_phase_suffix: match (telemetry.path_kind, telemetry.p2p_upgrade_phase) {
                (TransportPathKind::Relay, P2pUpgradePhase::Probing) if !force_relay => {
                    crate::i18n::t("session.network.phase_suffix_probing")
                }
                (
                    TransportPathKind::DirectLan | TransportPathKind::DirectWan,
                    P2pUpgradePhase::UpgradedDirect,
                ) => crate::i18n::t("session.network.phase_suffix_upgraded"),
                _ => "",
            },
            remote_addr_row_label: if channel_is_relay {
                crate::i18n::t("session.network.label_relay_node")
            } else {
                crate::i18n::t("session.network.label_remote_ip")
            },
            remote_ip_label: clean_ip(&telemetry.remote_addr),
            local_ip_label: clean_ip(&telemetry.local_addr),
            client_version_label,
            local_os_label: format_local_os_label_for(local_os, local_arch),
            remote_os_label: format_remote_os_label(remote_os),
            resolution_label: format_resolution_label(effective_res, telemetry),
            codec_accel_label: if is_connecting {
                "--"
            } else {
                format_codec_accel_label(telemetry, negotiated, hardware_codec_enabled)
            },
            codec_mode_label: format_codec_mode_label(telemetry, negotiated),
            capture_method_label: resolve_capture_method_label(telemetry, remote_os),
        }
    }

    /// 生成便于粘贴反馈或排查网络问题的结构化单段纯文本摘要（一键复制功能单一真值）。
    pub fn format_copy_summary(&self) -> String {
        let mut summary = crate::i18n::tf(
            "session.network.copy_summary_template",
            &[
                ("rtt", &self.rtt_label),
                ("frame_delay", &self.frame_delay_label),
                ("fps", &self.fps_label),
                ("bandwidth", &self.bandwidth_label),
                ("loss", &self.loss_label),
                ("channel", self.channel_label),
                ("channel_suffix", self.channel_phase_suffix),
                ("remote_addr_label", self.remote_addr_row_label),
                ("remote_ip", &self.remote_ip_label),
                ("local_ip", &self.local_ip_label),
                ("client_version", &self.client_version_label),
                ("local_os", &self.local_os_label),
                ("remote_os", self.remote_os_label),
                ("resolution", &self.resolution_label),
                ("codec_accel", self.codec_accel_label),
                ("codec_mode", &self.codec_mode_label),
                ("capture_method", &self.capture_method_label),
            ],
        );
        // 仅在有可读诊断时追加一行，保持复制文本既有格式与长度预算。
        if let Some(diagnostic) = self
            .p2p_upgrade_action
            .as_ref()
            .map(|action| action.diagnostic)
            .filter(|diagnostic| !diagnostic.is_empty())
        {
            summary.push_str(crate::i18n::t(
                "session.network.copy_summary_p2p_diag_prefix",
            ));
            summary.push_str(diagnostic);
        }
        summary
    }
}
