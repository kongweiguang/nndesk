//! 主控端麦克风采集、WebRTC AEC3 回声消除参考流绑定与本地音频设备热切换子模块：
//! - 将当前会话播放线程输出的 `AudioRenderReferenceTap` 精确传入 `AudioCapturerFactory::create_microphone_input_with_aec`，
//!   通过纯 Rust `sonora-aec3` 彻底滤除外放远端声音对本地麦克风的回声与啸叫；
//! - 统一托管「虚拟麦克风（`MicPassthrough`）」与「语音对讲（`VoiceIntercom`）」两条互斥语音模式的本地采集推流：
//!   任一模式开启即保持本地 Opus 采集推流，仅在两路均关闭时停止采集，杜绝“开语音对讲没声音”或互斥切换时误停流；
//! - 支持会话中免停机热切换本地播放声卡与本地麦克风输入设备。
//!
//! @author kongweiguang

mod capture;

use std::sync::atomic::Ordering;

use nndesk_media::audio::{enumerate_audio_input_devices, enumerate_audio_output_devices};
use nndesk_session_core::{ControlMessage, SystemControlKind};
use nndesk_ui::{AudioDeviceItem, SystemControlAck};

use super::LiveViewerSession;
use crate::viewer_pumps::ViewerAudioCommand;

/// 主控端本地麦克风运行期意外断开时推送给 UI 的权威说明文案。
pub const RUNTIME_MIC_DISCONNECTED_DETAIL: &str = "本地麦克风已断开，已自动关闭并通知被控端还原";

/// 纯函数：根据虚拟麦克风与语音对讲的请求/活跃状态，判断主控端是否应保持本地麦克风 Opus 采集推流。
///
/// 设计原因：两条远端播放通道复用同一条主控端本地麦克风采集推流链路；
/// 仅当两路均未请求且均未激活时才允许停止本地采集，避免互斥切换时误断流或开启语音对讲无声。
pub const fn should_keep_local_mic_capture(
    mic_requested: bool,
    mic_active: bool,
    intercom_requested: bool,
    intercom_active: bool,
) -> bool {
    mic_requested || mic_active || intercom_requested || intercom_active
}

/// 纯函数：在本地麦克风运行期异常断开时，根据此前活跃/请求通道生成需要补发给被控端的关闭指令与 UI 归位回执。
pub fn runtime_mic_disconnect_actions(
    was_mic: bool,
    was_intercom: bool,
) -> Vec<(ControlMessage, SystemControlAck)> {
    let mut actions = Vec::new();
    let close_mic = was_mic || !was_intercom;
    if close_mic {
        actions.push((
            ControlMessage::SetMicPassthrough { enabled: false },
            SystemControlAck {
                action: SystemControlKind::MicPassthrough,
                accepted: false,
                detail: Some(RUNTIME_MIC_DISCONNECTED_DETAIL.to_owned()),
            },
        ));
    }
    if was_intercom {
        actions.push((
            ControlMessage::SetVoiceIntercom { enabled: false },
            SystemControlAck {
                action: SystemControlKind::VoiceIntercom,
                accepted: false,
                detail: Some(RUNTIME_MIC_DISCONNECTED_DETAIL.to_owned()),
            },
        ));
    }
    actions
}

impl LiveViewerSession {
    /// 记录用户是否已请求开启虚拟麦克风直通。
    pub(crate) fn set_mic_requested(&self, requested: bool) {
        self.mic_requested.store(requested, Ordering::Release);
    }

    /// 查询当前是否处于期待开启虚拟麦克风直通的状态。
    pub fn is_mic_requested(&self) -> bool {
        self.mic_requested.load(Ordering::Acquire)
    }

    /// 记录用户是否已请求开启扬声器语音对讲。
    pub(crate) fn set_voice_intercom_requested(&self, requested: bool) {
        self.voice_intercom_requested
            .store(requested, Ordering::Release);
    }

    /// 查询当前是否处于期待开启扬声器语音对讲的状态。
    pub fn is_voice_intercom_requested(&self) -> bool {
        self.voice_intercom_requested.load(Ordering::Acquire)
    }

    /// 将未确认的语音通道请求位对齐至当前实际活跃态：
    /// 供 UI 8 秒 Ack 超时清理时调用，防止迟到回执意外拉起本地麦克风采集，同时绝不误伤已激活通道。
    pub fn clear_pending_voice_requests(&self) {
        self.mic_requested.store(
            self.mic_passthrough.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.voice_intercom_requested.store(
            self.voice_intercom.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.stop_mic_capture_if_idle();
    }

    /// 按动作种类查询对应语音模式当前是否仍处于期待开启态。
    pub(crate) fn is_voice_kind_requested(&self, kind: SystemControlKind) -> bool {
        match kind {
            SystemControlKind::MicPassthrough => self.is_mic_requested(),
            SystemControlKind::VoiceIntercom => self.is_voice_intercom_requested(),
            _ => false,
        }
    }

    /// 判断虚拟麦克风或语音对讲是否至少有一路处于请求或激活态。
    pub(crate) fn is_any_voice_requested_or_active(&self) -> bool {
        should_keep_local_mic_capture(
            self.mic_requested.load(Ordering::Acquire),
            self.mic_passthrough.load(Ordering::Acquire),
            self.voice_intercom_requested.load(Ordering::Acquire),
            self.voice_intercom.load(Ordering::Acquire),
        )
    }

    /// 仅当虚拟麦克风与语音对讲两路均已关闭时才停止本地麦克风 Opus 采集推流，防止互斥切模式时误关流。
    pub(crate) fn stop_mic_capture_if_idle(&self) {
        if !self.is_any_voice_requested_or_active() {
            self.stop_mic_capture_stream();
        }
    }

    /// 清空全部语音模式状态并无条件停止本地麦克风采集（供会话建链、重连与断开时调用）。
    pub(crate) fn reset_voice_state(&self) {
        self.mic_requested.store(false, Ordering::Release);
        self.voice_intercom_requested
            .store(false, Ordering::Release);
        self.stop_mic_capture_stream();
    }

    /// 检查本地麦克风 Opus 采集发送任务是否仍在活跃运行。
    pub(super) fn is_mic_capture_running(&self) -> bool {
        let cancel_alive = self
            .mic_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|c| !c.is_cancelled());
        let task_alive = self
            .mic_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|h| !h.is_finished());
        cancel_alive && task_alive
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

    /// 热切换本地麦克风透传/语音对讲使用的采集设备（保持 AEC3 滤波器与 Opus 编码器不断流）。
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

    /// 立即停止并回收本机麦克风采集与发送任务，并清空两路语音活跃标记。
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
        self.mic_passthrough.store(false, Ordering::SeqCst);
        self.voice_intercom.store(false, Ordering::SeqCst);
    }

    /// 设置控制端远端音频播放音量（夹紧至 `0.0..=1.0`）。
    pub fn set_audio_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.audio_volume
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// 读取控制端远端音频播放音量。
    pub fn audio_volume(&self) -> f32 {
        f32::from_bits(self.audio_volume.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }
}
