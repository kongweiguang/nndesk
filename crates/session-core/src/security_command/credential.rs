//! 安全命令凭证、平台执行票据与代次准入校验。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::AppError;

use super::{
    ownership::clear_security_resource_ownership,
    registry::{global_registry, record_effect_for},
};

/// 隐私安全资源规范标识（宿主命令 target 与平台资源归属共用）。
pub const SECURITY_RESOURCE_PRIVACY_SCREEN: &str = "privacy_screen";
/// 物理输入锁资源规范标识。
pub const SECURITY_RESOURCE_INPUT_LOCK: &str = "input_lock";

pub(super) type ResourceKey = (String, &'static str);

/// 安全命令凭证：可跨线程克隆，撤销后所有迟到检查立即失效。
#[derive(Clone, Debug)]
pub struct SecurityCommandCredential {
    pub(super) inner: Arc<CredentialInner>,
}

#[derive(Debug)]
pub(super) struct CredentialInner {
    pub(super) owner: String,
    pub(super) generation: u64,
    pub(super) target: &'static str,
    pub(super) deadline: Instant,
    pub(super) cancelled: AtomicBool,
    pub(super) reason: Mutex<Option<String>>,
    pub(super) started: AtomicBool,
    pub(super) finished: AtomicBool,
    pub(super) effect_committed: AtomicBool,
    pub(super) compensation_restored_active: AtomicBool,
    pub(super) compensation_claimed: AtomicBool,
}

impl SecurityCommandCredential {
    /// 所属会话/资源 owner。
    pub fn owner(&self) -> &str {
        &self.inner.owner
    }

    /// 本命令单调代次。
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    /// 命令目标标签。
    pub fn target(&self) -> &'static str {
        self.inner.target
    }

    /// 是否已被超时/断线显式撤销，或已越过截止时间。
    pub fn is_valid(&self) -> bool {
        self.is_valid_at(Instant::now())
    }

    /// 在指定时间判断凭证是否仍属于当前活跃 `(owner, generation)` 且可产生系统副作用。
    pub fn is_valid_at(&self, now: Instant) -> bool {
        self.can_apply_side_effect_at(now)
    }

    /// 是否已显式撤销。
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// 读取撤销原因。
    pub fn cancel_reason(&self) -> Option<String> {
        self.inner
            .reason
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 撤销本命令并登记被撤销的 `(owner, generation)` 恢复责任；返回是否此前未撤销。
    pub fn cancel(&self, reason: &str) -> bool {
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.cancel_entry(&self.inner, reason)
    }

    /// 标记进入原生副作用调用阶段。
    pub fn mark_started(&self) {
        self.inner.started.store(true, Ordering::Release);
    }

    /// 标记命令结束（正常/失败/放弃都要结束）并释放活跃代次槽位。
    pub fn mark_finished(&self) {
        self.inner.finished.store(true, Ordering::Release);
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.finish_entry(&self.inner);
    }

    /// 是否已完成整个安全命令生命周期（供确定性测试等待超时迟到任务收尾）。
    pub fn is_finished(&self) -> bool {
        self.inner.finished.load(Ordering::Acquire)
    }

    /// 是否已进入过原生副作用阶段。
    pub fn was_started(&self) -> bool {
        self.inner.started.load(Ordering::Acquire)
    }

    /// 平台是否已实际提交过原生 OS 副作用（用于区分未执行即过期与迟到完成需补偿）。
    pub fn effect_committed(&self) -> bool {
        self.inner.effect_committed.load(Ordering::Acquire)
    }

    /// 是否仍是当前活跃 owner/generation 且未超时，可用于平台原生副作用前闸门。
    pub(super) fn can_apply_side_effect_at(&self, now: Instant) -> bool {
        if self.inner.cancelled.load(Ordering::Acquire)
            || self.inner.finished.load(Ordering::Acquire)
            || now > self.inner.deadline
        {
            return false;
        }
        let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        let key = resource_key(&self.inner.owner, self.inner.target);
        registry.latest_registered_generation.get(&key) == Some(&self.inner.generation)
            && registry
                .active
                .get(&key)
                .is_some_and(|set| set.contains(&self.inner.generation))
    }

    /// 是否仍属被撤销且未被更新代次实际提交 OS 副作用接管的 `(owner, generation)`。
    /// 仅登记新请求但未真正提交 OS 副作用的新代次，不得提前剥夺旧已执行请求的补偿资格。
    pub(super) fn can_compensate_effect(&self) -> bool {
        if !self.inner.cancelled.load(Ordering::Acquire)
            || self.inner.finished.load(Ordering::Acquire)
        {
            return false;
        }
        let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        let key = resource_key(&self.inner.owner, self.inner.target);
        let committed = registry
            .committed_owner_generation
            .get(&key)
            .copied()
            .unwrap_or(0);
        committed <= self.inner.generation
    }

    /// 原子认领一次补偿资格，确保被撤销代次最多补偿一次。
    pub(super) fn claim_compensation(&self) -> bool {
        if !self.can_compensate_effect() {
            return false;
        }
        !self.inner.compensation_claimed.swap(true, Ordering::AcqRel)
    }
}

/// 显式平台执行票据：携带凭证跨越 CurtainCommand / 物理输入锁命令 / 阻塞线程，
/// 在获得串行执行权且真正调用 OS 副作用前校验当前活跃或撤销补偿代次。
/// 同时支持绑定 owner 的隐私屏条件释放票据：校验当前全局归属仍属该 owner 且无新活跃 owner 接管。
#[derive(Clone, Debug)]
pub struct SecurityCommandTicket {
    pub(super) credential: SecurityCommandCredential,
    compensating: bool,
    conditional_privacy_owner: Option<String>,
}

impl SecurityCommandTicket {
    /// 构造活跃副作用票据：仅凭证仍为当前活跃 (owner, generation) 时允许执行。
    pub fn effect(credential: &SecurityCommandCredential) -> Self {
        Self {
            credential: credential.clone(),
            compensating: false,
            conditional_privacy_owner: None,
        }
    }

    /// 构造迟到补偿票据：仅凭证仍属被撤销且未被新代次接管的 (owner, generation) 时允许执行。
    pub fn compensation(credential: &SecurityCommandCredential) -> Self {
        Self {
            credential: credential.clone(),
            compensating: true,
            conditional_privacy_owner: None,
        }
    }

    /// 构造绑定指定会话 owner 的条件隐私屏释放票据，供断线守卫原子校验并关闭隐私屏。
    pub fn conditional_privacy_release(owner: &str) -> Self {
        Self {
            credential: detached_privacy_credential(owner),
            compensating: false,
            conditional_privacy_owner: Some(owner.to_owned()),
        }
    }

    /// 关联的安全命令凭证（条件释放票据返回仅承载 owner 的分离凭证）。
    pub fn credential(&self) -> &SecurityCommandCredential {
        &self.credential
    }

    /// 当前票据是否仍处于补偿模式。
    pub const fn is_compensating(&self) -> bool {
        self.compensating
    }

    /// 当前票据是否为绑定 owner 的隐私屏条件释放票据。
    pub fn is_conditional_privacy_release(&self) -> bool {
        self.conditional_privacy_owner.is_some()
    }

    /// 条件释放票据是否因其他 owner 已接管隐私屏而应无副作用跳过。
    pub fn is_conditional_privacy_release_skipped(&self) -> bool {
        self.conditional_privacy_owner
            .as_deref()
            .is_some_and(|owner| check_privacy_owner_release(owner).is_err())
    }

    /// 在真正执行 OS 副作用前显式校验代次，不依赖调用线程的 thread-local 上下文。
    pub fn check(&self) -> Result<(), AppError> {
        if let Some(owner) = &self.conditional_privacy_owner {
            return check_privacy_owner_release(owner);
        }
        check_credential_allowed(&self.credential, self.compensating)
    }

    /// 原生副作用提交后显式登记真实生效资源归属并标记副作用已真实发生。
    pub fn record_outcome(&self, active: bool) {
        if let Some(owner) = &self.conditional_privacy_owner {
            if !active {
                clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
            }
            return;
        }
        record_effect_for(&self.credential.inner, self.compensating, active);
    }

    /// 同一登记表锁内原子复核票据仍有效并提交 effect_committed 与资源归属；
    /// 返回 false 表示期间已撤销/被替代，调用方必须本地回滚且不得让外层触发补偿。
    pub fn try_commit_effect(&self, active: bool) -> bool {
        if let Some(owner) = &self.conditional_privacy_owner {
            if check_privacy_owner_release(owner).is_err() {
                return false;
            }
            if !active {
                clear_security_resource_ownership(owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
            }
            return true;
        }
        if self.compensating {
            return false;
        }
        let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
        registry.try_commit_effect(self, active)
    }

    /// 补偿成功恢复为原 Active 模式时保留既有资源归属，禁止补偿收尾按 Off 清理。
    pub fn mark_compensation_active_target(&self) {
        if self.compensating {
            self.credential
                .inner
                .compensation_restored_active
                .store(true, Ordering::Release);
        }
    }

    /// 仅标记已真实提交副作用但不改写资源归属（用于多 owner 持有引用解除）。
    pub fn note_effect_committed(&self) {
        if self.conditional_privacy_owner.is_some() {
            return;
        }
        if !self.compensating {
            self.credential
                .inner
                .effect_committed
                .store(true, Ordering::Release);
        }
    }
}

/// 为条件释放票据构造不参与代次登记的分离凭证，仅用于承载 owner/target 元数据。
fn detached_privacy_credential(owner: &str) -> SecurityCommandCredential {
    SecurityCommandCredential {
        inner: Arc::new(CredentialInner {
            owner: owner.to_owned(),
            generation: 0,
            target: SECURITY_RESOURCE_PRIVACY_SCREEN,
            deadline: Instant::now() + Duration::from_secs(86_400),
            cancelled: AtomicBool::new(false),
            reason: Mutex::new(None),
            started: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            effect_committed: AtomicBool::new(false),
            compensation_restored_active: AtomicBool::new(false),
            compensation_claimed: AtomicBool::new(false),
        }),
    }
}

/// 校验条件释放票据是否仍可释放全局隐私屏，仅以已实际提交 OS 副作用的归属为准。
fn check_privacy_owner_release(owner: &str) -> Result<(), AppError> {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    // 仅以已真正提交 OS 副作用的当前归属判断接管：仅登记但未提交的新 owner 不算接管，
    // 否则旧 owner 断线释放会被误跳过并留下无人负责的残留幕布。
    if let Some((held_owner, _)) = registry
        .held_resources
        .get(SECURITY_RESOURCE_PRIVACY_SCREEN)
        && held_owner != owner
    {
        return Err(AppError::InvalidState(format!(
            "隐私屏已由其他 owner 接管（请求 owner={owner}，当前 owner={held_owner}）"
        )));
    }
    Ok(())
}

/// 校验凭证在当前模式下是否允许执行原生副作用或迟到补偿。
pub(super) fn check_credential_allowed(
    credential: &SecurityCommandCredential,
    compensating: bool,
) -> Result<(), AppError> {
    let allowed = if compensating {
        credential.can_compensate_effect()
    } else {
        credential.can_apply_side_effect_at(Instant::now())
    };
    if allowed {
        Ok(())
    } else {
        Err(AppError::InvalidState(format!(
            "安全命令代次已过期或被更新代次接管（owner={}，generation={}，target={}）",
            credential.owner(),
            credential.generation(),
            credential.target()
        )))
    }
}

/// 构造代次槽位键；隐私屏为进程级单例，跨 owner 共用同一全局代次槽。
pub(super) fn resource_key(owner: &str, target: &'static str) -> ResourceKey {
    // 隐私屏是进程级全局单例资源：跨 owner 共用同一全局代次槽，避免新会话接管后旧会话仍可操作/补偿。
    if target == SECURITY_RESOURCE_PRIVACY_SCREEN {
        (String::new(), target)
    } else {
        (owner.to_owned(), target)
    }
}

/// 平台迟到补偿回调签名：显式接收补偿票据以跨越阻塞线程复核代次。
pub type SecurityCompensationCallback =
    dyn Fn(&SecurityCommandTicket) -> Result<(), AppError> + Send + Sync;
