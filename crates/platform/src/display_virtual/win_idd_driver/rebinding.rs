//! Parsec VDD 保活心跳线程与 MttVDD PnP 输出名重排映射同步助手。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
};

use super::{
    ControllerInner, IddDriverController, IddDriverProtocol, IddDriverTransport,
    PARSEC_KEEPALIVE_INTERVAL,
};
use crate::error::InfraError;

pub(super) struct ParsecKeepaliveHandle {
    stop_pair: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl ParsecKeepaliveHandle {
    pub(super) fn spawn(transport: Arc<dyn IddDriverTransport>) -> Result<Self, InfraError> {
        let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_pair = Arc::clone(&stop_pair);
        let join = thread::Builder::new()
            .name("nndesk-parsec-vdd-keepalive".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*worker_pair;
                let _ = transport.parsec_ping_keepalive();
                loop {
                    let Ok(guard) = lock.lock() else { break };
                    if *guard {
                        break;
                    }
                    match cvar.wait_timeout(guard, PARSEC_KEEPALIVE_INTERVAL) {
                        Ok((g, _)) if *g => break,
                        Ok((g, _)) => {
                            drop(g);
                            let _ = transport.parsec_ping_keepalive();
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|err| InfraError::VirtualDisplay {
                reason: format!("启动 Parsec VDD 100ms 保活心跳线程失败：{err}"),
            })?;
        Ok(Self {
            stop_pair,
            join: Some(join),
        })
    }

    pub(super) fn stop(&mut self) {
        let (lock, cvar) = &*self.stop_pair;
        if let Ok(mut stop) = lock.lock() {
            *stop = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ParsecKeepaliveHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 合并单条设备名重排映射：链式更新已有目标并折叠旧映射，保证不遗留过时目标。
fn merge_rebinding_pair(list: &mut Vec<(String, String)>, old: &str, new: &str) {
    if old.eq_ignore_ascii_case(new) {
        return;
    }
    for (_, target) in list.iter_mut() {
        if target.eq_ignore_ascii_case(old) {
            *target = new.to_owned();
        }
    }
    if let Some((_, target)) = list
        .iter_mut()
        .find(|(source, _)| source.eq_ignore_ascii_case(old))
    {
        *target = new.to_owned();
    } else {
        list.push((old.to_owned(), new.to_owned()));
    }
    list.retain(|(source, target)| !source.eq_ignore_ascii_case(target));
}

/// 批量合并重排映射并保持链式去重。
pub(super) fn merge_rebinding_pairs(
    list: &mut Vec<(String, String)>,
    pairs: impl IntoIterator<Item = (String, String)>,
) {
    for (old, new) in pairs {
        merge_rebinding_pair(list, &old, &new);
    }
}

/// 将 PnP 重启后旧的 `\.\DISPLAY#` 输出名重排映射同步到控制器台账与待回填队列。
pub(super) fn apply_device_rebindings(
    inner: &mut ControllerInner,
    rebindings: &[(String, String)],
) {
    if rebindings.is_empty() {
        return;
    }
    for (old, new) in rebindings {
        if old.eq_ignore_ascii_case(new) {
            continue;
        }
        for entry in inner
            .active_slots
            .iter_mut()
            .chain(inner.protected_mtt.iter_mut())
        {
            if entry.protocol == IddDriverProtocol::MttVdd
                && !entry.device_name.is_empty()
                && entry.device_name.eq_ignore_ascii_case(old)
            {
                entry.device_name = new.clone();
            }
        }
        if let Some(covered) = inner.mtt_zero_covered.as_mut() {
            for entry in covered.iter_mut() {
                if entry.protocol == IddDriverProtocol::MttVdd
                    && entry.device_name.eq_ignore_ascii_case(old)
                {
                    entry.device_name = new.clone();
                }
            }
        }
        merge_rebinding_pair(&mut inner.device_rebindings, old, new);
    }
}

impl IddDriverController {
    /// Windows PnP 重排导致已挂载虚拟屏改名（如 `DISPLAY84 -> DISPLAY86`）时，
    /// 同步更新控制器内部槽位台账、受保护旧屏台账与归零覆盖台账，防止后续恢复或销毁校验因设备名失配被拒。
    pub fn sync_renamed_slot_device(
        &self,
        slot: u8,
        old_device: &str,
        new_device: &str,
    ) -> Result<(), InfraError> {
        let old = old_device.trim();
        let new = new_device.trim();
        if old.is_empty() || new.is_empty() || old.eq_ignore_ascii_case(new) {
            return Ok(());
        }
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器变更锁已中毒".to_owned(),
            })?;
        let mut state = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        let inner = &mut *state;
        for entry in inner
            .active_slots
            .iter_mut()
            .chain(inner.protected_mtt.iter_mut())
        {
            if entry.slot == slot
                && !entry.device_name.is_empty()
                && entry.device_name.eq_ignore_ascii_case(old)
            {
                entry.device_name = new.to_owned();
            }
        }
        if let Some(covered) = inner.mtt_zero_covered.as_mut() {
            for entry in covered.iter_mut() {
                if entry.slot == slot
                    && !entry.device_name.is_empty()
                    && entry.device_name.eq_ignore_ascii_case(old)
                {
                    entry.device_name = new.to_owned();
                }
            }
        }
        Ok(())
    }
}
