//! macOS `IOSurface` 零拷贝被控端媒体管线运行器（与 `win_vram_host` 对称）：
//! 串联 `MacSckScreenCapturer::capture_zero_copy` → 单槽最新帧投递邮箱 → 独立硬件编码线程
//! `MacVtZeroCopyEncoder`（可取消 JIT 2ms 第二帧延迟投递），并复用 `HostMediaCore` 统一节奏与代次状态。
//!
//! @author kongweiguang

#![cfg(target_os = "macos")]

mod commands;
mod encode_worker;
mod loop_main;
mod loop_state;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64},
    },
    thread,
};

use crossbeam_channel::bounded;
use nndesk_proto::{ChromaSubsampling, VideoCodecKind};
use nndesk_session_core::{
    AppError,
    ports::media::{CursorInfo, EncodedFrame, EncoderConfig, H264ProfileHint, ScreenCapturer},
};
use tokio::sync::watch;
use tracing::info;

pub use self::encode_worker::MacEncodeBackpressureProbe;
use self::{
    encode_worker::{MacJitEncodeThreadCtx, ZeroCopyEncodeMailbox, run_mac_jit_encode_thread},
    loop_main::{MacCaptureLoopCtx, run_mac_capture_loop},
};
use crate::{
    capture::mac_sck::MacSckScreenCapturer,
    codec::mac_vt_enc::{MacVtZeroCopyEncoder, ZeroCopyEncoderWakeFn},
    frame_pool::FrameBufferPool,
    pipeline::{
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        elevate_current_thread_priority,
        host_runner::{HostBudgetGate, HostMediaConfig, HostMediaRunner, HostPipelineCommand},
        still_keepalive::SharedHostCounters,
    },
};

impl HostMediaRunner {
    /// 启动 macOS ScreenCaptureKit `IOSurface` → VideoToolbox 零拷贝采集与 JIT 2ms 异步硬编管线运行器。
    pub fn spawn_mac_zero_copy(
        codec: VideoCodecKind,
        encoder_config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
    ) -> Result<Self, AppError> {
        Self::spawn_mac_zero_copy_with_backpressure(
            codec,
            encoder_config,
            h264_profile_hint,
            config,
            fallback_pool,
            None,
        )
    }

    /// 启动带可选跨层发送背压探针的 macOS `IOSurface` 零拷贝采集与 JIT 2ms 异步硬编管线运行器。
    /// 实际采集显示器 ID 与 runner 共享，只有 SCK 切屏成功才发布新 ID，失败时保留原屏。
    pub fn spawn_mac_zero_copy_with_backpressure(
        codec: VideoCodecKind,
        mut encoder_config: EncoderConfig,
        h264_profile_hint: H264ProfileHint,
        config: HostMediaConfig,
        fallback_pool: FrameBufferPool,
        backpressure: Option<MacEncodeBackpressureProbe>,
    ) -> Result<Self, AppError> {
        let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
        let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
        let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
        let cursor_mailbox = Arc::new(CursorMailbox::new());
        let cursor_mailbox_for_cap = Arc::clone(&cursor_mailbox);
        let cursor_mode = Arc::new(CursorModeControl::new(config.cursor_capture_mode));
        let cursor_mode_for_cap = Arc::clone(&cursor_mode);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let pending_idr = Arc::new(AtomicBool::new(false));
        let budget_paused = Arc::new(AtomicBool::new(false));
        let budget_generation = Arc::new(AtomicU64::new(0));
        let min_active_seq = Arc::new(AtomicU64::new(0));
        let active_display_id = Arc::new(AtomicU16::new(config.initial_display_id));
        let active_display_id_for_cap = Arc::clone(&active_display_id);
        let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));
        counters.set_runner_instance_id(crate::pipeline::host_runner::allocate_host_runner_id());
        let (fatal_exit_tx, fatal_exit_rx) = watch::channel(None::<String>);
        let (encoder_recovery_tx, encoder_recovery_rx) =
            watch::channel(None::<crate::pipeline::host_recovery::HostEncoderFailure>);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), AppError>>(1);
        let stop_for_cap = Arc::clone(&stop_flag);
        let pending_idr_for_cap = Arc::clone(&pending_idr);
        let budget_paused_for_cap = Arc::clone(&budget_paused);
        let budget_gate_for_cap = HostBudgetGate {
            paused: Arc::clone(&budget_paused),
            generation: Arc::clone(&budget_generation),
            min_active_seq: Arc::clone(&min_active_seq),
        };
        let budget_gate_for_enc = HostBudgetGate {
            paused: Arc::clone(&budget_paused),
            generation: Arc::clone(&budget_generation),
            min_active_seq: Arc::clone(&min_active_seq),
        };
        let counters_for_cap = Arc::clone(&counters);

        let join_handle = thread::Builder::new()
            .name("nndesk-mac-sck-cap".to_owned())
            .spawn(move || {
                elevate_current_thread_priority();
                let mailbox = Arc::new(ZeroCopyEncodeMailbox::new());
                let mailbox_for_waker = Arc::clone(&mailbox);
                let waker: ZeroCopyEncoderWakeFn =
                    Arc::new(move || mailbox_for_waker.cv.notify_one());

                let encoder = match MacVtZeroCopyEncoder::new(
                    codec,
                    encoder_config.clone(),
                    h264_profile_hint,
                    Some(waker),
                ) {
                    Ok(enc) => enc,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if encoder_config.chroma == ChromaSubsampling::Yuv444
                    && !encoder.is_chroma_444_active()
                {
                    encoder_config.chroma = ChromaSubsampling::Yuv420;
                }
                let raw_requested_dims = (encoder_config.width, encoder_config.height);
                let desired_size = (encoder_config.width >= 2 && encoder_config.height >= 2)
                    .then_some((encoder_config.width, encoder_config.height));
                let mut capturer = match MacSckScreenCapturer::new_zero_copy_with_limit(
                    Some(config.initial_display_id),
                    config.target_fps,
                    encoder_config.chroma,
                    encoder_config.color_depth,
                    desired_size,
                    config.mac_capture_limit,
                    fallback_pool.clone(),
                ) {
                    Ok(cap) => cap,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if let Err(err) = capturer.set_cursor_capture_mode(config.cursor_capture_mode) {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
                cursor_mode_for_cap.initialize(
                    capturer.cursor_capture_mode(),
                    config.initial_frame_seq.max(1),
                );
                let mut encoder = encoder;
                if let Some((eff_w, eff_h)) = capturer.desired_output_size()
                    && (eff_w, eff_h) != (encoder_config.width, encoder_config.height)
                {
                    encoder_config.width = eff_w;
                    encoder_config.height = eff_h;
                    if let Err(err) = encoder.reconfigure(&encoder_config) {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                }

                let effective_backpressure = backpressure.or_else(|| {
                    config.backpressure_hook.clone().map(|hook| {
                        Arc::new(move || hook.is_backpressured()) as MacEncodeBackpressureProbe
                    })
                });
                let downstream_needs_idr = Arc::new(AtomicBool::new(false));
                let encode_disconnected = Arc::new(AtomicBool::new(false));
                let encoded_tx_for_still = encoded_tx.clone();
                let enc_ctx = MacJitEncodeThreadCtx {
                    encoder_recovery: encoder_recovery_tx,
                    encoder,
                    mailbox: Arc::clone(&mailbox),
                    encoded_tx,
                    stop_flag: Arc::clone(&stop_for_cap),
                    counters: Arc::clone(&counters_for_cap),
                    downstream_needs_idr: Arc::clone(&downstream_needs_idr),
                    encode_disconnected: Arc::clone(&encode_disconnected),
                    backpressure: effective_backpressure,
                    initial_frame_seq: config.initial_frame_seq.max(1),
                    budget_gate: budget_gate_for_enc,
                    cursor_mode: Arc::clone(&cursor_mode_for_cap),
                };

                let enc_thread = match thread::Builder::new()
                    .name("nndesk-mac-vt-enc".to_owned())
                    .spawn(move || {
                        elevate_current_thread_priority();
                        run_mac_jit_encode_thread(enc_ctx);
                    }) {
                    Ok(handle) => {
                        let _ = ready_tx.send(Ok(()));
                        handle
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(AppError::Media(format!(
                            "启动 macOS JIT 硬件编码线程失败：{err}"
                        ))));
                        return;
                    }
                };

                info!(
                    ?codec,
                    display_id = config.initial_display_id,
                    fps = config.target_fps,
                    chroma = ?encoder_config.chroma,
                    "macOS ScreenCaptureKit IOSurface -> VideoToolbox 零拷贝管线已启动"
                );
                run_mac_capture_loop(MacCaptureLoopCtx {
                    codec,
                    capturer,
                    initial_encoder_cfg: encoder_config,
                    raw_requested_dims,
                    config,
                    fallback_pool,
                    mailbox: Arc::clone(&mailbox),
                    cmd_rx,
                    encoded_tx: encoded_tx_for_still,
                    cursor_tx,
                    cursor_mailbox: cursor_mailbox_for_cap,
                    cursor_mode: cursor_mode_for_cap,
                    stop_flag: stop_for_cap,
                    pending_idr: pending_idr_for_cap,
                    budget_paused: budget_paused_for_cap,
                    budget_gate: budget_gate_for_cap,
                    active_display_id: active_display_id_for_cap,
                    counters: counters_for_cap,
                    downstream_needs_idr,
                    encode_disconnected,
                    fatal_exit: fatal_exit_tx,
                });
                mailbox.close_and_drain();
                let _ = enc_thread.join();
            })
            .map_err(|err| AppError::Media(format!("启动 macOS 零拷贝采集线程失败：{err}")))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(HostMediaRunner::from_parts(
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
                    capture_backend_label: Arc::new(Mutex::new(Some("SCK"))),
                    fatal_exit_rx,
                    encoder_recovery_rx,
                    join_handle,
                },
            )),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(AppError::Media(
                    "macOS 零拷贝采集线程在初始化完成前意外退出".to_owned(),
                ))
            }
        }
    }
}
