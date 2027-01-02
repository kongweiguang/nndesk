//! MttVDD 独占事务守卫：持有操作闸门并维护活动租约的提交、保留与中止收敛。
//!
//! @author kongweiguang

use super::{MttVddOpError, MttVddPool, lock::LockGuard};

/// 独占事务守卫：持有操作闸门，并在进入前无活动租约时临时获取独占活动租约。
pub(crate) struct ExclusiveTx {
    pub(super) gate: Option<LockGuard>,
    pub(super) new_lease: Option<LockGuard>,
    pub(super) had_active_lease: bool,
}

impl ExclusiveTx {
    pub(super) fn had_active_lease(&self) -> bool {
        self.had_active_lease
    }

    /// 结束事务并确定活动租约去留：保留活动屏时把新租约登记进池状态，归零时释放租约。
    /// 若提交后登记/释放状态失败，返回显式已提交错误（绝不误报为已回滚）；成功后清理池内待恢复缓存。
    pub(super) fn finish(self, pool: &MttVddPool, keep_active: bool) -> Result<(), MttVddOpError> {
        self.finish_with_pending_policy(pool, keep_active, true)
    }

    /// 回滚失败已登记待恢复记录时结束事务：只收敛锁与租约状态，绝不清空 `pending_recovery`，
    /// 保证 `pending_recovery()` 持续可见直到恢复真正成功。
    pub(super) fn finish_preserving_pending(
        self,
        pool: &MttVddPool,
        keep_active: bool,
    ) -> Result<(), MttVddOpError> {
        self.finish_with_pending_policy(pool, keep_active, false)
    }

    /// 锁与租约收敛实现；`clear_pending` 仅在正常事务提交或成功恢复后为真。
    fn finish_with_pending_policy(
        mut self,
        pool: &MttVddPool,
        keep_active: bool,
        clear_pending: bool,
    ) -> Result<(), MttVddOpError> {
        if keep_active {
            if let Some(lease) = self.new_lease.take() {
                match pool.lock_inner() {
                    Ok(mut inner) => {
                        inner.owner_lease = Some(lease);
                        if clear_pending {
                            inner.pending_recovery = None;
                        }
                    }
                    Err(err) => {
                        // 提交已生效且屏幕已激活，必须保留 OS 租约直到进程退出以免显示失去保护。
                        std::mem::forget(lease);
                        drop(self.gate.take());
                        return Err(MttVddOpError::RollbackPending(format!(
                            "MttVDD 事务已提交并激活显示，但登记占用租约失败：{err}"
                        )));
                    }
                }
            } else if clear_pending {
                match pool.lock_inner() {
                    Ok(mut inner) => inner.pending_recovery = None,
                    Err(err) => {
                        drop(self.gate.take());
                        return Err(MttVddOpError::RollbackPending(format!(
                            "MttVDD 事务已提交，但清理池内待恢复缓存失败：{err}"
                        )));
                    }
                }
            }
        } else {
            drop(self.new_lease.take());
            match pool.lock_inner() {
                Ok(mut inner) => {
                    inner.owner_lease = None;
                    if clear_pending {
                        inner.pending_recovery = None;
                    }
                }
                Err(err) => {
                    drop(self.gate.take());
                    return Err(MttVddOpError::RollbackPending(format!(
                        "MttVDD 事务已提交归零，但清理池内租约状态失败：{err}"
                    )));
                }
            }
        }
        drop(self.gate.take());
        Ok(())
    }

    /// 事务未提交即失败时放弃新获取的租约并释放闸门；原有活动租约始终留在池状态中保持保护。
    pub(super) fn abort(mut self, err: MttVddOpError) -> MttVddOpError {
        drop(self.new_lease.take());
        drop(self.gate.take());
        err
    }
}
