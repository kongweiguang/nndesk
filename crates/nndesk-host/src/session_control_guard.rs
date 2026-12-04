//! 无头被控端单会话脏标记状态（`SessionControlState`）、退出精准恢复、剪贴板发送泵与阻塞显示指令拦截（`session_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    ControlMessage, StreamNegotiation,
    ports::{system::HostPowerControlPort, transport::PeerTransport},
};
use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, PrivacyScreenMode, VideoCodecKind};
use nndesk_infrastructure::SystemClipboardPort;
use nndesk_protocol::SystemControlKind;
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::{ControlContext, send_system_control_ack};
use crate::session_control_os::{
    spawn_attach_virtual_display_op, spawn_detach_virtual_display_op, spawn_restore_displays_op,
    spawn_virtual_display_op,
};

const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);
const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 单会话系统控制副作用的原子脏标记与偏好状态。
pub(crate) struct SessionControlState {
    pub(crate) privacy_screen_active: Arc<AtomicBool>,
    pub(crate) host_muted_touched: Arc<AtomicBool>,
    pub(crate) restore_host_audio_on_disconnect: Arc<AtomicBool>,
    pub(crate) display_mode_modified: Arc<AtomicBool>,
    pub(crate) input_locked_active: Arc<AtomicBool>,
    pub(crate) prefer_hardware_codec: Arc<AtomicBool>,
    pub(crate) saved_hw_format: Mutex<Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>>,
}

impl SessionControlState {
    pub(crate) fn new(prefer_hardware_encoder: bool) -> Self {
        Self {
            privacy_screen_active: Arc::new(AtomicBool::new(false)),
            host_muted_touched: Arc::new(AtomicBool::new(false)),
            restore_host_audio_on_disconnect: Arc::new(AtomicBool::new(true)),
            display_mode_modified: Arc::new(AtomicBool::new(false)),
            input_locked_active: Arc::new(AtomicBool::new(false)),
            prefer_hardware_codec: Arc::new(AtomicBool::new(prefer_hardware_encoder)),
            saved_hw_format: Mutex::new(None),
        }
    }
}

/// 当软编解码模式激活（`prefer_hw == false`）时，强制钳制流协商至软件编码器支持的 `H.264 + YUV420 + 8-bit`。
pub(crate) fn enforce_software_codec_clamp(clamped: &mut StreamNegotiation, prefer_hw: bool) {
    if prefer_hw {
        return;
    }
    if clamped.selected_codec != VideoCodecKind::H264 {
        clamped.selected_codec = VideoCodecKind::H264;
        push_unique_reason(
            &mut clamped.adjustment_reasons,
            "当前已关闭硬件编解码，软编模式已自动切换为 H.264",
        );
    }
    if clamped.chroma != ChromaSubsampling::Yuv420 {
        clamped.chroma = ChromaSubsampling::Yuv420;
        push_unique_reason(
            &mut clamped.adjustment_reasons,
            "软编解码模式仅支持 YUV 4:2:0 常规色度，已自动回退",
        );
    }
    if clamped.color_depth != ColorDepth::Bit8 {
        clamped.color_depth = ColorDepth::Bit8;
        push_unique_reason(
            &mut clamped.adjustment_reasons,
            "软编解码模式仅支持 SDR 8-bit 位深，已自动回退",
        );
    }
}

fn push_unique_reason(reasons: &mut Vec<String>, reason: &str) {
    if !reasons.iter().any(|existing| existing == reason) {
        reasons.push(reason.to_owned());
    }
}

/// 拦截会触发底层虚拟屏驱动阻塞调用的消息，直接下沉至独立异步任务以保证 Plane 0 零阻塞。
pub(super) async fn try_intercept_blocking_display_msg(
    ctx: &Arc<ControlContext>,
    msg: &ControlMessage,
) -> bool {
    match msg {
        ControlMessage::RequestVirtualDisplay {
            width,
            height,
            refresh_hz,
            make_primary,
        } => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::VirtualDisplay,
                    false,
                    Some("观看模式会话禁止变更远端显示器拓扑".to_owned()),
                )
                .await;
            } else {
                spawn_virtual_display_op(
                    Arc::clone(ctx),
                    *width,
                    *height,
                    *refresh_hz,
                    *make_primary,
                );
            }
            true
        }
        ControlMessage::AttachVirtualDisplay {
            slot,
            width,
            height,
            refresh_hz,
            mode,
        } => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::VirtualDisplay,
                    false,
                    Some("观看模式会话禁止挂载远端虚拟显示器".to_owned()),
                )
                .await;
            } else {
                spawn_attach_virtual_display_op(
                    Arc::clone(ctx),
                    *slot,
                    *width,
                    *height,
                    *refresh_hz,
                    *mode,
                );
            }
            true
        }
        ControlMessage::DetachVirtualDisplay { display_id } => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::VirtualDisplay,
                    false,
                    Some("观看模式会话禁止卸载远端虚拟显示器".to_owned()),
                )
                .await;
            } else {
                spawn_detach_virtual_display_op(Arc::clone(ctx), *display_id);
            }
            true
        }
        ControlMessage::RestoreDisplays => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::RestoreDisplays,
                    false,
                    Some("观看模式会话禁止还原远端显示器拓扑".to_owned()),
                )
                .await;
            } else {
                spawn_restore_displays_op(Arc::clone(ctx));
            }
            true
        }
        _ => false,
    }
}

/// 生成 250ms 周期的被控端本地剪贴板增量轮询发送泵。
pub(crate) fn spawn_clipboard_tx_task(
    peer: Arc<IrohPeerTransport>,
    clipboard: Arc<SystemClipboardPort>,
    clipboard_sync_enabled: Arc<AtomicBool>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CLIPBOARD_POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    if !clipboard_sync_enabled.load(Ordering::SeqCst) {
                        continue;
                    }
                    if let Ok(Some(payload)) = clipboard.poll_changed().await
                        && peer.send_control(&ControlMessage::ClipboardUpdate(payload)).await.is_err()
                    {
                        break;
                    }
                }
            }
        }
    })
}

/// 按本会话原子脏标记在阻塞线程池中有界恢复宿主机安全交互态。
pub(crate) async fn restore_system_control_bounded(
    control: Arc<dyn HostPowerControlPort>,
    state: Arc<SessionControlState>,
) {
    let restore_privacy = state.privacy_screen_active.swap(false, Ordering::SeqCst);
    let restore_audio = state.host_muted_touched.swap(false, Ordering::SeqCst)
        && state
            .restore_host_audio_on_disconnect
            .load(Ordering::SeqCst);
    let unlock_input = state.input_locked_active.swap(false, Ordering::SeqCst);
    let restore_display = state.display_mode_modified.swap(false, Ordering::SeqCst);

    if !restore_privacy && !restore_audio && !unlock_input && !restore_display {
        return;
    }

    let task = tokio::task::spawn_blocking(move || {
        if unlock_input {
            let _ = control.set_input_locked(false);
        }
        if restore_privacy {
            let _ = control.set_privacy_mode(PrivacyScreenMode::Off);
        }
        if restore_audio {
            let _ = control.restore_host_audio_state();
        }
        if restore_display {
            let _ = control.restore_display_settings();
        }
    });
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("会话退出恢复系统安全控制任务异常：{err}"),
        Err(_) => warn!("会话退出恢复系统安全控制超时（500ms）"),
    }
}
