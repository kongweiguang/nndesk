//! 被控端文件访问安全边界验证器（P0-6 根因治本）。
//!
//! 安全红线：
//! 1. **绝对黑名单（任何会话与白名单均不可绕过）**：拉黑 NNDesk 自身全部 `DataDirLayout` 数据/配置/密钥/日志目录
//!    （含 `vault.toml`/`vault.key`/`devices.sqlite` 所在目录、`~/.nndesk*`、`%ProgramData%\nnDesk`）以及操作系统
//!    敏感目录（Windows `C:\Windows`、`WindowsApps`、`System Volume Information`、`systemprofile`；
//!    Unix/macOS `/etc`、`/private/etc`、`/System`、`/var/db`、`/proc`、`/sys`、`/dev`）；
//! 2. **防符号链接/目录联接越界**：读与列目录直接 `fs::canonicalize`，写入时沿最近已存在祖先做
//!    `fs::canonicalize` 并逐段校验仅含 `Component::Normal`（若目标已存在则直接规范化目标本身），杜绝
//!    通过用户目录内符号链接逃逸读写 `vault` 或系统文件；
//! 3. **`SYSTEM` 服务边界收敛**：Windows `nndesk-host`（`NT AUTHORITY\SYSTEM`）强制将允许范围收敛至
//!    当前活动控制台登录用户 Profile 目录及公共目录（或剪贴板显式 `RemoteFilesOffered` 白名单），未解析到
//!    登录用户时默认拒绝一切常规访问；
//! 4. **会话信任分级**：区分 `TrustedOwner`（同账号 `TrustedPeerKey` / 无人值守自控）与 `AssistPin`
//!    （临时 6 位 PIN 协助）；关闭「允许远程协助传输文件」时仅放行剪贴板显式 Offer 的非敏感文件下载。
//!
//! @author kongweiguang

mod clipboard_offer;
mod defaults;
mod paths;
mod types;

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub use self::defaults::collect_default_forbidden_roots;
#[cfg(feature = "desktop")]
use self::defaults::collect_system_service_allowed_roots;
use self::defaults::default_console_identity_probe;
pub use self::paths::{
    AuthorizedRootDirectory, canonical_compare_key, collect_restricted_root_directories,
    dir_modified_unix_secs, is_filesystem_root, is_path_within_root, normalize_display_path,
    resolve_authorized_root_directory,
};
use self::paths::{
    is_key_within_root, normalize_root_list, resolve_canonical_target, validate_raw_path_syntax,
};
use self::types::{CONSOLE_IDENTITY_MISMATCH_REASON, OfferedClipboardWhitelist};
pub use self::types::{
    ClipboardOfferRollback, ConsoleIdentityProbe, FileAccessOperation, FileSessionTrust,
    HostFileAccessPolicy, MAX_OFFERED_CLIPBOARD_FILES,
};
use crate::error::InfraError;
#[cfg(feature = "desktop")]
use crate::platform::win_session::ActiveConsoleUserDirs;

/// 线程安全的被控端文件访问安全边界验证器（支持动态刷新剪贴板显式 Offer 文件白名单）。
#[derive(Clone)]
pub struct HostFileAccessGuard {
    forbidden_keys: Vec<String>,
    config_root_keys: Vec<String>,
    config_listable_keys: Vec<String>,
    config_download_keys: Vec<String>,
    allowed_roots: Option<Vec<PathBuf>>,
    allowed_keys: Option<Vec<String>>,
    /// 构造期固化的用户目录快照；根枚举不得重新解析并混入其他用户的目录。
    #[cfg(feature = "desktop")]
    system_user_dirs: Option<ActiveConsoleUserDirs>,
    bound_console_identity: Option<(u32, String)>,
    console_identity_probe: Option<ConsoleIdentityProbe>,
    session_trust: FileSessionTrust,
    allow_assist_file_transfer: bool,
    dynamic_assist_toggle: Option<Arc<AtomicBool>>,
    offered_files: Arc<Mutex<OfferedClipboardWhitelist>>,
}

impl fmt::Debug for HostFileAccessGuard {
    /// 避免派生 Debug 意外把用户 SID、会话身份或探针实现打入日志。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostFileAccessGuard")
            .field("session_trust", &self.session_trust)
            .field(
                "has_bound_console_identity",
                &self.bound_console_identity.is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl HostFileAccessGuard {
    /// 使用显式策略构造验证器（全平台零副作用，便于集成测试隔离验证全部边界）。
    pub fn with_policy(policy: HostFileAccessPolicy) -> Self {
        let forbidden_keys = normalize_root_list(&policy.forbidden_roots);
        let allowed_keys = policy.allowed_roots.as_deref().map(normalize_root_list);
        Self {
            forbidden_keys,
            config_root_keys: Vec::new(),
            config_listable_keys: Vec::new(),
            config_download_keys: Vec::new(),
            allowed_roots: policy.allowed_roots,
            allowed_keys,
            #[cfg(feature = "desktop")]
            system_user_dirs: None,
            bound_console_identity: None,
            console_identity_probe: None,
            session_trust: policy.session_trust,
            allow_assist_file_transfer: policy.allow_assist_file_transfer,
            dynamic_assist_toggle: None,
            offered_files: Arc::new(Mutex::new(OfferedClipboardWhitelist::default())),
        }
    }

    /// 按当前宿主机真实运行环境构造默认安全边界验证器：
    /// - 自动收集当前 `config_root`、全部已知 NNDesk 数据目录及操作系统敏感目录入黑名单；
    /// - `SYSTEM` 服务态只采集同一次已验证控制台身份对应的 Profile 与校验后的 `%PUBLIC%`，
    ///   无有效交互用户时允许根为空并默认拒绝，绝不回退到 `dirs::home_dir()` 或调用方下载目录。
    pub fn for_current_host(
        config_root: &Path,
        is_system_service: bool,
        session_trust: FileSessionTrust,
        allow_assist_file_transfer: bool,
    ) -> Self {
        if is_system_service {
            #[cfg(feature = "desktop")]
            {
                let system_user_dirs =
                    crate::platform::win_session::resolve_active_console_user_known_dirs();
                let public_dir = std::env::var_os("PUBLIC").map(PathBuf::from);
                return Self::for_system_service_with_snapshot(
                    config_root,
                    session_trust,
                    allow_assist_file_transfer,
                    system_user_dirs,
                    public_dir,
                );
            }
            #[cfg(not(feature = "desktop"))]
            {
                return Self::with_policy(HostFileAccessPolicy {
                    forbidden_roots: collect_default_forbidden_roots(config_root),
                    allowed_roots: Some(Vec::new()),
                    session_trust,
                    allow_assist_file_transfer,
                });
            }
        }
        Self::with_policy(HostFileAccessPolicy {
            forbidden_roots: collect_default_forbidden_roots(config_root),
            allowed_roots: None,
            session_trust,
            allow_assist_file_transfer,
        })
    }

    /// 使用显式控制台快照构造 `SYSTEM` 服务策略，是生产构造与确定性回归测试共用的唯一允许根规则。
    ///
    /// 快照中的 Profile 和 `public_dir` 都必须重新通过语法、 canonical、目录类型、盘符根及绝对黑名单校验；
    /// 快照仅固化展示候选，不会绕过上述允许根边界。
    #[cfg(feature = "desktop")]
    pub fn for_system_service_with_snapshot(
        config_root: &Path,
        session_trust: FileSessionTrust,
        allow_assist_file_transfer: bool,
        system_user_dirs: Option<ActiveConsoleUserDirs>,
        public_dir: Option<PathBuf>,
    ) -> Self {
        let forbidden_roots = collect_default_forbidden_roots(config_root);
        let forbidden_keys = normalize_root_list(&forbidden_roots);
        let allowed_roots = collect_system_service_allowed_roots(
            system_user_dirs.as_ref(),
            public_dir.as_deref(),
            &forbidden_keys,
        );
        let guard = Self::with_policy(HostFileAccessPolicy {
            forbidden_roots,
            allowed_roots: Some(allowed_roots),
            session_trust,
            allow_assist_file_transfer,
        });
        match system_user_dirs {
            Some(dirs) => guard.with_system_user_dirs(dirs),
            None => guard,
        }
    }

    /// 返回受限模式下（如 Windows `SYSTEM` 服务态）允许浏览的根目录集合；非受限模式返回 `None`。
    pub fn allowed_roots(&self) -> Option<&[PathBuf]> {
        self.allowed_roots.as_deref()
    }

    /// 返回构造期固化的活动控制台用户目录快照，供根枚举只读消费。
    #[cfg(feature = "desktop")]
    pub fn system_user_dirs(&self) -> Option<&ActiveConsoleUserDirs> {
        self.system_user_dirs.as_ref()
    }

    /// 附加构造期用户目录快照，并从同一快照绑定身份；该方法不扩展任何允许根。
    #[cfg(feature = "desktop")]
    pub fn with_system_user_dirs(mut self, dirs: ActiveConsoleUserDirs) -> Self {
        if self.bound_console_identity.is_none() {
            self.bound_console_identity = match (dirs.session_id, dirs.user_sid.as_deref()) {
                (Some(session_id), Some(user_sid)) => Some((session_id, user_sid.to_owned())),
                _ => None,
            };
        }
        if self.bound_console_identity.is_some() && self.console_identity_probe.is_none() {
            self.console_identity_probe = Some(default_console_identity_probe());
        }
        self.system_user_dirs = Some(dirs);
        self
    }

    /// 绑定构造时已验证的控制台身份；未显式注入探针时使用生产活体查询。
    pub fn with_console_identity_binding(
        mut self,
        session_id: u32,
        user_sid: impl Into<String>,
    ) -> Self {
        self.bound_console_identity = Some((session_id, user_sid.into()));
        if self.console_identity_probe.is_none() {
            self.console_identity_probe = Some(default_console_identity_probe());
        }
        self
    }

    /// 注入确定性活体身份探针，仅供测试模拟注销、换用户或会话漂移，不改变允许根。
    pub fn with_console_identity_probe(mut self, probe: ConsoleIdentityProbe) -> Self {
        self.console_identity_probe = Some(probe);
        self
    }

    /// 在文件系统 I/O 和 Offer 白名单放行前核验活体身份，任何未知或漂移都 fail closed。
    pub fn verify_console_identity(&self) -> Result<(), InfraError> {
        let Some((expected_session_id, expected_user_sid)) = &self.bound_console_identity else {
            return Ok(());
        };
        let identity_matches = self
            .console_identity_probe
            .as_ref()
            .and_then(|probe| probe())
            .is_some_and(|(session_id, user_sid)| {
                session_id == *expected_session_id
                    && user_sid.eq_ignore_ascii_case(expected_user_sid)
            });
        if identity_matches {
            Ok(())
        } else {
            Err(InfraError::PermissionDenied {
                action: "file_access_identity",
                reason: CONSOLE_IDENTITY_MISMATCH_REASON.to_owned(),
            })
        }
    }

    /// 判断错误是否为控制台身份失效，供文件浏览器整次中止而非返回旧用户的部分条目。
    pub fn is_identity_mismatch_error(err: &InfraError) -> bool {
        matches!(
            err,
            InfraError::PermissionDenied {
                action: "file_access_identity",
                ..
            }
        )
    }

    /// 将文件访问错误转换为最终用户文案，保留可操作原因但不暴露内部 action 或枚举名。
    pub fn format_error_for_user(err: &InfraError) -> String {
        match err {
            InfraError::PermissionDenied { reason, .. } => reason.clone(),
            _ => err.to_string(),
        }
    }

    /// 仅豁免默认下载子目录；服务数据根合并保护且绝不豁免系统敏感路径。
    pub fn with_config_download_exception(mut self, root: &Path, download: &Path) -> Self {
        self.config_root_keys = normalize_root_list(&[root.to_path_buf()]);
        self.config_listable_keys = self.config_root_keys.clone();
        let default_download_keys = normalize_root_list(&[root.join("downloads")]);
        self.config_download_keys = normalize_root_list(&[download.to_path_buf()])
            .into_iter()
            .filter(|download_key| {
                default_download_keys.contains(download_key)
                    && self.config_root_keys.iter().any(|root_key| {
                        download_key != root_key && is_key_within_root(download_key, root_key)
                    })
            })
            .collect();
        #[cfg(windows)]
        if let Some(program_data) = std::env::var_os("ProgramData") {
            let parent = PathBuf::from(program_data).join("nnDesk");
            let parent_keys = normalize_root_list(&[parent]);
            let applicable: Vec<_> = parent_keys
                .into_iter()
                .filter(|parent_key| {
                    self.config_listable_keys
                        .iter()
                        .any(|root_key| is_key_within_root(root_key, parent_key))
                })
                .collect();
            self.forbidden_keys.retain(|key| !applicable.contains(key));
            self.config_root_keys.extend(applicable);
        }
        self
    }

    /// 校验当前会话是否获准枚举被控端根目录（替代脆弱的 `dirs::home_dir()` 探测，避免 `SYSTEM` 进程
    /// 因 `systemprofile` 命中绝对黑名单导致首屏文件列表误报权限不足）。
    pub fn check_list_roots_permitted(&self) -> Result<(), InfraError> {
        self.verify_console_identity()?;
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                    .to_owned(),
            });
        }
        if self
            .allowed_keys
            .as_ref()
            .is_some_and(|keys| keys.is_empty())
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "系统服务态未解析到活动控制台用户目录，暂不允许浏览文件系统".to_owned(),
            });
        }
        Ok(())
    }

    /// 绑定运行期动态可变的协助文件传输开关（被控端在设置中切换后对活跃 `AssistPin` 会话立即生效）。
    pub fn with_dynamic_assist_toggle(mut self, toggle: Arc<AtomicBool>) -> Self {
        self.dynamic_assist_toggle = Some(toggle);
        self
    }

    /// 查询当前临时协助会话是否允许常规文件传输。
    fn is_assist_transfer_allowed(&self) -> bool {
        self.dynamic_assist_toggle
            .as_ref()
            .map(|flag| flag.load(Ordering::Acquire))
            .unwrap_or(self.allow_assist_file_transfer)
    }

    /// 校验并授权一次文件浏览、下载或上传操作；通过后返回规范化的绝对路径，拒绝则返回明确权限错误。
    ///
    /// 安全顺序约束：
    /// 1. 在触碰任何文件系统调用（`fs::canonicalize` / `symlink_metadata`）之前，先执行纯语法层拦截
    ///    （拒绝 `..`、NUL、Windows UNC/DeviceNS/非磁盘 Verbatim、驱动器相对路径及 NTFS ADS），
    ///    紧随其后核验活体控制台身份，再对未授权 `AssistPin` 会话提前拒绝，彻底杜绝 Windows SMB/NTLM 外泄；
    /// 2. 再解析规范路径并按「绝对黑名单 → 剪贴板显式 Offer 白名单 → 协助文件开关 → SYSTEM 活动用户根目录」校验。
    pub fn authorize(
        &self,
        raw_path: &Path,
        operation: FileAccessOperation,
    ) -> Result<PathBuf, InfraError> {
        if raw_path.as_os_str().is_empty() {
            return Err(InfraError::invalid_input("path", "文件路径不能为空"));
        }
        validate_raw_path_syntax(raw_path)?;
        self.verify_console_identity()?;

        // 0. 未开启文件传输权限的临时协助会话：对 ListDir/WriteUpload 或无剪贴板 Offer 时的 ReadDownload
        //    在触碰文件系统前直接拒绝，杜绝无权对端探测本机路径存在性或触发系统 I/O。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            let may_match_offer = operation == FileAccessOperation::ReadDownload
                && self
                    .offered_files
                    .lock()
                    .ok()
                    .is_some_and(|state| !state.keys.is_empty());
            if !may_match_offer {
                return Err(InfraError::PermissionDenied {
                    action: "file_access",
                    reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                        .to_owned(),
                });
            }
        }

        let canonical = resolve_canonical_target(raw_path, operation)?;
        let key = canonical_compare_key(&canonical);

        // 1. 绝对黑名单：严禁读取或篡改 NNDesk 自身凭据/密钥目录及操作系统敏感目录。
        if self.is_forbidden_key(&key)
            && !(operation == FileAccessOperation::ListDir
                && self.config_listable_keys.contains(&key)
                && !self.is_always_forbidden_key(&key))
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "目标路径位于 NNDesk 配置密钥区或系统敏感目录，已禁止访问".to_owned(),
            });
        }

        // 2. 剪贴板显式 Offer 白名单（仅限下载，且绝不绕过上方绝对黑名单）。
        if operation == FileAccessOperation::ReadDownload
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|state| state.keys.contains(&key))
        {
            return Ok(canonical);
        }

        // 3. 临时 PIN 协助会话文件传输开关门禁（支持运行期热切换动态生效）。
        if self.session_trust == FileSessionTrust::AssistPin && !self.is_assist_transfer_allowed() {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "当前临时协助会话未开启文件传输权限，仅允许下载剪贴板显式分享的文件"
                    .to_owned(),
            });
        }

        // 4. Windows `SYSTEM` 服务边界收敛：必须位于当前活动控制台登录用户允许根目录内。
        if let Some(allowed) = &self.allowed_keys
            && !allowed.iter().any(|root| is_key_within_root(&key, root))
        {
            return Err(InfraError::PermissionDenied {
                action: "file_access",
                reason: "系统服务态仅允许访问当前活动控制台用户目录或剪贴板显式分享的文件"
                    .to_owned(),
            });
        }

        Ok(canonical)
    }

    /// 判断规范化路径键是否命中黑名单或 Windows `systemprofile`。
    pub(super) fn is_forbidden_key(&self, key: &str) -> bool {
        self.is_always_forbidden_key(key)
            || (self
                .config_root_keys
                .iter()
                .any(|root| is_key_within_root(key, root))
                && !self
                    .config_download_keys
                    .iter()
                    .any(|root| is_key_within_root(key, root)))
    }

    /// 操作系统与其他配置根禁止访问，不受下载目录例外影响。
    fn is_always_forbidden_key(&self, key: &str) -> bool {
        if key.contains("/systemprofile/") || key.ends_with("/systemprofile") {
            return true;
        }
        self.forbidden_keys
            .iter()
            .any(|root| is_key_within_root(key, root))
    }
}
