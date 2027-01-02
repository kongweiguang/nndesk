//! `HostMediaRunner` 工作线程启动装配与 `from_parts`（拆离自 `runner.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::bounded;
use nndesk_session_core::{
    AppError,
    ports::media::{CursorInfo, EncodedFrame, ScreenCapturer, VideoEncoder},
};
use tokio::sync::watch;

use super::{
    HostLoopContext, HostMediaConfig, HostMediaRunner, HostPipelineCommand, HostRunnerParts,
    StartupValidationGate, allocate_host_runner_id, run_host_loop,
};
use crate::{
    frame_pool::FrameBufferPool,
    pipeline::{
        HighResTimerGuard,
        cursor_mailbox::{CursorMailbox, CursorModeControl},
        elevate_current_thread_priority,
        host_recovery::HostEncoderFailure,
        still_keepalive::SharedHostCounters,
    },
};

impl HostMediaRunner {
    /// 启动专用高优先级采集+编码 OS 线程，可选传入共享 `FrameBufferPool` 回收采集帧缓冲。
    pub fn spawn(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_capturer_builder(move || Ok(capturer), encoder, config, recycle_pool)
    }

    /// 启动并等待首个可独立解码随机访问 AU 后才返回，供热替换/恢复提交使用。
    pub fn spawn_validated(
        capturer: Box<dyn ScreenCapturer>,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_internal(move || Ok(capturer), encoder, config, recycle_pool, true)
    }

    /// 启动并等待首个可独立解码随机访问 AU 后才返回，供组合根发布新编码器世代。
    pub fn spawn_validated_with_capturer_builder<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        Self::spawn_internal(capturer_builder, encoder, config, recycle_pool, true)
    }

    /// 启动专用高优先级采集+编码 OS 线程，并在该专用线程内亲自执行 `capturer_builder` 创建采集器。
    pub fn spawn_with_capturer_builder<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        Self::spawn_internal(capturer_builder, encoder, config, recycle_pool, false)
    }

    /// 在专用 OS 线程内隔离采集、编码及 Windows 桌面状态，避免阻塞 UI 或异步运行时线程。
    fn spawn_internal<F>(
        capturer_builder: F,
        encoder: Box<dyn VideoEncoder>,
        config: HostMediaConfig,
        recycle_pool: Option<FrameBufferPool>,
        wait_validated_output: bool,
    ) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<Box<dyn ScreenCapturer>, AppError> + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = bounded::<HostPipelineCommand>(32);
        let (encoded_tx, encoded_rx) = bounded::<EncodedFrame>(config.encoded_queue_depth.max(1));
        let (cursor_tx, cursor_rx) = bounded::<CursorInfo>(config.cursor_queue_depth.max(1));
        let cursor_mailbox = Arc::new(CursorMailbox::new());
        let cursor_mailbox_for_thread = Arc::clone(&cursor_mailbox);
        let mut initial_cursor = CursorModeControl::new(config.cursor_capture_mode);
        initial_cursor.validated_startup_request =
            wait_validated_output.then_some(config.cursor_capture_mode);
        let cursor_mode = Arc::new(initial_cursor);
        let cursor_mode_for_thread = Arc::clone(&cursor_mode);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let pending_idr = Arc::new(AtomicBool::new(false));
        let budget_paused = Arc::new(AtomicBool::new(false));
        let budget_generation = Arc::new(AtomicU64::new(0));
        let min_active_seq = Arc::new(AtomicU64::new(0));
        let active_display_id = Arc::new(AtomicU16::new(config.initial_display_id));
        let active_display_id_for_thread = Arc::clone(&active_display_id);
        let counters = Arc::new(SharedHostCounters::new(config.initial_frame_seq));
        counters.set_runner_instance_id(allocate_host_runner_id());
        let capture_backend_label = Arc::new(Mutex::new(None));
        let capture_backend_label_for_thread = Arc::clone(&capture_backend_label);
        let (fatal_exit_tx, fatal_exit_rx) = watch::channel(None::<String>);
        let fatal_exit_for_thread = fatal_exit_tx.clone();
        let (encoder_recovery_tx, encoder_recovery_rx) = watch::channel(None::<HostEncoderFailure>);
        let encoder_recovery_for_thread = encoder_recovery_tx.clone();
        let (ready_tx, ready_rx) =
            std::sync::mpsc::sync_channel::<Result<Option<&'static str>, AppError>>(1);
        let stop_for_thread = Arc::clone(&stop_flag);
        let pending_idr_for_thread = Arc::clone(&pending_idr);
        let budget_paused_for_thread = Arc::clone(&budget_paused);
        let budget_generation_for_thread = Arc::clone(&budget_generation);
        let min_active_seq_for_thread = Arc::clone(&min_active_seq);
        let counters_for_thread = Arc::clone(&counters);

        let join_handle = thread::Builder::new()
            .name("nndesk-host-media".to_owned())
            .spawn(move || {
                #[cfg(windows)]
                let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let encoder = encoder;
                let _timer_guard = HighResTimerGuard::acquire();
                elevate_current_thread_priority();
                let capturer = match capturer_builder() {
                    Ok(cap) => {
                        let backend_label = cap.backend_label();
                        *capture_backend_label_for_thread
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = backend_label;
                        cap
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let mut capturer = capturer;
                match capturer.set_cursor_capture_mode(config.cursor_capture_mode) {
                    Ok(actual) => {
                        cursor_mode_for_thread.initialize(actual, config.initial_frame_seq.max(1))
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                }
                let startup_gate = if wait_validated_output {
                    Some(StartupValidationGate {
                        ready_tx,
                        deadline: Instant::now() + Duration::from_millis(1500),
                        backend_label: capturer.backend_label(),
                    })
                } else {
                    let _ = ready_tx.send(Ok(capturer.backend_label()));
                    None
                };
                let ctx = HostLoopContext {
                    startup_gate,
                    capturer,
                    encoder,
                    config,
                    recycle_pool,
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
                    #[cfg(windows)]
                    capture_backend_label: capture_backend_label_for_thread,
                    fatal_exit: fatal_exit_for_thread,
                    encoder_recovery: encoder_recovery_for_thread,
                    require_fresh_cursor_frame: false,
                    pending_display_switch: None,
                };
                run_host_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动被控端媒体线程失败：{err}")))?;

        match ready_rx.recv() {
            Ok(Ok(_)) => Ok(Self::from_parts(HostRunnerParts {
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
            })),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                Err(AppError::Media(
                    "被控端媒体采集线程在初始化完成前意外退出".to_owned(),
                ))
            }
        }
    }
}
