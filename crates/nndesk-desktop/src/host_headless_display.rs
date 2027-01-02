//! 桌面内嵌被控端无头主机自动虚拟主屏与 15 秒延迟回收协同控制器（`host_service` 子模块）。
//!
//! 设计原因：无头虚拟主屏生命周期状态机、延迟回收代际防抖与显示轮询已统一收口至
//! `nndesk-host-runtime::headless_display_guard`；本文件仅保留桌面端专属的唤醒后实时
//! 显示器拓扑刷新、启动目标重对账与桌面文案映射。
//!
//! @author kongweiguang

use std::{ops::Deref, time::Duration};

use nndesk_host_runtime::headless_display_guard::HeadlessDisplayGuard;
pub(crate) use nndesk_host_runtime::headless_display_guard::wait_and_publish_headless_displays;
use nndesk_media::CaptureFactory;
use nndesk_session_core::{
    AppError, ControlMessage, HostSessionOrchestrator,
    ports::{media::DisplayInfo, transport::PeerTransport},
};

use crate::shared_peer::display_infos_to_descriptors;

/// 桌面内嵌被控端无头虚拟主屏协调器；生命周期核心经 `Deref` 直达 `HeadlessDisplayGuard`。
pub struct HeadlessDisplayCoordinator(HeadlessDisplayGuard);

impl Deref for HeadlessDisplayCoordinator {
    type Target = HeadlessDisplayGuard;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Default for HeadlessDisplayCoordinator {
    /// 构造默认使用 `HEADLESS_RECLAIM_GRACE`（15 秒）宽限期的无头虚拟屏协调器。
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessDisplayCoordinator {
    /// 构造无头虚拟屏协调器（默认宽限期 `HEADLESS_RECLAIM_GRACE = 15s`）。
    pub fn new() -> Self {
        Self(HeadlessDisplayGuard::new(None))
    }

    /// 构造自定义回收宽限期的协调器（供外置集成测试无等待验证延迟回收与重连防抖）。
    pub fn with_reclaim_grace(reclaim_grace: Duration) -> Self {
        Self(HeadlessDisplayGuard::with_reclaim_grace(
            None,
            reclaim_grace,
        ))
    }
}

/// 在会话接纳与唤醒后刷新真实显示器拓扑并同步至编排器及对端（供测试注入自定义枚举闭包）。
///
/// 设计原因：与 `nndesk-host/src/headless_host_sessions.rs` 对齐，确保应用启动后新点亮的扩展屏
/// 在下一次会话接纳时无需重启桌面端即可出现在选择器与输入映射中；
/// 当 `allow_live_enumerate == false`（测试显式注入假拓扑）时跳过实时枚举，保护测试隔离性。
pub async fn refresh_live_displays_after_auth<F>(
    orchestrator: &HostSessionOrchestrator,
    peer: &dyn PeerTransport,
    allow_live_enumerate: bool,
    enumerate: F,
) -> Option<Vec<DisplayInfo>>
where
    F: FnOnce() -> Vec<DisplayInfo> + Send + 'static,
{
    if !allow_live_enumerate {
        return None;
    }
    let live_displays = tokio::task::spawn_blocking(enumerate).await.ok()?;
    if live_displays.is_empty() {
        return Some(live_displays);
    }
    let descriptors = display_infos_to_descriptors(&live_displays);
    let (_, previous) = orchestrator.displays_with_generation();
    let changed = previous != descriptors;
    if changed {
        orchestrator.update_displays(descriptors.clone());
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            peer.send_control(&ControlMessage::DisplayTopology(descriptors)),
        )
        .await;
    }
    Some(live_displays)
}

/// 按刷新前记录的设备身份恢复启动目标，并在对端收到新协商后更新本地会话副本。
async fn sync_startup_record_after_display_refresh(
    orchestrator: &HostSessionOrchestrator,
    peer: &dyn PeerTransport,
    record: &mut nndesk_session_core::HostSessionRecord,
    expected_device_name: Option<&str>,
) -> Result<(), AppError> {
    let latest = orchestrator
        .reconcile_startup_capture_target(record.session_id, expected_device_name)
        .ok_or_else(|| AppError::NotFound("显示拓扑刷新后会话已结束".to_owned()))?;
    let negotiation_changed = record.negotiated.display_id != latest.negotiated.display_id
        || record.negotiated.width != latest.negotiated.width
        || record.negotiated.height != latest.negotiated.height;
    if negotiation_changed {
        tokio::time::timeout(
            Duration::from_secs(1),
            peer.send_control(&ControlMessage::NegotiateStream(latest.negotiated.clone())),
        )
        .await
        .map_err(|_| AppError::Timeout("同步刷新后的采集目标协商超时".to_owned()))??;
    }
    *record = latest;
    Ok(())
}

/// 仅在入站视频会话鉴权通过后刷新实时显示器拓扑；若为无头主机则自动挂载虚拟主屏并同步拓扑。
///
/// 根因修复（Issue #65）：不再在启动期 `effective_deps.displays` 非空时直接早退，
/// 仅在生产实时枚举模式（`effective_deps.use_paired_capture_and_input == true`）下执行唤醒后刷新，
/// 兼顾后激活扩展屏热发现与测试显式拓扑覆盖。
pub(super) async fn prepare_headless_display_after_auth(
    coordinator: &HeadlessDisplayCoordinator,
    orchestrator: &HostSessionOrchestrator,
    record: &mut nndesk_session_core::HostSessionRecord,
    effective_deps: &mut super::HostRuntimeDeps,
    peer: &dyn PeerTransport,
) -> Result<(), AppError> {
    let expected_device_name = orchestrator
        .displays()
        .into_iter()
        .find(|display| display.id == record.active_display_id)
        .map(|display| display.name);
    let already_probed_live = if effective_deps.use_paired_capture_and_input {
        if let Some(live) = refresh_live_displays_after_auth(orchestrator, peer, true, || {
            CaptureFactory::enumerate_displays().unwrap_or_default()
        })
        .await
            && !live.is_empty()
        {
            effective_deps.displays = live;
            sync_startup_record_after_display_refresh(
                orchestrator,
                peer,
                record,
                expected_device_name.as_deref(),
            )
            .await?;
            return Ok(());
        }
        true
    } else {
        false
    };
    if !effective_deps.displays.is_empty() {
        return Ok(());
    }
    if !already_probed_live {
        let live_before = tokio::task::spawn_blocking(CaptureFactory::enumerate_displays)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        if !live_before.is_empty() {
            let descriptors = display_infos_to_descriptors(&live_before);
            orchestrator.update_displays(descriptors.clone());
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                peer.send_control(&ControlMessage::DisplayTopology(descriptors)),
            )
            .await;
            effective_deps.displays = live_before;
            sync_startup_record_after_display_refresh(
                orchestrator,
                peer,
                record,
                expected_device_name.as_deref(),
            )
            .await?;
            return Ok(());
        }
    }
    match coordinator
        .ensure_display_after_auth(
            record.session_id,
            record.negotiated.width,
            record.negotiated.height,
            record.negotiated.target_fps,
            false,
        )
        .await
    {
        Ok(true) => {
            let latest = wait_and_publish_headless_displays(orchestrator, peer).await?;
            if latest.is_empty() {
                return Err(AppError::Media(
                    "无头虚拟主屏挂载后未枚举到可用显示器".to_owned(),
                ));
            }
            effective_deps.displays = latest;
            sync_startup_record_after_display_refresh(
                orchestrator,
                peer,
                record,
                expected_device_name.as_deref(),
            )
            .await?;
            Ok(())
        }
        Ok(false) => Ok(()),
        Err(err) => Err(map_headless_mount_failure(&err)),
    }
}

/// 将无头桌面主屏挂载失败投影为面向主控端的清晰提示，避免把内部“鉴权后”时序词写入错误而误导用户；
/// 同时剥离内层“媒体管线错误：”前缀，防止经上层统一格式化后出现重复嵌套错误前缀。
pub fn map_headless_mount_failure(err: &AppError) -> AppError {
    let raw = err.to_string();
    let detail = nndesk_session_core::strip_redundant_media_error_prefix(&raw);
    AppError::Media(format!("无头桌面宿主自动挂载虚拟主屏失败：{detail}"))
}
