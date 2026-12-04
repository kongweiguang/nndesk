//! 桌面内嵌被控端虚拟屏 DXGI 轮询识别与 `DisplayTopology` 热切换广播助手（`host_control_os` 子模块）。
//!
//! @author kongweiguang

use std::{collections::HashSet, time::Duration};

use nndesk_application::{
    ControlMessage, SystemControlKind,
    ports::{media::DisplayInfo, transport::PeerTransport},
};
use nndesk_media::CaptureFactory;

use crate::{
    host_control::{ControlRxContext, send_system_control_ack},
    shared_peer::display_infos_to_descriptors,
};

const VIRTUAL_DISPLAY_POLL_STEP: Duration = Duration::from_millis(100);
const VIRTUAL_DISPLAY_POLL_MAX_STEPS: usize = 15;

/// 轮询 DXGI 显示器列表等待新挂载的虚拟显示器就绪并解析其真实 `display_id`。
pub(super) async fn poll_dxgi_virtual_display(
    prev_names: &HashSet<String>,
    fallback_id: u16,
    target_w: u32,
    target_h: u32,
) -> (u16, Vec<DisplayInfo>) {
    let mut latest = Vec::new();
    for step in 0..VIRTUAL_DISPLAY_POLL_MAX_STEPS {
        if step > 0 {
            tokio::time::sleep(VIRTUAL_DISPLAY_POLL_STEP).await;
        }
        latest = enumerate_displays_blocking().await;
        if let Some(found) = find_activated_virtual_display(&latest, prev_names, target_w, target_h)
        {
            return (found.id, latest);
        }
    }
    let resolved_id = latest
        .iter()
        .find(|d| d.is_virtual)
        .or_else(|| latest.iter().find(|d| d.id == fallback_id))
        .map(|d| d.id)
        .unwrap_or(fallback_id);
    (resolved_id, latest)
}

fn find_activated_virtual_display<'a>(
    displays: &'a [DisplayInfo],
    prev_names: &HashSet<String>,
    target_w: u32,
    target_h: u32,
) -> Option<&'a DisplayInfo> {
    if let Some(exact) = displays
        .iter()
        .find(|d| d.is_virtual && d.width == target_w && d.height == target_h)
    {
        return Some(exact);
    }
    if let Some(vdisp) = displays
        .iter()
        .find(|d| d.is_virtual && !prev_names.contains(&d.name))
    {
        return Some(vdisp);
    }
    displays.iter().find(|d| {
        if prev_names.contains(&d.name) {
            return false;
        }
        let lower = d.name.to_ascii_lowercase();
        lower.contains("virtual")
            || lower.contains("idd")
            || lower.contains("nndesk")
            || lower.contains("parsec")
            || lower.contains("indirect")
    })
}

/// 在阻塞线程池中枚举当前全部物理与虚拟显示器。
pub(super) async fn enumerate_displays_blocking() -> Vec<DisplayInfo> {
    tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
        .await
        .unwrap_or_default()
}

/// 切换主采集运行器目标屏幕、同步输入注入边界并广播最新 `DisplayTopology` + `SystemControlAck`。
pub(super) async fn switch_runner_and_broadcast_topology(
    ctx: &ControlRxContext,
    switch_to_display: Option<u16>,
    refreshed: Vec<DisplayInfo>,
    ack_kind: SystemControlKind,
) {
    if let Some(runner) = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        if let Some(display_id) = switch_to_display {
            let _ = runner.switch_display(display_id);
        }
        runner.request_idr();
    }

    if !refreshed.is_empty() {
        let active_ids: HashSet<u16> = refreshed.iter().map(|d| d.id).collect();
        ctx.subordinate_runners
            .prune_removed_displays(&active_ids)
            .await;
        let mut inj = ctx
            .injector_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        inj.update_displays(refreshed.clone());
    }

    let descriptors = display_infos_to_descriptors(&refreshed);
    ctx.orchestrator.update_displays(descriptors.clone());
    let _ = ctx
        .peer_ctrl
        .send_control(&ControlMessage::DisplayTopology(descriptors))
        .await;
    send_system_control_ack(&ctx.peer_ctrl, ack_kind, true, None).await;
}
