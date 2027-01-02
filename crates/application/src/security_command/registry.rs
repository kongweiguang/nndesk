//! 全局安全命令登记表、线程执行作用域守卫与副作用归属登记。
//!
//! @author kongweiguang

use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::AppError;

use super::credential::{
    CredentialInner, ResourceKey, SECURITY_RESOURCE_INPUT_LOCK, SecurityCommandCredential,
    SecurityCommandTicket, check_credential_allowed, resource_key,
};

/// 全局命令登记表：记录活跃/被撤销的 `(owner, generation)` 及实际副作用资源归属。
#[derive(Default)]
pub(super) struct SecurityCommandRegistry {
    pub(super) next_generation: u64,
    pub(super) entries: Vec<Weak<CredentialInner>>,
    /// 最新登记的请求代次：用于阻断尚未开始/尚未提交的过期票据副作用。
    pub(super) latest_registered_generation: HashMap<ResourceKey, u64>,
    /// 最新真正提交过 OS 副作用的代次：用于阻止旧代次覆盖已实际接管的 owner 状态。
    pub(super) committed_owner_generation: HashMap<ResourceKey, u64>,
    pub(super) active: HashMap<ResourceKey, BTreeSet<u64>>,
    pub(super) held_resources: HashMap<&'static str, (String, u64)>,
    pub(super) recovery_resources: HashMap<&'static str, BTreeSet<String>>,
}

impl SecurityCommandRegistry {
    /// 与注册/撤销/归属更新共用同一登记表锁，原子校验有效代次并提交副作用与归属。
    pub(super) fn try_commit_effect(
        &mut self,
        ticket: &SecurityCommandTicket,
        active: bool,
    ) -> bool {
        let entry = &ticket.credential.inner;
        if entry.cancelled.load(Ordering::Acquire)
            || entry.finished.load(Ordering::Acquire)
            || Instant::now() > entry.deadline
        {
            return false;
        }
        let key = resource_key(&entry.owner, entry.target);
        if self.latest_registered_generation.get(&key) != Some(&entry.generation)
            || !self
                .active
                .get(&key)
                .is_some_and(|set| set.contains(&entry.generation))
        {
            return false;
        }
        let committed = self
            .committed_owner_generation
            .get(&key)
            .copied()
            .unwrap_or(0);
        if entry.generation < committed {
            return false;
        }
        if entry.effect_committed.load(Ordering::Acquire) {
            return true;
        }
        entry.effect_committed.store(true, Ordering::Release);
        self.committed_owner_generation
            .insert(key, entry.generation);
        if active {
            self.held_resources
                .insert(entry.target, (entry.owner.clone(), entry.generation));
            remove_recovery_owner(self, entry.target, &entry.owner);
        } else {
            self.held_resources.remove(entry.target);
            remove_recovery_owner(self, entry.target, &entry.owner);
        }
        true
    }

    /// 登记新命令并推进全局单调代次，同时惰性清理已结束的弱引用条目。
    fn register(
        &mut self,
        owner: &str,
        target: &'static str,
        timeout: Duration,
    ) -> SecurityCommandCredential {
        self.entries.retain(|weak| {
            weak.upgrade()
                .is_some_and(|entry| !entry.finished.load(Ordering::Acquire))
        });
        self.next_generation = self.next_generation.saturating_add(1);
        let generation = self.next_generation;
        let inner = Arc::new(CredentialInner {
            owner: owner.to_owned(),
            generation,
            target,
            deadline: Instant::now() + timeout,
            cancelled: AtomicBool::new(false),
            reason: Mutex::new(None),
            started: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            effect_committed: AtomicBool::new(false),
            compensation_restored_active: AtomicBool::new(false),
            compensation_claimed: AtomicBool::new(false),
        });
        let key = resource_key(owner, target);
        self.latest_registered_generation
            .insert(key.clone(), generation);
        self.active
            .entry(key.clone())
            .or_default()
            .insert(generation);
        self.entries.push(Arc::downgrade(&inner));
        SecurityCommandCredential { inner }
    }

    /// 标记条目已撤销并从活跃代次集合中摘除。
    pub(super) fn cancel_entry(&mut self, entry: &CredentialInner, reason: &str) -> bool {
        let was_new = !entry.cancelled.swap(true, Ordering::AcqRel);
        let mut slot = entry.reason.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(reason.to_owned());
        }
        drop(slot);
        let key = resource_key(&entry.owner, entry.target);
        if let Some(set) = self.active.get_mut(&key) {
            set.remove(&entry.generation);
            if set.is_empty() {
                self.active.remove(&key);
            }
        }
        was_new
    }

    /// 收尾条目：释放活跃槽位、清理弱引用并按需回收空闲物理输入锁 owner 条目。
    pub(super) fn finish_entry(&mut self, entry: &CredentialInner) {
        let key = resource_key(&entry.owner, entry.target);
        if let Some(set) = self.active.get_mut(&key) {
            set.remove(&entry.generation);
            if set.is_empty() {
                self.active.remove(&key);
            }
        }
        self.entries.retain(|weak| {
            weak.upgrade()
                .is_some_and(|item| !item.finished.load(Ordering::Acquire))
        });
        self.reclaim_idle_input_lock_owner(&entry.owner, entry.target);
    }

    /// 当物理输入锁维度的指定会话 owner 满足「无活跃命令、无当前持有者、无待恢复记录、无在途补偿/命令」时，
    /// 回收其 `latest_registered_generation` 与 `committed_owner_generation` 条目，防止长期服务内存单调增长；
    /// 共享隐私屏资源继续保留全局单调代次保护，绝不回收。
    pub(super) fn reclaim_idle_input_lock_owner(&mut self, owner: &str, target: &'static str) {
        if target != SECURITY_RESOURCE_INPUT_LOCK {
            return;
        }
        self.entries.retain(|weak| {
            weak.upgrade()
                .is_some_and(|item| !item.finished.load(Ordering::Acquire))
        });
        let key = resource_key(owner, target);
        let has_active = self
            .active
            .get(&key)
            .is_some_and(|generations| !generations.is_empty());
        let is_held_by_owner = self
            .held_resources
            .get(target)
            .is_some_and(|(held_owner, _)| held_owner == owner);
        let has_recovery = self
            .recovery_resources
            .get(target)
            .is_some_and(|owners| owners.contains(owner));
        let has_unfinished_or_inflight =
            self.entries.iter().filter_map(Weak::upgrade).any(|item| {
                item.target == target
                    && item.owner == owner
                    && !item.finished.load(Ordering::Acquire)
            });
        if !has_active && !is_held_by_owner && !has_recovery && !has_unfinished_or_inflight {
            self.latest_registered_generation.remove(&key);
            self.committed_owner_generation.remove(&key);
        }
    }

    /// 撤销指定 owner 全部未完成安全命令，返回本次新撤销的条数。
    fn revoke_owner(&mut self, owner: &str) -> usize {
        let targets: Vec<Arc<CredentialInner>> = self
            .entries
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|entry| entry.owner == owner && !entry.finished.load(Ordering::Acquire))
            .collect();
        let mut revoked = 0usize;
        for entry in targets {
            if self.cancel_entry(&entry, "会话断线/退出撤销待决安全命令") {
                revoked += 1;
            }
        }
        revoked
    }

    /// 统计指定 owner 当前仍有效且未完成的安全命令数。
    fn active_count(&self, owner: &str) -> usize {
        self.entries
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|entry| {
                !entry.finished.load(Ordering::Acquire)
                    && entry.owner == owner
                    && !entry.cancelled.load(Ordering::Acquire)
            })
            .count()
    }
}

/// 获取进程级全局安全命令登记表互斥锁。
pub(super) fn global_registry() -> &'static Mutex<SecurityCommandRegistry> {
    static REGISTRY: OnceLock<Mutex<SecurityCommandRegistry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(SecurityCommandRegistry::default()))
}

/// 入队前登记一条安全命令，返回带 owner/代次/截止时间的凭证。
pub fn register_security_command(
    owner: &str,
    target: &'static str,
    timeout: Duration,
) -> SecurityCommandCredential {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .register(owner, target, timeout)
}

/// 撤销指定 owner 全部未完成安全命令（断线/退出必须先调用）。
pub fn revoke_security_commands_for_owner(owner: &str) -> usize {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .revoke_owner(owner)
}

/// 查询指定 owner 当前仍有效且未完成的安全命令数（诊断与确定性测试）。
pub fn active_security_command_count(owner: &str) -> usize {
    global_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .active_count(owner)
}

/// 平台安全副作用线程上下文：区分正在产生副作用与正在执行迟到补偿。
#[derive(Clone)]
struct ExecutionScopeEntry {
    credential: SecurityCommandCredential,
    compensating: bool,
}

thread_local! {
    static SECURITY_EXECUTION_SCOPES: RefCell<Vec<ExecutionScopeEntry>> =
        const { RefCell::new(Vec::new()) };
}

/// RAII 线程上下文守卫，退出时恢复上一层作用域避免嵌套污染。
pub(super) struct ExecutionScopeGuard;

impl ExecutionScopeGuard {
    /// 压入当前线程的安全命令执行作用域。
    pub(super) fn enter(credential: SecurityCommandCredential, compensating: bool) -> Self {
        SECURITY_EXECUTION_SCOPES.with(|scopes| {
            scopes.borrow_mut().push(ExecutionScopeEntry {
                credential,
                compensating,
            });
        });
        Self
    }
}

impl Drop for ExecutionScopeGuard {
    /// 退出作用域时弹出栈顶记录，避免嵌套污染外层上下文。
    fn drop(&mut self) {
        SECURITY_EXECUTION_SCOPES.with(|scopes| {
            scopes.borrow_mut().pop();
        });
    }
}

/// 读取当前线程栈顶安全命令执行作用域。
fn current_execution_scope() -> Option<ExecutionScopeEntry> {
    SECURITY_EXECUTION_SCOPES.with(|scopes| scopes.borrow().last().cloned())
}

/// 平台原生副作用前代次闸门：无作用域（普通非命令调用）放行；
/// 处于安全命令作用域时仅当前活跃代次可执行副作用，仅被撤销且未被接管的代次可执行补偿。
pub fn ensure_platform_security_effect_allowed() -> Result<(), AppError> {
    let Some(scope) = current_execution_scope() else {
        return Ok(());
    };
    check_credential_allowed(&scope.credential, scope.compensating)
}

/// 平台副作用成功后的资源归属登记：记录真实生效资源所属 `(owner, generation)`，
/// 供断线守卫只回收自身会话资源并防止其他会话误清理。
pub fn record_platform_security_effect_outcome(active: bool) {
    let Some(scope) = current_execution_scope() else {
        return;
    };
    record_effect_for(&scope.credential.inner, scope.compensating, active);
}

/// 按凭证代次记录已提交的原生副作用及对应资源归属，拦截迟到旧代次覆盖新接管状态。
pub(super) fn record_effect_for(entry: &CredentialInner, compensating: bool, active: bool) {
    if !compensating {
        entry.effect_committed.store(true, Ordering::Release);
    }
    let key = resource_key(&entry.owner, entry.target);
    let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    if compensating {
        if !active {
            if registry
                .held_resources
                .get(entry.target)
                .is_some_and(|(owner, generation)| {
                    owner == &entry.owner && *generation == entry.generation
                })
            {
                registry.held_resources.remove(entry.target);
            }
            remove_recovery_owner(&mut registry, entry.target, &entry.owner);
        }
        return;
    }
    let committed = registry
        .committed_owner_generation
        .get(&key)
        .copied()
        .unwrap_or(0);
    if entry.generation < committed {
        // 已有更新代次实际提交 OS 副作用完成接管：迟到旧代次既不得改归属也不得覆盖新状态。
        return;
    }
    registry
        .committed_owner_generation
        .insert(key, entry.generation);
    if active {
        registry
            .held_resources
            .insert(entry.target, (entry.owner.clone(), entry.generation));
        remove_recovery_owner(&mut registry, entry.target, &entry.owner);
    } else {
        registry.held_resources.remove(entry.target);
        remove_recovery_owner(&mut registry, entry.target, &entry.owner);
    }
}

/// 从指定资源的待恢复集合中移除 owner，集合清空时同步回收键。
pub(super) fn remove_recovery_owner(
    registry: &mut SecurityCommandRegistry,
    target: &'static str,
    owner: &str,
) {
    let remove_set = registry
        .recovery_resources
        .get_mut(target)
        .map(|owners| {
            owners.remove(owner);
            owners.is_empty()
        })
        .unwrap_or(false);
    if remove_set {
        registry.recovery_resources.remove(target);
    }
}

/// 登记补偿失败后的会话恢复责任，供断线守卫或诊断追踪。
pub(super) fn mark_compensation_recovery(credential: &SecurityCommandCredential) {
    let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .recovery_resources
        .entry(credential.inner.target)
        .or_default()
        .insert(credential.inner.owner.clone());
}
