//! 主控端实时会话四平面后台接收泵：
//! - Plane 2 视频帧接收、单连接多屏按 `display_id` 独立解码器分流、`StreamReset` 即时 0ms IDR 恢复；
//! - `800ms` 交互无帧看门狗自动补发 `RequestIdr`；
//! - Plane 0 控制流、Plane 1 真 Opus 自适应抗抖动播放 + AEC3 参考流及 500ms 真实编解码耗时遥测。
//!
//! @author kongweiguang

#[path = "../viewer_pumps_control/mod.rs"]
mod control;
mod media_io;
#[path = "../viewer_pumps_telemetry.rs"]
mod telemetry;
#[path = "../viewer_pumps_termination.rs"]
mod termination;
mod video_loop;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use nndesk_media::ViewerMediaRunner;
use nndesk_net::VideoRecvEvent;
use nndesk_proto::AccessMode;
use nndesk_session_core::{
    AppError, IdrReason, ViewerSessionSnapshot, tools::VirtualClipboardShelf,
};
use tokio_util::sync::CancellationToken;

pub(crate) use control::{LatestClipboardWriter, barrier_clipboard_before_paste};
pub use control::{ViewerAudioCommand, should_activate_uac_warning_for_rejection};
use control::{ViewerControlRxArgs, spawn_viewer_control_rx};
use media_io::{spawn_viewer_clipboard_poll, spawn_viewer_datagram_rx};
pub use telemetry::{
    FIRST_FRAME_IDR_RETRY_CAP, FrameRecoveryDecision, H264FallbackGate, ViewerFrameRecoveryGate,
    build_h264_fallback_profile, first_frame_idr_retry_delay, resolve_measured_rtt_ms,
    update_telemetry_ewma_ms,
};
use telemetry::{
    IdrRequestDispatcher, TelemetryTaskArgs, bind_decoder_idr_callback,
    run_first_frame_idr_retry_loop, spawn_decoder_runner_blocking,
    spawn_telemetry_and_watchdog_task,
};
use termination::ViewerTerminationCoordinator;
use video_loop::{ViewerVideoRxArgs, spawn_viewer_video_rx};

use crate::{
    shared_peer::now_unix_us,
    viewer_clock_sync::{ClockSyncFilter, EncodeTimingTracker},
    viewer_session::{ActiveViewerPipelines, LiveViewerSession},
    viewer_wire_seq::DisplayWireSeqTracker,
};

/// 主控端解码输入队列深度：留足 8 帧突发吸收余量，避免高刷微抖动误丢中间 P 帧。
pub(crate) const VIEWER_DECODE_QUEUE_DEPTH: usize = 8;

/// 已归因的断链仅阻塞本屏；无法归因时才同步重置全部参考链，避免误解码。
fn recover_stream(
    display_id: Option<u16>,
    primary_id: u16,
    primary: &mut ViewerFrameRecoveryGate,
    secondary: &mut HashMap<u16, ViewerFrameRecoveryGate>,
    sequences: &mut DisplayWireSeqTracker,
    rtt_ms: u64,
    now: Instant,
) -> bool {
    if let Some(target) = display_id {
        sequences.reset_display(target);
        let gate = if target == primary_id {
            primary
        } else {
            secondary.entry(target).or_default()
        };
        gate.on_submit_dropped(rtt_ms, now)
    } else {
        sequences.clear();
        let mut request = primary.on_submit_dropped(rtt_ms, now);
        for gate in secondary.values_mut() {
            request |= gate.on_submit_dropped(rtt_ms, now);
        }
        request
    }
}

#[cfg(test)]
#[path = "../../tests/suites/viewer_recovery_teardown.rs"]
mod recovery_teardown_tests;
#[cfg(test)]
#[path = "../../tests/suites/viewer_recovery.rs"]
mod recovery_tests;

/// 将视频接收通道的终止结果分类为可读原因：正常事件返回 `None`，
/// 意外 EOF 或传输错误必须返回可上报原因，绝不能折叠为静默退出导致 UI 永久等待首帧。
pub(super) fn video_stream_termination_reason(
    result: &Result<Option<VideoRecvEvent>, AppError>,
) -> Option<String> {
    match result {
        Ok(Some(_)) => None,
        Ok(None) => Some("远端已停止发送画面，连接已中断".to_owned()),
        Err(err) => Some(format!("接收远端画面失败：{err}")),
    }
}

/// 仅消费队列中已归因的重置事件，避免无参回调在下一帧再次清空其他屏幕的参考链。
pub(crate) async fn start_viewer_pipelines(
    session: &Arc<LiveViewerSession>,
    snapshot: &ViewerSessionSnapshot,
) -> Result<ActiveViewerPipelines, AppError> {
    let transport = session
        .orchestrator
        .active_transport()
        .ok_or_else(|| AppError::InvalidState("会话建链后缺少活跃传输句柄".to_owned()))?;
    let negotiated = snapshot
        .negotiated
        .clone()
        .ok_or_else(|| AppError::InvalidState("会话建链后缺少流协商参数".to_owned()))?;

    let cancel = CancellationToken::new();
    let idr_dispatcher = IdrRequestDispatcher::new();
    let (is_hw_decoder, runner) =
        spawn_decoder_runner_blocking(negotiated.selected_codec, session.prefer_hardware_decoder())
            .await?;
    bind_decoder_idr_callback(&runner, &idr_dispatcher, None);
    let hw_decoder = Arc::new(AtomicBool::new(is_hw_decoder));
    let runner_arc = Arc::new(Mutex::new(Some(runner)));
    if LiveViewerSession::should_enable_zero_copy_surface_slot() {
        let surface_slot = runner_arc
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(ViewerMediaRunner::latest_surface_slot);
        if let Some(slot) = surface_slot {
            let weak_runner = Arc::downgrade(&runner_arc);
            let weak_session = Arc::downgrade(session);
            let disable_cb = Arc::new(move || {
                if let Some(r_arc) = weak_runner.upgrade()
                    && let Some(r) = r_arc.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
                {
                    r.disable_surface_slot();
                    if let Some(sess) = weak_session.upgrade() {
                        sess.bind_latest_slot(r.latest_frame_slot());
                    }
                }
            });
            session.bind_latest_surface_slot_with_fallback(slot, Some(disable_cb));
        }
    } else if let Some(frame_slot) = runner_arc
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(ViewerMediaRunner::latest_frame_slot)
    {
        session.bind_latest_slot(frame_slot);
    }

    session.audio_enabled.store(
        negotiated.audio_enabled && session.enable_audio_playback,
        Ordering::Relaxed,
    );
    session
        .clipboard_sync
        .store(snapshot.profile.clipboard_sync, Ordering::Relaxed);
    session
        .actual_width
        .store(negotiated.width, Ordering::Relaxed);
    session
        .actual_height
        .store(negotiated.height, Ordering::Relaxed);

    let initial_display_id = snapshot
        .active_display_id
        .or_else(|| snapshot.negotiated.as_ref().map(|neg| neg.display_id))
        .unwrap_or(0);
    let secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_negotiated = Arc::new(Mutex::new(negotiated));
    let reset_recovery_gate = Arc::new(AtomicBool::new(false));
    let generation = snapshot.generation;
    let termination = Arc::new(ViewerTerminationCoordinator::new(
        Arc::clone(session),
        generation,
        Arc::clone(&runner_arc),
        Arc::clone(&secondary_decoders),
        cancel.clone(),
    ));
    let rx_bytes_counter = Arc::new(AtomicU64::new(0));
    let clock_sync = Arc::new(ClockSyncFilter::new());
    let encode_timing = Arc::new(EncodeTimingTracker::new());
    let last_decoded_activity_us = Arc::new(AtomicU64::new(now_unix_us()));
    let mut tasks = vec![idr_dispatcher.spawn_worker(Arc::clone(session), cancel.clone())];
    // 建链后立即索要一次首帧 IDR，并在首帧真正解码落槽前按 1s→2s→…→5s 有界重试，
    // 修复初始关键帧丢失或建链竞态导致的永久「等待远端画面」；首帧到达后任务自动退出。
    idr_dispatcher.request(None, IdrReason::InitialSync);
    let first_frame_stop = CancellationToken::new();
    let retry_runner = Arc::clone(&runner_arc);
    let retry_dispatcher = idr_dispatcher.clone();
    let retry_cancel = cancel.clone();
    let retry_first_frame_stop = first_frame_stop.clone();
    tasks.push(tokio::spawn(async move {
        run_first_frame_idr_retry_loop(
            retry_runner,
            retry_cancel,
            retry_first_frame_stop,
            first_frame_idr_retry_delay,
            move || retry_dispatcher.request(None, IdrReason::InitialSync),
        )
        .await;
    }));

    let iroh_peer = session.current_iroh_transport();
    // 预注册主观察屏幕，确保建链 0~500ms 内首批流被 RESET/截断时仍能精确归因到正确 display_id。
    if let Some(peer) = iroh_peer.as_ref() {
        peer.register_expected_video_display(initial_display_id);
        for display_id in session.detached_display_ids() {
            peer.register_expected_video_display(display_id);
        }
    }

    tasks.push(spawn_viewer_video_rx(ViewerVideoRxArgs {
        transport: Arc::clone(&transport),
        iroh_peer,
        session: Arc::clone(session),
        initial_display_id,
        runner_arc: Arc::clone(&runner_arc),
        secondary_decoders: Arc::clone(&secondary_decoders),
        active_negotiated: Arc::clone(&active_negotiated),
        rx_bytes_counter: Arc::clone(&rx_bytes_counter),
        clock_sync: Arc::clone(&clock_sync),
        encode_timing: Arc::clone(&encode_timing),
        reset_recovery_gate: Arc::clone(&reset_recovery_gate),
        idr_dispatcher: idr_dispatcher.clone(),
        cancel: cancel.clone(),
        first_frame_stop: first_frame_stop.clone(),
        termination: Arc::clone(&termination),
    }));

    tasks.push(spawn_viewer_control_rx(ViewerControlRxArgs {
        session: Arc::clone(session),
        transport: Arc::clone(&transport),
        runner_arc: Arc::clone(&runner_arc),
        active_negotiated: Arc::clone(&active_negotiated),
        hw_decoder: Arc::clone(&hw_decoder),
        last_applied_prefer_hw: Arc::new(AtomicBool::new(session.prefer_hardware_decoder())),
        secondary_decoders: Arc::clone(&secondary_decoders),
        reset_recovery_gate: Arc::clone(&reset_recovery_gate),
        clock_sync: Arc::clone(&clock_sync),
        idr_dispatcher: idr_dispatcher.clone(),
        generation,
        cancel: cancel.clone(),
        termination: Arc::clone(&termination),
    }));

    tasks.push(spawn_viewer_datagram_rx(
        Arc::clone(&transport),
        Arc::clone(session),
        Arc::clone(&clock_sync),
        Arc::clone(&encode_timing),
        generation,
        cancel.clone(),
    ));

    let local_clip_shelf = Arc::new(VirtualClipboardShelf::new());
    if let Some(clipboard) = session.clipboard.clone()
        && snapshot.access_mode == AccessMode::FullControl
    {
        let local_clip_shelf = Arc::clone(&local_clip_shelf);
        tasks.push(
            crate::virtual_clip_bridge::spawn_viewer_virtual_file_bulk_rx_task(
                Arc::clone(&transport),
                Arc::clone(&session.file_transfer),
                Arc::clone(&local_clip_shelf),
                cancel.clone(),
            ),
        );
        tasks.push(spawn_viewer_clipboard_poll(
            Arc::clone(&transport),
            Arc::clone(session),
            clipboard,
            local_clip_shelf,
            cancel.clone(),
        ));
    }

    tasks.push(spawn_telemetry_and_watchdog_task(TelemetryTaskArgs {
        session: Arc::clone(session),
        transport: Arc::clone(&transport),
        runner_arc: Arc::clone(&runner_arc),
        active_negotiated: Arc::clone(&active_negotiated),
        hw_decoder: Arc::clone(&hw_decoder),
        rx_bytes_counter,
        clock_sync,
        encode_timing,
        last_decoded_activity_us,
        idr_dispatcher,
        generation,
        cancel: cancel.clone(),
        first_frame_stop: first_frame_stop.clone(),
    }));

    Ok(ActiveViewerPipelines {
        local_clip_shelf,
        cancel,
        decoder_runner: runner_arc,
        secondary_decoders,
        tasks,
    })
}
