//! Windows 随包 MttVDD 驱动安装、跨语言目录 ACL 配置与托管标记安全卸载实现。
//!
//! @author kongweiguang

use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

use chrono::Utc;

use super::{
    BUILTIN_USERS_SID, MANAGED_VDD_MARKER_SCHEMA_VERSION, MTT_VDD_CONFIG_DIR,
    MTT_VDD_DEFAULT_HARDWARE_ID, ManagedVddMarker, NNDESK_MANAGED_VDD_MARKER_FILENAME,
    find_oem_inf_in_pnputil_enum, is_valid_inf_filename, is_valid_oem_inf_name,
    parse_inf_catalog_filename, parse_inf_root_hardware_id, parse_published_oem_inf,
    should_disable_idle_mtt_for_setup,
};
use crate::{
    error::InfraError,
    platform::{
        win_driver_pnp::{
            ensure_root_vdd_device_installed, remove_root_vdd_devices,
            trust_catalog_signer_certificate,
        },
        win_idd_mtt::probe_primary_hardware_encode_gpu,
        win_mtt_pnp::{MttVddPnpPort, MttVddPnpState, WindowsMttVddPnpPort},
        win_mtt_settings::initialize_mtt_vdd_settings_idle,
        win_power_win32::is_current_process_elevated,
    },
    storage::atomic::atomic_write_file,
};

/// `CREATE_NO_WINDOW` 标志：运行 `pnputil` / `icacls` 时静默隐藏控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// `pnputil` 成功但提示可能需要重启的退出码（`ERROR_SUCCESS_REBOOT_REQUIRED`）。
const EXIT_REBOOT_REQUIRED: i32 = 3010;
/// `pnputil` 驱动包已存在且最新时的退出码（`ERROR_NO_MORE_ITEMS`）。
const EXIT_NO_MORE_ITEMS: i32 = 259;

/// 拼接 `%SystemRoot%\System32\<tool>` 绝对路径（缺省回退 `C:\Windows`），防止提权路径受 `PATH` 劫持。
fn system32_tool_path(tool_name: &str) -> PathBuf {
    let system_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    system_root.join("System32").join(tool_name)
}

/// 校验当前进程已具备管理员权限。
pub(super) fn ensure_elevated(action: &'static str, reason: &str) -> Result<(), InfraError> {
    let elevated = is_current_process_elevated()?;
    if !elevated {
        return Err(InfraError::PermissionDenied {
            action,
            reason: reason.to_owned(),
        });
    }
    Ok(())
}

/// 管理员提权安装随包 MttVDD 驱动并配置配置目录跨语言 ACL。
pub(super) fn setup_bundled_vdd_driver_win(inf_path: &Path) -> Result<String, InfraError> {
    ensure_elevated(
        "setup_bundled_vdd_driver",
        "安装虚拟显示器驱动与配置目录权限需要管理员权限",
    )?;

    let inf_text = fs::read_to_string(inf_path).unwrap_or_default();
    let hardware_id = parse_inf_root_hardware_id(&inf_text)
        .unwrap_or_else(|| MTT_VDD_DEFAULT_HARDWARE_ID.to_owned());

    // 1. 先准备 C:\VirtualDisplayDriver、跨语言 Users 写权限与默认 vdd_settings.xml（若尚不存在），
    // 确保 Root\MttVDD 首次加载时立即读到合法配置并启动控制管道，同时绝不覆盖用户既有配置。
    let config_dir = Path::new(MTT_VDD_CONFIG_DIR);
    fs::create_dir_all(config_dir)
        .map_err(|err| InfraError::storage_io("创建 MttVDD 配置目录", err))?;

    let xml_path = config_dir.join("vdd_settings.xml");
    let bundled_template = inf_path
        .parent()
        .map(|dir| dir.join("vdd_settings.xml"))
        .filter(|path| path.is_file());
    let encode_gpu = probe_primary_hardware_encode_gpu();
    initialize_mtt_vdd_settings_idle(&xml_path, bundled_template.as_deref(), encode_gpu.as_ref())
        .map_err(|err| err.into_infra_error())?;

    let grant_spec = format!("{BUILTIN_USERS_SID}:(OI)(CI)M");
    let icacls_path = system32_tool_path("icacls.exe");
    let acl_output = Command::new(&icacls_path)
        .args([MTT_VDD_CONFIG_DIR, "/grant", &grant_spec, "/T", "/C"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| InfraError::VirtualDisplay {
            reason: format!("执行 {} 配置目录权限失败：{err}", icacls_path.display()),
        })?;
    if !acl_output.status.success() {
        let acl_diag = format!(
            "{} {}",
            String::from_utf8_lossy(&acl_output.stdout).trim(),
            String::from_utf8_lossy(&acl_output.stderr).trim()
        );
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "配置 {MTT_VDD_CONFIG_DIR} Users 修改权限失败（退出码 {:?}）：{}",
                acl_output.status.code(),
                acl_diag.trim()
            ),
        });
    }

    // 2. 若随包携带 Authenticode 签名 .cat，先将叶级签名者证书登记至 LocalMachine\TrustedPublisher，
    // 避免静默安装（如 SignPath Foundation 签名）被 Windows 安全确认弹窗阻断。
    if let Some(cat_name) = parse_inf_catalog_filename(&inf_text)
        && let Some(cat_path) = inf_path.parent().map(|dir| dir.join(cat_name))
        && cat_path.is_file()
    {
        trust_catalog_signer_certificate(&cat_path)?;
    }

    // 3. 通过 pnputil 预置驱动包至 DriverStore 并获取发布名 oem<N>.inf。
    let pnputil_path = system32_tool_path("pnputil.exe");
    let output = Command::new(&pnputil_path)
        .arg("/add-driver")
        .arg(inf_path)
        .arg("/install")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| InfraError::VirtualDisplay {
            reason: format!("执行 {} 安装驱动失败：{err}", pnputil_path.display()),
        })?;

    let exit_code = output.status.code().unwrap_or(-1);
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if exit_code != 0 && exit_code != EXIT_REBOOT_REQUIRED && exit_code != EXIT_NO_MORE_ITEMS {
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "pnputil 安装虚拟显示器驱动失败（退出码 {exit_code}）：{}",
                combined.trim()
            ),
        });
    }

    // 4. 创建（若不存在）并绑定 Root\MttVDD PnP 设备节点，确保全新主机真正拉起 MttVDD.dll 与控制管道。
    let (created_devnode, pnp_reboot_required) =
        ensure_root_vdd_device_installed(inf_path, &hardware_id)?;

    let source_inf_name = inf_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("MttVDD.inf")
        .to_owned();
    let published_oem_inf = parse_published_oem_inf(&combined)
        .or_else(|| find_oem_inf_by_original_name(&source_inf_name));

    let marker = ManagedVddMarker {
        schema_version: MANAGED_VDD_MARKER_SCHEMA_VERSION,
        source_inf_name: source_inf_name.clone(),
        published_oem_inf: published_oem_inf.clone(),
        hardware_id: Some(hardware_id.clone()),
        installed_at_unix_ms: Utc::now().timestamp_millis(),
    };
    let marker_bytes =
        serde_json::to_vec_pretty(&marker).map_err(|err| InfraError::VirtualDisplay {
            reason: format!("序列化虚拟屏托管标记失败：{err}"),
        })?;
    let marker_path = config_dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
    atomic_write_file(&marker_path, &marker_bytes)?;

    // 空闲安装不以一屏幻影显示器干扰用户：存在其它活跃物理/非 MttVDD 输出时，
    // 将安装刚启用的 Root\MttVDD 置于 DICS_DISABLE，首次使用由 PnP 事务按需唤醒。
    let adapters =
        crate::virtual_display_win::enumerate_host_display_adapters().map_err(|err| {
            InfraError::VirtualDisplay {
                reason: format!("枚举宿主机显示输出以回收空闲 MttVDD 失败：{err}"),
            }
        })?;
    if should_disable_idle_mtt_for_setup(&adapters) {
        let pnp = WindowsMttVddPnpPort;
        if pnp
            .query_state(&hardware_id)
            .map_err(|err| err.into_infra_error())?
            == MttVddPnpState::Enabled
        {
            pnp.set_enabled(&hardware_id, false)
                .map_err(|err| err.into_infra_error())?;
        }
    }

    let reboot_hint = if exit_code == EXIT_REBOOT_REQUIRED || pnp_reboot_required {
        "（系统提示可能需要重启后生效）"
    } else {
        ""
    };
    let oem_hint = published_oem_inf
        .as_deref()
        .map(|oem| format!("（发布名 {oem}）"))
        .unwrap_or_default();
    let node_hint = if created_devnode {
        format!("、已创建 {hardware_id} 设备节点")
    } else {
        format!("、已更新 {hardware_id} 设备节点")
    };
    Ok(format!(
        "已安装虚拟显示器驱动 {source_inf_name}{oem_hint}{node_hint} 并配置 {MTT_VDD_CONFIG_DIR} 目录权限{reboot_hint}"
    ))
}

/// 严格核验托管标记后安全卸载由 NNDesk 安装的 MttVDD 驱动与设备节点。
pub(super) fn uninstall_managed_vdd_driver_win() -> Result<String, InfraError> {
    let config_dir = Path::new(MTT_VDD_CONFIG_DIR);
    let dir_meta = match fs::symlink_metadata(config_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(
                "未检测到 NNDesk 托管安装的虚拟显示器驱动标记，已跳过卸载以保护用户自有驱动"
                    .to_owned(),
            );
        }
        Err(err) => {
            return Err(InfraError::storage_io("检查 MttVDD 配置目录元数据", err));
        }
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(InfraError::CorruptConfiguration {
            path: config_dir.display().to_string(),
            reason: "检测到 MttVDD 配置目录为符号链接或非常规目录，已拒绝执行卸载".to_owned(),
        });
    }

    let marker_path = config_dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
    let marker_meta = match fs::symlink_metadata(&marker_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(
                "未检测到 NNDesk 托管安装的虚拟显示器驱动标记，已跳过卸载以保护用户自有驱动"
                    .to_owned(),
            );
        }
        Err(err) => {
            return Err(InfraError::storage_io("读取虚拟屏托管标记元数据", err));
        }
    };
    if marker_meta.file_type().is_symlink() || !marker_meta.file_type().is_file() {
        return Err(InfraError::CorruptConfiguration {
            path: marker_path.display().to_string(),
            reason: "检测到虚拟屏托管标记为符号链接或非常规文件，已拒绝执行卸载".to_owned(),
        });
    }

    ensure_elevated(
        "uninstall_managed_vdd_driver",
        "卸载托管虚拟显示器驱动需要管理员权限",
    )?;

    let raw = fs::read_to_string(&marker_path)
        .map_err(|err| InfraError::storage_io("读取虚拟屏托管标记文件", err))?;
    let marker: ManagedVddMarker =
        serde_json::from_str(&raw).map_err(|err| InfraError::CorruptConfiguration {
            path: marker_path.display().to_string(),
            reason: format!("解析虚拟屏托管标记失败：{err}"),
        })?;
    if !is_valid_inf_filename(&marker.source_inf_name) {
        return Err(InfraError::CorruptConfiguration {
            path: marker_path.display().to_string(),
            reason: format!(
                "虚拟屏托管标记中的源驱动文件名非法（{}），已拒绝卸载以保护系统驱动",
                marker.source_inf_name
            ),
        });
    }

    let hardware_id = marker
        .hardware_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or(MTT_VDD_DEFAULT_HARDWARE_ID);
    let removed_devices = remove_root_vdd_devices(hardware_id)?;

    let target_oem = marker
        .published_oem_inf
        .filter(|oem| is_valid_oem_inf_name(oem))
        .or_else(|| find_oem_inf_by_original_name(&marker.source_inf_name));

    let mut detail = if removed_devices > 0 {
        format!("已移除 {removed_devices} 个托管虚拟显示设备节点并清理标记")
    } else {
        String::from("已清理 NNDesk 虚拟屏托管标记")
    };
    if let Some(oem_inf) = target_oem {
        let pnputil_path = system32_tool_path("pnputil.exe");
        let output = Command::new(&pnputil_path)
            .args(["/delete-driver", &oem_inf, "/uninstall", "/force"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|err| InfraError::VirtualDisplay {
                reason: format!(
                    "执行 {} 卸载驱动 {oem_inf} 失败：{err}",
                    pnputil_path.display()
                ),
            })?;
        let exit_code = output.status.code().unwrap_or(-1);
        if exit_code != 0 && exit_code != EXIT_REBOOT_REQUIRED {
            let diag = format!(
                "{} {}",
                String::from_utf8_lossy(&output.stdout).trim(),
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Err(InfraError::VirtualDisplay {
                reason: format!(
                    "卸载托管虚拟显示器驱动 {oem_inf} 失败（退出码 {exit_code}）：{}",
                    diag.trim()
                ),
            });
        }
        detail = format!(
            "已卸载 NNDesk 托管虚拟显示器驱动 {oem_inf}（移除 {removed_devices} 个设备节点）"
        );
    }

    match fs::remove_file(&marker_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(InfraError::storage_io("清理虚拟屏托管标记文件", err)),
    }
    Ok(detail)
}

/// 当标记中缺少缓存的 `oem<N>.inf` 时，回退查询 `pnputil /enum-drivers` 按精确源 `.inf` 文件名 token 匹配发布名。
fn find_oem_inf_by_original_name(source_inf_name: &str) -> Option<String> {
    if !is_valid_inf_filename(source_inf_name) {
        return None;
    }
    let output = Command::new(system32_tool_path("pnputil.exe"))
        .arg("/enum-drivers")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    find_oem_inf_in_pnputil_enum(&stdout, source_inf_name)
}
