//! 无头被控端反向麦克风透传与扬声器语音对讲外放兜底执行器（`session_media_reconfig` 子模块）：
//! 优先启用虚拟声卡并通过 `AudioEndpointPort` 自动切换默认录音端点，未装虚拟声卡时回退扬声器对讲外放。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::AppError;
use nndesk_media::{CpalAudioPlayer, probe_virtual_mic_render_device};
use nndesk_protocol::SystemControlKind;
use tracing::info;

use crate::{
    session_control::{ControlContext, send_system_control_ack},
    session_control_os::run_blocking_bounded,
};

/// 异步执行 `SetMicPassthrough`：优先虚拟麦克风自动路由，未装虚拟声卡时回退扬声器语音对讲外放。
pub(crate) fn spawn_mic_passthrough_op(ctx: Arc<ControlContext>, enabled: bool) {
    tokio::spawn(async move {
        if !enabled {
            ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
            *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            if let Some(ref ep) = ctx.deps.audio_endpoint {
                let _ = ep.restore_original_default_mic();
            }
            send_system_control_ack(&ctx.peer, SystemControlKind::MicPassthrough, true, None).await;
            return;
        }

        let preferred_input = ctx
            .selected_input_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let audio_ep = ctx.deps.audio_endpoint.clone();

        let open_res = run_blocking_bounded("打开反向语音注入通道", move || {
            if let Some(device_name) = probe_virtual_mic_render_device() {
                let player = CpalAudioPlayer::new_for_device_name(&device_name)?;
                let mut detail = format!("虚拟麦克风直通已激活：{device_name}");
                if let Some(ep) = audio_ep
                    && let Ok(Some(switched)) =
                        ep.activate_virtual_mic_as_default(preferred_input.as_deref())
                {
                    detail = format!("已自动切换默认麦克风至虚拟声卡：{}", switched.name);
                }
                return Ok((player, detail));
            }

            let fallback = CpalAudioPlayer::new_with_reference_tap(None, None).map_err(|err| {
                AppError::Media(format!(
                    "被控端未检测到虚拟声卡且无可用扬声器外放对讲端点：{err}"
                ))
            })?;
            Ok((
                fallback,
                "未检测到虚拟声卡，已启用扬声器语音对讲外放兜底".to_owned(),
            ))
        })
        .await;

        match open_res {
            Ok((player, detail)) => {
                {
                    let mut guard = ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if ctx.cancel.is_cancelled() {
                        drop(guard);
                        drop(player);
                        ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
                        if let Some(ref ep) = ctx.deps.audio_endpoint {
                            let _ = ep.restore_original_default_mic();
                        }
                        return;
                    }
                    *guard = Some(Box::new(player));
                }
                ctx.mic_passthrough_enabled.store(true, Ordering::SeqCst);
                info!(session_id = %ctx.session_id, %detail, "无头被控端反向麦克风已就绪");
                send_system_control_ack(
                    &ctx.peer,
                    SystemControlKind::MicPassthrough,
                    true,
                    Some(detail),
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
