//! 单会话系统安全守卫（`HostPowerSessionGuard`）、流档位钳制与虚拟屏阻塞控制消息拦截（`host_control` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ControlMessage, StreamNegotiation, SystemControlKind,
    ports::system::HostPowerControlPort,
};
use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, PrivacyScreenMode, StreamProfile, VideoCodecKind,
};
use tracing::warn;

use super::{ControlRxContext, send_system_control_ack};
use crate::host_control_os::{
    spawn_attach_virtual_display_op, spawn_detach_virtual_display_op, spawn_restore_displays_op,
    spawn_virtual_display_op,
};

const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

/// 单会话系统安全与音频覆盖守卫：按原子脏标记追踪本会话实际改动过的状态，断开或退出时仅精准还原被本会话修改过的项目。
#[derive(Clone)]
pub struct HostPowerSessionGuard {
    power: Arc<dyn HostPowerControlPort>,
    privacy_screen_active: Arc<AtomicBool>,
    host_muted_touched: Arc<AtomicBool>,
    restore_host_audio_on_disconnect: Arc<AtomicBool>,
    display_mode_modified: Arc<AtomicBool>,
    input_locked_active: Arc<AtomicBool>,
}

impl HostPowerSessionGuard {
    /// 绑定跨平台 `HostPowerControlPort` 创建空白守卫。
    pub fn new(power: Arc<dyn HostPowerControlPort>) -> Self {
        Self {
            power,
            privacy_screen_active: Arc::new(AtomicBool::new(false)),
            host_muted_touched: Arc::new(AtomicBool::new(false)),
            restore_host_audio_on_disconnect: Arc::new(AtomicBool::new(true)),
            display_mode_modified: Arc::new(AtomicBool::new(false)),
            input_locked_active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn mark_input_locked(&self, locked: bool) {
        self.input_locked_active.store(locked, Ordering::SeqCst);
    }

    pub fn mark_privacy_screen(&self, active: bool) {
        self.privacy_screen_active.store(active, Ordering::SeqCst);
    }

    pub fn mark_host_muted(&self, touched: bool) {
        self.host_muted_touched.store(touched, Ordering::SeqCst);
    }

    pub fn set_restore_host_audio_on_disconnect(&self, restore: bool) {
        self.restore_host_audio_on_disconnect
            .store(restore, Ordering::SeqCst);
    }

    pub fn mark_display_mode_modified(&self, modified: bool) {
        self.display_mode_modified.store(modified, Ordering::SeqCst);
    }

    /// 立即恢复本会话期间修改过的物理显示器分辨率与系统 DPI 缩放。
    pub fn restore_display_settings_now(&self) -> Result<(), AppError> {
        let res = self.power.restore_display_settings();
        if res.is_ok() {
            self.display_mode_modified.store(false, Ordering::SeqCst);
        }
        res
    }

    /// 检查当前守卫是否存在需要执行 OS 清理的脏状态。
    pub fn has_pending_restore(&self) -> bool {
        self.input_locked_active.load(Ordering::SeqCst)
            || self.privacy_screen_active.load(Ordering::SeqCst)
            || (self.host_muted_touched.load(Ordering::SeqCst)
                && self.restore_host_audio_on_disconnect.load(Ordering::SeqCst))
            || self.display_mode_modified.load(Ordering::SeqCst)
    }

    /// 按原子脏标记幂等恢复由本会话修改过的系统状态。
    pub fn restore_safe_defaults(&self) {
        if self.input_locked_active.swap(false, Ordering::SeqCst) {
            let _ = self.power.set_input_locked(false);
        }
        if self.privacy_screen_active.swap(false, Ordering::SeqCst) {
            let _ = self.power.set_privacy_mode(PrivacyScreenMode::Off);
        }
        if self.host_muted_touched.swap(false, Ordering::SeqCst)
            && self.restore_host_audio_on_disconnect.load(Ordering::SeqCst)
        {
            let _ = self.power.restore_host_audio_state();
        }
        if self.display_mode_modified.swap(false, Ordering::SeqCst) {
            let _ = self.power.restore_display_settings();
        }
    }
}

/// 在阻塞线程池中有界执行 `HostPowerSessionGuard::restore_safe_defaults`。
pub(crate) async fn restore_power_guard_bounded(guard: HostPowerSessionGuard) {
    if !guard.has_pending_restore() {
        return;
    }
    let task = tokio::task::spawn_blocking(move || guard.restore_safe_defaults());
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("会话退出恢复系统安全控制任务异常：{err}"),
        Err(_) => warn!("会话退出恢复系统安全控制超时（500ms）"),
    }
}

/// 根据原始请求档位与双方能力求交后的 `StreamNegotiation` 生成钳制后的有效 `StreamProfile`。
pub(crate) fn build_clamped_stream_profile(
    requested: &StreamProfile,
    clamped: &StreamNegotiation,
) -> StreamProfile {
    let mut effective = requested.clone();
    effective.preferred_codec = clamped.selected_codec;
    effective.chroma = clamped.chroma;
    effective.color_depth = clamped.color_depth;
    effective.target_fps = clamped.target_fps.clamp(1, 240);
    effective.audio_enabled = clamped.audio_enabled;
    let init_kbps = clamped.initial_bitrate_kbps.max(256);
    effective.min_bitrate_kbps = requested.min_bitrate_kbps.min(init_kbps).max(256);
    effective.max_bitrate_kbps = requested
        .max_bitrate_kbps
        .max(init_kbps)
        .max(effective.min_bitrate_kbps);
    effective
}

/// 当用户显式关闭“使用硬件编解码”（`prefer_hw == false`）时，将流协商结果强制钳制至软件编解码器支持的 `H.264 + YUV420 + 8-bit`，并记录清晰中文原因。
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

/// 拦截会触发底层虚拟屏驱动阻塞调用的消息，直接下沉至独立后台任务以保证 Plane 0 零阻塞。
pub(super) async fn try_intercept_blocking_display_msg(
    ctx: &Arc<ControlRxContext>,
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
                    &ctx.peer_ctrl,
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
                    &ctx.peer_ctrl,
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
                    &ctx.peer_ctrl,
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
                    &ctx.peer_ctrl,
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
