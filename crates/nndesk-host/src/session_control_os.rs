//! 无头被控端 Plane 0 系统控制与显示拓扑异步执行器：
//! - 将所有可能阻塞的 Win32/OS 系统控制调用统一下沉至独立 `tokio::spawn` + 6 秒超时 + `spawn_blocking`，
//!   彻底杜绝任何慢 OS 调用冻结 Plane 0（键鼠输入、Ping/Pong 与其他控制指令零阻塞）；
//! - 虚拟显示器激活后按 100ms 步进（上限 1500ms）轮询真实 DXGI 显示器清单，精确对齐实际 DXGI ID；
//! - 统一承载防窥模式、分辨率/缩放热切换、应用列表查询与反向麦克风虚拟设备绑定。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage,
    ports::{media::DisplayInfo, transport::PeerTransport},
};
use nndesk_domain::PrivacyScreenMode;
use nndesk_media::{CaptureFactory, CpalAudioPlayer, probe_virtual_mic_render_device};
use nndesk_protocol::SystemControlKind;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

use crate::{
    session_control::{ControlContext, send_system_control_ack},
    shared_peer::display_infos_to_descriptors,
};

/// 单次宿主机 OS 系统控制调用（电源、隐私屏、分辨率、应用启动等）的有界超时上限。
pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 虚拟显示器激活后轮询 DXGI 显示器清单的单步间隔与总轮询次数（15 × 100ms = 1500ms）。
const VIRTUAL_DISPLAY_POLL_STEP: Duration = Duration::from_millis(100);
const VIRTUAL_DISPLAY_POLL_MAX_STEPS: usize = 15;

/// 在阻塞线程池中有界执行同步 OS 操作，将业务错误、任务异常与 6s 超时统一归一为可读中文错误字符串。
async fn run_blocking_bounded<T, F>(op_label: &'static str, op: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, AppError> + Send + 'static,
{
    match tokio::time::timeout(OS_CONTROL_OP_TIMEOUT, tokio::task::spawn_blocking(op)).await {
        Ok(Ok(Ok(val))) => Ok(val),
        Ok(Ok(Err(err))) => Err(err.to_string()),
        Ok(Err(err)) => Err(format!("{op_label}任务执行异常：{err}")),
        Err(_) => Err(format!("{op_label}执行超时（6s）")),
    }
}

/// 在独立后台任务中有界执行单项宿主机 OS 控制动作并回发 `SystemControlAck`，绝不阻塞 Plane 0 接收循环。
///
/// 设计原因：脏标记仅在底层 OS 调用明确返回 `Ok(())` 后才按 `flag_update_on_success` 更新，
/// 防止 OS 调用失败或超时时提前置脏并误触发断线恢复副作用。
pub(crate) fn spawn_bounded_system_ack_op<F>(
    ctx: Arc<ControlContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    flag_update_on_success: Option<(Arc<AtomicBool>, bool)>,
    op: F,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                if let Some((flag, value)) = flag_update_on_success {
                    flag.store(value, Ordering::SeqCst);
                }
                // 若慢 OS 调用在会话断线之后才完成，立即补跑一次幂等恢复，防止遗留黑屏或锁键鼠。
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                    )
                    .await;
                    return;
                }
                send_system_control_ack(&ctx.peer, kind, true, None).await;
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                send_system_control_ack(&ctx.peer, kind, false, Some(reason)).await;
            }
        }
    });
}

/// 异步派发 `SetPrivacyMode` 精细防窥模式控制，并在 OS 调用成功后更新会话脏标记，避免阻塞 Plane 0。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlContext>, mode: PrivacyScreenMode) {
    let target_active = mode != PrivacyScreenMode::Off;
    let flag_update = Some((
        Arc::clone(&ctx.control_state.privacy_screen_active),
        target_active,
    ));
    let control = Arc::clone(&ctx.system_control);
    spawn_bounded_system_ack_op(
        ctx,
        SystemControlKind::PrivacyScreen,
        "切换远端防窥模式",
        flag_update,
        move || control.set_privacy_mode(mode),
    );
}

/// 异步派发 `RequestVirtualDisplay`：先在阻塞线程中调用编排器激活虚拟屏，再轮询真实 DXGI 显示器清单
/// （最长 1500ms、每 100ms 一次）精确匹配实际 DXGI ID 并切换采集源、更新输入拓扑与广播 `DisplayTopology`。
pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlContext>,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let prev_names: HashSet<String> = ctx
            .orchestrator
            .displays()
            .into_iter()
            .map(|d| d.name)
            .collect();

        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector);
        let sid = ctx.session_id;
        let req_msg = ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        };
        if let Err(reason) = run_blocking_bounded("激活虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(sid, &req_msg, &mut **inj_guard)
        })
        .await
        {
            warn!(session_id = %sid, "激活虚拟显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let handle_display_id = ctx.orchestrator.active_display_id(sid).unwrap_or(0);
        let (real_dxgi_id, refreshed) = match &ctx.deps.displays_override {
            Some(base_displays) => (
                handle_display_id,
                synthesize_virtual_display_list(
                    base_displays,
                    handle_display_id,
                    width,
                    height,
                    refresh_hz,
                    make_primary,
                ),
            ),
            None => poll_dxgi_virtual_display(&prev_names, handle_display_id, width, height).await,
        };

        if real_dxgi_id != handle_display_id {
            let mut inj_guard = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
            let _ = ctx.orchestrator.handle_control_message(
                sid,
                &ControlMessage::SwitchDisplay {
                    display_id: real_dxgi_id,
                },
                &mut **inj_guard,
            );
        }

        switch_runner_and_broadcast_topology(
            &ctx,
            Some(real_dxgi_id),
            refreshed,
            SystemControlKind::VirtualDisplay,
        )
        .await;
    });
}

/// 异步派发 `RestoreDisplays`：在阻塞线程还原虚拟显示器并恢复已修改的物理分辨率/DPI 缩放，
/// 再刷新物理显示器清单、切换采集源/请求 IDR 并广播 `DisplayTopology`。
pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector);
        let sid = ctx.session_id;
        let virtual_res = run_blocking_bounded("还原虚拟显示器", move || {
            let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
            orch.handle_control_message(sid, &ControlMessage::RestoreDisplays, &mut **inj_guard)
        })
        .await;

        let control = Arc::clone(&ctx.system_control);
        let mode_res = run_blocking_bounded("还原物理分辨率与缩放设置", move || {
            control.restore_display_settings()
        })
        .await;

        let mut errors = Vec::new();
        if let Err(reason) = virtual_res {
            warn!(session_id = %sid, "还原虚拟显示器失败：{reason}");
            errors.push(reason);
        }
        if let Err(reason) = mode_res {
            warn!(session_id = %sid, "还原物理分辨率与缩放设置失败：{reason}");
            errors.push(reason);
        } else {
            ctx.control_state
                .display_mode_modified
                .store(false, Ordering::SeqCst);
        }

        let refreshed = enumerate_displays_or_override(&ctx).await;
        let target_display = refreshed
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| refreshed.first())
            .map(|d| d.id)
            .unwrap_or_else(|| ctx.orchestrator.active_display_id(sid).unwrap_or(0));

        if errors.is_empty() {
            switch_runner_and_broadcast_topology(
                &ctx,
                Some(target_display),
                refreshed,
                SystemControlKind::RestoreDisplays,
            )
            .await;
            return;
        }

        if errors.len() < 2 {
            apply_runner_and_broadcast_topology(&ctx, Some(target_display), refreshed).await;
        }
        send_system_control_ack(
            &ctx.peer,
            SystemControlKind::RestoreDisplays,
            false,
            Some(errors.join("；")),
        )
        .await;
    });
}

/// 异步执行 `ListDisplayModes`，有界查询指定显示器支持的分辨率与刷新率档位并回发 `DisplayModesList`。
pub(crate) fn spawn_list_display_modes_op(ctx: Arc<ControlContext>, display_id: u16) {
    tokio::spawn(async move {
        let control = Arc::clone(&ctx.system_control);
        let modes = match run_blocking_bounded("枚举显示器分辨率档位", move || {
            control.list_display_modes(display_id)
        })
        .await
        {
            Ok(list) => list,
            Err(reason) => {
                warn!(session_id = %ctx.session_id, display_id, "{reason}");
                Vec::new()
            }
        };
        let _ = ctx
            .peer
            .send_control(&ControlMessage::DisplayModesList { display_id, modes })
            .await;
    });
}

/// 异步执行 `SetDisplayMode`：应用新分辨率/刷新率，仅在 OS 调用成功后置位显示配置脏标记、刷新拓扑、请求 IDR 并回发 Ack。
pub(crate) fn spawn_set_display_mode_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let control = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整分辨率", move || {
            control.set_display_mode(display_id, width, height, refresh_hz)
        })
        .await
        {
            Ok(()) => {
                ctx.control_state
                    .display_mode_modified
                    .store(true, Ordering::SeqCst);
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                    )
                    .await;
                    return;
                }
                let mut refreshed = enumerate_displays_or_override(&ctx).await;
                if ctx.deps.displays_override.is_some()
                    && let Some(item) = refreshed.iter_mut().find(|d| d.id == display_id)
                {
                    item.width = width;
                    item.height = height;
                    item.refresh_hz = refresh_hz;
                }
                switch_runner_and_broadcast_topology(
                    &ctx,
                    None,
                    refreshed,
                    SystemControlKind::DisplayMode,
                )
                .await;
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::DisplayMode,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步执行 `SetDisplayScale`：应用系统 DPI 缩放，仅在 OS 调用成功后置位显示配置脏标记、刷新拓扑、请求 IDR 并回发 Ack。
pub(crate) fn spawn_set_display_scale_op(
    ctx: Arc<ControlContext>,
    display_id: u16,
    scale_percent: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let control = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整系统缩放", move || {
            control.set_display_scale(display_id, scale_percent)
        })
        .await
        {
            Ok(()) => {
                ctx.control_state
                    .display_mode_modified
                    .store(true, Ordering::SeqCst);
                if ctx.cancel.is_cancelled() {
                    crate::session_control::restore_system_control_bounded(
                        Arc::clone(&ctx.system_control),
                        Arc::clone(&ctx.control_state),
                    )
                    .await;
                    return;
                }
                let mut refreshed = enumerate_displays_or_override(&ctx).await;
                if ctx.deps.displays_override.is_some()
                    && let Some(item) = refreshed.iter_mut().find(|d| d.id == display_id)
                {
                    item.scale_percent = scale_percent;
                }
                switch_runner_and_broadcast_topology(
                    &ctx,
                    None,
                    refreshed,
                    SystemControlKind::DisplayScale,
                )
                .await;
            }
            Err(reason) => {
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::DisplayScale,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步执行 `ListInstalledApps`，有界枚举被控端已安装常用桌面应用并回发 `InstalledAppsList`。
pub(crate) fn spawn_list_installed_apps_op(ctx: Arc<ControlContext>) {
    tokio::spawn(async move {
        let control = Arc::clone(&ctx.system_control);
        let apps = match run_blocking_bounded("枚举已安装应用", move || {
            control.list_installed_apps()
        })
        .await
        {
            Ok(list) => list,
            Err(reason) => {
                warn!(session_id = %ctx.session_id, "{reason}");
                Vec::new()
            }
        };
        let _ = ctx
            .peer
            .send_control(&ControlMessage::InstalledAppsList { apps })
            .await;
    });
}

/// 异步执行 `SetMicPassthrough`：开启时探测虚拟麦克风渲染设备（VB-Cable/BlackHole）并初始化定向播放器，
/// 未检测到驱动时如实回发中文诊断失败 Ack；关闭时立刻停用并释放播放器句柄。
pub(crate) fn spawn_mic_passthrough_op(ctx: Arc<ControlContext>, enabled: bool) {
    tokio::spawn(async move {
        if !enabled {
            ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
            *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            send_system_control_ack(&ctx.peer, SystemControlKind::MicPassthrough, true, None).await;
            return;
        }

        let probe_res = run_blocking_bounded("探测并打开虚拟麦克风设备", || {
            let Some(device_name) = probe_virtual_mic_render_device() else {
                return Err(AppError::Media(
                    "被控端未检测到虚拟麦克风音频设备（如 VB-Cable / BlackHole）".to_owned(),
                ));
            };
            let player = CpalAudioPlayer::new_for_device_name(&device_name)?;
            Ok((device_name, player))
        })
        .await;

        match probe_res {
            Ok((device_name, player)) => {
                // 在持有 `mic_player` 锁时复检会话取消态，防止断线清理后迟到的探测结果回写并泄漏音频播放器。
                {
                    let mut guard = ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if ctx.cancel.is_cancelled() {
                        drop(guard);
                        drop(player);
                        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                        return;
                    }
                    *guard = Some(Box::new(player));
                }
                ctx.mic_passthrough_enabled.store(true, Ordering::SeqCst);
                info!(session_id = %ctx.session_id, %device_name, "已开启反向麦克风透传");
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::MicPassthrough,
                    true,
                    Some(device_name),
                )
                .await;
            }
            Err(reason) => {
                ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::MicPassthrough,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 虚拟显示器激活后按 100ms 步进（上限 1500ms）轮询 `CaptureFactory::enumerate_displays()`，
/// 找出新出现的虚拟显示器真实 DXGI ID，避免直接沿用与 DXGI 索引不一致的 GDI ID 导致黑屏。
async fn poll_dxgi_virtual_display(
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
        latest = tokio::task::spawn_blocking(|| {
            CaptureFactory::enumerate_displays().unwrap_or_default()
        })
        .await
        .unwrap_or_default();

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

/// 在最新 DXGI 显示器清单中优先匹配 `is_virtual == true` 或新挂载的虚拟显示输出。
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
    if let Some(virtual_disp) = displays.iter().find(|d| d.is_virtual) {
        return Some(virtual_disp);
    }
    displays
        .iter()
        .find(|d| !prev_names.contains(&d.name) && is_likely_virtual_display_name(&d.name))
}

/// 启发式识别常见虚拟显示器驱动名称（用于驱动尚未被底层标记 `is_virtual` 时的兜底匹配）。
fn is_likely_virtual_display_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("virtual")
        || lower.contains("idd")
        || lower.contains("nndesk")
        || lower.contains("parsec")
        || lower.contains("indirect")
}

/// 在测试注入 `displays_override` 模式下合成包含虚拟屏的显示器拓扑清单。
fn synthesize_virtual_display_list(
    base_displays: &[DisplayInfo],
    target_display: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
    make_primary: bool,
) -> Vec<DisplayInfo> {
    let mut list = base_displays.to_vec();
    if make_primary {
        for item in &mut list {
            item.is_primary = false;
        }
    }
    let next_x = list
        .iter()
        .map(|d| d.x.saturating_add(d.width as i32))
        .max()
        .unwrap_or(0);
    list.retain(|d| d.id != target_display);
    list.push(DisplayInfo {
        id: target_display,
        name: format!("NNDesk Virtual Display #{target_display}"),
        width,
        height,
        refresh_hz,
        x: next_x,
        y: 0,
        is_primary: make_primary,
        is_virtual: true,
        scale_percent: 100,
    });
    list
}

/// 刷新当前显示器清单：测试环境沿用 `displays_override`，生产环境在阻塞线程重新枚举 DXGI 显示器。
async fn enumerate_displays_or_override(ctx: &ControlContext) -> Vec<DisplayInfo> {
    match &ctx.deps.displays_override {
        Some(base) => base.clone(),
        None => {
            tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
                .await
                .unwrap_or_default()
        }
    }
}

/// 切换采集源/触发 IDR、同步热更新输入注入器与编排器显示器拓扑并推送 `DisplayTopology`。
async fn apply_runner_and_broadcast_topology(
    ctx: &ControlContext,
    switch_to_display: Option<u16>,
    refreshed: Vec<DisplayInfo>,
) {
    if let Some(runner) = ctx
        .media_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        if let Some(display_id) = switch_to_display {
            let _ = runner.switch_display(display_id);
        }
        runner.request_idr();
    }

    {
        let mut inj = ctx.injector.lock().unwrap_or_else(|p| p.into_inner());
        inj.update_displays(refreshed.clone());
    }

    let descriptors = display_infos_to_descriptors(&refreshed);
    ctx.orchestrator.update_displays(descriptors.clone());
    let _ = ctx
        .peer
        .send_control(&ControlMessage::DisplayTopology(descriptors))
        .await;
}

/// 切换采集源/触发 IDR、同步热更新输入注入器与编排器显示器拓扑、推送 `DisplayTopology` 并回发成功 Ack。
async fn switch_runner_and_broadcast_topology(
    ctx: &ControlContext,
    switch_to_display: Option<u16>,
    refreshed: Vec<DisplayInfo>,
    ack_kind: SystemControlKind,
) {
    apply_runner_and_broadcast_topology(ctx, switch_to_display, refreshed).await;
    send_system_control_ack(&ctx.peer, ack_kind, true, None).await;
}

/// 构造用于串行化虚拟屏/分辨率与媒体热切操作的轻量异步互斥锁。
pub(crate) fn new_async_op_lock() -> AsyncMutex<()> {
    AsyncMutex::new(())
}
