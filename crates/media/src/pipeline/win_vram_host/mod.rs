//! Windows 纯显存（VRAM）零拷贝与跨 GPU LUID 自适应被控端媒体管线运行器：
//! 串联 `DxgiScreenCapturer::capture_gpu_frame` → GPU 色彩转换 → `MfHardwareEncoder` / `NvencNativeEncoder`，
//! 复用 `HostMediaCore` 统一帧间隔、静帧保活、IDR 武装与光标采集代次状态。
//!
//! @author kongweiguang

mod commands;
mod encode;
mod fallback;
mod handoff;
mod loop_main;
mod loop_state;
#[cfg(all(test, windows))]
mod tests;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64},
    },
    thread,
};

use crossbeam_channel::{Receiver, Sender, bounded};
use nndesk_session_core::{
    AppError,
    ports::media::{CursorInfo, EncodedFrame},
};
use tokio::sync::watch;

#[cfg(test)]
pub(crate) use self::fallback::{
    build_gdi_fallback_for_vram_error, try_degrade_vram_capture_failure,
};
pub use self::fallback::{build_vram_exact_gdi_with, resolve_vram_runtime_gdi_target};
#[cfg(test)]
pub(crate) use self::loop_state::{VramRollbackOutcome, apply_vram_rollback_outcome};
use crate::{
    capture::win_dxgi::DxgiScreenCapturer,
    codec::{
        win_mf_enc::MfHardwareEncoder, win_mf_enc_vram::VramEncoderBackend,
        win_nvenc_native::NvencNativeEncoder,
    },
    frame_pool::FrameBufferPool,
    pipeline::{
        HighResTimerGuard,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        elevate_current_thread_priority,
        host_recovery::HostEncoderFailure,
        host_runner::{HostMediaConfig, HostMediaRunner, HostPipelineCommand},
        still_keepalive::SharedHostCounters,
    },
};

/// 在 VRAM 故障降级至 CPU GDI 交接时，按「上次已发布 ID」与「GDI 实际绑定设备名」
/// 原子决定是否发布运行期重编号恢复事件（委托给跨模块共享的 `publish_gdi_recovery_handoff`）。
pub(crate) fn publish_vram_gdi_handoff_display_state(
    counters: &SharedHostCounters,
    active_display_id: &AtomicU16,
    published_display_id: u16,
    gdi_display_id: u16,
    previous_device_name: Option<&str>,
    actual_gdi_device_name: Option<&str>,
) -> Option<u64> {
    crate::pipeline::publish_gdi_recovery_handoff(
        counters,
        active_display_id,
        published_display_id,
        gdi_display_id,
        previous_device_name,
        actual_gdi_device_name,
    )
}

impl HostMediaRunner {
    /// 启动基于 Media Foundation 硬件 MFT 的 Windows 纯显存（VRAM）零拷贝采集 + 硬编管线运行器。
    pub fn spawn_vram_zero_copy(
        encoder: MfHardwareEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner(
            VramEncoderBackend::Mf(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }

    /// 启动基于原生 NVIDIA NVENC DirectX 11 的纯显存（VRAM）零拷贝采集 + 硬编管线运行器。
    pub fn spawn_native_nvenc_zero_copy(
        encoder: NvencNativeEncoder,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        spawn_vram_runner(
            VramEncoderBackend::NativeNvenc(Box::new(encoder)),
            config,
            fallback_pool,
        )
    }
}

pub(super) struct VramHostLoopContext {
    pub(super) capturer: DxgiScreenCapturer,
    pub(super) encoder: VramEncoderBackend,
    pub(super) config: HostMediaConfig,
    pub(super) cmd_rx: Receiver<HostPipelineCommand>,
    pub(super) encoded_tx: Sender<EncodedFrame>,
    pub(super) cursor_tx: Sender<CursorInfo>,
    pub(super) cursor_mailbox: Arc<CursorMailbox>,
    pub(super) cursor_mode: Arc<CursorModeControl>,
    pub(super) stop_flag: Arc<AtomicBool>,
    pub(super) pending_idr: Arc<AtomicBool>,
    pub(super) budget_paused: Arc<AtomicBool>,
    pub(super) budget_generation: Arc<AtomicU64>,
    pub(super) min_active_seq: Arc<AtomicU64>,
    pub(super) active_display_id: Arc<AtomicU16>,
    pub(super) counters: Arc<SharedHostCounters>,
    pub(super) capture_backend_label: Arc<Mutex<Option<&'static str>>>,
    pub(super) fatal_exit: watch::Sender<Option<String>>,
    pub(super) encoder_recovery: watch::Sender<Option<HostEncoderFailure>>,
}

/// 统一启动 MF 或原生 NVENC 显存零拷贝被控端采集与编码工作线程并等待 DXGI 初始化就绪。
/// 实际显示器 ID 与 runner 共享，只有真实 GPU 采集帧才能确认并发布新 ID。
fn spawn_vram_runner(
    encoder: VramEncoderBackend,
    config: HostMediaConfig,
    fallback_pool: FrameBufferPool,
) -> Result<HostMediaRunner, AppError> {
    let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
    let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
    let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
    let cursor_mailbox = Arc::new(CursorMailbox::new());
    let cursor_mailbox_for_thread = Arc::clone(&cursor_mailbox);
    let cursor_mode = Arc::new(CursorModeControl::new(config.cursor_capture_mode));
    let cursor_mode_for_thread = Arc::clone(&cursor_mode);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let pending_idr = Arc::new(AtomicBool::new(false));
    let budget_paused = Arc::new(AtomicBool::new(false));
    let budget_generation = Arc::new(AtomicU64::new(0));
    let min_active_seq = Arc::new(AtomicU64::new(0));
    let active_display_id = Arc::new(AtomicU16::new(config.initial_display_id));
    let active_display_id_for_thread = Arc::clone(&active_display_id);
    let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));
    counters.set_runner_instance_id(crate::pipeline::host_runner::allocate_host_runner_id());
    let capture_backend_label = Arc::new(Mutex::new(Some("DXGI")));
    let capture_backend_label_for_thread = Arc::clone(&capture_backend_label);
    let (fatal_exit_tx, fatal_exit_rx) = watch::channel(None::<String>);
    let (encoder_recovery_tx, encoder_recovery_rx) = watch::channel(None::<HostEncoderFailure>);
    let encoder_recovery_for_thread = encoder_recovery_tx.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), AppError>>(1);
    let stop_for_thread = Arc::clone(&stop_flag);
    let pending_idr_for_thread = Arc::clone(&pending_idr);
    let budget_paused_for_thread = Arc::clone(&budget_paused);
    let budget_generation_for_thread = Arc::clone(&budget_generation);
    let min_active_seq_for_thread = Arc::clone(&min_active_seq);
    let counters_for_thread = Arc::clone(&counters);

    let join_handle = thread::Builder::new()
        .name("nndesk-host-vram".to_owned())
        .spawn(move || {
            let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
            let encoder = encoder;
            let _timer_guard = HighResTimerGuard::acquire();
            elevate_current_thread_priority();
            let shared_dev = encoder.d3d11_device().cloned();
            let mut capturer = match DxgiScreenCapturer::new_with_device(
                Some(config.initial_display_id),
                fallback_pool,
                shared_dev,
            ) {
                Ok(cap) => cap,
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };
            match capturer.set_cursor_capture_mode(config.cursor_capture_mode) {
                Ok(actual) => {
                    cursor_mode_for_thread.initialize(actual, config.initial_frame_seq.max(1));
                    let _ = ready_tx.send(Ok(()));
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            }
            loop_main::run_vram_host_loop(VramHostLoopContext {
                capturer,
                encoder,
                config,
                cmd_rx,
                encoded_tx,
                cursor_tx,
                cursor_mailbox: cursor_mailbox_for_thread,
                cursor_mode: cursor_mode_for_thread,
                stop_flag: stop_for_thread,
                pending_idr: pending_idr_for_thread,
                budget_paused: budget_paused_for_thread,
                budget_generation: budget_generation_for_thread,
                min_active_seq: min_active_seq_for_thread,
                active_display_id: active_display_id_for_thread,
                counters: counters_for_thread,
                capture_backend_label: capture_backend_label_for_thread,
                fatal_exit: fatal_exit_tx,
                encoder_recovery: encoder_recovery_for_thread,
            });
        })
        .map_err(|err| AppError::Media(format!("启动 VRAM 零拷贝被控端线程失败：{err}")))?;

    let init = ready_rx
        .recv()
        .map_err(|_| AppError::Media("VRAM 零拷贝采集线程在初始化前意外退出".to_owned()))
        .and_then(|r| r);
    if let Err(err) = init {
        let _ = join_handle.join();
        return Err(err);
    }
    Ok(HostMediaRunner::from_parts(
        crate::pipeline::host_runner::HostRunnerParts {
            cmd_tx,
            encoded_rx,
            cursor_rx,
            cursor_mailbox,
            cursor_mode,
            stop_flag,
            pending_idr,
            budget_paused,
            budget_generation,
            min_active_seq,
            active_display_id,
            counters,
            capture_backend_label,
            fatal_exit_rx,
            encoder_recovery_rx,
            join_handle,
        },
    ))
}
