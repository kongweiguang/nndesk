//! 安全资源归属查询、恢复责任清除与注册表驻留诊断。
//!
//! @author kongweiguang

use std::sync::{Weak, atomic::Ordering};

use super::{
    credential::{
        ResourceKey, SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN, resource_key,
    },
    registry::{global_registry, remove_recovery_owner},
};

/// 指定 owner 前缀下的安全命令注册表条目诊断快照（供内存有界回收回归测试验证）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SecurityRegistryDiagnostics {
    pub input_lock_latest_registered_count: usize,
    pub input_lock_committed_owner_count: usize,
    pub input_lock_active_count: usize,
    pub input_lock_recovery_owner_count: usize,
    pub input_lock_unfinished_entry_count: usize,
    pub input_lock_held_by_prefix: bool,
    pub privacy_committed_generation: Option<u64>,
}

/// 统计指定 `owner_prefix` 在物理输入锁维度的注册表驻留条目数，以及共享隐私屏全局代次水位。
pub fn security_registry_diagnostics_for_owner_prefix(
    owner_prefix: &str,
) -> SecurityRegistryDiagnostics {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    let matches_input_lock_key = |(owner, target): &ResourceKey| -> bool {
        *target == SECURITY_RESOURCE_INPUT_LOCK && owner.starts_with(owner_prefix)
    };
    let input_lock_latest_registered_count = registry
        .latest_registered_generation
        .keys()
        .filter(|key| matches_input_lock_key(key))
        .count();
    let input_lock_committed_owner_count = registry
        .committed_owner_generation
        .keys()
        .filter(|key| matches_input_lock_key(key))
        .count();
    let input_lock_active_count = registry
        .active
        .iter()
        .filter(|(key, set)| matches_input_lock_key(key) && !set.is_empty())
        .count();
    let input_lock_recovery_owner_count = registry
        .recovery_resources
        .get(SECURITY_RESOURCE_INPUT_LOCK)
        .map(|owners| {
            owners
                .iter()
                .filter(|owner| owner.starts_with(owner_prefix))
                .count()
        })
        .unwrap_or(0);
    let input_lock_unfinished_entry_count = registry
        .entries
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|entry| {
            entry.target == SECURITY_RESOURCE_INPUT_LOCK
                && entry.owner.starts_with(owner_prefix)
                && !entry.finished.load(Ordering::Acquire)
        })
        .count();
    let input_lock_held_by_prefix = registry
        .held_resources
        .get(SECURITY_RESOURCE_INPUT_LOCK)
        .is_some_and(|(held_owner, _)| held_owner.starts_with(owner_prefix));
    let privacy_key = resource_key("", SECURITY_RESOURCE_PRIVACY_SCREEN);
    let privacy_committed_generation = registry
        .committed_owner_generation
        .get(&privacy_key)
        .copied();
    SecurityRegistryDiagnostics {
        input_lock_latest_registered_count,
        input_lock_committed_owner_count,
        input_lock_active_count,
        input_lock_recovery_owner_count,
        input_lock_unfinished_entry_count,
        input_lock_held_by_prefix,
        privacy_committed_generation,
    }
}

/// 查询指定规范资源是否仍实际归属该会话 owner（仅用于断线守卫自身资源判定）。
pub fn security_resource_owned_by(owner: &str, target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .held_resources
        .get(target)
        .is_some_and(|(held_owner, _)| held_owner == owner)
}

/// 查询资源当前是否有明确归属 owner（区分旧测试桩无归属记录与已被其他会话接管）。
pub fn security_resource_has_owner(target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry.held_resources.contains_key(target)
}

/// 查询指定会话 owner 是否仍有失败的补偿恢复责任。
pub fn security_resource_recovery_pending_for_owner(owner: &str, target: &'static str) -> bool {
    let registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    registry
        .recovery_resources
        .get(target)
        .is_some_and(|owners| owners.contains(owner))
}

/// 守卫确认自身资源已恢复后清除归属与恢复责任（不得影响其他会话）。
/// 隐私屏为进程级全局单例：只要当前没有其他 owner 持有 held_resources（为空或持有者就是本 owner），
/// 以其他会话最早活跃代次为上限推进 `committed_owner_generation`，令断线前任何迟到补偿票据失效而不误伤已登记的新会话；
/// 若当前不存在其他会话的活跃命令，则同步推进 `next_generation` 保证未来新会话获得严格更大的代次。
pub fn clear_security_resource_ownership(owner: &str, target: &'static str) {
    let mut registry = global_registry().lock().unwrap_or_else(|p| p.into_inner());
    let clear_held = registry
        .held_resources
        .get(target)
        .is_some_and(|(held_owner, _)| held_owner == owner);
    if clear_held {
        registry.held_resources.remove(target);
    }
    if target == SECURITY_RESOURCE_PRIVACY_SCREEN {
        let held_by_other = registry
            .held_resources
            .get(target)
            .is_some_and(|(held_owner, _)| held_owner != owner);
        if !held_by_other {
            let key = resource_key(owner, target);
            // 共享隐私屏全部会话复用同一 key，须从凭证项反查是否存在其他会话的活跃命令。
            let active = registry.active.get(&key);
            let min_other_gen = registry
                .entries
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|entry| {
                    entry.target == target
                        && entry.owner != owner
                        && active.is_some_and(|set| set.contains(&entry.generation))
                })
                .map(|entry| entry.generation)
                .min();
            let advanced = min_other_gen.unwrap_or_else(|| {
                registry.next_generation = registry.next_generation.saturating_add(1);
                registry.next_generation
            });
            let entry = registry.committed_owner_generation.entry(key).or_insert(0);
            if *entry < advanced {
                *entry = advanced;
            }
        }
    }
    remove_recovery_owner(&mut registry, target, owner);
    registry.reclaim_idle_input_lock_owner(owner, target);
}
