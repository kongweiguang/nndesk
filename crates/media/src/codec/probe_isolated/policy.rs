//! 跨进程硬件编解码隔离探针的短路策略、历史熔断复用与结果构造辅助。
//!
//! 设计原因：将纯策略与护盾状态推导从子进程拉起及 CLI 早退入口中剥离，确保平台短路逻辑统一且易于审查。
//!
//! @author kongweiguang

use std::path::Path;

use tracing::{info, warn};

use super::{DeferredCodecProbeOutcome, IsolatedCodecProbeOutcome};
use crate::codec::{
    hw_guard::{
        HardwareCodecGuardState, clear_driver_fault_record, current_gpu_driver_fingerprint,
        in_memory_driver_fault_record, is_hardware_codec_disabled_by_cli,
        is_hardware_codec_disabled_by_env, is_hardware_codec_user_enabled,
        load_driver_fault_record, should_reuse_driver_fault_record,
    },
    probe::{CodecProbeReport, software_only_codec_probe_report},
};

/// 构造无副作用结果；全局发布统一由 `publish_deferred_codec_probe_outcome` 完成。
pub(super) fn finish_outcome(
    report: CodecProbeReport,
    guard_state: HardwareCodecGuardState,
    freshly_tripped_fault: bool,
) -> DeferredCodecProbeOutcome {
    DeferredCodecProbeOutcome::new(IsolatedCodecProbeOutcome {
        report,
        guard_state,
        freshly_tripped_fault,
    })
}

/// 成功探测附带“发布时才清除旧熔断”动作，过期结果丢弃时保留既有保护记录。
pub(super) fn finish_successful_outcome(
    report: CodecProbeReport,
    guard_state: HardwareCodecGuardState,
    state_dir: Option<&Path>,
) -> DeferredCodecProbeOutcome {
    DeferredCodecProbeOutcome::with_clear_on_publish(
        IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        },
        state_dir.map(Path::to_path_buf),
    )
}

/// 在不启动子进程、不读写熔断文件的前提下解析隔离探测的显式策略与平台短路结果。
/// Env/Cli/User 的先后顺序不可调整；只有这些显式意愿都放行时，不支持平台才返回 PlatformUnsupported。
pub fn try_short_circuit_isolated_probe_for_platform(
    env_disabled: bool,
    cli_disabled: bool,
    user_enabled: bool,
    platform_supported: bool,
) -> Option<IsolatedCodecProbeOutcome> {
    let guard_state = if env_disabled {
        HardwareCodecGuardState::DisabledByEnv
    } else if cli_disabled {
        HardwareCodecGuardState::DisabledByCli
    } else if !user_enabled {
        HardwareCodecGuardState::DisabledByUser
    } else if !platform_supported {
        HardwareCodecGuardState::PlatformUnsupported
    } else {
        return None;
    };
    Some(IsolatedCodecProbeOutcome {
        report: software_only_codec_probe_report(),
        guard_state,
        freshly_tripped_fault: false,
    })
}

/// 统一执行外部禁用、用户关闭与同指纹历史熔断短路判定；命中时 0ms 返回软编解结果。
#[cfg(not(windows))]
pub(super) fn evaluate_policy_short_circuit(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> Option<DeferredCodecProbeOutcome> {
    evaluate_policy_short_circuit_for_platform(
        state_dir,
        force_reprobe,
        crate::codec::hw_guard::platform_supports_hardware_codecs(),
    )
}

/// 带显式平台能力的短路判定，保持生产路径与跨平台测试完全一致。
pub(super) fn evaluate_policy_short_circuit_for_platform(
    state_dir: Option<&Path>,
    force_reprobe: bool,
    platform_supported: bool,
) -> Option<DeferredCodecProbeOutcome> {
    if let Some(outcome) = try_short_circuit_isolated_probe_for_platform(
        is_hardware_codec_disabled_by_env(),
        is_hardware_codec_disabled_by_cli(),
        is_hardware_codec_user_enabled(),
        platform_supported,
    ) {
        return Some(DeferredCodecProbeOutcome::new(outcome));
    }

    if !force_reprobe {
        let current_fp = current_gpu_driver_fingerprint();
        let disk_record = state_dir.and_then(load_driver_fault_record);
        let cached = match disk_record {
            Some(saved) => {
                if should_reuse_driver_fault_record(&saved, &current_fp) {
                    Some(saved)
                } else {
                    info!(exit_code = ?saved.exit_code, stage = %saved.stage, "检测到过期或非原生崩溃的历史熔断记录，自动清理后重新执行隔离硬件编解码探测");
                    if let Some(dir) = state_dir {
                        clear_driver_fault_record(dir);
                    }
                    None
                }
            }
            // 仅在磁盘完全无记录（如持久化失败）时复用进程内有效崩溃熔断，避免覆盖驱动更新自愈。
            None => in_memory_driver_fault_record()
                .filter(|saved| should_reuse_driver_fault_record(saved, &current_fp)),
        };
        if let Some(saved) = cached {
            warn!(exit_code = ?saved.exit_code_hex, stage = %saved.stage, "命中同版本显卡驱动真实崩溃熔断记录，跳过硬件探测并安全使用 OpenH264 软件编解码");
            return Some(finish_outcome(
                software_only_codec_probe_report(),
                HardwareCodecGuardState::TrippedByDriverFault(saved),
                false,
            ));
        }
    }

    None
}

/// 根据探针返回的报告及显式平台能力推导护盾运行态，保持真实路径与注入测试一致。
pub(super) fn guard_state_from_report(
    report: &CodecProbeReport,
    platform_supported: bool,
) -> HardwareCodecGuardState {
    if !platform_supported {
        return HardwareCodecGuardState::PlatformUnsupported;
    }
    let hw_encoder = report.has_hardware_encoder();
    let hw_decoder = report.has_hardware_decoder();
    if hw_encoder || hw_decoder {
        HardwareCodecGuardState::Active {
            hw_encoder,
            hw_decoder,
        }
    } else {
        HardwareCodecGuardState::SoftwareOnlyNoHardware
    }
}
