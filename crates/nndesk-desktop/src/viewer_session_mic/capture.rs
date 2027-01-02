//! 主控端麦克风 AEC3 采集推流启动、互斥模式切换与失败回滚子模块。
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_media::AudioCapturerFactory;
use nndesk_proto::DatagramPacket;
use nndesk_session_core::{ControlMessage, SystemControlKind};
use nndesk_ui::SystemControlAck;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::super::LiveViewerSession;
use super::runtime_mic_disconnect_actions;

impl LiveViewerSession {
    /// 在被控端确认开启虚拟麦克风或语音对讲后，确保本机带 WebRTC AEC3 参考流的真 Opus 麦克风采集与 Plane 1 推流处于运行态。
    ///
    /// 防呆取舍：若当前另一语音模式已拉起本地采集推流，互斥切模式时直接平滑复用既有采集流并原子切换模式位，
    /// 既避免重复开麦卡顿，也彻底根治互斥切换瞬间误停本地推流的缺陷。
    pub(crate) async fn confirm_and_start_voice_capture(
        self: &Arc<Self>,
        action: SystemControlKind,
        detail: Option<String>,
        session_cancel: CancellationToken,
    ) {
        if session_cancel.is_cancelled() || !self.is_voice_kind_requested(action) {
            return;
        }
        let Some(transport) = self.active_transport() else {
            self.clear_voice_kind_state(action);
            self.stop_mic_capture_if_idle();
            let mode_name = voice_mode_label(action);
            self.push_system_control_ack(SystemControlAck {
                action,
                accepted: false,
                detail: Some(format!("当前会话未连接，无法开启{mode_name}")),
            });
            return;
        };

        // 互斥切换热复用：若本机麦克风采集流已在运行，直接平滑接管模式状态并确认，不中断采集。
        if self.is_mic_capture_running() {
            if session_cancel.is_cancelled() || !self.is_voice_kind_requested(action) {
                return;
            }
            self.commit_exclusive_voice_active(action);
            self.push_system_control_ack(SystemControlAck {
                action,
                accepted: true,
                detail,
            });
            return;
        }

        self.stop_mic_capture_stream();
        let selected_dev = self.selected_local_audio_input_device();
        let aec_tap = Arc::clone(&self.aec_reference_tap);
        let open_res = tokio::task::spawn_blocking(move || {
            AudioCapturerFactory::create_microphone_input_with_aec(
                selected_dev.as_deref(),
                Some(aec_tap),
            )
        })
        .await;

        let mut capturer = match open_res {
            Ok(Ok(cap)) => cap,
            Ok(Err(err)) => {
                self.fail_voice_startup(action, &transport, format!("打开本机麦克风失败：{err}"))
                    .await;
                return;
            }
            Err(err) => {
                self.fail_voice_startup(
                    action,
                    &transport,
                    format!("初始化本机麦克风线程异常：{err}"),
                )
                .await;
                return;
            }
        };

        if session_cancel.is_cancelled()
            || !self.is_voice_kind_requested(action)
            || self.active_transport().is_none()
        {
            drop(capturer);
            self.clear_voice_kind_active(action);
            return;
        }
        // 在拉起发送任务前先原子提交目标语音模式，避免采集流瞬时断开时读不到活跃通道标记。
        self.commit_exclusive_voice_active(action);

        let cancel = session_cancel.child_token();
        let (frame_tx, mut frame_rx) = mpsc::channel(16);
        let (dev_cmd_tx, mut dev_cmd_rx) =
            tokio::sync::watch::channel::<Option<String>>(self.selected_local_audio_input_device());
        let cap_cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            while !cap_cancel.is_cancelled() {
                if dev_cmd_rx.has_changed().unwrap_or(false) {
                    let next_dev = dev_cmd_rx.borrow_and_update().clone();
                    if let Err(err) = capturer.select_device(next_dev.as_deref()) {
                        warn!("热切换本机麦克风输入设备失败：{err}");
                    }
                }
                match capturer.capture_next(20) {
                    Ok(Some(frame)) => {
                        if let Err(mpsc::error::TrySendError::Closed(_)) = frame_tx.try_send(frame)
                        {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!("本机麦克风采集循环异常终止：{err}");
                        break;
                    }
                }
            }
        });

        let send_cancel = cancel.clone();
        let session_weak = Arc::downgrade(self);
        let send_task = self.runtime.spawn(async move {
            let mut failure_detail: Option<String> = None;
            loop {
                let frame = tokio::select! {
                    _ = send_cancel.cancelled() => break,
                    maybe = frame_rx.recv() => match maybe {
                        Some(frame) => frame,
                        None => {
                            if !send_cancel.is_cancelled() {
                                failure_detail = Some("本机麦克风采集流意外中断".to_owned());
                            }
                            break;
                        }
                    }
                };
                if let Err(err) = transport
                    .send_datagram(&DatagramPacket::MicAudio {
                        seq: frame.seq,
                        timestamp_us: frame.timestamp_us,
                        channels: frame.channels,
                        frame_ms: frame.frame_ms,
                        payload: frame.payload,
                    })
                    .await
                {
                    warn!("发送语音 Datagram 失败，停止本地麦克风采集：{err}");
                    send_cancel.cancel();
                    failure_detail = Some(format!("语音音频发送中断：{err}"));
                    break;
                }
            }
            send_cancel.cancel();
            if let Some(session) = session_weak.upgrade() {
                let was_intercom = session.voice_intercom.swap(false, Ordering::SeqCst);
                let was_mic = session.mic_passthrough.swap(false, Ordering::SeqCst);
                if let Some(detail) = failure_detail {
                    warn!(reason = %detail, was_mic, was_intercom, "本地麦克风运行期中断，自动通知被控端还原并归位 UI");
                    let was_mic_req = session.mic_requested.swap(false, Ordering::SeqCst);
                    let was_intercom_req = session
                        .voice_intercom_requested
                        .swap(false, Ordering::SeqCst);
                    let cleanup_actions = runtime_mic_disconnect_actions(
                        was_mic || was_mic_req,
                        was_intercom || was_intercom_req,
                    );
                    for (close_msg, ack) in cleanup_actions {
                        session.push_system_control_ack(ack);
                        let _ = tokio::time::timeout(
                            Duration::from_secs(2),
                            transport.send_control(&close_msg),
                        )
                        .await;
                    }
                }
            }
        });

        *self
            .mic_device_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(dev_cmd_tx);
        *self.mic_cancel.lock().unwrap_or_else(|p| p.into_inner()) = Some(cancel);
        *self.mic_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(send_task);
        if session_cancel.is_cancelled() || !self.is_voice_kind_requested(action) {
            self.clear_voice_kind_active(action);
            self.stop_mic_capture_if_idle();
            return;
        }
        self.push_system_control_ack(SystemControlAck {
            action,
            accepted: true,
            detail,
        });
    }

    /// 原子提交当前激活的语音模式并互斥清除另一模式的请求与活跃标记。
    fn commit_exclusive_voice_active(&self, action: SystemControlKind) {
        match action {
            SystemControlKind::MicPassthrough => {
                self.voice_intercom.store(false, Ordering::SeqCst);
                self.voice_intercom_requested.store(false, Ordering::SeqCst);
                self.mic_passthrough.store(true, Ordering::SeqCst);
            }
            SystemControlKind::VoiceIntercom => {
                self.mic_passthrough.store(false, Ordering::SeqCst);
                self.mic_requested.store(false, Ordering::SeqCst);
                self.voice_intercom.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
    }

    /// 清除指定语音模式的请求态与活跃态。
    fn clear_voice_kind_state(&self, action: SystemControlKind) {
        match action {
            SystemControlKind::MicPassthrough => {
                self.mic_requested.store(false, Ordering::Release);
                self.mic_passthrough.store(false, Ordering::Release);
            }
            SystemControlKind::VoiceIntercom => {
                self.voice_intercom_requested
                    .store(false, Ordering::Release);
                self.voice_intercom.store(false, Ordering::Release);
            }
            _ => {}
        }
    }

    /// 仅清除指定语音模式的活跃态。
    fn clear_voice_kind_active(&self, action: SystemControlKind) {
        match action {
            SystemControlKind::MicPassthrough => {
                self.mic_passthrough.store(false, Ordering::Release);
            }
            SystemControlKind::VoiceIntercom => {
                self.voice_intercom.store(false, Ordering::Release);
            }
            _ => {}
        }
    }

    /// 本地麦克风启动失败时回滚对应语音模式、通知被控端关闭并向 UI 投递明确失败原因。
    async fn fail_voice_startup(
        &self,
        action: SystemControlKind,
        transport: &Arc<dyn nndesk_session_core::ports::transport::PeerTransport>,
        reason: String,
    ) {
        self.clear_voice_kind_state(action);
        self.stop_mic_capture_if_idle();
        self.push_system_control_ack(SystemControlAck {
            action,
            accepted: false,
            detail: Some(reason),
        });
        let close_msg = match action {
            SystemControlKind::VoiceIntercom => ControlMessage::SetVoiceIntercom { enabled: false },
            _ => ControlMessage::SetMicPassthrough { enabled: false },
        };
        let _ =
            tokio::time::timeout(Duration::from_secs(2), transport.send_control(&close_msg)).await;
    }
}

/// 返回语音模式的中文显示标签。
fn voice_mode_label(action: SystemControlKind) -> &'static str {
    match action {
        SystemControlKind::VoiceIntercom => "语音对讲",
        _ => "虚拟麦克风",
    }
}
