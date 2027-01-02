//! 自建中继与 STUN 发现提示刷新、健康元数据持久化与自动切换（`account_sync::tasks` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex, OnceLock, atomic::Ordering};

use nndesk_core::ports::{
    storage::{SecretVault, SettingsStore},
    transport::RelayPolicy,
};
use nndesk_net::CustomRelayHint;
use tracing::{info, warn};

use super::super::{
    ACCOUNT_SESSION_VAULT_KEY, AccountSyncManager, DiscoveredRelayInfo, relay::hint_from_health,
};
use crate::{server_client::ServerHealthResponse, shared_peer::resolve_effective_device_name};

/// 中继落盘前的集成测试观察点；回调克隆后再执行，避免测试门控中毒全局登记锁。
type AdvertisedRelaySaveHook = Arc<dyn Fn() + Send + Sync + 'static>;
static ADVERTISED_RELAY_SAVE_HOOK: OnceLock<Mutex<Option<AdvertisedRelaySaveHook>>> =
    OnceLock::new();

/// 获取中继落盘测试观察点，仅供确定性编排并发设置事务。
fn advertised_relay_save_hook() -> &'static Mutex<Option<AdvertisedRelaySaveHook>> {
    ADVERTISED_RELAY_SAVE_HOOK.get_or_init(|| Mutex::new(None))
}

impl AccountSyncManager {
    /// 启动恢复登录态后重新挂载发现提示。
    ///
    /// 设计原因：自建 STUN 站点与中继策略无关，纯 STUN 服务器（无 `relay_url`）也必须生效；
    /// QAD 端口与固定证书只由 `apply_relay_policy_with_hint` 在 `Custom` 下采用。
    pub(in crate::account::account_sync) async fn reapply_matching_custom_relay_hint(&self) {
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        if matches!(current.relay_policy, RelayPolicy::Disabled) {
            return;
        }
        let hint = self.nat_discovery_hint_for(&current.relay_policy);
        if hint != CustomRelayHint::default()
            && let Err(err) = self
                .endpoint
                .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                .await
        {
            warn!("启动恢复自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 把最新健康响应中的 STUN 站点与 QAD 提示实时推给端点。
    pub(in crate::account::account_sync) async fn apply_health_hint(
        &self,
        health: &ServerHealthResponse,
    ) {
        let policy = self.endpoint.relay_policy();
        if matches!(policy, RelayPolicy::Disabled) {
            return;
        }
        let urls = match &policy {
            RelayPolicy::Custom(urls) => urls.clone(),
            RelayPolicy::DefaultN0 | RelayPolicy::Disabled => Vec::new(),
        };
        let hint = hint_from_health(&urls, &policy, health);
        if let Err(err) = self
            .endpoint
            .apply_relay_policy_with_hint(policy, hint)
            .await
        {
            warn!("应用自建 STUN 站点与中继 QAD 提示失败：{err}");
        }
    }

    /// 缓存健康检查通告的中继地址、QAD 端口与固定证书 PEM。
    pub(in crate::account::account_sync) fn record_discovered_health(
        &self,
        health: &ServerHealthResponse,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_stun_ports: health.relay_stun_ports,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
            nat_discovery: health.nat_discovery.clone(),
        };
    }

    /// 仅当当前登录代次仍匹配且存在会话时写入发现的中继元信息，返回是否采纳；
    /// 防止启动恢复的迟到健康响应污染已切换的新账号会话。
    pub(in crate::account::account_sync) fn record_discovered_health_if_generation(
        &self,
        expected_gen: u64,
        health: &ServerHealthResponse,
    ) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.session_generation.load(Ordering::SeqCst) != expected_gen || guard.session.is_none()
        {
            return false;
        }
        guard.discovered_relay = DiscoveredRelayInfo {
            relay_url: health.relay_url.clone(),
            relay_quic_port: health.relay_quic_port,
            relay_stun_ports: health.relay_stun_ports,
            relay_quic_cert_pem: health.relay_quic_cert_pem.clone(),
            nat_discovery: health.nat_discovery.clone(),
        };
        true
    }

    /// 刷新已登录会话内存快照中的中继元信息；当 `relay_url`、`relay_quic_port` 或 `relay_quic_cert_pem`
    /// 较本地 Vault 缓存发生变化时同步加密写回 `EncryptedSecretVault`，确保下次冷启动直接使用最新 QAD 证书与端口。
    /// 设计约束：写回全程持有 `session_op_lock` 并在写入前核验 `expected_gen`，
    /// 保证过期启动恢复流程永远不能覆盖新登录账号所写入的 Vault 会话。
    pub(in crate::account::account_sync) async fn update_session_relay_metadata_and_persist(
        &self,
        expected_gen: u64,
        health: &ServerHealthResponse,
    ) {
        let _op_guard = self.session_op_lock.lock().await;
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return;
        }
        let updated_to_persist = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.session_generation.load(Ordering::SeqCst) != expected_gen {
                return;
            }
            let Some(sess) = guard.session.as_mut() else {
                return;
            };
            let changed = sess.relay_url != health.relay_url
                || sess.relay_quic_port != health.relay_quic_port
                || sess.relay_stun_ports != health.relay_stun_ports
                || sess.relay_quic_cert_pem != health.relay_quic_cert_pem
                || sess.nat_discovery != health.nat_discovery;
            if !changed {
                return;
            }
            sess.relay_url = health.relay_url.clone();
            sess.relay_quic_port = health.relay_quic_port;
            sess.relay_stun_ports = health.relay_stun_ports;
            sess.relay_quic_cert_pem = health.relay_quic_cert_pem.clone();
            sess.nat_discovery = health.nat_discovery.clone();
            sess.clone()
        };
        if self.session_generation.load(Ordering::SeqCst) != expected_gen {
            return;
        }
        match serde_json::to_vec(&updated_to_persist) {
            Ok(encoded) => {
                if let Err(err) = self
                    .vault
                    .store_secret(ACCOUNT_SESSION_VAULT_KEY, &encoded)
                    .await
                {
                    warn!("持久化刷新后的自建中继 QAD 元信息至加密 Vault 失败：{err}");
                }
            }
            Err(err) => {
                warn!("编码刷新后的账号会话 JSON 失败：{err}");
            }
        }
    }

    /// 安装或清除中继落盘前的测试观察点；生产路径不安装时仅检查空观察点。
    #[doc(hidden)]
    pub fn set_advertised_relay_save_hook_for_test(
        &self,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) {
        *advertised_relay_save_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// 在中继写盘前执行测试观察点，回调期间不持有登记表锁，避免门控与测试清理形成死锁。
    fn run_advertised_relay_save_hook_for_test(&self) {
        let hook = advertised_relay_save_hook()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// 登录/注册发现自建中继后自动应用或挂载 QAD 提示（尊重用户显式自定义或禁用中继策略）。
    ///
    /// 设计原因（Codex M09 / P2-01）：若已注入 `settings_save_lock`，持锁后若可取得 `DesktopRuntime` 弱引用，
    /// 必须先调用 `drain_settings_save_queue_locked` 排空待落盘 GUI 设置队列，再读取最新磁盘设置与修订号，
    /// 避免并发 GUI 保存队列中的修订因 CAS 冲突而丢失，同时保留内存中已与 OS 对账的 `launch_on_startup`。
    /// 已落盘后的提交流程必须同步维护缓存修订与 `last_confirmed`，且不得把并发 GUI 自启草稿写入确认基线。
    pub(super) async fn auto_apply_advertised_relay(&self, relay_url: &str) {
        let _save_guard = match self.settings_save_lock.get() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let runtime = self.runtime_weak.get().and_then(std::sync::Weak::upgrade);
        if let Some(rt) = &runtime {
            rt.drain_settings_save_queue_locked().await;
        }
        let current = match self.settings_store.load().await {
            Ok(settings) => settings,
            Err(_) => self
                .cached_settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
        };
        let urls = vec![relay_url.to_owned()];
        let hint = self.custom_relay_hint_for(&urls);

        match &current.relay_policy {
            RelayPolicy::DefaultN0 => {
                let mut next = current.clone();
                next.device_name = resolve_effective_device_name(&next.device_name);
                next.relay_policy = RelayPolicy::Custom(urls);
                // 测试可在此暂停已排空队列、尚未写盘的中继保存，确定性插入 GUI 乐观事务。
                self.run_advertised_relay_save_hook_for_test();
                if let Ok(saved) = self
                    .settings_store
                    .save_if_revision_matches(&next, current.revision)
                    .await
                {
                    *self.device_name.lock().unwrap_or_else(|p| p.into_inner()) =
                        saved.device_name.clone();
                    self.host_orchestrator.update_host_name(&saved.device_name);
                    if let Some(rt) = &runtime {
                        // 专用提交流程以已确认自启值更新基线，并避让队列中的 GUI 乐观草稿。
                        rt.commit_advertised_relay_settings(saved.clone());
                    } else {
                        // 独立管理器或运行时已销毁时保留原有原始锁回退路径（一并保留静默自启标志）。
                        let cached = self
                            .cached_settings
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        let mut updated = saved.clone();
                        updated.launch_on_startup = cached.launch_on_startup;
                        updated.launch_minimized_on_startup = cached.launch_minimized_on_startup;
                        updated.language = cached.language;
                        drop(cached);
                        *self
                            .cached_settings
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = updated;
                    }
                    let _ = self
                        .endpoint
                        .apply_relay_policy_with_hint(saved.relay_policy.clone(), hint)
                        .await;
                    if let Some(ref svc) = self.service_host {
                        svc.push_config_async(nndesk_platform::HostServiceConfigPatch {
                            relay_policy: Some(saved.relay_policy),
                            ..nndesk_platform::HostServiceConfigPatch::default()
                        });
                    }
                    info!(%relay_url, "已从默认 N0 自动切换并持久化为自建中继");
                }
            }
            RelayPolicy::Custom(existing) if urls_contain_relay(existing, relay_url) => {
                let _ = self
                    .endpoint
                    .apply_relay_policy_with_hint(current.relay_policy.clone(), hint)
                    .await;
            }
            RelayPolicy::Disabled | RelayPolicy::Custom(_) => {}
        }
    }
}

/// 忽略首尾空白与尾部斜杠，判断自定义中继 URL 列表是否指向指定通告中继地址。
pub(in crate::account::account_sync) fn urls_contain_relay(
    urls: &[String],
    advertised: &str,
) -> bool {
    let target = advertised.trim().trim_end_matches('/');
    if target.is_empty() {
        return false;
    }
    urls.iter().any(|entry| {
        entry
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(target)
    })
}
