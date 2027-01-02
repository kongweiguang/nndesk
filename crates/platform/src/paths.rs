//! NNDesk 本地数据根目录解析与标准文件布局，支持 `NNDESK_CONFIG_ROOT` 隔离测试与生产环境。
//!
//! @author kongweiguang

use std::{
    env,
    path::{Path, PathBuf},
};

use crate::error::InfraError;

/// 允许通过环境变量覆写配置与数据根目录，用于隔离集成测试、便携模式与多实例运行。
pub const CONFIG_ROOT_ENV_VAR: &str = "NNDESK_CONFIG_ROOT";

/// 正式发行版默认根目录名称（位于用户主目录下）。
pub const RELEASE_DATA_DIR_NAME: &str = ".nndesk";

/// 开发构建默认根目录名称（位于用户主目录下），避免调试写入污染正式配置。
pub const DEV_DATA_DIR_NAME: &str = ".nndesk-dev";

/// NNDesk 基础设施层统一文件布局，确保 SQLite、TOML 设置与 Vault 共享同一可预测目录结构。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataDirLayout {
    root: PathBuf,
}

impl DataDirLayout {
    /// 按环境变量 `NNDESK_CONFIG_ROOT` 优先、其次按构建模式（正式 `~/.nndesk` / 开发 `~/.nndesk-dev`）解析根目录。
    pub fn resolve_default() -> Result<Self, InfraError> {
        let env_override = env::var_os(CONFIG_ROOT_ENV_VAR);
        Self::resolve_with_inputs(
            env_override.as_deref().and_then(|value| value.to_str()),
            dirs::home_dir(),
            cfg!(debug_assertions),
        )
    }

    /// 解析 Windows 机器级后台系统服务默认数据根目录（优先 `NNDESK_CONFIG_ROOT`，
    /// 否则落于 `%ProgramData%\nnDesk\host`，确保 `LocalSystem` 服务在无用户登录开机阶段独立可读可写）。
    pub fn resolve_windows_service_default() -> Result<Self, InfraError> {
        let env_override = env::var_os(CONFIG_ROOT_ENV_VAR);
        let program_data = env::var_os("ProgramData");
        Self::resolve_windows_service_with_inputs(
            env_override.as_deref().and_then(|v| v.to_str()),
            program_data.as_deref().and_then(|v| v.to_str()),
        )
    }

    /// 纯函数式 Windows 系统服务默认根目录解析，便于跨平台零副作用单测校验优先级。
    pub fn resolve_windows_service_with_inputs(
        env_override: Option<&str>,
        program_data: Option<&str>,
    ) -> Result<Self, InfraError> {
        if let Some(raw) = env_override {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Self::from_root(PathBuf::from(trimmed));
            }
        }
        let base = program_data
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(r"C:\ProgramData");
        Self::from_root(PathBuf::from(base).join("nnDesk").join("host"))
    }

    /// 显式绑定指定根目录，供依赖注入与 `tempfile` 隔离测试使用，绝不触碰用户真实主目录。
    pub fn from_root(root: impl Into<PathBuf>) -> Result<Self, InfraError> {
        let root = root.into();
        if root.as_os_str().is_empty() {
            return Err(InfraError::invalid_input("root", "数据根目录路径不能为空"));
        }
        Ok(Self { root })
    }

    /// 纯函数式根目录解析入口：委托 `kong_core::AppDirs::resolve_with_override` 处理环境变量覆盖与用户主目录解析，
    /// 并保留 NNDesk 既有扁平文件布局（`~/.nndesk/settings.toml` 而非子目录 `config/`）。
    pub fn resolve_with_inputs(
        env_override: Option<&str>,
        home_dir: Option<PathBuf>,
        is_debug_build: bool,
    ) -> Result<Self, InfraError> {
        let folder = if is_debug_build {
            DEV_DATA_DIR_NAME
        } else {
            RELEASE_DATA_DIR_NAME
        };
        if let Some(raw) = env_override {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let dirs =
                    kong_core::AppDirs::resolve_with_override(folder, Some(Path::new(trimmed)))
                        .map_err(|err| InfraError::invalid_input("root", err.to_string()))?;
                let root = dirs
                    .config_root()
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from(trimmed));
                return Self::from_root(root);
            }
        }
        let home = home_dir.ok_or_else(|| {
            InfraError::invalid_input(
                "home_dir",
                "无法解析当前用户主目录，请通过 NNDESK_CONFIG_ROOT 显式指定数据根目录",
            )
        })?;
        let dirs = kong_core::AppDirs::from_root(home.join(folder))
            .map_err(|err| InfraError::invalid_input("home_dir", err.to_string()))?;
        let root = dirs
            .config_root()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join(folder));
        Self::from_root(root)
    }

    /// 返回数据根目录路径。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 返回 SQLite 设备簿文件路径（`devices.sqlite`）。
    pub fn devices_db_path(&self) -> PathBuf {
        self.root.join("devices.sqlite")
    }

    /// 返回全局 TOML 设置文件路径（`settings.toml`）。
    pub fn settings_path(&self) -> PathBuf {
        self.root.join("settings.toml")
    }

    /// 返回本地加密 Vault 密文文件路径（`vault.toml`）。
    pub fn vault_path(&self) -> PathBuf {
        self.root.join("vault.toml")
    }

    /// 返回本地主密钥降级存储文件路径（`vault.key`），仅在系统密钥环不可用或显式文件模式时使用。
    pub fn local_vault_key_path(&self) -> PathBuf {
        self.root.join("vault.key")
    }

    /// 返回虚拟显示器跨进程拓扑恢复状态文件路径（`virtual_display_state.json`）。
    pub fn virtual_display_state_path(&self) -> PathBuf {
        self.root.join("virtual_display_state.json")
    }

    /// 返回崩溃安全的默认麦克风录音端点备份文件路径（`audio_endpoint_state.json`）。
    pub fn audio_endpoint_state_path(&self) -> PathBuf {
        self.root.join("audio_endpoint_state.json")
    }

    /// 返回按每档分辨率记忆最适系统 DPI 缩放比例的持久化文件路径（`display_dpi_memory.json`）。
    pub fn display_dpi_memory_path(&self) -> PathBuf {
        self.root.join("display_dpi_memory.json")
    }

    /// 返回物理屏系统 DPI 缩放崩溃恢复状态文件路径（与 `virtual_display_state.json` 同级）。
    pub fn physical_display_dpi_state_path(&self) -> PathBuf {
        self.root.join("physical_display_dpi_state.json")
    }

    /// 返回原物理屏活动窗口就地自适应 Write-Ahead 账本文件路径（`viewport_ledger.json`）。
    pub fn viewport_ledger_path(&self) -> PathBuf {
        self.root.join("viewport_ledger.json")
    }
}
