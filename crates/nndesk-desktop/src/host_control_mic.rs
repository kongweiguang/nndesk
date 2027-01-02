//! 桌面内嵌被控端反向语音链路执行器（`host_control_media` 子模块）：
//! 严格拆分并互斥执行「虚拟麦克风直通（`SetMicPassthrough`）」与「扬声器语音对讲（`SetVoiceIntercom`）」：
//! - 虚拟麦克风仅允许绑定同家族成对虚拟声卡（渲染端注入 + 同家族录音端切换默认麦），缺失时严格拒绝并回传配置引导，绝不静默公放；
//! - 语音对讲明确打开物理扬声器外放、绝不触碰系统默认麦克风，开启前先互斥关闭虚拟麦克风并还原默认麦；
//! - `SelectAudioInputDevice` 热切换仅在虚拟麦克风激活态下重新配对同家族渲染+录音端点，不影响语音对讲。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_media::{
    CpalAudioPlayer, classify_virtual_audio_family, enumerate_audio_output_devices,
    probe_paired_virtual_mic,
};
use nndesk_session_core::{AppError, SystemControlKind};
use tracing::{info, warn};

pub use nndesk_host_runtime::session_media_reconfig::{
    cleanup_voice_state_on_disconnect, format_voice_intercom_opened_detail,
    open_paired_virtual_mic_with,
};

use crate::{
    host_control::{ControlRxContext, send_system_control_ack},
    host_control_os::run_blocking_bounded,
};

/// 被控端缺少成对虚拟声卡时回传主控端的权威引导文案（严禁静默降级物理音箱公放）。
pub(crate) const MISSING_PAIRED_VIRTUAL_MIC_DETAIL: &str =
    "被控端未配置成对虚拟声卡（可在被控端「设置 → 驱动」启用 Steam 虚拟声卡或安装 VB-Cable）";

/// 异步派发 `SetMicPassthrough`：互斥关闭语音对讲，仅在存在同家族成对虚拟声卡时启用直通，绝不静默降级公放。
pub(crate) fn spawn_mic_passthrough_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        let _voice_guard = ctx.voice_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        if !enabled {
            let was_mic = ctx.mic_passthrough_enabled.swap(false, Ordering::SeqCst);
            if was_mic || !ctx.voice_intercom_enabled.load(Ordering::SeqCst) {
                *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
            if let Some(ref ep) = ctx.deps.audio_endpoint {
                let _ = ep.restore_original_default_mic();
            }
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::MicPassthrough,
                true,
                None,
            )
            .await;
            return;
        }

        let session_preferred = ctx
            .selected_input_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .filter(|s| {
                let t = s.trim();
                !t.is_empty()
                    && !t.eq_ignore_ascii_case("default")
                    && !t.eq_ignore_ascii_case("auto")
            });
        let preferred_input = session_preferred.or_else(|| {
            ctx.preferred_virtual_mic
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        });
        let audio_ep = ctx.deps.audio_endpoint.clone();

        let open_res =
            run_blocking_bounded("打开被控端虚拟麦克风注入通道", move || {
                open_paired_virtual_mic_with(
                    preferred_input.as_deref(),
                    audio_ep.as_ref(),
                    probe_paired_virtual_mic,
                    CpalAudioPlayer::new_for_device_name,
                )
            })
            .await;

        match open_res {
            Ok(Some((player, detail))) => {
                {
                    let mut guard = ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if ctx.cancel_ctrl.is_cancelled() {
                        drop(guard);
                        drop(player);
                        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                        if let Some(ref ep) = ctx.deps.audio_endpoint {
                            let _ = ep.restore_original_default_mic();
                        }
                        return;
                    }
                    // 互斥切换：仅在新虚拟麦克风通道就绪后关闭语音对讲并替换播放器，失败时不破坏既有对讲态。
                    ctx.voice_intercom_enabled.store(false, Ordering::SeqCst);
                    *guard = Some(Box::new(player));
                }
                ctx.mic_passthrough_enabled.store(true, Ordering::SeqCst);
                info!(session_id = %ctx.session_id, %detail, "桌面被控端虚拟麦克风已就绪");
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::MicPassthrough,
                    true,
                    Some(detail),
                )
                .await;
            }
            Ok(None) => {
                ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::MicPassthrough,
                    false,
                    Some(MISSING_PAIRED_VIRTUAL_MIC_DETAIL.to_owned()),
                )
                .await;
            }
            Err(reason) => {
                ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::MicPassthrough,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 异步派发 `SetVoiceIntercom`：互斥关闭虚拟麦克风并还原系统默认麦，随后通过物理扬声器显式外放对讲语音。
pub(crate) fn spawn_voice_intercom_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        let _voice_guard = ctx.voice_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled() {
            return;
        }
        if !enabled {
            let was_intercom = ctx.voice_intercom_enabled.swap(false, Ordering::SeqCst);
            if was_intercom || !ctx.mic_passthrough_enabled.load(Ordering::SeqCst) {
                *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
            send_system_control_ack(
                &ctx.peer_ctrl,
                &ctx.webrtc_slot,
                SystemControlKind::VoiceIntercom,
                true,
                None,
            )
            .await;
            return;
        }

        let host_audio_muted = ctx.power_guard.is_host_audio_muted();
        let open_res =
            run_blocking_bounded("打开被控端扬声器语音对讲通道", move || {
                let default_virtual_output = enumerate_audio_output_devices()
                    .into_iter()
                    .find(|dev| {
                        dev.is_default
                            && (dev.is_virtual
                                || classify_virtual_audio_family(&dev.name).is_some())
                    })
                    .map(|dev| dev.name);
                let player =
                    CpalAudioPlayer::new_with_reference_tap(None, None).map_err(|err| {
                        AppError::Media(format!(
                            "被控端无可用扬声器播放端点，无法开启语音对讲：{err}"
                        ))
                    })?;
                let detail = format_voice_intercom_opened_detail(
                    host_audio_muted,
                    default_virtual_output.as_deref(),
                );
                Ok((player, detail))
            })
            .await;

        match open_res {
            Ok((player, detail)) => {
                let was_mic = {
                    let mut guard = ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if ctx.cancel_ctrl.is_cancelled() {
                        drop(guard);
                        drop(player);
                        ctx.voice_intercom_enabled.store(false, Ordering::SeqCst);
                        return;
                    }
                    // 互斥切换：仅在扬声器就绪后关闭虚拟麦克风并替换播放器，失败时不破坏既有虚拟麦克风。
                    let was_mic = ctx.mic_passthrough_enabled.swap(false, Ordering::SeqCst);
                    *guard = Some(Box::new(player));
                    was_mic
                };
                if was_mic && let Some(ref ep) = ctx.deps.audio_endpoint {
                    let _ = ep.restore_original_default_mic();
                }
                ctx.voice_intercom_enabled.store(true, Ordering::SeqCst);
                info!(session_id = %ctx.session_id, %detail, "桌面被控端扬声器语音对讲已就绪");
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::VoiceIntercom,
                    true,
                    Some(detail),
                )
                .await;
            }
            Err(reason) => {
                ctx.voice_intercom_enabled.store(false, Ordering::SeqCst);
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    &ctx.webrtc_slot,
                    SystemControlKind::VoiceIntercom,
                    false,
                    Some(reason),
                )
                .await;
            }
        }
    });
}

/// 在虚拟麦克风已激活态下响应 `SelectAudioInputDevice`：串行重新配对同家族渲染+录音端点，不影响语音对讲。
pub(crate) fn spawn_rebind_virtual_mic_op(ctx: Arc<ControlRxContext>, preferred: Option<String>) {
    tokio::spawn(async move {
        let _voice_guard = ctx.voice_op_lock.lock().await;
        if ctx.cancel_ctrl.is_cancelled()
            || !ctx.mic_passthrough_enabled.load(Ordering::SeqCst)
            || ctx.voice_intercom_enabled.load(Ordering::SeqCst)
        {
            return;
        }
        let effective_preferred = preferred
            .filter(|s| {
                let t = s.trim();
                !t.is_empty()
                    && !t.eq_ignore_ascii_case("default")
                    && !t.eq_ignore_ascii_case("auto")
            })
            .or_else(|| {
                ctx.preferred_virtual_mic
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            });
        let audio_ep = ctx.deps.audio_endpoint.clone();
        let rebind_res = run_blocking_bounded("热切换虚拟麦克风配对声卡", move || {
            open_paired_virtual_mic_with(
                effective_preferred.as_deref(),
                audio_ep.as_ref(),
                probe_paired_virtual_mic,
                CpalAudioPlayer::new_for_device_name,
            )
        })
        .await;
        match rebind_res {
            Ok(Some((player, detail))) => {
                if ctx.cancel_ctrl.is_cancelled()
                    || !ctx.mic_passthrough_enabled.load(Ordering::SeqCst)
                    || ctx.voice_intercom_enabled.load(Ordering::SeqCst)
                {
                    drop(player);
                    if let Some(ref ep) = ctx.deps.audio_endpoint {
                        let _ = ep.restore_original_default_mic();
                    }
                    return;
                }
                *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(player));
                info!(session_id = %ctx.session_id, %detail, "桌面被控端虚拟麦克风已热切换同家族端点");
            }
            Ok(None) => {
                warn!(
                    session_id = %ctx.session_id,
                    "热切换虚拟麦克风输入设备未命中成对虚拟声卡，保持既有通道不变"
                );
            }
            Err(err) => {
                warn!(session_id = %ctx.session_id, "热切换虚拟麦克风端点失败：{err}");
            }
        }
    });
}
