//! 硬件编解码外部禁用文案与操作结果通知，按本机/后台角色独立呈现能力。
//!
//! @author kongweiguang

use crate::{
    bridge::{HardwareCodecMode, HardwareCodecSource, HardwareCodecStatusSnapshot},
    console::NoticeKind,
    i18n::{t, tf},
};

/// 识别外部禁用来源与健康侧能力，避免把单侧外部禁用误报成两侧全无能力。
pub(super) fn external_disable_subtitle(status: &HardwareCodecStatusSnapshot) -> &'static str {
    if status.mode == HardwareCodecMode::DisabledByPolicy {
        return match (
            status.service_delegated,
            status.source,
            status.hw_encoder,
            status.hw_decoder,
        ) {
            (true, HardwareCodecSource::HostService, _, true) => {
                t("settings.hw_codec.policy_disabled_service_local_dec")
            }
            (true, HardwareCodecSource::HostService, _, false) => {
                t("settings.hw_codec.policy_disabled_service_only")
            }
            (true, HardwareCodecSource::Local, true, _) => {
                t("settings.hw_codec.policy_disabled_local_service_enc")
            }
            (true, HardwareCodecSource::Both, _, _) => t("settings.hw_codec.policy_disabled_both"),
            _ => t("settings.hw_codec.policy_disabled_generic"),
        };
    }
    match (
        status.service_delegated,
        status.source,
        status.hw_encoder,
        status.hw_decoder,
    ) {
        (true, HardwareCodecSource::HostService, _, true) => {
            t("settings.hw_codec.ext_disabled_service_local_dec")
        }
        (true, HardwareCodecSource::HostService, _, false) => {
            t("settings.hw_codec.ext_disabled_service_only")
        }
        (true, HardwareCodecSource::Local, true, _) => {
            t("settings.hw_codec.ext_disabled_local_service_enc")
        }
        (true, HardwareCodecSource::Both, _, _) => t("settings.hw_codec.ext_disabled_both"),
        _ => t("settings.hw_codec.ext_disabled_generic"),
    }
}

/// 平台不支持文案的单一来源，设置行与操作结果通知共用，避免两处角色描述漂移。
pub(super) fn platform_unsupported_subtitle(status: &HardwareCodecStatusSnapshot) -> &'static str {
    match (status.service_delegated, status.source, status.hw_decoder) {
        (true, HardwareCodecSource::HostService, true) => {
            t("settings.hw_codec.platform_unsupported_service_local_dec")
        }
        (true, HardwareCodecSource::HostService, false) => {
            t("settings.hw_codec.platform_unsupported_service_only")
        }
        (true, HardwareCodecSource::Local, _) if status.hw_encoder => {
            t("settings.hw_codec.platform_unsupported_local_service_enc")
        }
        _ => t("settings.hw_codec.platform_unsupported_generic"),
    }
}

/// 纯函数：按真实角色能力（硬编/硬解、服务在线/旧版未知/离线）生成操作结果轻提示，绝不过度宣称完整就绪。
pub fn describe_hardware_codec_outcome_notice(
    status: &HardwareCodecStatusSnapshot,
) -> (NoticeKind, String) {
    if status.mode == HardwareCodecMode::PlatformUnsupported {
        return (
            NoticeKind::Info,
            platform_unsupported_subtitle(status).to_owned(),
        );
    }
    if status.service_delegated && !status.service_connected {
        return (
            NoticeKind::Info,
            t("settings.hw_codec.outcome_service_disconnected").to_owned(),
        );
    }
    match status.mode {
        HardwareCodecMode::Active => match (status.hw_encoder, status.hw_decoder) {
            (true, true) => (
                NoticeKind::Success,
                t("settings.hw_codec.outcome_active_both").to_owned(),
            ),
            (false, true) => (
                NoticeKind::Info,
                if status.service_delegated {
                    t("settings.hw_codec.outcome_partial_dec_delegated")
                } else {
                    t("settings.hw_codec.outcome_partial_dec_local")
                }
                .to_owned(),
            ),
            (true, false) => (
                NoticeKind::Info,
                if status.service_delegated {
                    t("settings.hw_codec.outcome_partial_enc_delegated")
                } else {
                    t("settings.hw_codec.outcome_partial_enc_local")
                }
                .to_owned(),
            ),
            (false, false) => (
                NoticeKind::Info,
                t("settings.hw_codec.no_hw_detected_desc").to_owned(),
            ),
        },
        HardwareCodecMode::DriverFaultFallback => {
            let code_clause = status
                .fault_code_hex
                .as_deref()
                .map(|c| tf("settings.hw_codec.fault_code_suffix", &[("code", c)]))
                .unwrap_or_default();
            let args = [("code_clause", code_clause.as_str())];
            let text = match status.source {
                HardwareCodecSource::HostService => {
                    tf("settings.hw_codec.outcome_fault_service", &args)
                }
                HardwareCodecSource::Both => tf("settings.hw_codec.outcome_fault_both", &args),
                HardwareCodecSource::Local => tf("settings.hw_codec.outcome_fault_local", &args),
            };
            (NoticeKind::Error, text)
        }
        HardwareCodecMode::ProbeUnavailable => {
            let text = match status.source {
                HardwareCodecSource::HostService => t("settings.hw_codec.outcome_probe_service"),
                HardwareCodecSource::Both => t("settings.hw_codec.outcome_probe_both"),
                HardwareCodecSource::Local => t("settings.hw_codec.outcome_probe_local"),
            };
            (NoticeKind::Info, text.to_owned())
        }
        HardwareCodecMode::PlatformUnsupported => (
            NoticeKind::Info,
            platform_unsupported_subtitle(status).to_owned(),
        ),
        HardwareCodecMode::NoHardwareDetected => (
            NoticeKind::Info,
            t("settings.hw_codec.no_hw_detected_desc").to_owned(),
        ),
        HardwareCodecMode::DisabledByUser => (
            NoticeKind::Info,
            t("settings.hw_codec.outcome_disabled_by_user").to_owned(),
        ),
        HardwareCodecMode::DisabledByPolicy => {
            let text = if status.service_delegated {
                match (status.source, status.hw_encoder, status.hw_decoder) {
                    (HardwareCodecSource::HostService, _, true) => {
                        t("settings.hw_codec.outcome_policy_service_local_dec")
                    }
                    (HardwareCodecSource::Local, true, _) => {
                        t("settings.hw_codec.outcome_policy_local_service_enc")
                    }
                    (HardwareCodecSource::Both, _, _) => {
                        t("settings.hw_codec.policy_disabled_both")
                    }
                    (HardwareCodecSource::HostService, _, false) => {
                        t("settings.hw_codec.policy_disabled_service_only")
                    }
                    _ => t("settings.hw_codec.policy_disabled_generic"),
                }
            } else {
                t("settings.hw_codec.policy_disabled_generic")
            };
            (NoticeKind::Info, text.to_owned())
        }
        HardwareCodecMode::DisabledByEnvOrCli => {
            let text = if status.service_delegated {
                match (status.source, status.hw_encoder, status.hw_decoder) {
                    (HardwareCodecSource::HostService, _, true) => {
                        t("settings.hw_codec.outcome_ext_service_local_dec")
                    }
                    (HardwareCodecSource::Local, true, _) => {
                        t("settings.hw_codec.outcome_ext_local_service_enc")
                    }
                    (HardwareCodecSource::Both, _, _) => t("settings.hw_codec.outcome_ext_both"),
                    (HardwareCodecSource::HostService, _, false) => {
                        t("settings.hw_codec.outcome_ext_service_only")
                    }
                    _ => t("settings.hw_codec.outcome_ext_generic"),
                }
            } else {
                t("settings.hw_codec.outcome_ext_generic")
            };
            (NoticeKind::Info, text.to_owned())
        }
    }
}
