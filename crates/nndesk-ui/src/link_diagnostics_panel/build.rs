//! `LinkDiagPanelModel` 双端实测、会话未测被动态与单机预检五态展示模型构造子模块（由 `link_diagnostics_panel.rs` 聚合）。
//!
//! @author kongweiguang

use nndesk_application::{
    DiagHealthLevel, LinkDiagReport, LinkPathMode, LinkRootCause, LocalEnvStatus, diagnose_link,
    diagnose_local_env,
};
use nndesk_domain::NatTopologyKind;

use super::{
    DiagCopyTarget, DiagVisualTone, LinkDiagPanelModel, format_local_probe_env_line,
    format_peer_net_env_line,
};
use crate::bridge::LocalNetProbeSnapshot;

impl LinkDiagPanelModel {
    /// 从会话报告或被动基线构造展示模型（`has_remote_peer == false` 时自动委托单机未测基线）。
    pub fn build(
        report: &LinkDiagReport,
        has_remote_peer: bool,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        if !has_remote_peer {
            return Self::build_local(
                &LocalNetProbeSnapshot {
                    env: report.local_env.clone(),
                    probed: false,
                    probe_elapsed_ms: None,
                    reflexive_addr: None,
                    checked_at_label: None,
                },
                running,
                last_error,
            );
        }
        let diagnosis = diagnose_link(report);
        let (localized_headline, localized_detail) =
            localize_link_diagnosis(report, diagnosis.cause);
        let (level, detail) = match last_error.map(str::trim).filter(|s| !s.is_empty()) {
            Some(err) => (
                DiagHealthLevel::Warning,
                crate::i18n::tf("tools.diag.detail.incomplete", &[("err", err)]),
            ),
            None => (diagnosis.level, localized_detail),
        };
        let (tone, collapsed_badge) = if running {
            (
                DiagVisualTone::Probing,
                crate::i18n::t("tools.diag.badge.probing"),
            )
        } else {
            let badge = match level {
                DiagHealthLevel::Good => crate::i18n::t("tools.diag.badge.good"),
                DiagHealthLevel::Warning => crate::i18n::t("tools.diag.badge.warning"),
                DiagHealthLevel::Critical => crate::i18n::t("tools.diag.badge.critical"),
            };
            (DiagVisualTone::from_health(level), badge)
        };
        Self {
            level,
            tone,
            collapsed_badge,
            headline: localized_headline,
            detail,
            local_env_line: format_peer_net_env_line(&report.local_env),
            remote_env_line: Some(format_peer_net_env_line(&report.remote_env)),
            metrics_line: format_session_metrics_line(report, running),
            probe_button_label: if running {
                crate::i18n::t("tools.diag.btn.probing")
            } else {
                crate::i18n::t("tools.diag.btn.probe")
            },
            probe_button_disabled: running,
            rules_button_label: crate::i18n::t("tools.diag.btn.copy_proxy_rules"),
            ai_button_label: crate::i18n::t("tools.diag.btn.copy_ai_prompt"),
        }
    }

    /// 构造会话内未执行主动 1.5s 双端探测前的诚实被动展示模型：
    /// - 实时遥测已确认直连（局域网 / 公网直连）时如实展示直连就绪，但隐藏未探测的对端环境行；
    /// - 当前处于中继或建链中且尚未探测时，保持中性未测态，绝不拿全空 `PeerNetEnvSnapshot::default()` 伪造「对端未知 / 运营商大内网」黄灯归因。
    pub fn build_passive_session(
        report: &LinkDiagReport,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        let is_direct = matches!(
            report.path_mode,
            LinkPathMode::Lan | LinkPathMode::DirectIpv4 | LinkPathMode::DirectIpv6
        );
        if is_direct {
            let mut direct = Self::build(report, true, running, last_error);
            direct.remote_env_line = None;
            return direct;
        }
        let trimmed_err = last_error.map(str::trim).filter(|s| !s.is_empty());
        let (level, tone, collapsed_badge) = if running {
            (
                DiagHealthLevel::Good,
                DiagVisualTone::Probing,
                crate::i18n::t("tools.diag.badge.probing"),
            )
        } else if trimmed_err.is_some() {
            (
                DiagHealthLevel::Warning,
                DiagVisualTone::Warning,
                crate::i18n::t("tools.diag.badge.pending_confirm"),
            )
        } else if report.path_mode == LinkPathMode::Relay {
            (
                DiagHealthLevel::Warning,
                DiagVisualTone::Neutral,
                crate::i18n::t("tools.diag.badge.relay_pending"),
            )
        } else {
            (
                DiagHealthLevel::Good,
                DiagVisualTone::Neutral,
                crate::i18n::t("tools.diag.badge.pending"),
            )
        };
        let headline = if report.path_mode == LinkPathMode::Relay {
            crate::i18n::t("tools.diag.headline.passive_relay").to_owned()
        } else {
            crate::i18n::t("tools.diag.headline.passive_connecting").to_owned()
        };
        let detail = match trimmed_err {
            Some(err) => crate::i18n::tf("tools.diag.detail.incomplete", &[("err", err)]),
            None => crate::i18n::t("tools.diag.detail.passive").to_owned(),
        };
        let local_probed = report.local_env.nat_kind != nndesk_domain::NatTopologyKind::Unknown;
        Self {
            level,
            tone,
            collapsed_badge,
            headline,
            detail,
            local_env_line: format_local_probe_env_line(&report.local_env, local_probed),
            remote_env_line: None,
            metrics_line: format_session_metrics_line(report, running),
            probe_button_label: if running {
                crate::i18n::t("tools.diag.btn.probing")
            } else {
                crate::i18n::t("tools.diag.btn.probe")
            },
            probe_button_disabled: running,
            rules_button_label: crate::i18n::t("tools.diag.btn.copy_proxy_rules"),
            ai_button_label: crate::i18n::t("tools.diag.btn.copy_ai_prompt"),
        }
    }

    /// 从主控台本机单端预检快照构造五态诚实展示模型（未探测显示中性灰点「待检测」，隐藏「对端：」行）。
    pub fn build_local(
        probe: &LocalNetProbeSnapshot,
        running: bool,
        last_error: Option<&str>,
    ) -> Self {
        let local_diag = diagnose_local_env(&probe.env, probe.probed);
        let (local_badge, local_headline, local_detail) =
            localize_local_env_diagnosis(&probe.env, probe.probed, local_diag.status);
        let trimmed_err = last_error.map(str::trim).filter(|s| !s.is_empty());
        let level = if trimmed_err.is_some() {
            DiagHealthLevel::Warning
        } else {
            local_diag.level
        };
        let detail = match trimmed_err {
            Some(err) => crate::i18n::tf("tools.diag.detail.incomplete", &[("err", err)]),
            None => local_detail,
        };
        let (tone, collapsed_badge) = if running {
            (
                DiagVisualTone::Probing,
                crate::i18n::t("tools.diag.badge.probing"),
            )
        } else if trimmed_err.is_some() {
            (
                DiagVisualTone::Warning,
                crate::i18n::t("tools.diag.badge.pending_confirm"),
            )
        } else if local_diag.is_unprobed() {
            (DiagVisualTone::Neutral, local_badge)
        } else {
            (DiagVisualTone::from_health(local_diag.level), local_badge)
        };
        let metrics_line = if running {
            crate::i18n::t("tools.diag.metrics.local_probing").to_owned()
        } else if probe.probed {
            format_local_probe_metrics(probe)
        } else {
            crate::i18n::t("tools.diag.metrics.local_unprobed").to_owned()
        };
        Self {
            level,
            tone,
            collapsed_badge,
            headline: if running && local_diag.is_unprobed() {
                crate::i18n::t("tools.diag.headline.local_probing").to_owned()
            } else {
                local_headline
            },
            detail,
            local_env_line: format_local_probe_env_line(&probe.env, probe.probed),
            remote_env_line: None,
            metrics_line,
            probe_button_label: if running {
                crate::i18n::t("tools.diag.btn.probing")
            } else {
                crate::i18n::t("tools.diag.btn.probe")
            },
            probe_button_disabled: running,
            rules_button_label: crate::i18n::t("tools.diag.btn.copy_proxy_rules"),
            ai_button_label: crate::i18n::t("tools.diag.btn.copy_ai_prompt"),
        }
    }

    /// 叠加复制按钮 1.5 秒 `"已复制 ✓"` 瞬时反馈文案。
    pub fn with_copy_feedback(mut self, copied: Option<DiagCopyTarget>) -> Self {
        match copied {
            Some(DiagCopyTarget::ProxyRules) => {
                self.rules_button_label = crate::i18n::t("tools.diag.btn.copied")
            }
            Some(DiagCopyTarget::AiPrompt) => {
                self.ai_button_label = crate::i18n::t("tools.diag.btn.copied")
            }
            None => {}
        }
        self
    }
}

fn format_session_metrics_line(report: &LinkDiagReport, running: bool) -> String {
    if running && report.rtt_avg_ms == 0 {
        crate::i18n::t("tools.diag.metrics.session_probing").to_owned()
    } else if report.rtt_avg_ms > 0 || report.uplink_mbps > 0.0 || report.downlink_mbps > 0.0 {
        let up = format!("{:.1}", report.uplink_mbps.max(0.0));
        let down = format!("{:.1}", report.downlink_mbps.max(0.0));
        let loss = format!("{:.1}", report.loss_percent.max(0.0));
        crate::i18n::tf(
            "tools.diag.metrics.session",
            &[
                ("rtt", &report.rtt_avg_ms.to_string()),
                ("jitter", &report.jitter_ms.to_string()),
                ("up", &up),
                ("down", &down),
                ("loss", &loss),
            ],
        )
    } else {
        crate::i18n::t("tools.diag.metrics.session_unprobed").to_owned()
    }
}

fn format_local_probe_metrics(probe: &LocalNetProbeSnapshot) -> String {
    let elapsed = match probe.probe_elapsed_ms {
        Some(ms) => crate::i18n::tf(
            "tools.diag.metrics.local_stun_elapsed",
            &[("ms", &ms.to_string())],
        ),
        None => crate::i18n::t("tools.diag.metrics.local_done").to_owned(),
    };
    let mapped = match probe
        .reflexive_addr
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(addr) => crate::i18n::tf("tools.diag.metrics.local_mapped", &[("addr", addr)]),
        None => crate::i18n::t("tools.diag.metrics.local_mapped_none").to_owned(),
    };
    match probe
        .checked_at_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(ts) => crate::i18n::tf(
            "tools.diag.metrics.local_summary_with_time",
            &[("elapsed", &elapsed), ("mapped", &mapped), ("time", ts)],
        ),
        None => format!("{elapsed} · {mapped}"),
    }
}

/// 在 UI 层按当前语言本地化双端链路诊断标题与详情，保持 `nndesk-domain` 纯业务枚举不依赖 i18n。
fn localize_link_diagnosis(report: &LinkDiagReport, cause: LinkRootCause) -> (String, String) {
    let local = &report.local_env;
    let remote = &report.remote_env;
    let v6_note = match (local.has_global_ipv6, remote.has_global_ipv6) {
        (false, false) => crate::i18n::t("tools.diag.link.ipv6_note_both_missing"),
        (false, true) => crate::i18n::t("tools.diag.link.ipv6_note_local_missing"),
        (true, false) => crate::i18n::t("tools.diag.link.ipv6_note_remote_missing"),
        (true, true) => "",
    };

    let (headline, mut detail) = match cause {
        LinkRootCause::SameLanMissed => (
            crate::i18n::t("tools.diag.link.same_lan_missed_headline").to_owned(),
            crate::i18n::t("tools.diag.link.same_lan_missed_detail").to_owned(),
        ),
        LinkRootCause::DirectHealthy => {
            let mut text = crate::i18n::t("tools.diag.link.direct_healthy_detail").to_owned();
            if let Some(tun) = local.tun_interface.as_deref().filter(|_| local.has_tun()) {
                text.push_str(&crate::i18n::tf(
                    "tools.diag.link.direct_healthy_tun_hint",
                    &[("tun", tun)],
                ));
            }
            return (
                crate::i18n::t("tools.diag.link.direct_healthy_headline").to_owned(),
                text,
            );
        }
        LinkRootCause::LocalTunHijack => {
            let tun = local.tun_interface.as_deref().unwrap_or_default();
            (
                crate::i18n::t("tools.diag.link.local_tun_headline").to_owned(),
                crate::i18n::tf(
                    "tools.diag.link.local_tun_detail",
                    &[("tun", tun), ("v6_note", v6_note)],
                ),
            )
        }
        LinkRootCause::RemoteTunHijack => {
            let tun = remote.tun_interface.as_deref().unwrap_or_default();
            (
                crate::i18n::t("tools.diag.link.remote_tun_headline").to_owned(),
                crate::i18n::tf(
                    "tools.diag.link.remote_tun_detail",
                    &[("tun", tun), ("v6_note", v6_note)],
                ),
            )
        }
        LinkRootCause::Ipv6FirewallBlocked => (
            crate::i18n::t("tools.diag.link.ipv6_firewall_headline").to_owned(),
            crate::i18n::t("tools.diag.link.ipv6_firewall_detail").to_owned(),
        ),
        LinkRootCause::UdpBlocked => (
            crate::i18n::t("tools.diag.link.udp_blocked_headline").to_owned(),
            crate::i18n::tf(
                "tools.diag.link.udp_blocked_detail",
                &[("v6_note", v6_note)],
            ),
        ),
        LinkRootCause::BothSymmetricNat => (
            crate::i18n::t("tools.diag.link.both_symmetric_headline").to_owned(),
            crate::i18n::tf(
                "tools.diag.link.both_symmetric_detail",
                &[("v6_note", v6_note)],
            ),
        ),
        LinkRootCause::SingleSymmetricNat => {
            let side = if local.nat_kind == NatTopologyKind::Symmetric {
                crate::i18n::t("tools.diag.link.single_symmetric_local")
            } else {
                crate::i18n::t("tools.diag.link.single_symmetric_remote")
            };
            (
                crate::i18n::tf(
                    "tools.diag.link.single_symmetric_headline",
                    &[("side", side)],
                ),
                crate::i18n::tf(
                    "tools.diag.link.single_symmetric_detail",
                    &[("side", side), ("v6_note", v6_note)],
                ),
            )
        }
        LinkRootCause::CgnatWithoutIpv6 => (
            crate::i18n::t("tools.diag.link.cgnat_headline").to_owned(),
            crate::i18n::tf("tools.diag.link.cgnat_detail", &[("v6_note", v6_note)]),
        ),
    };
    if !local.has_tun() && local.proxy_detected {
        detail.push_str(crate::i18n::t("tools.diag.link.system_proxy_hint"));
    }
    (headline, detail)
}

/// 在 UI 层按当前语言本地化单机本机预检徽标、标题与详情，与 `diagnose_local_env` 分支一一对应。
fn localize_local_env_diagnosis(
    env: &nndesk_domain::PeerNetEnvSnapshot,
    probed: bool,
    status: LocalEnvStatus,
) -> (&'static str, String, String) {
    if let Some(tun) = env.tun_interface.as_deref().filter(|_| env.has_tun()) {
        return (
            crate::i18n::t("tools.diag.local.badge_advisory"),
            crate::i18n::t("tools.diag.local.tun_headline").to_owned(),
            crate::i18n::tf("tools.diag.local.tun_detail", &[("tun", tun)]),
        );
    }

    match (status, env.nat_kind, probed) {
        (LocalEnvStatus::Unprobed, _, _) | (_, NatTopologyKind::Unknown, false) => {
            let detail = if env.proxy_detected {
                crate::i18n::t("tools.diag.local.unprobed_proxy_detail")
            } else {
                crate::i18n::t("tools.diag.local.unprobed_detail")
            };
            (
                crate::i18n::t("tools.diag.local.badge_unprobed"),
                crate::i18n::t("tools.diag.local.unprobed_headline").to_owned(),
                detail.to_owned(),
            )
        }
        (_, NatTopologyKind::Unknown, true) => {
            let (headline, detail) = if env.has_global_ipv6 {
                (
                    crate::i18n::t("tools.diag.local.unavailable_ipv6_headline"),
                    crate::i18n::t("tools.diag.local.unavailable_ipv6_detail"),
                )
            } else {
                (
                    crate::i18n::t("tools.diag.local.unavailable_headline"),
                    crate::i18n::t("tools.diag.local.unavailable_detail"),
                )
            };
            (
                crate::i18n::t("tools.diag.local.badge_unavailable"),
                headline.to_owned(),
                detail.to_owned(),
            )
        }
        (_, NatTopologyKind::UdpBlocked, _) => (
            crate::i18n::t("tools.diag.local.badge_relay_only"),
            crate::i18n::t("tools.diag.local.udp_blocked_headline").to_owned(),
            crate::i18n::t("tools.diag.local.udp_blocked_detail").to_owned(),
        ),
        (_, NatTopologyKind::Symmetric, _) if !env.has_global_ipv6 => (
            crate::i18n::t("tools.diag.local.badge_advisory"),
            crate::i18n::t("tools.diag.local.sym_no_v6_headline").to_owned(),
            crate::i18n::t("tools.diag.local.sym_no_v6_detail").to_owned(),
        ),
        (_, NatTopologyKind::Symmetric, _) => {
            let mut detail = crate::i18n::t("tools.diag.local.sym_v6_detail").to_owned();
            if env.proxy_detected {
                detail.push_str(crate::i18n::t("tools.diag.local.system_proxy_hint"));
            }
            (
                crate::i18n::t("tools.diag.local.badge_ready"),
                crate::i18n::t("tools.diag.local.sym_v6_headline").to_owned(),
                detail,
            )
        }
        (_, NatTopologyKind::Cone, _) => {
            let (headline, base_detail) = if env.has_global_ipv6 {
                (
                    crate::i18n::t("tools.diag.local.cone_dual_headline"),
                    crate::i18n::t("tools.diag.local.cone_dual_detail"),
                )
            } else {
                (
                    crate::i18n::t("tools.diag.local.cone_headline"),
                    crate::i18n::t("tools.diag.local.cone_detail"),
                )
            };
            let mut detail = base_detail.to_owned();
            if env.proxy_detected {
                detail.push_str(crate::i18n::t("tools.diag.local.system_proxy_hint"));
            }
            (
                crate::i18n::t("tools.diag.local.badge_ready"),
                headline.to_owned(),
                detail,
            )
        }
    }
}
