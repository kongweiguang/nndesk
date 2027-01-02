//! Windows 真断信号熄屏（`PrivacyTakeover`）虚拟屏接管、保留名单拓扑核验与恢复释放实现。
//!
//! @author kongweiguang

use nndesk_session_core::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplaySpec},
};

use crate::platform::{
    virtual_display::{
        DisplayTopologySnapshot, SystemVirtualDisplayPort, VirtualDisplayOwnerKind,
        device_name_from_token,
    },
    virtual_display_state::{
        VirtualDisplayRuntimeState, is_virtual_topology_entry, recovered_index_unconfirmed,
        recovery_error, unconfirmed_recovered_index_error, verify_idd_recovery,
    },
    win_idd_driver::{MAX_EXTENDED_VIRTUAL_DISPLAYS, VirtualDisplayMountMode},
};

/// 与手动挂载共用操作锁直到熄屏完成。恢复中保留的引用只用于清理，不能证明物理屏仍处于熄屏状态。
pub(crate) fn acquire_privacy_takeover_on_port(
    port: &SystemVirtualDisplayPort,
    width: u32,
    height: u32,
    refresh_hz: u16,
) -> Result<VirtualDisplayHandle, AppError> {
    let mount = port.lock_mount()?;
    port.merge_persisted()?;
    let (free_slot, first_existing, preserved) = {
        let mut g = port.lock_state()?;
        if g.privacy_recovery_pending {
            return Err(AppError::Conflict(
                "显示器尚未完全还原，请先重试还原显示器，再开启防窥".to_owned(),
            ));
        }
        let existing = g
            .find_handle_by_owner(VirtualDisplayOwnerKind::PrivacyTakeover)
            .or_else(|| {
                let rs = g.privacy_reused_slot?;
                g.active_handles
                    .iter()
                    .find(|x| VirtualDisplayRuntimeState::effective_slot(x) == rs)
                    .cloned()
            });
        if let Some(h) = existing {
            if g.privacy_takeover_refs == 0 {
                return Err(AppError::Conflict(
                    "上次防窥接管尚未清理，请先退出防窥模式再重试".to_owned(),
                ));
            }
            g.privacy_takeover_refs = g.privacy_takeover_refs.saturating_add(1);
            return Ok(h);
        }
        // 新接管前清掉上一次失败留下的借用身份；它只用于 CCD 保留，不得继承到新屏上。
        g.privacy_reused_slot = None;
        g.privacy_reused_devices.clear();
        let free = (0..(MAX_EXTENDED_VIRTUAL_DISPLAYS as u8))
            .rev()
            .find(|&c| !g.is_slot_occupied(c));
        (
            free,
            g.active_handles.first().cloned(),
            // 冷启动只有 IDD 记录、尚无句柄的屏幕也必须写进保留名单，否则熄屏会把它们一并拆掉。
            g.claimed_devices(None),
        )
    };
    let dev_of = |h: &VirtualDisplayHandle| {
        device_name_from_token(&h.token)
            .unwrap_or(&h.token)
            .to_owned()
    };
    let authoritative = port.privacy_topology_is_authoritative();
    // 有空槽时先在挂新屏前核验历史保留名单：旧 IDD 名称可能已被物理屏复用，
    // 这类冲突必须先拒绝，避免先挂后拆，更不能把物理屏写进保留名单。
    // 预检结果只用于提前拒绝；最终保留名单必须由挂载后的最新快照重新过滤，
    // 这样预检后新上线的合法虚拟屏仍能被保留。
    if free_slot.is_some() && !preserved.is_empty() {
        let live = port.backend().capture_topology_snapshot()?;
        verify_privacy_preserved(&live, &preserved, authoritative)?;
    }
    let (handle, preserved) = if let Some(slot) = free_slot {
        let mut spec = VirtualDisplaySpec::extend(slot, width, height, refresh_hz);
        spec.make_primary = true;
        let attached = port.attach_slot_with_owner_locked(
            &mount,
            slot,
            spec,
            VirtualDisplayMountMode::Extended,
            VirtualDisplayOwnerKind::PrivacyTakeover,
        )?;
        // 新屏到达后必须用同一份最新快照重验目标与全部保留名；快照失败或目标无法确认时
        // 保留登记供显式恢复，绝不因一次读取失败把句柄静默留成“上次接管未清理”。
        let live = match port.backend().capture_topology_snapshot() {
            Ok(live) => live,
            Err(error) => {
                mark_privacy_recovery_pending(port);
                return Err(privacy_pending_error(error.into()));
            }
        };
        if let Err(error) = verify_privacy_target(&live, &dev_of(&attached), !authoritative) {
            mark_privacy_recovery_pending(port);
            return Err(privacy_pending_error(error));
        }
        match verify_privacy_preserved(&live, &preserved, authoritative) {
            Ok(filtered) => (attached, filtered),
            Err(error) => {
                // 保留名单冲突时只有 Mtt 归属可确认才允许定向撤销；否则保留记录并提示显式恢复，
                // 禁止借机重放基线或跳过归属核验去误拆未登记屏。
                let records = port.lock_state()?.active_idd_slots.clone();
                let ownership_confirmed = port
                    .backend()
                    .observe_idd_slots(&records, &live)
                    .unwrap_or(false);
                if !ownership_confirmed {
                    mark_privacy_recovery_pending(port);
                    return Err(privacy_pending_error(error));
                }
                if let Err(rollback) = rollback_privacy_attach(port, &attached) {
                    mark_privacy_recovery_pending(port);
                    return Err(privacy_pending_error(AppError::Internal(format!(
                        "{error}，防窥回滚失败：{rollback}"
                    ))));
                }
                return Err(error);
            }
        }
    } else if let Some(reused) = first_existing {
        let live_snap = port.backend().capture_topology_snapshot()?;
        let live_ccd = port.backend().capture_ccd_topology_snapshot()?;
        // 借用屏路径用同一份最新快照重验保留名与目标；未写基线/未占用槽位，失败即无副作用。
        let preserved = verify_privacy_preserved(&live_snap, &preserved, authoritative)?;
        verify_privacy_target(&live_snap, &dev_of(&reused), false)?;
        {
            let mut state = port.lock_state()?;
            state.baseline_snapshot.get_or_insert(live_snap);
            if state.baseline_ccd_snapshot.is_none() {
                state.baseline_ccd_snapshot = live_ccd;
            }
        }
        let vdev = dev_of(&reused);
        let others: Vec<String> = preserved
            .into_iter()
            .filter(|d| !d.eq_ignore_ascii_case(&vdev))
            .collect();
        port.sync_persisted()?;
        {
            let mut state = port.lock_state()?;
            state.privacy_reused_slot = Some(VirtualDisplayRuntimeState::effective_slot(&reused));
            state.privacy_reused_devices = vec![vdev];
        }
        (reused, others)
    } else {
        return Err(AppError::InvalidState(
            "无可用虚拟屏槽位用于防窥接管".to_owned(),
        ));
    };
    if let Err(error) =
        port.backend()
            .blank_physical_displays_for_privacy(&dev_of(&handle), width, &preserved)
    {
        if let Err(rollback) = release_privacy_locked(port, &mount) {
            mark_privacy_recovery_pending(port);
            return Err(AppError::Internal(format!(
                "{error}，防窥回滚失败：{rollback}"
            )));
        }
        return Err(error.into());
    }
    port.lock_state()?.privacy_takeover_refs = 1;
    Ok(handle)
}

/// 标记防窥接管存在未确认恢复残留，阻止静默开启新接管。
fn mark_privacy_recovery_pending(port: &SystemVirtualDisplayPort) {
    if let Ok(mut state) = port.lock_state() {
        state.privacy_recovery_pending = true;
    }
    let _ = port.sync_persisted();
}

/// 核验失败但已保留待恢复屏时的统一错误：告诉用户下一步，而不是留下难以解释的“上次接管未清理”。
fn privacy_pending_error(error: AppError) -> AppError {
    AppError::InvalidState(format!(
        "{error}；防窥接管未完成，已保留待恢复的虚拟屏，请先退出防窥或执行“恢复物理显示器”后重试"
    ))
}

/// 按实时拓扑核验保留名单并返回可交给 CCD 的名单：在线同名项必须唯一且是虚拟屏；
/// 权威后端会丢弃已不存在的旧屏名，物理屏复用或歧义一律拒绝；轻量后端保留未枚举的旧名兼容。
fn verify_privacy_preserved(
    live: &DisplayTopologySnapshot,
    preserved: &[String],
    authoritative: bool,
) -> Result<Vec<String>, AppError> {
    let mut confirmed = Vec::new();
    for device in preserved {
        let mut entries = live
            .entries
            .iter()
            .filter(|entry| entry.device_name.eq_ignore_ascii_case(device));
        match (entries.next(), entries.next()) {
            (None, None) => {
                if !authoritative {
                    confirmed.push(device.clone());
                }
            }
            (Some(entry), None) if is_virtual_topology_entry(entry) => {
                // 离线虚拟屏不进入 CCD 保留名单；未激活的路径保留也无意义。
                if entry.active && entry.width > 0 && entry.height > 0 {
                    confirmed.push(device.clone());
                }
            }
            _ => {
                return Err(AppError::Conflict(format!(
                    "显示设备 {device} 的恢复记录与实时拓扑冲突（可能已被物理屏复用），已取消本次防窥"
                )));
            }
        }
    }
    Ok(confirmed)
}

/// 核验接管目标：实时拓扑里一旦出现同名条目就必须唯一、在线且是虚拟屏；
/// `allow_unlisted` 只允许不枚举虚拟屏的轻量后端暂时缺失，真实平台后端必须能确认目标。
fn verify_privacy_target(
    live: &DisplayTopologySnapshot,
    target: &str,
    allow_unlisted: bool,
) -> Result<(), AppError> {
    let mut targets = live
        .entries
        .iter()
        .filter(|entry| entry.device_name.eq_ignore_ascii_case(target));
    match (targets.next(), targets.next()) {
        (Some(entry), None)
            if is_virtual_topology_entry(entry)
                && entry.active
                && entry.width > 0
                && entry.height > 0 =>
        {
            Ok(())
        }
        (None, None) if allow_unlisted => Ok(()),
        _ => Err(AppError::Conflict(format!(
            "无法在实时拓扑中确认防窥虚拟屏 {target}，已取消本次防窥并保留原状态"
        ))),
    }
}

/// 定向撤销本次刚挂载的专属屏：只拆自己的绑定并清理记录，禁止重放基线；
/// 拆屏失败时保留记录，由上层包装成可恢复错误供用户显式处理。
fn rollback_privacy_attach(
    port: &SystemVirtualDisplayPort,
    handle: &VirtualDisplayHandle,
) -> Result<(), AppError> {
    let slot = VirtualDisplayRuntimeState::effective_slot(handle);
    port.backend()
        .destroy_virtual_display(handle)
        .map_err(|error| AppError::Internal(format!("拆卸防窥屏失败：{error}")))?;
    let mut state = port.lock_state()?;
    state.remove_slot_records(handle, slot);
    state.privacy_takeover_refs = 0;
    state.privacy_reused_slot = None;
    state.privacy_reused_devices.clear();
    drop(state);
    port.sync_persisted()?;
    Ok(())
}

/// 等待在途熄屏完成再消费引用，避免提前释放导致最后一次成功申请无人回收。
pub(crate) fn release_privacy_takeover_on_port(
    port: &SystemVirtualDisplayPort,
) -> Result<(), AppError> {
    let mount = port.lock_mount()?;
    port.merge_persisted()?;
    release_privacy_locked(port, &mount)
}

/// 仅末个引用触发恢复，先在状态锁外复核名单，避免发现冲突前已消耗引用或分离显示路径。
fn release_privacy_locked(
    port: &SystemVirtualDisplayPort,
    _mount: &std::sync::MutexGuard<'_, ()>,
) -> Result<(), AppError> {
    let (dedicated, was_reused, baseline, ccd_base, mut preserved, records, recovered, conflict) = {
        let mut g = port.lock_state()?;
        let ded = g.find_handle_by_owner(VirtualDisplayOwnerKind::PrivacyTakeover);
        if g.privacy_takeover_refs == 0 && ded.is_none() && g.privacy_reused_slot.is_none() {
            // 无接管句柄/借用屏时，仅确认无残留后清除历史失败标记，避免空转死锁后续开启。
            if g.privacy_recovery_pending {
                g.privacy_recovery_pending = false;
                drop(g);
                port.sync_persisted()?;
            }
            return Ok(());
        }
        if g.privacy_takeover_refs > 1 {
            g.privacy_takeover_refs -= 1;
            return Ok(());
        }
        let slot = ded.as_ref().map(VirtualDisplayRuntimeState::effective_slot);
        (
            ded.clone(),
            g.privacy_reused_slot.is_some(),
            g.baseline_snapshot.clone(),
            g.baseline_ccd_snapshot.clone(),
            g.claimed_devices(slot),
            g.active_idd_slots.clone(),
            ded.as_ref()
                .and_then(|handle| g.recovered_idd_record(handle)),
            g.conflicting_slot_device(),
        )
    };
    // 句柄与恢复记录对不上时，先拆分句柄会拆错设备、再删记录会删错槽位，必须在任何破坏性操作前拒绝。
    if let Some(slot) = conflict {
        let error = AppError::InvalidState(format!(
            "虚拟屏槽位 {slot} 的设备记录冲突，已停止操作并保留恢复记录，请刷新显示器列表后重试"
        ));
        return Err(recovery_error(port, error, None));
    }
    // 恢复的防窥 Parsec/Amyuni 屏同样无法确认旧索引；退出防窥属明确恢复，允许保底点亮后拒绝。
    if let Some(record) = &recovered
        && recovered_index_unconfirmed(record)
    {
        return Err(recovery_error(
            port,
            unconfirmed_recovered_index_error(&record.device_name),
            None,
        ));
    }
    verify_idd_recovery(port, &records)?;
    // 借用屏退出时，记录可能已随外部删除而不存在；此时只保留借用屏会让真实 Windows 的精确
    // CCD 恢复过滤掉其余仍在线的虚拟屏。这里把实时在线虚拟屏（含未登记设备）并入 CCD 保留名单，
    // 只用于本次恢复，不写入磁盘归属、不获得拔屏权限。快照失败则拒绝退出并保留状态供重试，
    // 绝不用不完整名单冒险分离未知屏。
    if was_reused {
        let live = port
            .backend()
            .capture_topology_snapshot()
            .map_err(|error| {
                AppError::InvalidState(format!(
                    "无法读取实时显示拓扑，防窥未退出且已保留待恢复状态，请重试：{error}"
                ))
            })?;
        for entry in &live.entries {
            if entry.active
                && !entry.device_name.is_empty()
                && is_virtual_topology_entry(entry)
                && !preserved
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(&entry.device_name))
            {
                preserved.push(entry.device_name.clone());
            }
        }
    }
    // 在产生破坏性恢复副作用前先登记待恢复责任，任一步失败都保留重试入口与看门狗。
    {
        let mut state = port.lock_state()?;
        state.privacy_takeover_refs = 0;
        state.privacy_recovery_pending = true;
    }
    if (dedicated.is_some() || was_reused)
        && let Some(ref snap) = baseline
    {
        port.backend()
            .restore_topology_preserving_virtuals(snap, ccd_base.as_ref(), &preserved)?;
    }
    if let Some(ref handle) = dedicated {
        port.backend().destroy_virtual_display(handle)?;
        if let Some(record) = recovered {
            port.backend().release_protected_idd_slot(&record)?;
        }
        let slot = VirtualDisplayRuntimeState::effective_slot(handle);
        port.lock_state()?.remove_slot_records(handle, slot);
    }
    {
        let mut state = port.lock_state()?;
        state.privacy_reused_slot = None;
        state.privacy_reused_devices.clear();
        state.privacy_recovery_pending = false;
        // 借用屏可能已随恢复文件被撤销；无任何句柄/记录时连同基线一起收尾，
        // 避免留下只有基线的毒丸文件，也绝不再把旧记录写回。
        state.clear_all_if_drained();
    }
    port.sync_persisted()?;
    Ok(())
}
