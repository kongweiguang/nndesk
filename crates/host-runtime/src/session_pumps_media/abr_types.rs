//! 无头被控端 ABR 调度参数、拓扑漂移同步上下文与切屏单步决策（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::{
    HostSessionOrchestrator,
    ports::media::{DisplayInfo, EncoderConfig, InputInjector},
};
use nndesk_domain::SessionId;
use nndesk_media::HostMediaRunner;
use nndesk_protocol::DisplayDescriptor;
use nndesk_transport::{AbrController, IrohPeerTransport, RelayCapPolicy};
use tokio_util::sync::CancellationToken;

use crate::{
    host_ext_handlers::WebRtcSessionSlot, session_pumps::subordinate::SubordinateDisplayMap,
};

/// 将协议层 `DisplayDescriptor` 还原为注入器所需的 `DisplayInfo` 快照，供多会话同步输入边界。
pub(super) fn descriptors_to_display_infos(descriptors: &[DisplayDescriptor]) -> Vec<DisplayInfo> {
    descriptors
        .iter()
        .map(|d| DisplayInfo {
            id: d.id,
            name: d.name.clone(),
            model_name: d.model_name.clone(),
            width: d.width,
            height: d.height,
            refresh_hz: d.refresh_hz,
            x: d.x,
            y: d.y,
            is_primary: d.is_primary,
            is_virtual: d.is_virtual,
            scale_percent: d.scale_percent,
            dpi_scale_percent: d.dpi_scale_percent,
        })
        .collect()
}

/// 运行期采集分辨率漂移自愈同步上下文：按会话追踪已送达的拓扑代际、核对代际防过期覆盖并重试失败发送。
pub(in crate::session_pumps) struct TopologyDriftSync {
    pub session_id: SessionId,
    pub orchestrator: Arc<HostSessionOrchestrator>,
    pub injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub allow_live_enumerate: bool,
}

/// 同一目标连续下发切屏命令的上限；达到上限后仍以实际采集 ID 为准，不再刷无效重试。
pub(in crate::session_pumps) const MAX_DISPLAY_SWITCH_RETRIES: u8 = 8;

/// 切屏待办的单步决策，将“已确认”“可重发”和“停止无效重试”显式分开。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::session_pumps) enum DisplaySwitchAction {
    Send,
    Confirmed,
    Exhausted,
}

/// 优先确认实际采集 ID；只有尚未达到目标且重试未耗尽时才允许继续下发命令。
pub(in crate::session_pumps) const fn display_switch_action(
    active_display_id: u16,
    target_display_id: u16,
    retries: u8,
) -> DisplaySwitchAction {
    if active_display_id == target_display_id {
        DisplaySwitchAction::Confirmed
    } else if retries >= MAX_DISPLAY_SWITCH_RETRIES {
        DisplaySwitchAction::Exhausted
    } else {
        DisplaySwitchAction::Send
    }
}

/// 收敛切屏决策：确认只清待办而不补满预算，真实帧纠偏可继续使用剩余额度；耗尽状态保持锁存。
pub(in crate::session_pumps) fn settle_display_switch(
    action: DisplaySwitchAction,
    pending_display_switch: &mut Option<u16>,
    _display_switch_retries: &mut u8,
) {
    if action != DisplaySwitchAction::Send {
        *pending_display_switch = None;
    }
}

/// 将 pending 切屏状态绑定到当前 runner 实例；新实例获得独立重试预算，同实例耗尽不会被重置。
/// runner 缺失时只清除待办，保留实例身份和耗尽锁存，避免同一实例短暂离开后重新获得预算。
pub(in crate::session_pumps) fn sync_runner_switch_state(
    last_runner_instance_id: &mut Option<u64>,
    pending_display_switch: &mut Option<u16>,
    display_switch_retries: &mut u8,
    current_runner: Option<(u64, u16)>,
    desired_display_id: Option<u16>,
) {
    match current_runner {
        Some((instance_id, active_display_id)) if *last_runner_instance_id != Some(instance_id) => {
            *last_runner_instance_id = Some(instance_id);
            *display_switch_retries = 0;
            *pending_display_switch =
                desired_display_id.filter(|target| *target != active_display_id);
        }
        Some((_, active_display_id)) => {
            if *display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                && let Some(target) = desired_display_id
                && (active_display_id != target || pending_display_switch.is_some())
            {
                *pending_display_switch = Some(target);
            }
        }
        None => {
            *pending_display_switch = None;
        }
    }
}

/// 读取权威主屏 ID：有 runner 时只信采集线程确认值；fallback 惰性求值，仅无 runner 时读取编排器。
pub(in crate::session_pumps) fn effective_primary_display_id(
    runner: &Mutex<Option<HostMediaRunner>>,
    fallback: impl FnOnce() -> Option<u16>,
) -> u16 {
    runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map_or_else(
            || fallback().unwrap_or(0),
            HostMediaRunner::active_display_id,
        )
}

/// 无头被控端 250ms ABR 循环与运行期拓扑漂移同步参数包。
pub(in crate::session_pumps) struct AbrTaskArgs {
    pub peer: Arc<IrohPeerTransport>,
    pub webrtc_slot: WebRtcSessionSlot,
    pub streams: SubordinateDisplayMap,
    pub media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub abr: Arc<Mutex<AbrController>>,
    pub relay_cap_policy_provider: Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
    pub active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    pub runner_op_lock: Arc<tokio::sync::Mutex<()>>,
    pub drift_sync: TopologyDriftSync,
    pub cancel: CancellationToken,
}
