//! Windows 虚拟显示器（MttVDD）与虚拟音频（Steam WHQL / VB-Cable）只读健康探测与受控运维模块。
//!
//! 设计原则与安全约束：
//! - **只读探测无副作用**：`probe_driver_health()` 严格基于在线 IddCx 管道/PnP 设备接口与成对虚拟声卡枚举，
//!   绝不以磁盘残留配置文件猜测虚拟屏可用性，也不把单边虚拟扬声器误报为虚拟麦克风；
//! - **跨语言安全 ACL**：为 `C:\VirtualDisplayDriver` 授权本地用户读写时统一使用内置 SID `*S-1-5-32-545`
//!   （`BUILTIN\Users`），避免中/英/日文 Windows 组名本地化差异导致授权失败；
//! - **托管标记防误删**：仅在安装时写入 `.nndesk-managed-vdd.json` 标记，卸载时严格核验该标记与合法 `oem<N>.inf`，
//!   绝不误删用户自行安装的第三方虚拟屏驱动；
//! - **受控 UAC 提权白名单**：桌面普通用户态仅允许通过 `DriverSetupAction` 枚举白名单参数
//!   （`--setup-vdd` / `--setup-steam-audio`）拉起同目录 `nndesk-host.exe`，杜绝任意命令注入；
//! - **跨平台安全编译**：非 Windows 平台返回清晰的只读平台不支持摘要，不破坏 macOS/Linux 构建与测试。
//!
//! @author kongweiguang

mod discovery;
mod elevated_diag;
mod health;
#[cfg(windows)]
mod win_audio;
#[cfg(windows)]
mod win_elevate;
#[cfg(windows)]
mod win_vdd;

use std::path::{Path, PathBuf};

pub use discovery::{
    find_bundled_vdd_dir, find_bundled_vdd_dir_near, find_inf_files_in_dir,
    find_oem_inf_in_pnputil_enum, find_steam_audio_driver_infs, find_steam_audio_driver_infs_in,
    find_steam_audio_driver_infs_in_roots, is_valid_inf_filename, is_valid_oem_inf_name,
    parse_inf_catalog_filename, parse_inf_root_hardware_id, parse_published_oem_inf,
    resolve_host_exe_path_from, should_disable_idle_mtt_for_setup,
};
pub use elevated_diag::{
    DriverSetupAction, ElevatedOpDiagnostic, ExplorerElevatedTrampolineResult,
    elevated_op_diagnostic_path, extract_matching_elevated_error, format_elevated_setup_exit_error,
    parse_explorer_elevated_trampoline_result, write_elevated_op_diagnostic,
    write_elevated_op_diagnostic_to_path,
};
pub use health::{
    DetectedVirtualDisplayDriver, DriverHealthProbeInputs, DriverHealthReport, ManagedVddMarker,
    VirtualAudioDriverHealth, VirtualDisplayDriverHealth, summarize_driver_health,
};

use crate::error::InfraError;

/// VB-Audio Virtual Cable 官方安全 HTTPS 下载页面（仅用于打开浏览器引导，不在应用内下载未签名二进制）。
pub const VB_CABLE_OFFICIAL_URL: &str = "https://vb-audio.com/Cable/";

/// Virtual Display Driver (MttVDD) 官方安全 HTTPS 发布页面（无随包驱动时引导用户前往官方获取）。
pub const MTT_VDD_OFFICIAL_URL: &str =
    "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest";

/// 随管理员安装包附带的虚拟显示器驱动相对目录（`{exe_dir}\drivers\vdd`）。
pub const BUNDLED_VDD_RELATIVE_DIR: &str = "drivers/vdd";

/// MttVDD 默认配置与托管标记根目录。
pub const MTT_VDD_CONFIG_DIR: &str = r"C:\VirtualDisplayDriver";

/// MttVDD 官方 INF 定义的默认 Root 枚举硬件 ID。
pub const MTT_VDD_DEFAULT_HARDWARE_ID: &str = r"Root\MttVDD";

/// NNDesk 托管安装的虚拟显示器驱动标记文件名（用于卸载时安全识别，防止误删用户自有驱动）。
pub const NNDESK_MANAGED_VDD_MARKER_FILENAME: &str = ".nndesk-managed-vdd.json";

/// Windows 本地内置 Users 组通用 SID（跨所有系统语言一致）。
pub const BUILTIN_USERS_SID: &str = "*S-1-5-32-545";

/// 受控提权运维白名单参数：安装或修复随包虚拟显示器驱动并配置目录权限。
pub const HOST_SETUP_VDD_ARG: &str = "--setup-vdd";

/// 受控提权运维白名单参数：启用本机 Steam 官方 WHQL 虚拟音频驱动。
pub const HOST_SETUP_STEAM_AUDIO_ARG: &str = "--setup-steam-audio";

/// 受控提权运维白名单参数：安装/更新并启动 NNDesk Windows 后台系统服务。
pub const HOST_INSTALL_SERVICE_ARG: &str = "--install-service";

/// 受控提权运维白名单参数：停止并卸载 NNDesk Windows 后台系统服务。
pub const HOST_UNINSTALL_SERVICE_ARG: &str = "--uninstall-service";

/// 托管标记文件当前 schema 版本号。
pub const MANAGED_VDD_MARKER_SCHEMA_VERSION: u32 = 1;

/// UAC 提权子进程向父进程回传最近一次运维诊断结果的文件名（位于 `%ProgramData%\nnDesk\`）。
pub const ELEVATED_OP_DIAGNOSTIC_FILENAME: &str = "last-elevated-op.json";

/// 机器级系统服务数据目录（`%ProgramData%\nnDesk\host`）的 SDDL：
/// 接管 Owner 为内置 `Administrators`，阻断继承并仅授予 `SYSTEM` + `Administrators` 完全控制。
pub const SERVICE_DATA_DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// 提权诊断根目录（`%ProgramData%\nnDesk`）的 SDDL：
/// 接管 Owner 为内置 `Administrators`，对 `BUILTIN\Users` 仅授予根目录读/遍历与直接文件非传播只读（`OINP`），
/// 保证普通用户可读取诊断文件且绝不向子目录（如 `host\` 或未来未受保护子目录）传播任何 `BU` 继承 ACE。
pub const ELEVATED_DIAG_DIR_SDDL: &str =
    "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OINP;FR;;;BU)(A;;FRFX;;;BU)";

/// 判断指定服务数据目录是否位于标准 `nnDesk\host` 双层布局下，需要先行加固父目录 `nnDesk`。
///
/// 设计原因：当服务安装或运行体先于 `write_elevated_op_diagnostic` 执行，或用户预先创建并锁死了
/// `%ProgramData%\nnDesk` 时，若不先以 `ELEVATED_DIAG_DIR_SDDL` 完成两步 Owner+DACL 接管，
/// 创建或校验 `host` 子目录可能被拒；统一按 `\` 与 `/` 切分以保证跨平台单测语义一致。
pub fn should_harden_service_parent_dir(dir: &Path) -> bool {
    let raw = dir.to_string_lossy();
    let mut segments = raw
        .split(['\\', '/'])
        .filter(|segment| !segment.is_empty())
        .rev();
    let Some(leaf) = segments.next() else {
        return false;
    };
    let Some(parent_leaf) = segments.next() else {
        return false;
    };
    leaf.eq_ignore_ascii_case("host") && parent_leaf.eq_ignore_ascii_case("nndesk")
}

/// 只读探测当前宿主机虚拟显示器与虚拟音频驱动健康状态。
///
/// 非 Windows 平台返回清晰的 `UnsupportedPlatform` 只读摘要。
pub fn probe_driver_health() -> DriverHealthReport {
    #[cfg(windows)]
    {
        use crate::platform::{
            virtual_display::rank_usable_virtual_adapters,
            virtual_display_win::{
                enumerate_host_display_adapters, is_windows_virtual_adapter_usable,
                probe_online_idd_interfaces,
            },
            win_audio_endpoint::enumerate_paired_virtual_mics,
        };

        let online_interfaces = probe_online_idd_interfaces();
        let usable_display_drivers: Vec<(String, String)> = enumerate_host_display_adapters()
            .ok()
            .map(|adapters| {
                let mut seen = Vec::new();
                for (_, adapter) in
                    rank_usable_virtual_adapters(&adapters, is_windows_virtual_adapter_usable)
                {
                    if let Some(kind) = adapter.detected_virtual_driver {
                        let id = kind.stable_id().to_owned();
                        if !seen.iter().any(|(existing_id, _)| existing_id == &id) {
                            seen.push((id, kind.display_name().to_owned()));
                        }
                    }
                }
                seen
            })
            .unwrap_or_default();
        let usable_display_driver_name =
            usable_display_drivers.first().map(|(_, name)| name.clone());
        let mtt_config_dir_writable = if (online_interfaces.mtt_vdd_pipe_online
            && !online_interfaces.mtt_vdd_pipe_access_denied)
            || (online_interfaces.mtt_vdd_pnp_ready
                && !online_interfaces.mtt_vdd_pipe_access_denied)
        {
            crate::platform::win_mtt_settings::mtt_vdd_config_is_ready(Path::new(
                crate::platform::win_idd_mtt::MTT_VDD_DEFAULT_XML_PATH,
            ))
        } else {
            false
        };
        let available_paired_virtual_mics = enumerate_paired_virtual_mics();
        let paired_virtual_mic = available_paired_virtual_mics.first().cloned();
        let steam_audio_infs = find_steam_audio_driver_infs();
        let bundled_vdd_dir = find_bundled_vdd_dir();
        let managed_vdd_installed = Path::new(MTT_VDD_CONFIG_DIR)
            .join(NNDESK_MANAGED_VDD_MARKER_FILENAME)
            .is_file();

        summarize_driver_health(DriverHealthProbeInputs {
            online_interfaces,
            usable_display_driver_name,
            usable_display_drivers,
            mtt_config_dir_writable,
            paired_virtual_mic,
            available_paired_virtual_mics,
            steam_audio_infs,
            bundled_vdd_dir,
            managed_vdd_installed,
        })
    }
    #[cfg(not(windows))]
    {
        DriverHealthReport {
            virtual_display: VirtualDisplayDriverHealth::UnsupportedPlatform {
                detail: "当前操作系统不支持 Windows 虚拟显示器驱动管理".to_owned(),
            },
            virtual_audio: VirtualAudioDriverHealth::UnsupportedPlatform {
                detail: "当前操作系统不支持 Windows 虚拟音频驱动自动启用".to_owned(),
            },
            bundled_vdd_available: false,
            bundled_vdd_dir: None,
            managed_vdd_installed: false,
            available_display_drivers: Vec::new(),
            available_audio_drivers: Vec::new(),
            steam_audio_available: false,
        }
    }
}

/// 安装或修复随包 MttVDD 虚拟显示器驱动：
/// 1. 校验 `driver_dir` 内 `.inf` 并调用 `pnputil /add-driver <inf> /install`；
/// 2. 创建 `C:\VirtualDisplayDriver` 并使用跨语言通用内置 SID `*S-1-5-32-545` 配置本地 Users 修改权限；
/// 3. 原子写入 `.nndesk-managed-vdd.json` 托管标记，供后续卸载时安全识别。
pub fn setup_bundled_vdd_driver(driver_dir: &Path) -> Result<String, InfraError> {
    if !driver_dir.is_dir() {
        return Err(InfraError::invalid_input(
            "driver_dir",
            format!("随包虚拟显示器驱动目录不存在：{}", driver_dir.display()),
        ));
    }
    let infs = find_inf_files_in_dir(driver_dir);
    let primary_inf = select_primary_vdd_inf(&infs).ok_or_else(|| {
        InfraError::invalid_input(
            "driver_dir",
            format!(
                "虚拟显示器驱动目录中未找到 .inf 安装文件：{}",
                driver_dir.display()
            ),
        )
    })?;

    #[cfg(windows)]
    {
        win_vdd::setup_bundled_vdd_driver_win(&primary_inf)
    }
    #[cfg(not(windows))]
    {
        let _ = primary_inf;
        Err(InfraError::Unsupported {
            feature: "windows_vdd_setup",
            reason: "当前非 Windows 平台，不支持安装 Windows 虚拟显示器驱动".to_owned(),
        })
    }
}

/// 安全卸载由 NNDesk 托管安装的 MttVDD 虚拟显示器驱动。
///
/// 安全红线：仅当 `C:\VirtualDisplayDriver\.nndesk-managed-vdd.json` 标记存在时才执行卸载，
/// 若不存在标记则视为用户自行安装的第三方驱动并安全跳过，绝不误删用户环境。
pub fn uninstall_managed_vdd_driver() -> Result<String, InfraError> {
    #[cfg(windows)]
    {
        win_vdd::uninstall_managed_vdd_driver_win()
    }
    #[cfg(not(windows))]
    {
        Err(InfraError::Unsupported {
            feature: "windows_vdd_uninstall",
            reason: "当前非 Windows 平台，不支持卸载 Windows 虚拟显示器驱动".to_owned(),
        })
    }
}

/// 通过 `newdev.dll!DiInstallDriverW`（参照 `ref/Sunshine/src/platform/windows/audio.cpp`）启用本机 Steam 官方 WHQL 虚拟音频驱动。
pub fn setup_steam_virtual_audio() -> Result<String, InfraError> {
    #[cfg(windows)]
    {
        win_audio::setup_steam_virtual_audio_win()
    }
    #[cfg(not(windows))]
    {
        Err(InfraError::Unsupported {
            feature: "windows_steam_audio_setup",
            reason: "当前非 Windows 平台，不支持启用 Steam WHQL 虚拟音频驱动".to_owned(),
        })
    }
}

/// 定位同目录 `nndesk-host.exe`，仅传入受控白名单参数（`--setup-vdd` / `--setup-steam-audio`），
/// 通过 Win32 `ShellExecuteExW("runas", ...)` 触发一次 UAC 提权执行并等待子进程退出。
pub fn launch_elevated_host_driver_setup(action: DriverSetupAction) -> Result<(), InfraError> {
    #[cfg(windows)]
    {
        win_elevate::launch_elevated_host_driver_setup_win(action)
    }
    #[cfg(not(windows))]
    {
        let _ = action;
        Err(InfraError::Unsupported {
            feature: "windows_elevated_driver_setup",
            reason: "当前非 Windows 平台，不支持 UAC 提权驱动运维".to_owned(),
        })
    }
}

/// 从驱动目录 `.inf` 列表中优先选择 MttVDD 主安装描述文件。
fn select_primary_vdd_inf(infs: &[PathBuf]) -> Option<PathBuf> {
    infs.iter()
        .find(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                let lower = name.to_ascii_lowercase();
                lower.contains("mttvdd") || lower.contains("vdd") || lower.contains("idd")
            })
        })
        .or_else(|| infs.first())
        .cloned()
}
