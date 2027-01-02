//! 硬件编解码偏好热切换、短路护盾判定与权威重测入口（`control_ipc_codec` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_media::{
    CodecProbeReport, HardwareCodecGuardState, IsolatedCodecProbeOutcome,
    is_hardware_codec_disabled_by_cli, is_hardware_codec_disabled_by_env,
    platform_supports_hardware_codecs,
};

use super::{
    clear_fault_fields, converge_software_runtime, guard_state_from_probe_report,
    publish_hardware_codec_outcome_if_generation, publish_hardware_codec_outcome_locked,
};
use crate::headless_host::HeadlessHostRuntime;

/// 原子应用一次已落盘的硬编偏好；过期提交直接跳过，关闭方向不启动后台探测。
pub(crate) fn apply_hardware_codec_preference(
    host: &Arc<HeadlessHostRuntime>,
    hw_enabled: bool,
    hw_pref_changed: bool,
    committed_generation: u64,
) {
    let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
    if prefs.hardware_codec_enabled != hw_enabled
        || host.codec_pref_generation.load(Ordering::Acquire) != committed_generation
    {
        tracing::debug!(committed_generation, "跳过已过期的硬编偏好即时发布");
        return;
    }
    let published = host
        .hardware_codec_status
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    // 开启方向在不支持平台上只收敛权威软件状态，绝不派生无意义的探测任务；外部策略仍保持最高优先级。
    if hw_enabled
        && (!platform_supports_hardware_codecs() || published.platform_unsupported == Some(true))
    {
        let externally_disabled = matches!(
            published.mode,
            nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByEnvOrCli
                | nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByPolicy
        );
        {
            let mut status = host
                .hardware_codec_status
                .write()
                .unwrap_or_else(|p| p.into_inner());
            status.user_enabled = true;
            status.hw_encoder = false;
            if !externally_disabled {
                status.mode =
                    nndesk_infrastructure::HostHardwareCodecModeDto::SoftwareOnlyNoHardware;
                status.platform_unsupported = Some(true);
            }
            clear_fault_fields(&mut status);
        }
        converge_software_runtime(host);
        drop(prefs);
        host.broadcast_peer_capabilities_ext();
        return;
    }
    if !hw_enabled {
        {
            let mut status = host
                .hardware_codec_status
                .write()
                .unwrap_or_else(|p| p.into_inner());
            let externally_disabled = matches!(
                status.mode,
                nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByEnvOrCli
                    | nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByPolicy
            );
            status.user_enabled = false;
            status.hw_encoder = false;
            if !externally_disabled {
                status.mode = nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByUser;
            }
            clear_fault_fields(&mut status);
        }
        converge_software_runtime(host);
        drop(prefs);
        host.broadcast_peer_capabilities_ext();
        return;
    }

    let unpublished_divergence = published.user_enabled != hw_enabled;
    let probe_unavailable_recovery = matches!(
        published.mode,
        nndesk_infrastructure::HostHardwareCodecModeDto::ProbeUnavailable
    );
    if !hw_pref_changed && !unpublished_divergence && !probe_unavailable_recovery {
        return;
    }
    let transitioning_from_disabled = hw_pref_changed
        || !published.user_enabled
        || published.mode == nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByUser;
    {
        let mut status = host
            .hardware_codec_status
            .write()
            .unwrap_or_else(|p| p.into_inner());
        status.user_enabled = true;
        let externally_disabled = matches!(
            status.mode,
            nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByEnvOrCli
                | nndesk_infrastructure::HostHardwareCodecModeDto::DisabledByPolicy
        );
        if transitioning_from_disabled && !externally_disabled {
            // 正常开启只是“当前软件、等待确认”，不是探测失败，不得触发 ProbeUnavailable 告警。
            status.mode = nndesk_infrastructure::HostHardwareCodecModeDto::SoftwareOnlyNoHardware;
            status.hw_encoder = false;
            clear_fault_fields(&mut status);
        }
    }
    // 开启方向在真实报告发布前始终 fail-closed。
    host.prefer_hardware_encoder.store(false, Ordering::Relaxed);
    if transitioning_from_disabled {
        converge_software_runtime(host);
    }
    drop(prefs);
    if transitioning_from_disabled {
        host.broadcast_peer_capabilities_ext();
    }
    struct CodecProbeInflightGuard(Arc<HeadlessHostRuntime>);
    impl Drop for CodecProbeInflightGuard {
        fn drop(&mut self) {
            if self.0.codec_probe_inflight.fetch_sub(1, Ordering::AcqRel) == 1 {
                self.0.codec_probe_settled.notify_waiters();
            }
        }
    }

    host.codec_probe_inflight.fetch_add(1, Ordering::AcqRel);
    let host_bg = Arc::clone(host);
    tokio::spawn(async move {
        let _inflight_guard = CodecProbeInflightGuard(Arc::clone(&host_bg));
        let _codec_guard = host_bg.codec_mutation_lock.lock().await;
        if let Err(err) = reprobe_hardware_codecs_and_refresh(&host_bg, false).await {
            tracing::warn!("后台硬编探测失败：{err}");
        }
    });
}

/// 在派发阻塞任务前解析重测短路状态，显式禁用始终优先于平台能力。
fn reprobe_short_circuit_guard_state(
    configured_pref: bool,
    hw_pref: bool,
) -> Option<HardwareCodecGuardState> {
    if is_hardware_codec_disabled_by_env() {
        Some(HardwareCodecGuardState::DisabledByEnv)
    } else if is_hardware_codec_disabled_by_cli() {
        Some(HardwareCodecGuardState::DisabledByCli)
    } else if !configured_pref {
        Some(HardwareCodecGuardState::DisabledByPolicy)
    } else if !hw_pref {
        Some(HardwareCodecGuardState::DisabledByUser)
    } else if !platform_supports_hardware_codecs() {
        Some(HardwareCodecGuardState::PlatformUnsupported)
    } else {
        None
    }
}

/// 按当前偏好与全局护盾执行一次权威探测并发布结果；短路路径不派发阻塞任务。
pub(crate) async fn reprobe_hardware_codecs_and_refresh(
    host: &HeadlessHostRuntime,
    force_reprobe: bool,
) -> Result<(), String> {
    let loopback_only = host.loopback_only;
    let (generation, hw_pref) = {
        let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
        let hw_pref = prefs.hardware_codec_enabled;
        if !loopback_only {
            // 全局用户门控与代次在同一把偏好锁内一致读/写，消除锁外 TOCTOU。
            nndesk_media::set_hardware_codec_user_enabled(hw_pref);
        }
        (host.codec_pref_generation.load(Ordering::Acquire), hw_pref)
    };
    let configured_pref = host.configured_prefer_hardware_encoder;
    if let Some(guard_state) = reprobe_short_circuit_guard_state(configured_pref, hw_pref) {
        let deferred = nndesk_media::DeferredCodecProbeOutcome::new(IsolatedCodecProbeOutcome {
            report: nndesk_media::software_only_codec_probe_report(),
            guard_state,
            freshly_tripped_fault: false,
        });
        if !publish_hardware_codec_outcome_if_generation(host, generation, deferred) {
            tracing::debug!(generation, "丢弃已过期的硬编短路结果");
        }
        return Ok(());
    }

    let root = host.layout.root().to_path_buf();
    let probe_override = host.codec_probe_override.clone();
    let deferred = tokio::task::spawn_blocking(move || {
        if let Some(probe) = probe_override {
            return nndesk_media::DeferredCodecProbeOutcome::new(probe(force_reprobe));
        }
        if loopback_only {
            // 恢复探测忽略旧的临时失败门控，但所有全局副作用仍延后到代次校验后的发布。
            let report = nndesk_media::probe_local_codecs_unpublished();
            let guard_state =
                guard_state_from_probe_report(&report, platform_supports_hardware_codecs());
            return nndesk_media::DeferredCodecProbeOutcome::new(IsolatedCodecProbeOutcome {
                report,
                guard_state,
                freshly_tripped_fault: false,
            });
        }
        nndesk_media::probe_local_codecs_isolated_deferred(Some(&root), force_reprobe)
    })
    .await
    .map_err(|err| format!("后台硬件编解码探测任务异常终止：{err}"))?;
    if !publish_hardware_codec_outcome_if_generation(host, generation, deferred) {
        tracing::debug!(generation, "丢弃已过期的硬编探测结果");
    }
    Ok(())
}

/// 兼容既有公开注入入口：将外部权威探针报告按编译目标平台能力应用到服务宿主。
pub fn apply_hardware_codec_reprobe_report(host: &HeadlessHostRuntime, report: &CodecProbeReport) {
    apply_hardware_codec_reprobe_report_for_platform(
        host,
        report,
        platform_supports_hardware_codecs(),
    );
}

/// 供跨平台回归测试显式模拟支持硬件的目标平台；真实生产入口始终使用编译期平台能力。
#[doc(hidden)]
pub fn apply_hardware_codec_reprobe_report_for_platform(
    host: &HeadlessHostRuntime,
    report: &CodecProbeReport,
    platform_supported: bool,
) {
    let guard_state = guard_state_from_probe_report(report, platform_supported);
    let outcome = IsolatedCodecProbeOutcome {
        report: report.clone(),
        guard_state,
        freshly_tripped_fault: false,
    };
    let prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
    publish_hardware_codec_outcome_locked(
        host,
        prefs.hardware_codec_enabled,
        outcome,
        platform_supported,
    );
    drop(prefs);
    host.broadcast_peer_capabilities_ext();
}
