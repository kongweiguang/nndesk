//! Windows VRAM 零拷贝向 CPU GDI 管线无损交接上下文与转移入口（拆离自 `loop_main.rs`）。
//!
//! @author kongweiguang

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU16, AtomicU64},
};

use crossbeam_channel::{Receiver, Sender};
use nndesk_application::ports::media::CursorInfo;
use nndesk_domain::CursorCaptureMode;
use tokio::sync::watch;

use super::loop_state::VramLoopState;
use crate::{
    frame_pool::FrameBufferPool,
    pipeline::{
        PendingDisplaySwitch,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        host_recovery::HostEncoderFailure,
        host_runner::{HostLoopContext, HostMediaConfig, HostPipelineCommand, run_host_loop},
    },
};

/// 剥离已移入 `VramLoopState` 的字段后保留的交接上下文，避免部分移动时重复克隆原子句柄。
pub(super) struct VramHandoffCtx {
    pub(super) config: HostMediaConfig,
    pub(super) cmd_rx: Receiver<HostPipelineCommand>,
    pub(super) cursor_tx: Sender<CursorInfo>,
    pub(super) cursor_mailbox: Arc<CursorMailbox>,
    pub(super) cursor_mode: Arc<CursorModeControl>,
    pub(super) stop_flag: Arc<AtomicBool>,
    pub(super) pending_idr: Arc<AtomicBool>,
    pub(super) budget_paused: Arc<AtomicBool>,
    pub(super) budget_generation: Arc<AtomicU64>,
    pub(super) min_active_seq: Arc<AtomicU64>,
    pub(super) active_display_id: Arc<AtomicU16>,
    pub(super) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(super) fatal_exit: watch::Sender<Option<String>>,
    pub(super) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
}

/// 将 VRAM 零拷贝状态无损交接至 CPU `run_host_loop`（延续编码器、帧序号、预算门控与待确认切屏）。
pub(super) fn handoff_vram_to_cpu_gdi(
    ctx: VramHandoffCtx,
    state: VramLoopState,
    gdi: crate::capture::win_gdi::WinGdiScreenCapturer,
    pool: FrameBufferPool,
    initial_display_id: u16,
    pending_display_switch: Option<PendingDisplaySwitch>,
) {
    *ctx.capture_backend_label
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
    ctx.cursor_mailbox.reset();
    ctx.cursor_mode
        .commit_forced_transition(CursorCaptureMode::Excluded, state.frame_seq.max(1));
    let mut fallback_config = ctx.config;
    fallback_config.initial_display_id = initial_display_id;
    fallback_config.initial_frame_seq = state.frame_seq.max(1);
    fallback_config.cursor_capture_mode = CursorCaptureMode::Excluded;
    let fallback_ctx = HostLoopContext {
        capturer: Box::new(gdi),
        encoder: Box::new(state.encoder),
        config: fallback_config,
        recycle_pool: Some(pool),
        cmd_rx: ctx.cmd_rx,
        encoded_tx: state.encoded_tx,
        cursor_tx: ctx.cursor_tx,
        cursor_mailbox: ctx.cursor_mailbox,
        cursor_mode: ctx.cursor_mode,
        stop_flag: ctx.stop_flag,
        pending_idr: ctx.pending_idr,
        budget_paused: ctx.budget_paused,
        budget_generation: ctx.budget_generation,
        min_active_seq: ctx.min_active_seq,
        active_display_id: ctx.active_display_id,
        counters: state.counters,
        capture_backend_label: ctx.capture_backend_label,
        fatal_exit: ctx.fatal_exit,
        encoder_recovery: ctx.encoder_recovery,
        startup_gate: None,
        require_fresh_cursor_frame: true,
        pending_display_switch,
    };
    run_host_loop(fallback_ctx);
}
