//! 跨进程硬件编解码能力隔离探针（`--probe-codecs`）：
//!
//! 设计原因与取舍：
//! - Windows 显卡驱动（如 `amdxc64.dll` / `amdh265enc64.dll` / `mfx_mft_*`）在 MFT 激活、D3D11 绑定或
//!   格式协商时可能抛出原生 SEH 硬件异常（如 `0xC0000094` 整数除零、`0xC0000005` 访问违例），
//!   Rust 侧无法在同进程安全拦截；
//! - 本模块复用当前可执行文件自身（与 `--state-watchdog` 同构，零额外二进制分发成本），
//!   以 `CREATE_NO_WINDOW` 无窗子进程运行硬件探测并在子进程内调用 `SetErrorMode(SEM_NOGPFAULTERRORBOX)`
//!   抑制系统崩溃弹窗；父进程并行读取 stdout/stderr（防管道缓冲死锁）并设 15 秒超时上限；
//! - 只有子进程以真实原生崩溃退出码（如 `0xC0000094`、Unix 信号）异常中止时才落盘 `hw_codec_guard.json`
//!   并触发持久熔断；超时、启动失败、输出非法等临时失败仅在当前进程内临时降级且绝不写盘，
//!   下次启动自动重试，同时兼容自动清理历史「`exit_code: null` / `0`」错误落盘的旧熔断文件。
//!
//! @author kongweiguang

#[path = "probe_subprocess.rs"]
mod subprocess;

use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::Duration,
};
use subprocess::{SubprocessProbeFailure, run_probe_subprocess};

use tracing::{info, warn};

use crate::codec::{
    hw_guard::{
        HardwareCodecFaultRecord, HardwareCodecGuardState, clear_driver_fault_record,
        current_gpu_driver_fingerprint, current_unix_secs, format_exit_code_hex,
        in_memory_driver_fault_record, is_genuine_native_crash_exit_code,
        is_hardware_codec_disabled_by_cli, is_hardware_codec_disabled_by_env,
        is_hardware_codec_user_enabled, load_driver_fault_record,
        platform_supports_hardware_codecs, save_driver_fault_record,
        set_hardware_codec_driver_fault, should_reuse_driver_fault_record,
    },
    probe::{CodecProbeReport, probe_local_codecs_with_stages, software_only_codec_probe_report},
    probe_admission::update_admitted_native_nvenc_codecs_from_report,
};

/// 命令行首参标志：将当前二进制切换为短生命周期硬件编解码隔离探针子进程模式。
pub const CODEC_PROBE_CLI_FLAG: &str = "--probe-codecs";

/// 传递给探针子进程的防递归环境变量标识。
pub const CODEC_PROBE_CHILD_ENV_VAR: &str = "NNDESK_CODEC_PROBE_CHILD";

/// 探针子进程 stderr 阶段标记前缀（用于在硬件异常瞬间精准定位故障阶段）。
pub const CODEC_PROBE_STAGE_PREFIX: &str = "NNDESK_PROBE_STAGE:";

/// 隔离探针子进程默认超时预算（正常机器 30~300ms 完成，15s 兜底慢驱动初始化与临时卡顿）。
pub const DEFAULT_CODEC_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// 隔离硬件编解码探测结果，同时承载最终可用报告、护盾运行态及是否本次首次触发自动熔断。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IsolatedCodecProbeOutcome {
    pub report: CodecProbeReport,
    pub guard_state: HardwareCodecGuardState,
    /// `true` 表示本次启动/重测中刚捕获到新的显卡驱动崩溃并落盘熔断，供 UI 做单次温和提示。
    pub freshly_tripped_fault: bool,
}

pub use super::probe_deferred::{DeferredCodecProbeOutcome, publish_deferred_codec_probe_outcome};

/// 构造无副作用结果；全局发布统一由 `publish_deferred_codec_probe_outcome` 完成。
fn finish_outcome(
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
fn finish_successful_outcome(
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

/// 纯函数判断命令行参数是否命中 `<exe> --probe-codecs` 隔离探针子进程入口。
pub fn is_codec_probe_child_args<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut it = args.into_iter();
    let _exe = it.next();
    it.next()
        .is_some_and(|arg| arg.as_ref() == CODEC_PROBE_CLI_FLAG)
}

/// 从探针子进程 `stderr` 文本中提取最后一条 `NNDESK_PROBE_STAGE:<stage>` 阶段名。
pub fn parse_last_probe_stage(stderr_text: &str) -> String {
    stderr_text
        .lines()
        .rev()
        .find_map(|line| {
            line.trim()
                .strip_prefix(CODEC_PROBE_STAGE_PREFIX)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "startup_init".to_owned())
}

/// 供 `nndesk-desktop` / `nndesk-host` 的 `main.rs` 顶部调用的早退入口：
/// - 命中 `--probe-codecs` 时在当前隔离进程内完成硬件探测、将 JSON 输出至 stdout 并返回 `Some(ExitCode::SUCCESS)`；
/// - 常规启动时零开销返回 `None`。
pub fn maybe_run_codec_probe_child_from_args() -> Option<ExitCode> {
    if !is_codec_probe_child_args(env::args()) {
        return None;
    }
    suppress_native_crash_dialogs();
    // 直接 CLI 调用也遵循同一短路顺序；不支持平台不得清理或扫描驱动状态、不得进入任何硬件后端。
    let early = try_short_circuit_isolated_probe_for_platform(
        is_hardware_codec_disabled_by_env(),
        is_hardware_codec_disabled_by_cli(),
        is_hardware_codec_user_enabled(),
        platform_supports_hardware_codecs(),
    );
    let report = if let Some(outcome) = early {
        update_admitted_native_nvenc_codecs_from_report(&outcome.report);
        outcome.report
    } else {
        // 子进程只负责探测真实硬件，清除可能残留的进程内熔断位。
        set_hardware_codec_driver_fault(None);
        probe_local_codecs_with_stages(|stage| {
            let mut err = io::stderr().lock();
            let _ = writeln!(err, "{CODEC_PROBE_STAGE_PREFIX}{stage}");
            let _ = err.flush();
        })
    };
    match serde_json::to_string(&report) {
        Ok(json) => {
            let mut out = io::stdout().lock();
            if out.write_all(json.as_bytes()).is_ok() && out.flush().is_ok() {
                Some(ExitCode::SUCCESS)
            } else {
                Some(ExitCode::FAILURE)
            }
        }
        Err(_) => Some(ExitCode::FAILURE),
    }
}

/// 供无返回值 `fn main()` 组合根一行接入的便捷入口：命中 `--probe-codecs` 时执行完探测后直接退出。
pub fn run_codec_probe_child_and_exit_if_matched() {
    if let Some(code) = maybe_run_codec_probe_child_from_args() {
        let raw = if code == ExitCode::SUCCESS { 0 } else { 1 };
        std::process::exit(raw);
    }
}

/// 在 Windows 探针子进程内关闭系统错误与 GP 故障弹窗，避免老驱动崩溃时 WER 挂起或弹窗打扰用户。
fn suppress_native_crash_dialogs() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Diagnostics::Debug::{
            SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
        };
        // SAFETY: 仅修改当前隔离探针子进程的错误提示模式，不影响父进程与其他进程。
        unsafe {
            let _ = SetErrorMode(
                SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX,
            );
        }
    }
}

/// 执行隔离探测并立即发布，保持既有调用方语义。
pub fn probe_local_codecs_isolated(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> IsolatedCodecProbeOutcome {
    publish_deferred_codec_probe_outcome(probe_local_codecs_isolated_deferred(
        state_dir,
        force_reprobe,
    ))
}

/// 执行隔离探测但不发布全局状态，供需要代次门控的 Host 组合根使用。
pub fn probe_local_codecs_isolated_deferred(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> DeferredCodecProbeOutcome {
    #[cfg(windows)]
    {
        let current_exe = env::current_exe().ok();
        probe_local_codecs_isolated_deferred_with_executable(
            current_exe.as_deref(),
            &[CODEC_PROBE_CLI_FLAG],
            state_dir,
            force_reprobe,
            DEFAULT_CODEC_PROBE_TIMEOUT,
        )
    }
    #[cfg(not(windows))]
    {
        probe_local_codecs_in_process_guarded(state_dir, force_reprobe)
    }
}

/// 非 Windows 平台默认进程内策略守卫探测（仍统一尊重 ENV / CLI / 用户偏好 / 熔断清除逻辑）。
#[cfg(not(windows))]
fn probe_local_codecs_in_process_guarded(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> DeferredCodecProbeOutcome {
    if let Some(early) = evaluate_policy_short_circuit(state_dir, force_reprobe) {
        return early;
    }
    let report = probe_local_codecs_with_stages(|_| {});
    let guard_state = guard_state_from_report(&report, platform_supports_hardware_codecs());
    finish_successful_outcome(report, guard_state, state_dir)
}

/// 使用显式指定的探针子进程可执行文件与参数执行完整跨进程隔离探测（供 Windows 生产路径与跨平台故障仿真测试共用）。
///
/// 闭环语义：
/// 1. 优先校验 `NNDESK_DISABLE_HW_CODEC` / `--disable-hw-codec` / 用户关闭开关 -> 0ms 返回软编解；
/// 2. 非强制重测时校验 `hw_codec_guard.json`：仅真实原生崩溃且 GPU 驱动指纹一致才复用熔断；
///    历史非崩溃旧记录（`exit_code: null`/`0`/普通错误）或指纹变更均自动删除旧文件并继续正常探测；
/// 3. 拉起无窗口隔离探针子进程并设超时上限：成功才清除旧熔断并返回实测报告；
///    真实原生崩溃则落盘熔断并置位驱动异常护盾；临时失败仅置位进程内临时门控，绝不写盘且保留既有有效崩溃记录。
pub fn probe_local_codecs_isolated_with_executable(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
) -> IsolatedCodecProbeOutcome {
    publish_deferred_codec_probe_outcome(probe_local_codecs_isolated_deferred_with_executable(
        executable,
        probe_args,
        state_dir,
        force_reprobe,
        timeout,
    ))
}

/// 供跨平台回归测试注入目标平台能力；生产调用方应使用上述编译期平台入口。
/// 该隐藏接口让 Windows 测试也能证明 `platform_supported = false` 在子进程启动前返回。
#[doc(hidden)]
pub fn probe_local_codecs_isolated_with_executable_for_platform(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
    platform_supported: bool,
) -> IsolatedCodecProbeOutcome {
    publish_deferred_codec_probe_outcome(
        probe_local_codecs_isolated_deferred_with_executable_and_platform(
            executable,
            probe_args,
            state_dir,
            force_reprobe,
            timeout,
            platform_supported,
        ),
    )
}

/// 可延迟发布的显式可执行文件探测实现，默认使用当前编译目标的平台能力。
fn probe_local_codecs_isolated_deferred_with_executable(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
) -> DeferredCodecProbeOutcome {
    probe_local_codecs_isolated_deferred_with_executable_and_platform(
        executable,
        probe_args,
        state_dir,
        force_reprobe,
        timeout,
        platform_supports_hardware_codecs(),
    )
}

/// 带显式平台能力的探测实现；短路判定必须位于指纹读取、熔断文件访问和子进程创建之前。
fn probe_local_codecs_isolated_deferred_with_executable_and_platform(
    executable: Option<&Path>,
    probe_args: &[&str],
    state_dir: Option<&Path>,
    force_reprobe: bool,
    timeout: Duration,
    platform_supported: bool,
) -> DeferredCodecProbeOutcome {
    if let Some(early) =
        evaluate_policy_short_circuit_for_platform(state_dir, force_reprobe, platform_supported)
    {
        return early;
    }

    let current_fp = current_gpu_driver_fingerprint();
    // 强制重测前先快照既有有效崩溃熔断记录；替换探针成功前绝不删除文件，临时失败时原样保留保护。
    // 同时保留进程内已生效但可能因落盘失败而不在磁盘上的有效熔断记录。
    let prior_valid_crash_guard = if force_reprobe {
        let in_memory_prior = in_memory_driver_fault_record()
            .filter(|saved| should_reuse_driver_fault_record(saved, &current_fp));
        let disk_prior = match state_dir.and_then(load_driver_fault_record) {
            Some(saved) if should_reuse_driver_fault_record(&saved, &current_fp) => Some(saved),
            Some(_) => {
                if let Some(dir) = state_dir {
                    clear_driver_fault_record(dir);
                }
                None
            }
            None => None,
        };
        in_memory_prior.or(disk_prior)
    } else {
        None
    };

    // 防止误在探针子进程内嵌套拉起子进程导致无限递归。
    if env::var_os(CODEC_PROBE_CHILD_ENV_VAR).is_some() {
        let report = probe_local_codecs_with_stages(|_| {});
        let guard_state = guard_state_from_report(&report, platform_supported);
        return finish_outcome(report, guard_state, false);
    }

    let probe_result = match executable {
        Some(exe) => run_probe_subprocess(exe, probe_args, timeout),
        None => Err(SubprocessProbeFailure {
            exit_code: None,
            stage: "resolve_probe_executable".to_owned(),
            reason: "无法定位当前可执行文件路径以启动隔离探针".to_owned(),
        }),
    };

    match probe_result {
        Ok(report) => {
            let guard_state = guard_state_from_report(&report, platform_supported);
            info!(
                hw_encoder = report.has_hardware_encoder(),
                hw_decoder = report.has_hardware_decoder(),
                "跨进程硬件编解码隔离探针完成"
            );
            finish_successful_outcome(report, guard_state, state_dir)
        }
        Err(failure) => {
            if is_genuine_native_crash_exit_code(failure.exit_code) {
                let fault = HardwareCodecFaultRecord {
                    exit_code: failure.exit_code,
                    exit_code_hex: failure.exit_code.map(format_exit_code_hex),
                    stage: failure.stage,
                    reason: failure.reason,
                    gpu_fingerprint: current_fp,
                    recorded_at_unix: current_unix_secs(),
                };
                warn!(
                    exit_code = ?fault.exit_code_hex,
                    stage = %fault.stage,
                    reason = %fault.reason,
                    "硬件编解码隔离探针真实崩溃，已自动熔断并降级至 OpenH264 软件编解码"
                );
                if let Some(dir) = state_dir
                    && let Err(err) = save_driver_fault_record(dir, &fault)
                {
                    warn!("持久化显卡驱动异常熔断记录失败：{err}");
                }
                finish_outcome(
                    software_only_codec_probe_report(),
                    HardwareCodecGuardState::TrippedByDriverFault(fault),
                    true,
                )
            } else if let Some(prior) = prior_valid_crash_guard {
                warn!(stage = %failure.stage, reason = %failure.reason, "强制重测探针临时失败，保留既有有效显卡驱动崩溃熔断保护");
                finish_outcome(
                    software_only_codec_probe_report(),
                    HardwareCodecGuardState::TrippedByDriverFault(prior),
                    false,
                )
            } else {
                warn!(stage = %failure.stage, reason = %failure.reason, "硬件编解码隔离探针临时失败，仅进程内降级至 OpenH264 软件编解码（不落盘熔断）");
                let guard_state = HardwareCodecGuardState::ProbeUnavailable {
                    stage: failure.stage,
                    reason: failure.reason,
                };
                finish_outcome(software_only_codec_probe_report(), guard_state, false)
            }
        }
    }
}

/// 统一执行外部禁用、用户关闭与同指纹历史熔断短路判定；命中时 0ms 返回软编解结果。
#[cfg(not(windows))]
fn evaluate_policy_short_circuit(
    state_dir: Option<&Path>,
    force_reprobe: bool,
) -> Option<DeferredCodecProbeOutcome> {
    evaluate_policy_short_circuit_for_platform(
        state_dir,
        force_reprobe,
        platform_supports_hardware_codecs(),
    )
}

/// 带显式平台能力的短路判定，保持生产路径与跨平台测试完全一致。
fn evaluate_policy_short_circuit_for_platform(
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
fn guard_state_from_report(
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
