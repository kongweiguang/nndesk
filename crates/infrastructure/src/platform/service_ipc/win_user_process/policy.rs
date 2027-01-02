//! Windows 交互用户身份 SID 校验、令牌降权策略、用户环境块快照与工作目录裁决纯逻辑。
//!
//! 设计约束：
//! - 全模块无 `#[cfg(windows)]` 门控，可在非 Windows 宿主机完成全部安全策略单测。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

#[cfg(feature = "desktop")]
use crate::platform::win_session::SessionLockState;

use super::error::{UserLaunchError, UserLaunchErrorKind};

/// 解析出的普通用户令牌选择策略（与 Win32 解耦，便于单元测试）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserElevationType {
    Default,
    Full,
    Limited,
    Unknown,
}

/// 选择交互用户登录令牌时的安全裁决结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InteractiveTokenChoice {
    /// 当前令牌就是普通用户或受限拆分令牌，直接复制为主令牌。
    UseDirect,
    /// 当前令牌是提升的拆分管理员令牌，改用同用户同会话的受限关联令牌。
    UseLinkedLimited,
}

/// 校验会话锁屏态是否允许启动交互用户进程：仅明确 `Unlocked` 放行，未知态绝不放行。
pub fn ensure_session_unlocked_for_launch(state: SessionLockState) -> Result<(), UserLaunchError> {
    match state {
        SessionLockState::Unlocked => Ok(()),
        SessionLockState::Locked => Err(UserLaunchError::new(
            UserLaunchErrorKind::DesktopLocked,
            "目标交互会话当前处于锁屏或安全桌面状态",
        )),
        SessionLockState::Unknown => Err(UserLaunchError::new(
            UserLaunchErrorKind::SessionLockUnknown,
            "无法确认目标交互会话锁屏状态（WTS 查询失败或返回异常）",
        )),
    }
}

/// 判断 SID 字符串是否属于真实非 `SYSTEM` 交互式登录用户（排除服务/窗口管理器等内置账户）。
pub fn is_interactive_user_sid(sid: &str) -> bool {
    let trimmed = sid.trim();
    if trimmed.len() < 9 || trimmed.len() > 184 || trimmed != sid {
        return false;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'S' | b's' | b'-'))
    {
        return false;
    }
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("S-1-") {
        return false;
    }
    let forbidden_exact = [
        "S-1-0-0",
        "S-1-1-0",
        "S-1-5-7",
        "S-1-5-18",
        "S-1-5-19",
        "S-1-5-20",
        "S-1-5-32-544",
    ];
    if forbidden_exact.contains(&upper.as_str()) {
        return false;
    }
    let forbidden_prefixes = [
        "S-1-5-80-",
        "S-1-5-82-",
        "S-1-5-83-",
        "S-1-5-90-",
        "S-1-5-96-",
    ];
    if forbidden_prefixes.iter().any(|p| upper.starts_with(p)) {
        return false;
    }
    let parts: Vec<&str> = upper.split('-').collect();
    if parts
        .iter()
        .skip(1)
        .any(|seg| seg.is_empty() || seg.parse::<u64>().is_err())
    {
        return false;
    }
    (upper.starts_with("S-1-5-21-") && parts.len() >= 8)
        || (upper.starts_with("S-1-12-1-") && parts.len() >= 7)
}

/// 根据令牌身份、提升类型与关联令牌信息选择普通交互用户令牌。
///
/// 设计约束：
/// - `SYSTEM`/服务账户、非交互 SID 与预期 SID 不一致一律拒绝；
/// - 拆分管理员提升令牌（`Full`）必须存在同用户、同会话的受限关联令牌（`Limited`），否则拒绝启动，
///   避免远程应用继承管理员高完整性令牌；
/// - 提升类型不可读（`Unknown`）时必须 fail-closed：无法证明令牌不是高完整性身份就绝不启动。
pub fn choose_interactive_user_token(
    elevation: UserElevationType,
    token_sid: &str,
    linked_sid: Option<&str>,
    linked_session_id: Option<u32>,
    expected_session_id: u32,
    expected_sid: Option<&str>,
) -> Result<InteractiveTokenChoice, UserLaunchError> {
    if !is_interactive_user_sid(token_sid) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserTokenUnavailable,
            format!("令牌 SID（{token_sid}）不是真实非 SYSTEM 交互式登录用户"),
        ));
    }
    if let Some(expected) = expected_sid
        && !token_sid.eq_ignore_ascii_case(expected.trim())
    {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::IdentityMismatch,
            format!("令牌 SID（{token_sid}）与预期用户 SID（{expected}）不一致"),
        ));
    }
    match elevation {
        UserElevationType::Full => {
            let Some(linked) = linked_sid else {
                return Err(UserLaunchError::new(
                    UserLaunchErrorKind::ElevationRequired,
                    "提升的拆分管理员令牌缺少受限关联令牌，拒绝以高完整性身份启动用户应用",
                ));
            };
            if !linked.eq_ignore_ascii_case(token_sid) {
                return Err(UserLaunchError::new(
                    UserLaunchErrorKind::IdentityMismatch,
                    format!("关联令牌 SID（{linked}）与登录用户（{token_sid}）不一致"),
                ));
            }
            if linked_session_id != Some(expected_session_id) {
                return Err(UserLaunchError::new(
                    UserLaunchErrorKind::IdentityMismatch,
                    format!(
                        "关联令牌会话（{linked_session_id:?}）与目标会话（{expected_session_id}）不一致"
                    ),
                ));
            }
            Ok(InteractiveTokenChoice::UseLinkedLimited)
        }
        UserElevationType::Unknown => Err(UserLaunchError::new(
            UserLaunchErrorKind::ElevationUnknown,
            "无法读取令牌提升类型，无法排除高完整性身份，拒绝启动用户应用",
        )),
        UserElevationType::Limited | UserElevationType::Default => {
            Ok(InteractiveTokenChoice::UseDirect)
        }
    }
}

/// 用户环境变量只读快照（KEY 大写/小写不敏感，值保持原样）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserEnvironmentSnapshot {
    entries: Vec<(String, String)>,
}

impl UserEnvironmentSnapshot {
    /// 由 `(KEY, VALUE)` 键值对构造快照。
    pub fn from_entries(entries: Vec<(String, String)>) -> Self {
        Self { entries }
    }

    /// 从 `CreateEnvironmentBlock` 返回的双 NUL 结尾 UTF-16 环境块解析键值快照。
    pub fn parse_unicode_block(raw: &[u16]) -> Self {
        let mut entries = Vec::new();
        let mut start = 0usize;
        while start < raw.len() {
            let mut end = start;
            while end < raw.len() && raw[end] != 0 {
                end += 1;
            }
            if end == start {
                break;
            }
            let entry = String::from_utf16_lossy(&raw[start..end]);
            if let Some((key, value)) = entry.split_once('=')
                && !key.is_empty()
            {
                entries.push((key.to_owned(), value.to_owned()));
            }
            start = end + 1;
        }
        Self { entries }
    }

    /// 返回全部环境变量条目。
    pub fn entries(&self) -> &[(String, String)] {
        &self.entries
    }

    /// 按大小写不敏感键名查询环境变量值。
    pub fn get(&self, key: &str) -> Option<&str> {
        let expected = key.trim();
        self.entries
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(expected))
            .map(|(_, value)| value.as_str())
    }

    /// 返回 `USERPROFILE` 路径。
    pub fn profile_dir(&self) -> Option<&Path> {
        self.get("USERPROFILE")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(Path::new)
    }

    /// 用快照展开 `%VAR%` 模板（未知变量保持原样，行为对齐 `ExpandEnvironmentStrings`）。
    pub fn expand_template(&self, template: &str) -> String {
        expand_windows_environment_template(template, |name| self.get(name).map(str::to_owned))
    }
}

/// 纯函数展开 `%VAR%` 模板；仅替换已知变量，保持未知片段原样避免误删路径。
pub fn expand_windows_environment_template(
    template: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after_start[..end];
        if name.is_empty() {
            out.push_str("%%");
        } else if let Some(value) = lookup(name) {
            out.push_str(&value);
        } else {
            out.push('%');
            out.push_str(name);
            out.push('%');
        }
        rest = &after_start[end + 1..];
    }
    out.push_str(rest);
    out
}

/// 判断路径是否落入 `systemprofile` 或 `System32`/`SysWOW64` 系统目录（大小写与分隔符归一）。
pub fn is_system_or_profile_dir(path: &Path) -> bool {
    let normalized = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    if normalized.contains("\\systemprofile\\") || normalized.ends_with("\\systemprofile") {
        return true;
    }
    normalized.contains("\\windows\\system32")
        || normalized.contains("\\windows\\syswow64")
        || normalized == r"\windows\system32"
        || normalized == r"\windows\syswow64"
}

/// 校验用户环境块是否确实指向真实登录用户，而不是 `SYSTEM` 的 `systemprofile`。
pub fn validate_user_environment(
    environment: &UserEnvironmentSnapshot,
) -> Result<(), UserLaunchError> {
    let profile = environment
        .get("USERPROFILE")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                "用户环境块缺少有效 USERPROFILE",
            )
        })?;
    if is_system_or_profile_dir(Path::new(profile)) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserEnvironmentUnavailable,
            format!("USERPROFILE（{profile}）仍指向系统服务账户目录"),
        ));
    }
    for key in ["APPDATA", "LOCALAPPDATA", "TEMP", "TMP"] {
        if let Some(value) = environment.get(key).map(str::trim)
            && !value.is_empty()
            && is_system_or_profile_dir(Path::new(value))
        {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                format!("用户环境变量 {key}（{value}）仍指向系统服务账户目录"),
            ));
        }
    }
    for key in ["APPDATA", "LOCALAPPDATA"] {
        if environment
            .get(key)
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            return Err(UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                format!("用户环境块缺少有效 {key}"),
            ));
        }
    }
    Ok(())
}

/// 解析用户进程工作目录：快捷方式工作目录 → 可执行文件父目录 → 用户 Profile 目录，绝不落入系统服务目录。
///
/// 设计约束：快捷方式的 `Start in` 可能已经过期（目录被删除、盘符失效或写成相对路径），
/// 直接把陈旧目录交给 `CreateProcessAsUserW` 会让一个完好的可执行文件启动失败，
/// 因此仅在“绝对路径 + 磁盘上确实存在为目录 + 非系统服务目录”三项同时成立时才采用请求目录。
pub fn resolve_user_working_directory(
    requested: Option<&Path>,
    executable: &Path,
    environment: &UserEnvironmentSnapshot,
) -> Result<PathBuf, UserLaunchError> {
    if let Some(dir) = requested
        .map(Path::new)
        .filter(|p| !p.as_os_str().is_empty())
        && dir.is_absolute()
        && dir.is_dir()
        && !is_system_or_profile_dir(dir)
    {
        return Ok(dir.to_path_buf());
    }
    if executable.is_absolute()
        && let Some(parent) = executable.parent().filter(|p| !p.as_os_str().is_empty())
        && !is_system_or_profile_dir(parent)
    {
        return Ok(parent.to_path_buf());
    }
    let profile = environment
        .get("USERPROFILE")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            UserLaunchError::new(
                UserLaunchErrorKind::UserEnvironmentUnavailable,
                "无法解析用户 Profile 作为兜底工作目录",
            )
        })?;
    if is_system_or_profile_dir(Path::new(profile)) {
        return Err(UserLaunchError::new(
            UserLaunchErrorKind::UserEnvironmentUnavailable,
            format!("兜底用户工作目录（{profile}）仍指向 systemprofile"),
        ));
    }
    Ok(PathBuf::from(profile))
}
