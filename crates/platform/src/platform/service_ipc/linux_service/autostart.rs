//! Linux XDG Autostart `.desktop` 与 `systemd --user` 单元生成、解析、对账及自启适配器。
//!
//! 设计取舍：
//! - XDG `.desktop` 参数转义/解析、`systemd --user` 单元渲染与对账逻辑均无 `cfg` 门控，支持跨平台离线单测。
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

use super::read_non_empty_env;

/// XDG Autostart 桌面入口文件名（写入 `~/.config/autostart/nndesk.desktop`）。
pub const LINUX_AUTOSTART_DESKTOP_FILENAME: &str = "nndesk.desktop";

/// `systemd --user` 被控端用户服务单元文件名。
pub const LINUX_SYSTEMD_UNIT_FILENAME: &str = "nndesk-host.service";

/// 计算 XDG Autostart `.desktop` 文件路径：优先遵循非空 `XDG_CONFIG_HOME`，否则回落 `~/.config/autostart/nndesk.desktop`。
pub fn xdg_autostart_desktop_path(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    resolve_xdg_config_root(xdg_config_home, home_dir)
        .join("autostart")
        .join(LINUX_AUTOSTART_DESKTOP_FILENAME)
}

/// 计算 `systemd --user` 服务单元文件路径（`~/.config/systemd/user/nndesk-host.service`）。
pub fn systemd_user_unit_path(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    resolve_xdg_config_root(xdg_config_home, home_dir)
        .join("systemd")
        .join("user")
        .join(LINUX_SYSTEMD_UNIT_FILENAME)
}

/// 按 XDG Base Directory 规范解析用户配置根目录。
fn resolve_xdg_config_root(xdg_config_home: Option<&Path>, home_dir: &Path) -> PathBuf {
    match xdg_config_home {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => home_dir.join(".config"),
    }
}

/// 按 FreeDesktop Desktop Entry 规范转义 `Exec=` 单个参数，防止空格、`%` 字段码与壳特殊字符注入。
pub fn escape_desktop_exec_arg(arg: &str) -> String {
    let pct_escaped = arg.replace('%', "%%");
    let needs_quoting = pct_escaped.is_empty()
        || pct_escaped.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\''
                        | '`'
                        | '\\'
                        | '$'
                        | '>'
                        | '<'
                        | '~'
                        | '|'
                        | '&'
                        | ';'
                        | '*'
                        | '?'
                        | '#'
                        | '('
                        | ')'
                )
        });
    if !needs_quoting {
        return pct_escaped;
    }

    let mut quoted = String::with_capacity(pct_escaped.len() + 2);
    quoted.push('"');
    for ch in pct_escaped.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// 生成标准 XDG Autostart `.desktop` 文件内容。
pub fn render_xdg_autostart_desktop(
    executable_path: &Path,
    args: &[String],
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut exec_parts = Vec::with_capacity(1 + args.len());
    exec_parts.push(escape_desktop_exec_arg(exe_str));
    for arg in args {
        exec_parts.push(escape_desktop_exec_arg(arg));
    }

    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=NNDesk\n\
         GenericName=Remote Desktop\n\
         Comment=NNDesk 跨平台远程桌面\n\
         Exec={exec}\n\
         Terminal=false\n\
         StartupNotify=false\n\
         Categories=Network;RemoteAccess;\n\
         X-GNOME-Autostart-enabled=true\n",
        exec = exec_parts.join(" ")
    ))
}

/// 按 FreeDesktop Desktop Entry 规范解析 `Exec=` 行参数列表（纯函数，可跨平台离线测试）。
pub fn parse_desktop_exec_line(content: &str) -> Option<Vec<String>> {
    let mut in_desktop_entry = false;
    let mut exec_raw = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_desktop_entry = trimmed == "[Desktop Entry]";
            continue;
        }
        if in_desktop_entry && let Some(value) = trimmed.strip_prefix("Exec=") {
            exec_raw = Some(value.trim());
            break;
        }
    }
    let exec_raw = exec_raw?;
    if exec_raw.is_empty() {
        return None;
    }

    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_quotes = false;
    let mut chars = exec_raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                in_token = true;
            }
            '\\' if in_quotes => {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
                in_token = true;
            }
            '%' => {
                if matches!(chars.peek(), Some('%')) {
                    let _ = chars.next();
                    current.push('%');
                } else {
                    current.push('%');
                }
                in_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            other => {
                current.push(other);
                in_token = true;
            }
        }
    }
    if in_token {
        args.push(current);
    }
    (!args.is_empty()).then_some(args)
}

/// 判断 `.desktop` 文件的 `Hidden` 与 `X-GNOME-Autostart-enabled` 键是否允许自启动。
fn is_xdg_desktop_entry_enabled(content: &str) -> bool {
    let mut in_desktop_entry = false;
    let mut hidden = false;
    let mut gnome_enabled = true;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_desktop_entry = trimmed == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("Hidden=") {
            hidden = val.trim().eq_ignore_ascii_case("true");
        } else if let Some(val) = trimmed.strip_prefix("X-GNOME-Autostart-enabled=") {
            gnome_enabled = !val.trim().eq_ignore_ascii_case("false");
        }
    }
    !hidden && gnome_enabled
}

/// 根据 XDG Autostart `.desktop` 文件内容判定当前登记的自启模式（纯函数，可跨平台离线测试）。
pub fn classify_xdg_desktop_mode(content: &str) -> AutoStartMode {
    if !is_xdg_desktop_entry_enabled(content) {
        return AutoStartMode::Disabled;
    }
    let Some(argv) = parse_desktop_exec_line(content) else {
        return AutoStartMode::Disabled;
    };
    if autostart_args_request_minimized(&argv[1..]) {
        AutoStartMode::MinimizedToTray
    } else {
        AutoStartMode::Interactive
    }
}

/// 判断 Linux XDG `.desktop` 文件是否需要按期望可执行文件与自启模式重写对账。
pub fn linux_desktop_needs_reconcile(
    content: Option<&str>,
    expected_exe: &Path,
    desired: AutoStartMode,
) -> bool {
    linux_desktop_needs_reconcile_with_args(content, expected_exe, &[], desired)
}

/// 带基础自定义参数的 Linux XDG `.desktop` 对账判定。
fn linux_desktop_needs_reconcile_with_args(
    content: Option<&str>,
    expected_exe: &Path,
    base_args: &[String],
    desired: AutoStartMode,
) -> bool {
    if !desired.is_enabled() {
        return content.is_some();
    }
    let Some(content) = content else {
        return true;
    };
    if !is_xdg_desktop_entry_enabled(content) {
        return true;
    }
    let Some(expected_exe_str) = expected_exe.to_str() else {
        return true;
    };
    let Some(argv) = parse_desktop_exec_line(content) else {
        return true;
    };
    let expected_args = normalize_autostart_args_for_mode(base_args, desired);
    !(argv[0] == expected_exe_str && argv[1..] == expected_args[..])
}

/// 按 systemd `ExecStart=` 引用规则转义单个命令行参数。
pub fn escape_systemd_exec_arg(arg: &str) -> String {
    let needs_quoting = arg.is_empty()
        || arg
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | '%'));
    if !needs_quoting {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// 生成 `systemd --user` 宿主服务单元文件，显式声明图形会话依赖与 `PassEnvironment` 传递列表。
pub fn render_systemd_user_unit(
    executable_path: &Path,
    args: &[String],
    config_root: Option<&Path>,
) -> Result<String, InfraError> {
    let exe_str = executable_path.to_str().ok_or_else(|| {
        InfraError::invalid_input("executable_path", "可执行文件路径包含非 UTF-8 字符")
    })?;
    if exe_str.trim().is_empty() {
        return Err(InfraError::invalid_input(
            "executable_path",
            "可执行文件路径不能为空",
        ));
    }

    let mut exec_parts = Vec::with_capacity(1 + args.len() + 2);
    exec_parts.push(escape_systemd_exec_arg(exe_str));
    for arg in args {
        exec_parts.push(escape_systemd_exec_arg(arg));
    }
    if let Some(root) = config_root {
        let root_str = root.to_str().ok_or_else(|| {
            InfraError::invalid_input("config_root", "配置根目录路径包含非 UTF-8 字符")
        })?;
        if root_str.trim().is_empty() {
            return Err(InfraError::invalid_input(
                "config_root",
                "配置根目录路径不能为空",
            ));
        }
        exec_parts.push("--config-root".to_owned());
        exec_parts.push(escape_systemd_exec_arg(root_str));
    }

    Ok(format!(
        "[Unit]\n\
         Description=NNDesk Remote Desktop Host\n\
         After=graphical-session.target network-online.target\n\
         PartOf=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec_start}\n\
         Restart=on-failure\n\
         RestartSec=3\n\
         PassEnvironment=WAYLAND_DISPLAY DISPLAY DBUS_SESSION_BUS_ADDRESS XDG_CURRENT_DESKTOP XDG_SESSION_TYPE\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        exec_start = exec_parts.join(" ")
    ))
}

/// Linux XDG Autostart 开机自启适配器，读写 `~/.config/autostart/nndesk.desktop`。
#[derive(Clone, Debug, Default)]
pub struct LinuxAutoStart {
    desktop_path_override: Option<PathBuf>,
    executable_path_override: Option<PathBuf>,
    args: Vec<String>,
}

impl LinuxAutoStart {
    /// 构造默认 Linux XDG Autostart 适配器（遵循 `XDG_CONFIG_HOME` 与当前可执行文件路径）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 使用显式 `.desktop` 目标路径与可执行文件路径构造适配器（供跨平台隔离测试使用）。
    pub fn with_paths(
        desktop_path: impl Into<PathBuf>,
        executable_path: impl Into<PathBuf>,
        args: Vec<String>,
    ) -> Self {
        Self {
            desktop_path_override: Some(desktop_path.into()),
            executable_path_override: Some(executable_path.into()),
            args,
        }
    }

    /// 解析最终 `.desktop` 目标路径。
    fn resolve_desktop_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.desktop_path_override {
            return Ok(path.clone());
        }
        let xdg_config_home = read_non_empty_env("XDG_CONFIG_HOME").map(PathBuf::from);
        let home = dirs::home_dir().ok_or_else(|| {
            InfraError::invalid_input("home_dir", "无法定位当前用户主目录以配置 XDG Autostart")
        })?;
        Ok(xdg_autostart_desktop_path(
            xdg_config_home.as_deref(),
            &home,
        ))
    }

    /// 解析写入 `Exec=` 的可执行文件路径。
    fn resolve_executable_path(&self) -> Result<PathBuf, InfraError> {
        if let Some(path) = &self.executable_path_override {
            return Ok(path.clone());
        }
        std::env::current_exe().map_err(|err| InfraError::storage_io("获取当前可执行文件路径", err))
    }
}

impl LinuxAutoStart {
    /// 读取 XDG Autostart `.desktop` 文件内容；文件不存在返回 `Ok(None)`。
    fn read_desktop_optional(&self) -> Result<Option<String>, AppError> {
        let path = self.resolve_desktop_path().map_err(AppError::from)?;
        match fs::read_to_string(&path) {
            Ok(content) => Ok(Some(content)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "读取 Linux XDG Autostart 配置",
                err,
            ))),
        }
    }

    /// 以指定参数列表原子写入 `.desktop` 文件，或幂等删除。
    fn write_or_remove_desktop(&self, args: Option<&[String]>) -> Result<(), AppError> {
        let desktop_path = self.resolve_desktop_path().map_err(AppError::from)?;
        if let Some(args) = args {
            let exe = self.resolve_executable_path().map_err(AppError::from)?;
            let content = render_xdg_autostart_desktop(&exe, args).map_err(AppError::from)?;
            atomic_write_file(&desktop_path, content.as_bytes()).map_err(AppError::from)?;
        } else {
            match fs::remove_file(&desktop_path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(AppError::from(InfraError::storage_io(
                        "移除 Linux XDG Autostart 文件",
                        err,
                    )));
                }
            }
        }
        Ok(())
    }
}

impl AutoStartPort for LinuxAutoStart {
    /// 检查 XDG Autostart `.desktop` 文件是否存在。
    fn is_enabled(&self) -> Result<bool, AppError> {
        let path = self.resolve_desktop_path().map_err(AppError::from)?;
        match fs::symlink_metadata(&path) {
            Ok(meta) => Ok(meta.is_file()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(AppError::from(InfraError::storage_io(
                "读取 Linux XDG Autostart 状态",
                err,
            ))),
        }
    }

    /// 开启时保留 `self.args` 原样原子写入 `~/.config/autostart/nndesk.desktop`；关闭时幂等删除。
    fn set_enabled(&self, enabled: bool) -> Result<(), AppError> {
        if enabled {
            self.write_or_remove_desktop(Some(&self.args))
        } else {
            self.write_or_remove_desktop(None)
        }
    }

    /// 读取并解析 `.desktop` 文件的 `Exec=` 行及启用标志以判定当前自启模式。
    fn current_mode(&self) -> Result<AutoStartMode, AppError> {
        let Some(content) = self.read_desktop_optional()? else {
            return Ok(AutoStartMode::Disabled);
        };
        Ok(classify_xdg_desktop_mode(&content))
    }

    /// 按目标模式规范化静默启动参数并原子写入或移除 `.desktop` 文件。
    fn set_mode(&self, mode: AutoStartMode) -> Result<(), AppError> {
        if mode.is_enabled() {
            let args = normalize_autostart_args_for_mode(&self.args, mode);
            self.write_or_remove_desktop(Some(&args))
        } else {
            self.write_or_remove_desktop(None)
        }
    }

    /// 校验 `.desktop` 文件的可执行文件路径与参数是否与期望模式完全一致。
    fn needs_reconcile(&self, desired: AutoStartMode) -> Result<bool, AppError> {
        let content = self.read_desktop_optional()?;
        let exe = self.resolve_executable_path().map_err(AppError::from)?;
        Ok(linux_desktop_needs_reconcile_with_args(
            content.as_deref(),
            &exe,
            &self.args,
            desired,
        ))
    }
}
