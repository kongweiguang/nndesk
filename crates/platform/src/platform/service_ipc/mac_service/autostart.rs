//! macOS LaunchAgent `.plist` 开机自启生成、解析、对账判定与原子读写适配器。
//!
//! 设计取舍：
//! - 路径计算、XML 转义/反转义、plist 渲染与对账判定保持纯函数，可在 Windows/Linux 宿主机 100% 离线单测。
//!
//! @author kongweiguang

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use nndesk_session_core::{
    AppError,
    ports::system::{AutoStartMode, AutoStartPort},
};

use crate::{
    error::InfraError,
    platform::{autostart_args_request_minimized, normalize_autostart_args_for_mode},
    storage::atomic::atomic_write_file,
};

/// macOS LaunchAgent 唯一服务标签（与桌面端 Bundle ID 对齐）。
pub const MAC_LAUNCH_AGENT_LABEL: &str = "com.kongweiguang.nndesk.desktop";

/// macOS LaunchAgent 配置文件名。
pub const MAC_LAUNCH_AGENT_FILENAME: &str = "com.kongweiguang.nndesk.desktop.plist";

/// 计算指定用户主目录下的 LaunchAgent `.plist` 完整路径（`~/Library/LaunchAgents/com.kongweiguang.nndesk.desktop.plist`）。
pub fn launch_agent_plist_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join("Library")
        .join("LaunchAgents")
        .join(MAC_LAUNCH_AGENT_FILENAME)
}

/// 对 XML 文本节点中的 5 个保留字符执行严格实体转义，避免含空格或特殊字符的路径破坏 `.plist` 结构。
pub fn escape_plist_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// 生成标准 Apple Property List 1.0 格式的 LaunchAgent 配置文件内容。
pub fn render_launch_agent_plist(
    label: &str,
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let trimmed_label = label.trim();
    if trimmed_label.is_empty() {
        return Err(InfraError::invalid_input(
            "label",
            "macOS LaunchAgent Label 不能为空",
        ));
    }
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut program_arguments = String::new();
    program_arguments.push_str(&format!(
        "        <string>{}</string>\n",
        escape_plist_xml(exe_str)
    ));
    for arg in args {
        program_arguments.push_str(&format!(
            "        <string>{}</string>\n",
            escape_plist_xml(arg)
        ));
    }

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{program_arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
        label = escape_plist_xml(trimmed_label),
    ))
}

/// 反转义 XML 文本节点中的标准实体引用（按单遍扫描避免二次解码 `&amp;lt;`）。
fn unescape_plist_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = &after_amp[..semi_idx];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after_amp[semi_idx + 1..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

/// 从 LaunchAgent `.plist` XML 中提取 `ProgramArguments` 字符串数组（纯函数，可跨平台离线测试）。
pub fn parse_launch_agent_program_arguments(xml: &str) -> Option<Vec<String>> {
    let key_pos = xml.find("<key>ProgramArguments</key>")?;
    let after_key = &xml[key_pos + "<key>ProgramArguments</key>".len()..];
    let array_start = after_key.find("<array>")?;
    let after_array = &after_key[array_start + "<array>".len()..];
    let array_end = after_array.find("</array>")?;
    let body = &after_array[..array_end];

    let mut args = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("<string>") {
        let after_open = &rest[start + "<string>".len()..];
        let end = after_open.find("</string>")?;
        args.push(unescape_plist_xml(&after_open[..end]));
        rest = &after_open[end + "</string>".len()..];
    }
    (!args.is_empty()).then_some(args)
}

/// 根据 LaunchAgent `.plist` 内容判定当前登记的自启模式（纯函数，可跨平台离线测试）。
pub fn classify_launch_agent_mode(xml: &str) -> AutoStartMode {
    let Some(argv) = parse_launch_agent_program_arguments(xml) else {
        return AutoStartMode::Disabled;
    };
    if autostart_args_request_minimized(&argv[1..]) {
        AutoStartMode::MinimizedToTray
    } else {
        AutoStartMode::Interactive
    }
}

/// 判断 macOS LaunchAgent `.plist` 是否需要按期望可执行文件与自启模式重写对账。
pub fn mac_launch_agent_needs_reconcile(
    xml: Option<&str>,
    expected_exe: &Path,
    desired: AutoStartMode,
) -> bool {
    mac_launch_agent_needs_reconcile_with_args(xml, expected_exe, &[], desired)
}

/// 带基础自定义参数的 macOS LaunchAgent 对账判定。
fn mac_launch_agent_needs_reconcile_with_args(
    xml: Option<&str>,
    expected_exe: &Path,
    base_args: &[String],
    desired: AutoStartMode,
) -> bool {
    if !desired.is_enabled() {
        return xml.is_some();
    }
    let Some(xml) = xml else {
        return true;
    };
    let Some(expected_exe_str) = expected_exe.to_str() else {
        return true;
    };
    let Some(argv) = parse_launch_agent_program_arguments(xml) else {
        return true;
    };
    let expected_args = normalize_autostart_args_for_mode(base_args, desired);
    !(argv[0] == expected_exe_str && argv[1..] == expected_args[..])
}

/// macOS LaunchAgent 开机自启适配器，通过原子读写 `~/Library/LaunchAgents/com.kongweiguang.nndesk.desktop.plist` 生效。
#[derive(Clone, Debug, Default)]
pub struct MacAutoStart {
    plist_path_override: Option<PathBuf>,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl MacAutoStart {
    /// 构造默认 macOS LaunchAgent 适配器（自动解析当前用户主目录与当前可执行文件路径）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用显式路径与启动参数构造适配器（供跨平台临时目录集成测试使用，绝不触碰真实 `~/Library/LaunchAgents`）。
    pub fn with_paths(
        plist_path: impl Into<PathBuf>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            plist_path_override: Some(plist_path.into()),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// 解析目标 `.plist` 文件路径。
    fn resolve_plist_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.plist_path_override {
            return Ok(path.clone());
        }
        let home = dirs::home_dir().ok_or_else(|| {
            InfraError::invalid_input("home_dir", "无法定位当前用户主目录以配置 macOS LaunchAgent")
        })?;
        Ok(launch_agent_plist_path(&home))
    }

    /// 解析写入 `.plist` 的可执行文件路径。
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.executable_path_override {
            return Ok(path.clone());
        }
        std::env::current_exe().map_err(|err| InfraError::storage_io("获取当前可执行文件路径", err))
    }
}

impl MacAutoStart {
    /// 读取目标 LaunchAgent `.plist` 文件文本；文件不存在时返回 `Ok(None)`。
    fn read_plist_optional(&self) -> Result<Option<String>, AppError> {
        let path = self.resolve_plist_path().map_err(AppError::from)?;
        match fs::read_to_string(&path) {
            Ok(content) => Ok(Some(content)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "读取 macOS LaunchAgent 配置",
                err,
            ))),
        }
    }

    /// 以指定参数列表原子写入 LaunchAgent `.plist`，或幂等删除并在真实 macOS 上通知 launchd 卸载。
    fn write_or_remove_plist(&self, args: Option<&[String]>) -> Result<(), AppError> {
        let plist_path = self.resolve_plist_path().map_err(AppError::from)?;
        if let Some(args) = args {
            let exe = self.resolve_executable_path().map_err(AppError::from)?;
            let xml = render_launch_agent_plist(MAC_LAUNCH_AGENT_LABEL, &exe, args)
                .map_err(AppError::from)?;
            atomic_write_file(&plist_path, xml.as_bytes()).map_err(AppError::from)?;
        } else {
            match fs::remove_file(&plist_path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(AppError::from(InfraError::storage_io(
                        "移除 macOS LaunchAgent 配置文件",
                        err,
                    )));
                }
            }
            // 仅在操作真实用户 LaunchAgents 目录时同步通知 launchd 卸载，避免临时目录集成测试触碰系统服务。
            #[cfg(target_os = "macos")]
            if self.plist_path_override.is_none() {
                let uid = unsafe { libc::geteuid() };
                let domain_target = format!("gui/{uid}/{MAC_LAUNCH_AGENT_LABEL}");
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &domain_target])
                    .status();
            }
        }
        Ok(())
    }
}

impl AutoStartPort for MacAutoStart {
    /// 检查 LaunchAgent `.plist` 文件是否已存在且为常规文件。
    fn is_enabled(&self) -> Result<bool, AppError> {
        let path = self.resolve_plist_path().map_err(AppError::from)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "读取 macOS LaunchAgent 状态",
                err,
            ))),
        }
    }

    /// 开启时保留 `self.args` 原样原子写入 LaunchAgent `.plist`；关闭时幂等删除目标 `.plist` 文件。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        if enabled {
            self.write_or_remove_plist(Some(&self.args))
        } else {
            self.write_or_remove_plist(None)
        }
    }

    /// 读取并解析 LaunchAgent `.plist` 的 `ProgramArguments` 以判定当前自启模式。
    fn current_mode(&self) -> Result<AutoStartMode, AppError> {
        let Some(xml) = self.read_plist_optional()? else {
            return Ok(AutoStartMode::Disabled);
        };
        Ok(classify_launch_agent_mode(&xml))
    }

    /// 按目标模式规范化静默启动参数并原子写入或移除 LaunchAgent `.plist`。
    fn set_mode(&self, mode: AutoStartMode) -> Result<(), AppError> {
        if mode.is_enabled() {
            let args = normalize_autostart_args_for_mode(&self.args, mode);
            self.write_or_remove_plist(Some(&args))
        } else {
            self.write_or_remove_plist(None)
        }
    }

    /// 校验 LaunchAgent `.plist` 的可执行文件路径与参数是否与期望模式完全一致。
    fn needs_reconcile(&self, desired: AutoStartMode) -> Result<bool, AppError> {
        let xml = self.read_plist_optional()?;
        let exe = self.resolve_executable_path().map_err(AppError::from)?;
        Ok(mac_launch_agent_needs_reconcile_with_args(
            xml.as_deref(),
            &exe,
            &self.args,
            desired,
        ))
    }
}
