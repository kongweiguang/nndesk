//! 桌面内嵌被控端反向麦克风透传与扬声器语音对讲外放兜底执行器（`host_control_media` 子模块）：
//! 优先打开虚拟声卡输出并通过 `AudioEndpointPort` 自动切换系统默认录音端点，
//! 未安装虚拟声卡时平滑回退物理扬声器语音对讲外放并回传清晰中文状态说明。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{AppError, SystemControlKind};
use nndesk_media::{CpalAudioPlayer, probe_virtual_mic_render_device};
use tracing::{info, warn};

use crate::{
    host_control::{ControlRxContext, send_system_control_ack},
    host_control_os::run_blocking_bounded,
};

/// 异步派发 `SetMicPassthrough`：连接虚拟声卡 + `AudioEndpointPort` 默认麦自动切换，无虚拟声卡时回退扬声器语音对讲。
pub(crate) fn spawn_mic_passthrough_op(ctx: Arc<ControlRxContext>, enabled: bool) {
    tokio::spawn(async move {
        if !enabled {
            ctx.mic_passthrough_enabled.store(false, Ordering::SeqCst);
            *ctx.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
            if let Some(ref ep) = ctx.deps.audio_endpoint {
                let _ = ep.restore_original_default_mic();
            }
            send_system_control_ack(
                &ctx.peer_ctrl,
                SystemControlKind::MicPassthrough,
                true,
                None,
            )
            .await;
            return;
        }

        let preferred_input = ctx
            .selected_input_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let audio_ep = ctx.deps.audio_endpoint.clone();

        let open_res = run_blocking_bounded("打开被控端反向语音注入通道", move || {
            if let Some(device_name) = probe_virtual_mic_render_device() {
                let player = CpalAudioPlayer::new_for_device_name(&device_name)?;
                let mut detail = format!("虚拟麦克风直通已激活：{device_name}");
                if let Some(ep) = audio_ep {
                    match ep.activate_virtual_mic_as_default(preferred_input.as_deref()) {
                        Ok(Some(switched)) => {
                            detail = format!(
                                "已自动切换系统默认麦克风至虚拟声卡：{}",
                                switched.name
                            );
                        }
                        Ok(None) => {}
                        Err(err) => {
                            warn!("自动切换默认录音端点至虚拟麦克风失败：{err}");
                        }
                    }
                }
                return Ok((player, detail));
            }

            // 未安装虚拟声卡时启用物理扬声器语音对讲外放兜底（不挂载参考流防本地自激）。
            let fallback_player =
                CpalAudioPlayer::new_with_reference_tap(None, None).map_err(|err| {
                    AppError::Media(format!(
                        "被控端未检测到虚拟声卡（如 VB-Cable / BlackHole），且无可用扬声器外放对讲端点：{err}"
                    ))
                })?;
            Ok((
                fallback_player,
                "未检测到虚拟声卡，已启用扬声器语音对讲外放兜底".to_owned(),
            ))
        })
        .await;

        match open_res {
            Ok((player, detail)) => {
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
                    *guard = Some(Box::new(player));
                }
                ctx.mic_passthrough_enabled.store(true, Ordering::SeqCst);
                info!(session_id = %ctx.session_id, %detail, "桌面被控端反向麦克风已就绪");
                send_system_control_ack(
                    &ctx.peer_ctrl,
                    SystemControlKind::MicPassthrough,
                    true,
                    Some(detail),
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
