//! 主控端麦克风采集、WebRTC AEC3 回声消除参考流绑定与本地音频设备热切换子模块：
//! - 将当前会话播放线程输出的 `AudioRenderReferenceTap` 精确传入 `AudioCapturerFactory::create_microphone_input_with_aec`，
//!   通过纯 Rust `sonora-aec3` 彻底滤除外放远端声音对本地麦克风的回声与啸叫；
//! - 支持会话中免停机热切换本地播放声卡与本地麦克风输入设备。
//!
//! @author kongweiguang

use std::sync::{Arc, atomic::Ordering};

use nndesk_application::{ControlMessage, SystemControlKind};
use nndesk_media::{
    AudioCapturerFactory,
    audio::{enumerate_audio_input_devices, enumerate_audio_output_devices},
};
use nndesk_protocol::DatagramPacket;
use nndesk_ui::{AudioDeviceItem, SystemControlAck};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::LiveViewerSession;
use crate::viewer_pumps::ViewerAudioCommand;

impl LiveViewerSession {
    /// 记录用户是否已请求开启本地麦克风透传。
    pub(crate) fn set_mic_requested(&self, requested: bool) {
        self.mic_requested.store(requested, Ordering::Release);
    }

    /// 查询当前是否处于期待开启本地麦克风透传的状态。
    pub(crate) fn is_mic_requested(&self) -> bool {
        self.mic_requested.load(Ordering::Acquire)
    }

    /// 列出本机所有可用播放输出设备（首项固定为「跟随系统默认扬声器」）。
    pub fn local_audio_output_devices(&self) -> Vec<AudioDeviceItem> {
        let mut items = vec![AudioDeviceItem::system_default("系统默认输出设备")];
        for dev in enumerate_audio_output_devices() {
            items.push(AudioDeviceItem {
                id: dev.id,
                name: dev.name,
                is_default: dev.is_default,
            });
        }
        items
    }

    /// 读取当前会话选中的本机播放输出设备 ID。
    pub fn selected_local_audio_output_device(&self) -> Option<String> {
        self.selected_local_output_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 热切换当前会话播放远端音频使用的本地声卡输出设备（`None` 或空串恢复跟随系统默认）。
    pub fn select_local_audio_output_device(
        &self,
        device_id: Option<String>,
    ) -> Result<(), String> {
        let normalized = device_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s != "default");
        *self
            .selected_local_output_device
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = normalized.clone();
        if let Some(tx) = self
            .audio_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = tx.try_send(ViewerAudioCommand::SelectOutputDevice(normalized));
        }
        Ok(())
    }

    /// 列出本机所有可用麦克风输入设备（首项固定为「系统默认麦克风」）。
    pub fn local_audio_input_devices(&self) -> Vec<AudioDeviceItem> {
        let mut items = vec![AudioDeviceItem::system_default("系统默认麦克风")];
        for dev in enumerate_audio_input_devices() {
            items.push(AudioDeviceItem {
                id: dev.id,
                name: dev.name,
                is_default: dev.is_default,
            });
        }
        items
    }

    /// 读取当前会话选中的本机麦克风输入设备 ID。
    pub fn selected_local_audio_input_device(&self) -> Option<String> {
        self.selected_local_input_device
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 热切换本地麦克风透传使用的采集设备（保持 AEC3 滤波器与 Opus 编码器不断流）。
    pub fn select_local_audio_input_device(&self, device_id: Option<String>) -> Result<(), String> {
        let normalized = device_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s != "default");
        *self
            .selected_local_input_device
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = normalized.clone();
        if let Some(tx) = self
            .mic_device_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let _ = tx.try_send(normalized);
        }
        Ok(())
    }

    /// 在被控端确认开启麦克风透传后启动本机带 WebRTC AEC3 参考流的真 Opus 麦克风采集与 Plane 1 推送任务。
    pub(crate) async fn confirm_and_start_mic_capture(self: &Arc<Self>, detail: Option<String>) {
        self.stop_mic_capture_stream();
        let Some(transport) = self.active_transport() else {
            self.mic_requested.store(false, Ordering::Release);
            self.push_system_control_ack(SystemControlAck {
                action: SystemControlKind::MicPassthrough,
                accepted: false,
                detail: Some("当前会话未连接，无法开启麦克风透传".to_owned()),
            });
            return;
        };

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
                self.fail_mic_startup(&transport, format!("打开本机麦克风失败：{err}"))
                    .await;
                return;
            }
            Err(err) => {
                self.fail_mic_startup(&transport, format!("初始化本机麦克风线程异常：{err}"))
                    .await;
                return;
            }
        };

        if !self.is_mic_requested() || self.active_transport().is_none() {
            drop(capturer);
            self.mic_passthrough.store(false, Ordering::Relaxed);
            return;
        }

        let cancel = CancellationToken::new();
        let (frame_tx, mut frame_rx) = mpsc::channel(16);
        let (dev_cmd_tx, dev_cmd_rx) = crossbeam_channel::bounded::<Option<String>>(4);
        let cap_cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            while !cap_cancel.is_cancelled() {
                while let Ok(next_dev) = dev_cmd_rx.try_recv() {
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
                    warn!("发送麦克风 Datagram 失败，停止麦克风透传：{err}");
                    send_cancel.cancel();
                    failure_detail = Some(format!("麦克风音频发送中断：{err}"));
                    break;
                }
            }
            send_cancel.cancel();
            if let Some(session) = session_weak.upgrade() {
                session.mic_passthrough.store(false, Ordering::Relaxed);
                if let Some(detail) = failure_detail {
                    session.mic_requested.store(false, Ordering::Release);
                    session.push_system_control_ack(SystemControlAck {
                        action: SystemControlKind::MicPassthrough,
                        accepted: false,
                        detail: Some(detail),
                    });
                }
            }
        });

        *self
            .mic_device_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(dev_cmd_tx);
        *self.mic_cancel.lock().unwrap_or_else(|p| p.into_inner()) = Some(cancel);
        *self.mic_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(send_task);
        self.mic_passthrough.store(true, Ordering::Relaxed);
        self.push_system_control_ack(SystemControlAck {
            action: SystemControlKind::MicPassthrough,
            accepted: true,
            detail,
        });
    }

    /// 麦克风启动失败时回滚状态、通知被控端关闭透传并向 UI 投递明确失败原因。
    async fn fail_mic_startup(
        &self,
        transport: &Arc<dyn nndesk_application::ports::transport::PeerTransport>,
        reason: String,
    ) {
        self.mic_requested.store(false, Ordering::Release);
        self.mic_passthrough.store(false, Ordering::Relaxed);
        self.push_system_control_ack(SystemControlAck {
            action: SystemControlKind::MicPassthrough,
            accepted: false,
            detail: Some(reason),
        });
        let _ = transport
            .send_control(&ControlMessage::SetMicPassthrough { enabled: false })
            .await;
    }

    /// 立即停止并回收本机麦克风采集与发送任务。
    pub fn stop_mic_capture_stream(&self) {
        *self
            .mic_device_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(cancel) = self
            .mic_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            cancel.cancel();
        }
        if let Some(handle) = self
            .mic_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            handle.abort();
        }
        self.mic_passthrough.store(false, Ordering::Relaxed);
    }
}
