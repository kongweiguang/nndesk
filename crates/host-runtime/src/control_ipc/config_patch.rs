//! 控制面配置补丁事务校验、预解码与落盘后运行态发布（`control_ipc` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{
    AssistAuthMode,
    ports::{
        storage::{
            MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS, MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS,
            SecretVault, SettingsStore,
        },
        transport::TransportEndpoint,
    },
};
use nndesk_infrastructure::HostServiceConfigPatch;
use tracing::warn;

use super::{
    codec,
    config_persist::{
        DecodedSecretPatch, DecodedSessionPatch, PersistPatchRequest,
        decode_account_session_patch, decode_unattended_secret_patch, persist_patch_files,
    },
    revision,
};
use crate::{
    cloud_sync::HOST_ACCOUNT_SESSION_VAULT_KEY,
    headless_host::{HeadlessHostRuntime, UNATTENDED_CHALLENGE_SECRET_VAULT_KEY},
    host_prefs::map_dto_auth_mode,
    shared_peer::resolve_effective_device_name,
};

pub(super) async fn apply_config_patch(
    host: &Arc<HeadlessHostRuntime>,
    patch: HostServiceConfigPatch,
) -> Result<(), String> {
    // 配置事务锁（`config_tx_lock`）串行化 `validate_request -> 持久化/运行时应用 -> confirm_applied`，
    // 防止并发 `UpdateConfig` 交叉写盘、乱序覆盖或触发修订号竞争；
    // 故意不持有 `codec_mutation_lock`，硬编探测仍留在后台独立任务中执行，避免 15s 探测阻塞 2s IPC。
    let _tx_guard = host.config_tx_lock.lock().await;
    apply_config_patch_inner(host, patch).await
}


/// 在持有 `config_tx_lock` 的事务边界内校验并应用配置补丁：
/// 先完成全量输入校验与备份读取，再按 `Vault 凭据 -> host_runtime_prefs.json -> settings.toml`
/// 顺序落盘并在任一步失败时逆序尽力回滚，全部落盘成功后才统一发布内存与运行态，消除半提交风险（Codex M04）。
async fn apply_config_patch_inner(
    host: &Arc<HeadlessHostRuntime>,
    patch: HostServiceConfigPatch,
) -> Result<(), String> {
    // 1. 版本化事务校验与全量敏感输入预校验/预解码：任何校验或解码失败必须在修改磁盘/内存前返回错误。
    let config_revision = revision::validate_request(host, &patch)?;
    if let Some(ref access_policy) = patch.access_policy {
        access_policy
            .validate()
            .map_err(|err| format!("服务访问策略无效：{err}"))?;
    }
    if let Some(ref relay_policy) = patch.relay_policy {
        nndesk_transport::validate_relay_policy(relay_policy)
            .map_err(|err| format!("服务中继策略无效：{err}"))?;
    }
    if let Some(cap_kbps) = patch.custom_relay_cap_bitrate_kbps
        && !(MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS..=MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS)
            .contains(&cap_kbps)
    {
        return Err(format!(
            "服务自建中继码率上限无效：{cap_kbps} kbps（允许范围 {MIN_CUSTOM_RELAY_CAP_BITRATE_KBPS}..={MAX_CUSTOM_RELAY_CAP_BITRATE_KBPS}）"
        ));
    }
    let decoded_secret = decode_unattended_secret_patch(&patch.unattended_secret_b64)?;
    let decoded_session = decode_account_session_patch(&patch.account_session_json)?;

    // 2. 在任何写盘前加载持久化现状与备份（`prev_settings` / `prev_prefs` / `prev_secret` / `prev_session_vault`）。
    let prev_settings = host
        .settings_store
        .load()
        .await
        .map_err(|err| format!("加载服务配置失败：{err}"))?;
    let expected_rev = prev_settings.revision;
    let _prev_relay_policy = prev_settings.relay_policy.clone();
    let mut candidate_settings = prev_settings.clone();
    let mut settings_dirty = false;
    let relay_patch_present = patch.relay_policy.is_some();
    let lan_patch_present = patch.enable_lan_discovery.is_some() || patch.device_name.is_some();

    if let Some(name) = patch.device_name {
        let effective = resolve_effective_device_name(&name);
        if candidate_settings.device_name != effective {
            candidate_settings.device_name = effective;
            settings_dirty = true;
        }
    }
    if let Some(policy) = patch.relay_policy
        && candidate_settings.relay_policy != policy
    {
        candidate_settings.relay_policy = policy;
        settings_dirty = true;
    }
    if let Some(cap_kbps) = patch.custom_relay_cap_bitrate_kbps
        && candidate_settings.custom_relay_cap_bitrate_kbps != cap_kbps
    {
        candidate_settings.custom_relay_cap_bitrate_kbps = cap_kbps;
        settings_dirty = true;
    }
    if let Some(ref access_policy) = patch.access_policy
        && candidate_settings.access_policy != *access_policy
    {
        candidate_settings.access_policy = access_policy.clone();
        settings_dirty = true;
    }
    if patch.access_policy.is_some() || patch.assist_auth_mode.is_some() {
        // `assist_auth_mode` 是远程协助鉴权的权威开关：无论本补丁修改了 `access_policy` 还是 `assist_auth_mode`，
        // 都将 `settings.access_policy.allow_unattended` 对齐到有效模式，确保 `settings.toml` / `cloud_sync.base_policy` / `orchestrator` 三者一致（Backend M7）。
        let effective_mode = patch
            .assist_auth_mode
            .map(map_dto_auth_mode)
            .unwrap_or_else(|| host.orchestrator.assist_auth_mode());
        let allow_unattended = matches!(
            effective_mode,
            AssistAuthMode::UnattendedOnly | AssistAuthMode::Both
        );
        if candidate_settings.access_policy.allow_unattended != allow_unattended {
            candidate_settings.access_policy.allow_unattended = allow_unattended;
            settings_dirty = true;
        }
    }
    if let Some(enable_lan) = patch.enable_lan_discovery
        && candidate_settings.enable_lan_discovery != enable_lan
    {
        candidate_settings.enable_lan_discovery = enable_lan;
        settings_dirty = true;
    }
    candidate_settings
        .access_policy
        .validate()
        .map_err(|err| format!("服务访问策略无效：{err}"))?;
    let prev_prefs = {
        host.runtime_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    };
    let mut candidate_prefs = prev_prefs.clone();
    let mut prefs_dirty = false;
    let mut hw_pref_changed = false;
    let mut pending_allow_file_transfer: Option<bool> = None;
    let mut pending_assist_auth_mode = None;
    let mut pending_preferred_virtual_display: Option<Option<String>> = None;
    let mut pending_preferred_virtual_audio: Option<Option<String>> = None;
    let mut pending_keep_virtual_displays: Option<bool> = None;

    if let Some(allow_ft) = patch.allow_file_transfer {
        pending_allow_file_transfer = Some(allow_ft);
        if candidate_prefs.allow_file_transfer != allow_ft {
            candidate_prefs.allow_file_transfer = allow_ft;
            prefs_dirty = true;
        }
    }
    if let Some(mode) = patch.assist_auth_mode {
        pending_assist_auth_mode = Some(mode);
        if candidate_prefs.assist_auth_mode != Some(mode) {
            candidate_prefs.assist_auth_mode = Some(mode);
            prefs_dirty = true;
        }
    }
    if let Some(allow_same) = patch.allow_same_account
        && candidate_prefs.allow_same_account != allow_same
    {
        candidate_prefs.allow_same_account = allow_same;
        prefs_dirty = true;
    }
    // 三态驱动偏好：Unchanged 不动；Clear 显式恢复自动（None）；Set(val) 指定驱动。
    match patch.preferred_virtual_display.clone() {
        nndesk_infrastructure::PatchValue::Unchanged => {}
        nndesk_infrastructure::PatchValue::Clear => {
            pending_preferred_virtual_display = Some(None);
            if candidate_prefs.preferred_virtual_display.is_some() {
                candidate_prefs.preferred_virtual_display = None;
                prefs_dirty = true;
            }
        }
        nndesk_infrastructure::PatchValue::Set(val) => {
            let normalized = Some(val);
            pending_preferred_virtual_display = Some(normalized.clone());
            if candidate_prefs.preferred_virtual_display != normalized {
                candidate_prefs.preferred_virtual_display = normalized;
                prefs_dirty = true;
            }
        }
    }
    match patch.preferred_virtual_audio.clone() {
        nndesk_infrastructure::PatchValue::Unchanged => {}
        nndesk_infrastructure::PatchValue::Clear => {
            pending_preferred_virtual_audio = Some(None);
            if candidate_prefs.preferred_virtual_audio.is_some() {
                candidate_prefs.preferred_virtual_audio = None;
                prefs_dirty = true;
            }
        }
        nndesk_infrastructure::PatchValue::Set(val) => {
            let normalized = Some(val)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
            pending_preferred_virtual_audio = Some(normalized.clone());
            if candidate_prefs.preferred_virtual_audio != normalized {
                candidate_prefs.preferred_virtual_audio = normalized;
                prefs_dirty = true;
            }
        }
    }
    if let Some(hw_enabled) = patch.hardware_codec_enabled
        && candidate_prefs.hardware_codec_enabled != hw_enabled
    {
        candidate_prefs.hardware_codec_enabled = hw_enabled;
        prefs_dirty = true;
        hw_pref_changed = true;
    }
    if let Some(keep_vdd) = patch.keep_virtual_displays_on_disconnect {
        pending_keep_virtual_displays = Some(keep_vdd);
        if candidate_prefs.keep_virtual_displays_on_disconnect != keep_vdd {
            candidate_prefs.keep_virtual_displays_on_disconnect = keep_vdd;
            prefs_dirty = true;
        }
    }
    if let Some(rev) = config_revision
        && rev > candidate_prefs.config_revision
    {
        candidate_prefs.config_revision = rev;
        prefs_dirty = true;
    }

    let _session_op_guard = match (&host.cloud_sync, &decoded_session) {
        (Some(mgr), DecodedSessionPatch::Clear | DecodedSessionPatch::Set { .. }) => {
            Some(mgr.session_op_lock.lock().await)
        }
        _ => None,
    };

    let prev_secret = if matches!(decoded_secret, DecodedSecretPatch::Unchanged) {
        None
    } else {
        host.vault
            .load_secret(UNATTENDED_CHALLENGE_SECRET_VAULT_KEY)
            .await
            .map_err(|err| format!("读取当前服务无人值守密钥失败：{err}"))?
    };
    let prev_session_vault = if matches!(decoded_session, DecodedSessionPatch::Unchanged) {
        None
    } else {
        host.vault
            .load_secret(HOST_ACCOUNT_SESSION_VAULT_KEY)
            .await
            .map_err(|err| format!("读取当前服务云端会话失败：{err}"))?
    };
    let had_session = matches!(decoded_session, DecodedSessionPatch::Clear)
        && (host
            .cloud_sync
            .as_ref()
            .is_some_and(|mgr| mgr.has_session())
            || prev_session_vault.is_some());


    // 3. 按 `Vault 凭据 -> host_runtime_prefs.json -> settings.toml` 顺序落盘，任一步失败即逆序尽力回滚。
    let (settings, relay_policy_changed) = persist_patch_files(
        host,
        PersistPatchRequest {
            decoded_secret: &decoded_secret,
            decoded_session: &decoded_session,
            prev_secret: prev_secret.as_deref(),
            prev_session_vault: prev_session_vault.as_deref(),
            prev_prefs: &prev_prefs,
            candidate_prefs: &candidate_prefs,
            prefs_dirty,
            prev_settings: &prev_settings,
            candidate_settings: &candidate_settings,
            settings_dirty,
            expected_rev,
        },
    )
    .await?;

    // 4. 全部磁盘落盘均已成功后，统一发布内存态、编解码状态、`orchestrator` 与云端会话状态。
    let mut committed_codec_pref: Option<(u64, bool)> = None;
    {
        let mut prefs = host.runtime_prefs.lock().unwrap_or_else(|p| p.into_inner());
        if prefs_dirty {
            *prefs = candidate_prefs;
        }
        if hw_pref_changed {
            host.codec_pref_generation.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(hw_enabled) = patch.hardware_codec_enabled {
            // 偏好值、代次和全局用户门控必须在同一把锁内提交，探测捕获才能形成一致快照。
            if !host.loopback_only {
                nndesk_media::set_hardware_codec_user_enabled(hw_enabled);
            }
            committed_codec_pref = Some((
                host.codec_pref_generation.load(Ordering::Acquire),
                prefs.hardware_codec_enabled,
            ));
        }
    }
    if let Some(allow_ft) = pending_allow_file_transfer {
        host.allow_file_transfer.store(allow_ft, Ordering::Relaxed);
    }
    // 仅更新原子上限供活跃会话 ABR 下一拍平滑读取，不因码率上限变更触发端点重绑。
    host.custom_relay_cap_bitrate_kbps
        .store(settings.custom_relay_cap_bitrate_kbps, Ordering::Release);
    if let Some(pref_disp) = pending_preferred_virtual_display
        && let Some(ref sys_vdisp) = host.system_virtual_display
    {
        sys_vdisp.set_preferred_driver(pref_disp);
    }
    if let Some(normalized) = pending_preferred_virtual_audio {
        *host
            .preferred_virtual_mic
            .write()
            .unwrap_or_else(|p| p.into_inner()) = normalized;
    }
    if let Some(keep_vdd) = pending_keep_virtual_displays {
        host.orchestrator
            .set_keep_virtual_displays_on_disconnect(keep_vdd);
        if !keep_vdd {
            let _ = host.reclaim_deferred_headless_display_if_idle();
        }
    }
    if let (Some(hw_enabled), Some((generation, _))) =
        (patch.hardware_codec_enabled, committed_codec_pref)
    {
        codec::apply_hardware_codec_preference(host, hw_enabled, hw_pref_changed, generation);
    }

    host.orchestrator.update_host_name(&settings.device_name);

    match decoded_secret {
        DecodedSecretPatch::Unchanged => {}
        DecodedSecretPatch::Clear => host.orchestrator.set_unattended_secret(None),
        DecodedSecretPatch::Set(raw) => host.orchestrator.set_unattended_secret(Some(raw)),
    }

    let policy_or_name_changed = if let Some(ref mgr) = host.cloud_sync {
        mgr.apply_policy_and_name_local(
            settings.access_policy.clone(),
            patch.allow_same_account,
            settings.device_name.clone(),
        )?
    } else {
        host.orchestrator
            .update_access_policy(settings.access_policy.clone())
            .map_err(|err| format!("更新服务访问策略失败：{err}"))?;
        false
    };
    // 必须在 `apply_policy_and_name_local` / `update_access_policy` 之后提交 `assist_auth_mode`，
    // 使 `HostSessionOrchestrator::set_assist_auth_mode` 同步维护的 `allow_unattended` 成为最终真值。
    if let Some(mode) = pending_assist_auth_mode {
        host.orchestrator
            .set_assist_auth_mode(map_dto_auth_mode(mode));
    }

    let mut session_changed = false;
    match decoded_session {
        DecodedSessionPatch::Unchanged => {}
        DecodedSessionPatch::Clear => {
            if let Some(ref mgr) = host.cloud_sync {
                if let Some(ref op_guard) = _session_op_guard {
                    mgr.commit_cleared_session_memory_with_guard(op_guard)
                        .await?;
                }
                // 注销前只要存在过会话即视为变更，确保后续重算中继提示剥离旧账号自建中继/QAD（Codex S13）。
                session_changed = had_session;
            }
        }
        DecodedSessionPatch::Set { parsed, .. } => {
            if let Some(ref mgr) = host.cloud_sync
                && let Some(ref op_guard) = _session_op_guard
            {
                session_changed = mgr.commit_stored_session_memory_with_guard(op_guard, *parsed)?;
            }
        }
    }
    drop(_session_op_guard);

    let relay_rebind_needed = !host.loopback_only
        && (relay_policy_changed
            || session_changed
            || (relay_patch_present && host.endpoint.relay_policy() != settings.relay_policy));

    if !host.loopback_only
        && let Some(ref mdns) = host.lan_discovery
        && let Err(err) = super::sync_lan_advertising_after_config(
            mdns.as_ref(),
            &prev_settings,
            &settings,
            lan_patch_present,
        )
        .await
    {
        warn!("IPC 配置热更新后刷新 mDNS 广播状态失败：{err}");
    }

    // 修订已在 Step 2 与偏好原子落盘并提交内存，先完成事务修订确认再异步派发中继热切换与云端同步，
    // 绝不让 `apply_relay_policy_with_hint` 内长达数秒的旧端点 `close()` 或远端 HTTP 阻塞 2s IPC 返回。
    revision::confirm_applied(host, config_revision)?;

    if let Some(ref mgr) = host.cloud_sync {
        let sync_cloud = (policy_or_name_changed || relay_policy_changed || session_changed)
            && mgr.has_session();
        mgr.schedule_relay_rebind_and_sync(
            relay_rebind_needed.then(|| settings.relay_policy.clone()),
            sync_cloud,
            session_changed || relay_policy_changed,
        );
    } else if relay_rebind_needed {
        let host_bg = Arc::clone(host);
        let fallback_policy = settings.relay_policy.clone();
        tokio::spawn(async move {
            let target_policy = host_bg
                .settings_store
                .load()
                .await
                .map(|loaded| loaded.relay_policy)
                .unwrap_or(fallback_policy);
            if let Err(err) = host_bg.endpoint.apply_relay_policy(target_policy).await {
                warn!("后台异步更新服务中继策略失败：{err}");
            }
        });
    }

    Ok(())
}
