//! 无头被控端启动阶段的系统控制端口解析与硬件编解码隔离探测（`headless_host` 子模块）。
//!
//! @author kongweiguang

use std::{path::Path, sync::Arc};

use nndesk_application::{AppError, ports::system::HostPowerControlPort};
use nndesk_infrastructure::{HostViewportFitController, OwnerKind, SystemControlAdapter};
use nndesk_media::{
    HardwareCodecGuardState, IsolatedCodecProbeOutcome, current_guard_state_snapshot,
    probe_local_codecs, probe_local_codecs_isolated, set_hardware_codec_user_enabled,
    software_only_codec_probe_report,
};

use crate::host_file_security::create_headless_power_and_viewport_control;

/// 解析宿主启动期电源/输入/视口控制端口及对应的 `HostViewportFitController`。
pub(super) fn resolve_startup_system_control(
    layout_root: &Path,
    owner_kind: OwnerKind,
    loopback_only: bool,
    power_control_override: Option<Arc<dyn HostPowerControlPort>>,
    system_control: Option<SystemControlAdapter>,
) -> (
    Arc<dyn HostPowerControlPort>,
    Option<Arc<HostViewportFitController>>,
) {
    match power_control_override {
            Some(port) => (port, None),
            None => match system_control {
                Some(adapter) => {
                    #[cfg(windows)]
                    {
                        let ledger_path =
                            nndesk_infrastructure::resolve_shared_viewport_ledger_path(Some(
                                layout_root,
                            ))
                            .ok();
                        let ctrl =
                            Arc::new(nndesk_infrastructure::HostViewportFitController::for_owner(
                                owner_kind,
                                ledger_path,
                            ));
                        if !loopback_only {
                            let _ = ctrl.startup_self_heal();
                        }
                        (
                            Arc::new(adapter.with_viewport_fit_controller(Arc::clone(&ctrl))),
                            Some(ctrl),
                        )
                    }
                    #[cfg(not(windows))]
                    {
                        (Arc::new(adapter), None)
                    }
                }
                None => {
                    let (power, ctrl) = create_headless_power_and_viewport_control(
                        layout_root,
                        owner_kind,
                        loopback_only,
                    );
                    (power, Some(ctrl))
                }
            },
        }
}

/// 在阻塞线程池或回环路径执行启动期编解码能力探测并返回统一护盾结果。
pub(super) async fn probe_startup_codecs(
    layout_root: &Path,
    loopback_only: bool,
    hardware_codec_user_enabled: bool,
    configured_prefer_hw: bool,
) -> Result<IsolatedCodecProbeOutcome, AppError> {
    let effective_hw_pref = configured_prefer_hw && hardware_codec_user_enabled;
    let outcome: IsolatedCodecProbeOutcome = if !loopback_only {
            set_hardware_codec_user_enabled(hardware_codec_user_enabled);
            let root = layout_root.to_path_buf();
            tokio::task::spawn_blocking(move || probe_local_codecs_isolated(Some(&root), false))
                .await
                .map_err(|err| {
                    AppError::Internal(format!("后台隔离探测本机编解码能力失败：{err}"))
                })?
        } else if !effective_hw_pref {
            let guard_state = if !hardware_codec_user_enabled {
                HardwareCodecGuardState::DisabledByUser
            } else if !configured_prefer_hw {
                HardwareCodecGuardState::DisabledByPolicy
            } else {
                HardwareCodecGuardState::DisabledByCli
            };
            IsolatedCodecProbeOutcome {
                report: software_only_codec_probe_report(),
                guard_state,
                freshly_tripped_fault: false,
            }
        } else {
            let report = probe_local_codecs();
            let guard_state = if report.has_hardware_encoder() || report.has_hardware_decoder() {
                HardwareCodecGuardState::Active {
                    hw_encoder: report.has_hardware_encoder(),
                    hw_decoder: report.has_hardware_decoder(),
                }
            } else {
                match current_guard_state_snapshot() {
                    state @ (HardwareCodecGuardState::TrippedByDriverFault(_)
                    | HardwareCodecGuardState::ProbeUnavailable { .. }
                    | HardwareCodecGuardState::DisabledByEnv
                    | HardwareCodecGuardState::DisabledByCli
                    | HardwareCodecGuardState::DisabledByPolicy
                    | HardwareCodecGuardState::DisabledByUser) => state,
                    _ => HardwareCodecGuardState::SoftwareOnlyNoHardware,
                }
            };
            IsolatedCodecProbeOutcome {
                report,
                guard_state,
                freshly_tripped_fault: false,
            }
        };
    Ok(outcome)
}
