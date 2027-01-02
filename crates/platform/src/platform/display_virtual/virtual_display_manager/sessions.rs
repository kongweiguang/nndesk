//! 虚拟显示器启动自愈、无头主屏会话引用计数与防窥接管门面方法。
//!
//! @author kongweiguang

use nndesk_session_core::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};

use super::{
    SystemVirtualDisplayPort,
    port_impl::{RestorePhysicalError, restore_physical_topology_impl},
};
use crate::{
    error::InfraError,
    platform::{
        state_watchdog::{
            recover_lingering_global_state_on_startup,
            recover_lingering_global_state_with_custom_healer,
        },
        virtual_display::VirtualDisplayOwnerKind,
        virtual_display_state::load_persisted_state,
        win_idd_driver::{IddDriverProtocol, VirtualDisplayMountMode},
        win_privacy_curtain::{acquire_privacy_takeover_on_port, release_privacy_takeover_on_port},
    },
};

impl SystemVirtualDisplayPort {
    /// 判断是否仍存在任何防窥接管残留（专属句柄、借用屏或待恢复标记），
    /// 供外层在申请/释放部分失败时登记真实恢复责任而非误以为无副作用。
    pub fn privacy_takeover_residue(&self) -> Result<bool, AppError> {
        let state = self.lock_state()?;
        Ok(state.privacy_takeover_refs > 0
            || state.privacy_reused_slot.is_some()
            || !state.privacy_reused_devices.is_empty()
            || state.privacy_recovery_pending
            || state
                .find_handle_by_owner(VirtualDisplayOwnerKind::PrivacyTakeover)
                .is_some())
    }

    /// 进程冷启动自检入口：防重入幂等还原强杀遗留看门狗状态、虚拟屏槽位、物理屏 DPI 缩放及活动窗口账本。
    pub fn startup_self_heal(&self) -> Result<(), AppError> {
        // 跨进程占用锁必须在任何拆屏/XML/PnP 操作之前检查：其它进程仍持有 MttVDD 活跃屏时
        // 保留其显示与持久化恢复记录，绝不把本地空表误当系统空闲。
        let has_live = {
            let state = self.lock_state()?;
            !state.active_handles.is_empty() || !state.active_idd_slots.is_empty()
        };
        if !has_live && self.backend.mtt_reclamation_busy()? {
            return Err(AppError::from(InfraError::Conflict {
                reason: "MttVDD 正被其它进程占用，已跳过快启动还原并保留现有显示与恢复记录"
                    .to_owned(),
            }));
        }
        if !has_live {
            let _ = self.backend.recover_pending_mtt_transaction()?;
        }
        let Some(root) = self.state_path.as_deref().and_then(std::path::Path::parent) else {
            return self.restore_all();
        };
        if self.uses_os_backend {
            let _ = recover_lingering_global_state_on_startup(root);
        } else {
            let mut hook = || {
                let _ = self.restore_all();
            };
            let _ = recover_lingering_global_state_with_custom_healer(root, Some(&mut hook));
        }
        let vdd_res = self.restore_all();
        let (dpi, _) =
            crate::platform::viewport_ledger::recover_host_display_and_viewport_on_startup(
                root,
                crate::platform::viewport_ledger::OwnerKind::UserWorker,
            )?;
        vdd_res?;
        if !dpi.is_clean() {
            return Err(AppError::from(InfraError::SystemControl {
                action: "recover_physical_display_dpi",
                reason: dpi.failures.join("；"),
            }));
        }
        Ok(())
    }

    /// 仅面向服务的交互式 Worker 冷启动：先按跨进程锁判定空闲，再恢复遗留槽位，
    /// 无任何 MttVDD 记录时回收空闲驱动（有物理屏则停用，无头唯一显示保持 count=1）。
    pub fn service_worker_startup_self_heal(&self) -> Result<(), AppError> {
        let has_live = {
            let state = self.lock_state()?;
            !state.active_handles.is_empty() || !state.active_idd_slots.is_empty()
        };
        if !has_live && self.backend.mtt_reclamation_busy()? {
            return Err(AppError::from(InfraError::Conflict {
                reason: "MttVDD 正被其它进程占用，已跳过快启动回收并保留现有显示与恢复记录"
                    .to_owned(),
            }));
        }
        if has_live {
            return Ok(());
        }
        let persisted = self
            .state_path
            .as_deref()
            .map(load_persisted_state)
            .transpose();
        self.startup_self_heal()?;
        let tracked_mtt = persisted?.flatten().is_some_and(|disk| {
            disk.active_idd_slots
                .iter()
                .any(|slot| slot.protocol == IddDriverProtocol::MttVdd)
        });
        if !tracked_mtt {
            self.backend.reset_idle_managed_mtt()?;
        }
        Ok(())
    }

    /// 无物理显示器（无头主机）单次幂等确保存在 1 块虚拟主屏（已有任意活跃屏时返回 `Ok(None)`）。
    pub fn ensure_headless_primary_display(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        if self
            .backend
            .capture_topology_snapshot()?
            .active_physical_count()
            > 0
            || !self.active_handles()?.is_empty()
        {
            return Ok(None);
        }
        let spec = VirtualDisplaySpec::super_screen(w, h, hz);
        self.attach_slot_with_owner(
            0,
            spec,
            VirtualDisplayMountMode::HeadlessPrimary,
            VirtualDisplayOwnerKind::HeadlessPrimary,
        )
        .map(Some)
    }

    /// 入站会话鉴权通过后申请或复用无头主虚拟屏（支持多控端并发引用计数，自动作废在途 15s 延迟回收令牌）。
    pub fn acquire_headless_session(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        self.merge_persisted()?;
        {
            let mut g = self.lock_state()?;
            g.headless_generation = g.headless_generation.wrapping_add(1);
            if let Some(hd) = g.find_handle_by_owner(VirtualDisplayOwnerKind::HeadlessPrimary) {
                g.headless_session_refs = g.headless_session_refs.saturating_add(1);
                return Ok(Some(hd));
            }
        }
        let Some(handle) = self.ensure_headless_primary_display(w, h, hz)? else {
            return Ok(None);
        };
        let mut g = self.lock_state()?;
        g.headless_session_refs = g.headless_session_refs.saturating_add(1);
        g.headless_generation = g.headless_generation.wrapping_add(1);
        Ok(Some(handle))
    }

    /// 认证会话断开时释放一次无头主虚拟屏引用；末个会话断开时返回 `Some(reclaim_epoch)` 供 15s 延迟回收。
    pub fn release_headless_session(&self) -> Result<Option<u64>, AppError> {
        let mut g = self.lock_state()?;
        if g.headless_session_refs == 0 {
            return Ok(None);
        }
        g.headless_session_refs -= 1;
        let idle = g.headless_session_refs == 0
            && g.find_handle_by_owner(VirtualDisplayOwnerKind::HeadlessPrimary)
                .is_some();
        Ok(idle.then(|| {
            g.headless_generation = g.headless_generation.wrapping_add(1);
            g.headless_generation
        }))
    }

    /// 15s 宽限期满后二次原子核验：`active_sessions == 0` 且无重连时才精确卸载 `HeadlessPrimary` 虚拟屏。
    pub fn reclaim_headless_if_idle(
        &self,
        epoch: u64,
        active_sessions: usize,
    ) -> Result<bool, AppError> {
        let target = {
            let g = self.lock_state()?;
            (active_sessions == 0 && g.headless_session_refs == 0 && g.headless_generation == epoch)
                .then(|| g.find_handle_by_owner(VirtualDisplayOwnerKind::HeadlessPrimary))
                .flatten()
        };
        target.map_or(Ok(false), |h| match restore_physical_topology_impl(self, &h) {
            Ok(()) => Ok(true),
            Err(RestorePhysicalError::WouldBlackout(reason)) => {
                tracing::debug!(epoch, %reason, "无头主虚拟屏是唯一活跃显示，空闲回收按防黑屏保护保留");
                Ok(false)
            }
            Err(RestorePhysicalError::App(err)) => Err(err),
        })
    }

    /// 开启 `MonitorPowerOff` 真断信号熄屏：挂载或复用虚拟主屏并用 CCD 关断物理屏，同时完整保留用户自建扩展虚拟屏槽位。
    pub fn acquire_privacy_takeover(
        &self,
        w: u32,
        h: u32,
        hz: u16,
    ) -> Result<VirtualDisplayHandle, AppError> {
        acquire_privacy_takeover_on_port(self, w, h, hz)
    }

    /// 退出 `MonitorPowerOff` 真熄屏：先三级保底点亮物理屏（保留用户扩展屏与无头屏），再仅拆卸 `PrivacyTakeover` 专属槽位。
    pub fn release_privacy_takeover(&self) -> Result<(), AppError> {
        release_privacy_takeover_on_port(self)
    }

    /// 防窥拓扑核验是否以实时快照为权威：真实平台后端（含 macOS）必须严格；
    /// 只有注入的轻量/模拟后端才允许显式声明为兼容模式，未声明时不会影响真实平台路径。
    pub(crate) fn privacy_topology_is_authoritative(&self) -> bool {
        self.uses_os_backend || self.backend.topology_reports_virtual_displays()
    }
}
