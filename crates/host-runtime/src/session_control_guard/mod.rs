//! 无头被控端单会话脏标记状态（`SessionControlState`）、退出精准恢复、剪贴板发送泵与阻塞显示指令拦截（`session_control` 子模块）。
//!
//! @author kongweiguang

mod clipboard_tx;
mod clipboard_writer;
mod restore;

pub(crate) use clipboard_tx::{ClipboardTxArgs, spawn_clipboard_tx_task};
#[cfg(test)]
use clipboard_writer::HostClipboardWriteOutcome;
pub(crate) use clipboard_writer::{HostLatestClipboardWriter, barrier_host_clipboard_before_paste};
pub(crate) use restore::restore_system_control_bounded;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
#[cfg(test)]
use std::time::Duration;

use nndesk_application::{
    AppError, ControlMessage, StreamNegotiation, ports::system::HostPowerControlPort,
};
use nndesk_domain::{AccessMode, ChromaSubsampling, ColorDepth, VideoCodecKind};
#[cfg(test)]
use nndesk_infrastructure::SystemClipboardPort;
#[cfg(test)]
use nndesk_protocol::ClipboardPayload;
use nndesk_protocol::SystemControlKind;
#[cfg(test)]
use tokio_util::sync::CancellationToken;

use super::{ControlContext, enqueue_system_control_ack};
use crate::session_control_os::{
    spawn_attach_virtual_display_op, spawn_detach_virtual_display_op, spawn_restore_displays_op,
    spawn_virtual_display_op,
};

#[cfg(test)]
#[path = "../../tests/units/clipboard_write_barrier.rs"]
mod barrier_tests;

/// 单会话系统控制副作用的原子脏标记与偏好状态。
pub(crate) struct SessionControlState {
    pub(crate) viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    pub(crate) privacy_screen_active: Arc<AtomicBool>,
    pub(crate) host_muted_touched: Arc<AtomicBool>,
    pub(crate) host_audio_muted: Arc<AtomicBool>,
    pub(crate) restore_host_audio_on_disconnect: Arc<AtomicBool>,
    pub(crate) display_mode_modified: Arc<AtomicBool>,
    pub(crate) input_locked_active: Arc<AtomicBool>,
    pub(crate) viewport_fit_touched: Arc<AtomicBool>,
    pub(crate) prefer_hardware_codec: Arc<AtomicBool>,
    pub(crate) saved_hw_format: Mutex<Option<(VideoCodecKind, ChromaSubsampling, ColorDepth)>>,
    /// 本会话在物理输入锁账本中的唯一持有者标识。
    pub(crate) input_lock_owner: String,
}

impl SessionControlState {
    pub(crate) fn new(prefer_hardware_encoder: bool) -> Self {
        Self {
            viewport_fit: None,
            privacy_screen_active: Arc::new(AtomicBool::new(false)),
            host_muted_touched: Arc::new(AtomicBool::new(false)),
            host_audio_muted: Arc::new(AtomicBool::new(false)),
            restore_host_audio_on_disconnect: Arc::new(AtomicBool::new(true)),
            display_mode_modified: Arc::new(AtomicBool::new(false)),
            input_locked_active: Arc::new(AtomicBool::new(false)),
            viewport_fit_touched: Arc::new(AtomicBool::new(false)),
            prefer_hardware_codec: Arc::new(AtomicBool::new(prefer_hardware_encoder)),
            saved_hw_format: Mutex::new(None),
            input_lock_owner: "host-session".to_owned(),
        }
    }

    /// 在适配器调用前登记恢复责任，失败时也保留断连恢复或显式丢弃义务。
    pub(crate) fn run_host_mute_operation(
        &self,
        control: &dyn HostPowerControlPort,
        muted: bool,
    ) -> Result<(), AppError> {
        self.host_muted_touched.store(true, Ordering::SeqCst);
        control.set_host_audio_muted(muted)
    }

    /// 绑定会话唯一标识，使退出时只释放本会话持有的物理输入锁引用。
    pub(crate) fn with_input_lock_owner(mut self, owner: impl Into<String>) -> Self {
        self.input_lock_owner = owner.into();
        self
    }

    pub(crate) fn with_viewport_fit(
        mut self,
        ctrl: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    ) -> Self {
        self.viewport_fit = ctrl;
        self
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
pub(super) fn try_intercept_blocking_display_msg(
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
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::VirtualDisplay,
                    false,
                    Some("观看模式会话禁止变更远端显示器拓扑".to_owned()),
                );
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
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::VirtualDisplay,
                    false,
                    Some("观看模式会话禁止挂载远端虚拟显示器".to_owned()),
                );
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
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::DetachVirtualDisplay,
                    false,
                    Some("观看模式会话禁止卸载远端虚拟显示器".to_owned()),
                );
            } else {
                spawn_detach_virtual_display_op(Arc::clone(ctx), *display_id);
            }
            true
        }
        ControlMessage::RestoreDisplays => {
            if ctx.granted_mode == AccessMode::ViewOnly {
                enqueue_system_control_ack(
                    &ctx.peer,
                    &ctx.webrtc_slot,
                    SystemControlKind::RestoreDisplays,
                    false,
                    Some("观看模式会话禁止还原远端显示器拓扑".to_owned()),
                );
            } else {
                spawn_restore_displays_op(Arc::clone(ctx));
            }
            true
        }
        _ => false,
    }
}
