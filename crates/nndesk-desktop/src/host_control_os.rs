//! 桌面内嵌被控端 Plane 0 系统控制、显示拓扑与媒体热重配异步执行器：
//! - 将全部可能阻塞的 Win32/OS 系统控制统一下沉至 `tokio::spawn` + 6 秒超时 + `spawn_blocking`，
//!   杜绝 Plane 0 接收循环因慢 OS 调用卡死；
//! - 虚拟显示器激活后按 100ms 步进（上限 1500ms）轮询真实 DXGI 显示器清单，精确对齐真实 DXGI ID；
//! - 承载 `SetHardwareCodec` 与 `UpdateProfile` 串行热重建、分辨率/缩放切换、应用列表与反向麦克风透传。
//!
//! @author kongweiguang

use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, ShutdownDeadline, SystemControlKind, negotiate_stream_parameters,
    ports::{
        media::{DisplayInfo, EncoderConfig},
        transport::PeerTransport,
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{
    ChromaSubsampling, ColorDepth, PrivacyScreenMode, StreamProfile, VideoCodecKind,
};
use nndesk_media::{
    CaptureFactory, CpalAudioPlayer, FrameBufferPool, HostMediaConfig,
    probe_virtual_mic_render_device,
};
use tracing::{info, warn};

use crate::{
    host_control::{
        ControlRxContext, HostPowerSessionGuard, build_clamped_stream_profile,
        restore_power_guard_bounded, send_system_control_ack,
    },
    host_service::start_host_media_runner,
    shared_peer::display_infos_to_descriptors,
};

/// 单次宿主机 OS 系统控制调用（电源、隐私屏、分辨率、应用启动、虚拟麦克风等）的有界超时上限。
pub(crate) const OS_CONTROL_OP_TIMEOUT: Duration = Duration::from_secs(6);

/// 虚拟显示器激活后轮询 DXGI 显示器清单的单步间隔与最大步数（15 × 100ms = 1500ms）。
const VIRTUAL_DISPLAY_POLL_STEP: Duration = Duration::from_millis(100);
const VIRTUAL_DISPLAY_POLL_MAX_STEPS: usize = 15;

/// 在阻塞线程池中有界执行同步 OS 调用，统一收敛业务错误、任务异常与 6 秒超时。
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

/// 在独立后台任务中有界执行单项 OS 控制并在成功后更新守卫脏标记，若期间会话已取消则立即兜底还原。
pub(crate) fn spawn_bounded_system_ack_op<F, M>(
    ctx: Arc<ControlRxContext>,
    kind: SystemControlKind,
    op_label: &'static str,
    op: F,
    on_success: M,
) where
    F: FnOnce() -> Result<(), AppError> + Send + 'static,
    M: FnOnce(&HostPowerSessionGuard) + Send + 'static,
{
    tokio::spawn(async move {
        match run_blocking_bounded(op_label, op).await {
            Ok(()) => {
                on_success(&ctx.power_guard);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone()).await;
                    return;
                }
                send_system_control_ack(&ctx.peer_ctrl, kind, true, None).await;
            }
            Err(reason) => {
                warn!(session_id = %ctx.session_id, action = ?kind, "{op_label}失败：{reason}");
                send_system_control_ack(&ctx.peer_ctrl, kind, false, Some(reason)).await;
            }
        }
    });
}

/// 异步派发 `SetPrivacyMode` 精细防窥模式控制，仅在成功切换时同步守卫脏标记。
pub(crate) fn spawn_privacy_mode_op(ctx: Arc<ControlRxContext>, mode: PrivacyScreenMode) {
    let active = mode != PrivacyScreenMode::Off;
    let sys = Arc::clone(&ctx.system_control);
    spawn_bounded_system_ack_op(
        ctx,
        SystemControlKind::PrivacyScreen,
        "切换远端防窥模式",
        move || sys.set_privacy_mode(mode),
        move |guard| guard.mark_privacy_screen(active),
    );
}

/// 异步派发 `RequestVirtualDisplay`：先在阻塞线程中通过编排器激活虚拟屏，再轮询真实 DXGI 清单
/// （上限 1500ms、每 100ms 一步）对齐真实 DXGI `display_id`，切换采集源、更新输入拓扑并广播 `DisplayTopology`。
pub(crate) fn spawn_virtual_display_op(
    ctx: Arc<ControlRxContext>,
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
        let inj = Arc::clone(&ctx.injector_for_ctrl);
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
                &ctx.peer_ctrl,
                SystemControlKind::VirtualDisplay,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let handle_display_id = ctx.orchestrator.active_display_id(sid).unwrap_or(0);
        let (real_dxgi_id, refreshed) =
            poll_dxgi_virtual_display(&prev_names, handle_display_id, width, height).await;

        if real_dxgi_id != handle_display_id {
            let mut inj_guard = ctx
                .injector_for_ctrl
                .lock()
                .unwrap_or_else(|p| p.into_inner());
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

/// 异步派发 `RestoreDisplays`：在阻塞线程同步还原虚拟显示器拓扑与已修改的物理分辨率/DPI 缩放，
/// 再刷新真实物理显示器清单、切换采集源、请求 IDR、广播 `DisplayTopology` 并回发 Ack。
pub(crate) fn spawn_restore_displays_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let orch = Arc::clone(&ctx.orchestrator);
        let inj = Arc::clone(&ctx.injector_for_ctrl);
        let power_guard = ctx.power_guard.clone();
        let sid = ctx.session_id;
        if let Err(reason) =
            run_blocking_bounded("还原远端显示器拓扑与分辨率缩放", move || {
                let vdisp_res = {
                    let mut inj_guard = inj.lock().unwrap_or_else(|p| p.into_inner());
                    orch.handle_control_message(
                        sid,
                        &ControlMessage::RestoreDisplays,
                        &mut **inj_guard,
                    )
                };
                let phys_res = power_guard.restore_display_settings_now();
                vdisp_res.and(phys_res)
            })
            .await
        {
            warn!(session_id = %sid, "还原远端显示器失败：{reason}");
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::RestoreDisplays,
                false,
                Some(reason),
            )
            .await;
            return;
        }

        let refreshed = enumerate_displays_blocking().await;
        let target_display = refreshed
            .iter()
            .find(|d| d.is_primary)
            .or_else(|| refreshed.first())
            .map(|d| d.id)
            .unwrap_or_else(|| ctx.orchestrator.active_display_id(sid).unwrap_or(0));

        switch_runner_and_broadcast_topology(
            &ctx,
            Some(target_display),
            refreshed,
            SystemControlKind::RestoreDisplays,
        )
        .await;
    });
}

/// 异步派发 `ListDisplayModes`，有界查询指定显示器分辨率/刷新率列表并回发 `DisplayModesList`。
pub(crate) fn spawn_list_display_modes_op(ctx: Arc<ControlRxContext>, display_id: u16) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let modes = match run_blocking_bounded("枚举显示器分辨率档位", move || {
            sys.list_display_modes(display_id)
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
            .peer_ctrl
            .send_control(&ControlMessage::DisplayModesList { display_id, modes })
            .await;
    });
}

/// 异步派发 `SetDisplayMode`：有界修改显示器分辨率/刷新率、标记脏位、刷新拓扑、请求 IDR 并回发 Ack。
pub(crate) fn spawn_set_display_mode_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    width: u32,
    height: u32,
    refresh_hz: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let sys = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整显示器分辨率", move || {
            sys.set_display_mode(display_id, width, height, refresh_hz)
        })
        .await
        {
            Ok(()) => {
                ctx.power_guard.mark_display_mode_modified(true);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone()).await;
                    return;
                }
                let refreshed = enumerate_displays_blocking().await;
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
                    &ctx.peer_ctrl,
                    SystemControlKind::DisplayMode,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `SetDisplayScale`：有界调整系统 DPI 缩放、标记脏位、等待 DWM 传播后刷新拓扑、请求 IDR 并回发 Ack。
pub(crate) fn spawn_set_display_scale_op(
    ctx: Arc<ControlRxContext>,
    display_id: u16,
    scale_percent: u16,
) {
    tokio::spawn(async move {
        let _display_guard = ctx.display_op_lock.lock().await;
        let sys = Arc::clone(&ctx.system_control);
        match run_blocking_bounded("调整系统 DPI 缩放", move || {
            sys.set_display_scale(display_id, scale_percent)
        })
        .await
        {
            Ok(()) => {
                ctx.power_guard.mark_display_mode_modified(true);
                if ctx.cancel_ctrl.is_cancelled() {
                    restore_power_guard_bounded(ctx.power_guard.clone()).await;
                    return;
                }
                // 给 DWM / 显示子系统留出短暂 DPI 传播窗口，确保重枚举的 `DisplayTopology` 立刻反映新缩放档位。
                tokio::time::sleep(Duration::from_millis(120)).await;
                let refreshed = enumerate_displays_blocking().await;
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
                    &ctx.peer_ctrl,
                    SystemControlKind::DisplayScale,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `ListInstalledApps`，有界枚举被控端已安装常用桌面应用并回发 `InstalledAppsList`。
pub(crate) fn spawn_list_installed_apps_op(ctx: Arc<ControlRxContext>) {
    tokio::spawn(async move {
        let sys = Arc::clone(&ctx.system_control);
        let apps =
            match run_blocking_bounded("枚举已安装应用", move || sys.list_installed_apps()).await
            {
                Ok(list) => list,
                Err(reason) => {
                    warn!(session_id = %ctx.session_id, "{reason}");
                    Vec::new()
                }
            };
        let _ = ctx
            .peer_ctrl
            .send_control(&ControlMessage::InstalledAppsList { apps })
            .await;
    });
}

/// 异步派发 `SetMicPassthrough`：开启时探测虚拟麦克风渲染设备（VB-Cable / BlackHole）并打开定向 `CpalAudioPlayer`，
/// 关闭时立即停用并释放播放器句柄；任何失败均回发真实中文诊断 Ack。
pub(crate) fn spawn_mic_passthrough_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        if !enabled {
            ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
            *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::MicPassthrough,
                true,
                None,
            )
            .await;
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
                // 在持有 `mic_player` 锁时复检取消态，防止断线清理后迟到的探测结果回写造成音频流泄漏。
                {
                    let mut guard = ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if ctx.cancel_ctrl.is_cancelled() {
                        drop(guard);
                        drop(player);
                        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                        return;
                    }
                    *guard = Some(Box::new(player));
                }
                ctx.mic_passthrough_enabled.store(true, Ordering::SeqCst);
                info!(session_id = %ctx.session_id, %device_name, "桌面被控端已开启反向麦克风透传");
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::MicPassthrough,
                    true,
                    Some(device_name),
                )
                .await;
            }
            Err(reason) => {
                ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::MicPassthrough,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步串行执行 `SetHardwareCodec`：更新本会话硬/软编偏好并热重建 `HostMediaRunner`；
/// 关闭硬编且当前处于 HEVC 时自动平滑回退至 H.264 4:2:0 8-bit 并回发权威 `NegotiateStream`，
/// 重建失败时自动回滚偏好并尝试恢复旧管线，绝不导致黑屏停流。
pub(crate) fn spawn_hardware_codec_toggle_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        let prev_prefer_hw = ctx.prefer_hardware_codec.swap(enabled, Ordering::SeqCst);
        let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
        let prev_cfg = ctx
            .cfg_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let display_id = ctx
            .orchestrator
            .active_display_id(ctx.session_id)
            .unwrap_or(0);

        let (target_codec, mut target_cfg) = if !enabled && prev_codec != VideoCodecKind::H264 {
            let mut downgraded = prev_cfg.clone();
            downgraded.chroma = ChromaSubsampling::Yuv420;
            downgraded.color_depth = ColorDepth::Bit8;
            (VideoCodecKind::H264, downgraded)
        } else {
            (prev_codec, prev_cfg.clone())
        };
        target_cfg.target_fps = target_cfg.target_fps.max(1);

        match rebuild_desktop_media_runner(&ctx, target_codec, target_cfg.clone(), display_id).await
        {
            Ok(()) => {
                *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) = target_codec;
                *ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner()) = target_cfg.clone();
                if target_codec != prev_codec {
                    let next_neg = nndesk_application::StreamNegotiation {
                        selected_codec: target_codec,
                        display_id,
                        width: target_cfg.width,
                        height: target_cfg.height,
                        target_fps: target_cfg.target_fps,
                        initial_bitrate_kbps: target_cfg.bitrate_kbps,
                        chroma: target_cfg.chroma,
                        color_depth: target_cfg.color_depth,
                        audio_enabled: ctx.audio_enabled.load(Ordering::Relaxed),
                    };
                    let _ = ctx
                        .peer_ctrl
                        .send_control(&ControlMessage::NegotiateStream(next_neg))
                        .await;
                }
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::HardwareCodec,
                    true,
                    None,
                )
                .await;
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, enabled, "热切换硬软编码偏好失败：{err}");
                ctx.prefer_hardware_codec
                    .store(prev_prefer_hw, Ordering::SeqCst);
                if !ctx.cancel_ctrl.is_cancelled() {
                    let _ =
                        rebuild_desktop_media_runner(&ctx, prev_codec, prev_cfg, display_id).await;
                }
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::HardwareCodec,
                    false,
                    Some(err.to_string()),
                )
                .await;
            }
        }
    });
}

/// 异步串行执行 `UpdateProfile` 能力交集钳制热重配（含编码器热重建与下发最新 `NegotiateStream`），不阻塞 Plane 0。
pub(crate) fn spawn_hot_profile_update_op(ctx: Arc<ControlRxContext>, profile: StreamProfile) {
    tokio::spawn(async move {
        let _runner_guard = ctx.runner_op_lock.lock().await;
        ctx.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);
        let host_caps = ctx.orchestrator.host_capabilities();
        let displays = ctx.orchestrator.displays();
        let mut clamped =
            negotiate_stream_parameters(&profile, &ctx.peer_capabilities, &host_caps, &displays);
        if let Some(active_id) = ctx.orchestrator.active_display_id(ctx.session_id) {
            clamped.display_id = active_id;
        }
        ctx.audio_enabled.store(
            clamped.audio_enabled && ctx.deps.enable_audio_capture,
            Ordering::Relaxed,
        );
        let clamped_profile = build_clamped_stream_profile(&profile, &clamped);

        let (prev_codec, prev_chroma, prev_depth, next_cfg) = {
            let mut abr_guard = ctx.abr_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            abr_guard.reconfigure_from_profile(&clamped_profile);
            let mut cfg_guard = ctx.cfg_for_ctrl.lock().unwrap_or_else(|p| p.into_inner());
            let prev_chroma = cfg_guard.chroma;
            let prev_depth = cfg_guard.color_depth;
            cfg_guard.target_fps = clamped.target_fps;
            cfg_guard.bitrate_kbps = abr_guard.current_bitrate_kbps().clamp(
                clamped_profile.min_bitrate_kbps,
                clamped_profile.max_bitrate_kbps,
            );
            cfg_guard.chroma = clamped.chroma;
            cfg_guard.color_depth = clamped.color_depth;
            let prev_codec = *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner());
            (prev_codec, prev_chroma, prev_depth, cfg_guard.clone())
        };

        if clamped.selected_codec != prev_codec {
            match rebuild_desktop_media_runner(
                &ctx,
                clamped.selected_codec,
                next_cfg,
                clamped.display_id,
            )
            .await
            {
                Ok(()) => {
                    *ctx.active_codec.lock().unwrap_or_else(|p| p.into_inner()) =
                        clamped.selected_codec;
                    info!(
                        session_id = %ctx.session_id,
                        from = ?prev_codec,
                        to = ?clamped.selected_codec,
                        chroma = ?clamped.chroma,
                        depth = ?clamped.color_depth,
                        "被控端热切编码器完成，通知主控端同步重建解码器"
                    );
                    let _ = ctx
                        .peer_ctrl
                        .send_control(&ControlMessage::NegotiateStream(clamped))
                        .await;
                }
                Err(err) => warn!(session_id = %ctx.session_id, "热切编码器失败：{err}"),
            }
            return;
        }

        if let Some(runner) = ctx
            .runner_for_ctrl
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = runner.reconfigure(next_cfg);
            if clamped.chroma != prev_chroma || clamped.color_depth != prev_depth {
                runner.request_idr();
            }
        }
        if clamped.chroma != prev_chroma
            || clamped.color_depth != prev_depth
            || clamped.chroma != profile.chroma
            || clamped.color_depth != profile.color_depth
        {
            let _ = ctx
                .peer_ctrl
                .send_control(&ControlMessage::NegotiateStream(clamped))
                .await;
        }
    });
}

/// 停旧 `HostMediaRunner` 并按当前会话硬/软编偏好热重建运行器与编码/光标接收槽（调用方须持有 `runner_op_lock`）。
async fn rebuild_desktop_media_runner(
    ctx: &ControlRxContext,
    codec: VideoCodecKind,
    next_cfg: EncoderConfig,
    display_id: u16,
) -> Result<(), AppError> {
    let old_runner = ctx
        .runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    let carry_seq = old_runner
        .as_ref()
        .map_or(1, nndesk_media::HostMediaRunner::next_frame_seq);
    if let Some(mut runner) = old_runner {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = runner.shutdown(stop_deadline);
        })
        .await;
    }
    if ctx.cancel_ctrl.is_cancelled() {
        return Err(AppError::Cancelled(
            "会话已断开，取消媒体管线热重建".to_owned(),
        ));
    }

    let prefer_hw = ctx.prefer_hardware_codec.load(Ordering::SeqCst);
    let mut effective_deps = ctx.deps.clone();
    effective_deps.prefer_hardware_encoder = prefer_hw;
    effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;

    let media_config = HostMediaConfig {
        initial_display_id: display_id,
        target_fps: next_cfg.target_fps,
        capture_timeout_ms: 16,
        encoded_queue_depth: 4,
        cursor_queue_depth: 16,
        ..HostMediaConfig::default()
    }
    .with_initial_frame_seq(carry_seq);
    let pool = FrameBufferPool::new(4, nndesk_media::DEFAULT_FRAME_POOL_MAX_BYTES);
    let h264_hint = resolve_h264_profile_hint(&ctx.peer_capabilities);
    let mut new_runner = start_host_media_runner(
        &effective_deps,
        codec,
        next_cfg,
        h264_hint,
        media_config,
        pool,
    )
    .await?;
    if ctx.cancel_ctrl.is_cancelled() {
        let stop_deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
        let _ = tokio::task::spawn_blocking(move || {
            let _ = new_runner.shutdown(stop_deadline);
        })
        .await;
        return Err(AppError::Cancelled(
            "会话已断开，回收刚创建的媒体管线".to_owned(),
        ));
    }
    new_runner.request_idr();

    *ctx.encoded_rx_slot
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = new_runner.encoded_receiver().clone();
    *ctx.cursor_rx_slot.lock().unwrap_or_else(|p| p.into_inner()) =
        new_runner.cursor_receiver().clone();
    *ctx.runner_for_ctrl
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(new_runner);
    Ok(())
}

/// 虚拟显示器激活后按 100ms 步进（上限 1500ms）轮询 `CaptureFactory::enumerate_displays()`，匹配真实 DXGI ID。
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

/// 在最新 DXGI 显示器清单中优先匹配目标宽高虚拟屏、任意虚拟屏或新挂载的虚拟驱动输出。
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
    if let Some(vdisp) = displays.iter().find(|d| d.is_virtual) {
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

/// 在阻塞线程池重新枚举当前真实显示器清单。
async fn enumerate_displays_blocking() -> Vec<DisplayInfo> {
    tokio::task::spawn_blocking(|| CaptureFactory::enumerate_displays().unwrap_or_default())
        .await
        .unwrap_or_default()
}

/// 切换采集显示器/请求 IDR、热更新输入注入器与编排器拓扑、广播 `DisplayTopology` 并回发成功 Ack。
async fn switch_runner_and_broadcast_topology(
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
