//! `DesktopRuntime` 启动前置基础装配辅助：加载设置、本地化初始化、加密 Vault、
//! 宿主机自启模式对账以及后台编解码器与显示器能力探测。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::{
    AppError,
    ports::{
        media::DisplayInfo,
        storage::{AppSettings, SecretVault, SettingsStore},
        system::AutoStartMode,
    },
};
use nndesk_infrastructure::{
    DataDirLayout, EncryptedSecretVault, LocalSealedKeyFileProvider, NodeIdentityStore,
    TomlSettingsStore, UnattendedPasswordStore,
};
use nndesk_media::{CaptureFactory, CodecProbeReport};
use nndesk_ui::HardwareCodecStatusSnapshot;
use tracing::warn;

use super::{DesktopRuntime, detect_system_locale_tag, hw_codec};
use crate::{desktop_prefs::DesktopPrefsManager, shared_peer::resolve_effective_device_name};

/// 启动前阶段加载出的核心持久化、身份与偏好句柄集合。
pub(super) struct LoadedStartupFoundation {
    pub(super) settings: AppSettings,
    pub(super) vault: Arc<EncryptedSecretVault>,
    pub(super) identity_store: NodeIdentityStore,
    pub(super) password_store: UnattendedPasswordStore,
    pub(super) prefs: Arc<DesktopPrefsManager>,
}

/// 加载设置、提前锁定系统语言、构建加密 Vault 与偏好管理器，并在非隔离环境下对账开机自启。
pub(super) async fn load_startup_foundation(
    layout: &DataDirLayout,
    settings_store: &TomlSettingsStore,
    isolated_env: bool,
) -> Result<LoadedStartupFoundation, AppError> {
    let mut settings = settings_store.load().await?;
    if !isolated_env {
        // 在投影驱动/系统服务/更新管理器等包含本地化文案的初始快照之前先行锁定系统与用户语言，
        // 消除非中文环境冷启动时缓存快照先按默认中文生成的竞态。
        let os_locale = detect_system_locale_tag();
        nndesk_ui::i18n::init_system_locale(os_locale.as_deref());
        nndesk_ui::i18n::apply_language_preference(settings.language);
    }
    let effective_name = resolve_effective_device_name(&settings.device_name);
    if settings.revision > 0 && settings.device_name != effective_name {
        let expected_rev = settings.revision;
        settings.device_name = effective_name.clone();
        if let Ok(saved) = settings_store
            .save_if_revision_matches(&settings, expected_rev)
            .await
        {
            settings = saved;
        }
    } else {
        settings.device_name = effective_name;
    }
    let vault = if isolated_env {
        let local_provider = Arc::new(LocalSealedKeyFileProvider::new(
            layout.local_vault_key_path(),
        ));
        Arc::new(EncryptedSecretVault::new(
            layout.vault_path(),
            local_provider,
        ))
    } else {
        Arc::new(EncryptedSecretVault::with_keyring_and_fallback(layout))
    };
    let vault_port: Arc<dyn SecretVault> = vault.clone();
    let identity_store = NodeIdentityStore::new(Arc::clone(&vault_port));
    let password_store = UnattendedPasswordStore::new(Arc::clone(&vault_port));
    let prefs = Arc::new(DesktopPrefsManager::load_with_isolation(
        layout.root(),
        isolated_env,
    ));
    if !isolated_env {
        reconcile_auto_start_mode(&prefs, &mut settings);
    }
    Ok(LoadedStartupFoundation {
        settings,
        vault,
        identity_store,
        password_store,
        prefs,
    })
}

/// 将设置中的开机自启开关与操作系统实际注册状态对账，避免覆盖用户手工禁用结果。
fn reconcile_auto_start_mode(prefs: &DesktopPrefsManager, settings: &mut AppSettings) {
    let Ok(actual_mode) = prefs.current_auto_start_mode() else {
        return;
    };
    if !actual_mode.is_enabled() && settings.launch_on_startup {
        // 用户已在系统设置/注册表中手工禁用自启：保持 OS 现实状态，绝不强行重新注册。
        settings.launch_on_startup = false;
    } else if actual_mode.is_enabled() && settings.launch_on_startup {
        let desired = AutoStartMode::from_flags(
            settings.launch_on_startup,
            settings.launch_minimized_on_startup,
        );
        if prefs.auto_start_needs_reconcile(desired).unwrap_or(false)
            && let Err(err) = prefs.apply_auto_start_mode(desired)
        {
            warn!("启动对账更新开机自启命令行失败：{err}");
        }
    } else if actual_mode.is_enabled() && !settings.launch_on_startup {
        settings.launch_on_startup = true;
        // 存量用户升级后默认保持静默驻留托盘（不因旧注册表为 Interactive 而降级为 false），
        // 并把 OS 自启命令行同步对账为当前期望模式。
        let desired = AutoStartMode::from_flags(
            settings.launch_on_startup,
            settings.launch_minimized_on_startup,
        );
        if prefs.auto_start_needs_reconcile(desired).unwrap_or(false)
            && let Err(err) = prefs.apply_auto_start_mode(desired)
        {
            warn!("启动对账更新开机自启命令行失败：{err}");
        }
    }
}

/// 在阻塞线程池中完成硬件编解码器探针与本地显示器枚举（含验收回退判断）。
pub(super) async fn probe_local_media_and_displays(
    layout: &DataDirLayout,
    isolated_env: bool,
    hw_user_pref: bool,
) -> Result<
    (
        CodecProbeReport,
        HardwareCodecStatusSnapshot,
        Vec<DisplayInfo>,
        bool,
    ),
    AppError,
> {
    let probe_root = layout.root().to_path_buf();
    let (codec_outcome, displays, use_acceptance_capturer) =
        tokio::task::spawn_blocking(move || {
            let outcome =
                hw_codec::run_runtime_codec_probe(&probe_root, isolated_env, hw_user_pref, false);
            let raw_displays = CaptureFactory::enumerate_displays().unwrap_or_default();
            let (displays, fallback) =
                DesktopRuntime::probe_acceptance_host_capture_fallback(raw_displays);
            (outcome, displays, fallback)
        })
        .await
        .map_err(|err| AppError::Internal(format!("后台探测本机媒体能力失败：{err}")))?;
    let initial_hw_codec_status = hw_codec::map_guard_state_to_ui_snapshot(
        &codec_outcome.guard_state,
        codec_outcome.freshly_tripped_fault,
    );
    Ok((
        codec_outcome.report,
        initial_hw_codec_status,
        displays,
        use_acceptance_capturer,
    ))
}
