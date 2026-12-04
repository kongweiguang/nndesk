//! 主控端实时会话四平面后台接收泵：
//! - Plane 2 视频帧接收、单连接多屏按 `display_id` 独立解码器分流、`StreamReset` 即时 0ms IDR 恢复；
//! - `800ms` 交互无帧看门狗自动补发 `RequestIdr`；
//! - Plane 0 控制流、Plane 1 真 Opus 自适应抗抖动播放 + AEC3 参考流及 500ms 真实编解码耗时遥测。
//!
//! @author kongweiguang

#[path = "viewer_pumps_control.rs"]
mod control;
#[path = "viewer_pumps_telemetry.rs"]
mod telemetry;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ControlMessage, IdrReason, ViewerSessionSnapshot,
    ports::media::{AudioFrame, EncodedFrame},
};
use nndesk_domain::AccessMode;
use nndesk_media::ViewerMediaRunner;
use nndesk_protocol::{DatagramPacket, FrameFlags};
use nndesk_transport::VideoRecvEvent;
use tokio_util::sync::CancellationToken;

pub use control::ViewerAudioCommand;
use control::{ViewerControlRxArgs, spawn_viewer_audio_worker, spawn_viewer_control_rx};
pub use telemetry::{FrameRecoveryDecision, ViewerFrameRecoveryGate};
use telemetry::{
    SecondaryFrameDispatch, TelemetryTaskArgs, bind_decoder_idr_callback,
    dispatch_to_secondary_decoder, recv_next_video_event, spawn_decoder_runner_blocking,
    spawn_telemetry_and_watchdog_task, update_frame_encode_timing,
};

use crate::{
    shared_peer::now_unix_us,
    viewer_session::{ActiveViewerPipelines, LiveViewerSession},
};

/// 主控端解码输入队列深度：留足 8 帧突发吸收余量，避免高刷微抖动误丢中间 P 帧。
pub(crate) const VIEWER_DECODE_QUEUE_DEPTH: usize = 8;

/// 启动单条主控端会话的主/副屏解码线程、四平面接收泵与 `800ms` 交互无帧看门狗。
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

    let (is_hw_decoder, runner) =
        spawn_decoder_runner_blocking(negotiated.selected_codec, session.prefer_hardware_decoder())
            .await?;
    bind_decoder_idr_callback(&runner, session, None);
    let hw_decoder = Arc::new(AtomicBool::new(is_hw_decoder));
    session.bind_latest_slot(runner.latest_frame_slot());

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

    let runner_arc = Arc::new(Mutex::new(Some(runner)));
    let secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let active_negotiated = Arc::new(Mutex::new(negotiated));
    let reset_recovery_gate = Arc::new(AtomicBool::new(false));
    let cancel = CancellationToken::new();
    let generation = snapshot.generation;
    let rx_bytes_counter = Arc::new(AtomicU64::new(0));
    let last_rtt_us = Arc::new(AtomicU64::new(0));
    let clock_offset_us = Arc::new(AtomicI64::new(0));
    let clock_synced = Arc::new(AtomicBool::new(false));
    let last_encode_us = Arc::new(AtomicU32::new(0));
    let last_decoded_activity_us = Arc::new(AtomicU64::new(now_unix_us()));
    let mut tasks = Vec::new();

    let iroh_peer = session.current_iroh_transport();
    if let Some(ref peer) = iroh_peer {
        let reset_flag = Arc::clone(&reset_recovery_gate);
        peer.set_on_recv_stream_reset(Arc::new(move || {
            reset_flag.store(true, Ordering::Release);
        }));
    }

    let t_video = Arc::clone(&transport);
    let sess_video = Arc::clone(session);
    let r_video = Arc::clone(&runner_arc);
    let sec_video = Arc::clone(&secondary_decoders);
    let neg_video = Arc::clone(&active_negotiated);
    let bytes_video = Arc::clone(&rx_bytes_counter);
    let rtt_video = Arc::clone(&last_rtt_us);
    let offset_video = Arc::clone(&clock_offset_us);
    let synced_video = Arc::clone(&clock_synced);
    let enc_us_video = Arc::clone(&last_encode_us);
    let decoded_ts_video = Arc::clone(&last_decoded_activity_us);
    let reset_gate_video = Arc::clone(&reset_recovery_gate);
    let c_video = cancel.clone();
    tasks.push(tokio::spawn(async move {
        let mut primary_gate = ViewerFrameRecoveryGate::new();
        let mut secondary_gates: HashMap<u16, ViewerFrameRecoveryGate> = HashMap::new();
        let mut last_wire_seq: Option<u64> = None;
        loop {
            let recv_event = tokio::select! {
                _ = c_video.cancelled() => break,
                ev = recv_next_video_event(&t_video, iroh_peer.as_ref()) => match ev {
                    Some(ev) => ev,
                    None => break,
                }
            };
            let rtt_ms = rtt_video.load(Ordering::Relaxed) / 1000;
            let now = Instant::now();

            let incoming = match recv_event {
                VideoRecvEvent::StreamReset { display_id } => {
                    let primary_id = sess_video
                        .orchestrator
                        .snapshot()
                        .active_display_id
                        .unwrap_or(0);
                    let target_id = display_id.unwrap_or(primary_id);
                    let should_req =
                        if sess_video.is_display_detached(target_id) && target_id != primary_id {
                            secondary_gates
                                .entry(target_id)
                                .or_default()
                                .on_submit_dropped(rtt_ms, now)
                        } else {
                            primary_gate.on_submit_dropped(rtt_ms, now)
                        };
                    if should_req {
                        let _ = sess_video
                            .orchestrator
                            .request_idr_for_display(target_id, IdrReason::PacketLoss)
                            .await;
                    }
                    continue;
                }
                VideoRecvEvent::Frame(frame) => frame,
            };

            if reset_gate_video.swap(false, Ordering::AcqRel) {
                primary_gate.reset_awaiting_idr();
                for gate in secondary_gates.values_mut() {
                    gate.reset_awaiting_idr();
                }
            }
            if last_wire_seq.is_some_and(|prev| incoming.header.frame_seq > prev.saturating_add(1))
            {
                primary_gate.mark_wire_gap();
                for gate in secondary_gates.values_mut() {
                    gate.mark_wire_gap();
                }
            }
            last_wire_seq = Some(incoming.header.frame_seq);
            bytes_video.fetch_add(incoming.payload.len() as u64, Ordering::Relaxed);
            update_frame_encode_timing(
                &incoming,
                &enc_us_video,
                &rtt_video,
                &offset_video,
                &synced_video,
            );

            let pkt_display_id = incoming.header.display_id;
            let primary_id = sess_video
                .orchestrator
                .snapshot()
                .active_display_id
                .unwrap_or(pkt_display_id);
            if sess_video.is_display_detached(pkt_display_id) {
                if pkt_display_id == primary_id {
                    let disp = SecondaryFrameDispatch {
                        display_id: pkt_display_id,
                        incoming: incoming.clone(),
                        rtt_ms,
                        now,
                    };
                    dispatch_to_secondary_decoder(
                        &sess_video,
                        &sec_video,
                        &mut secondary_gates,
                        &neg_video,
                        disp,
                    )
                    .await;
                } else {
                    let disp = SecondaryFrameDispatch {
                        display_id: pkt_display_id,
                        incoming,
                        rtt_ms,
                        now,
                    };
                    dispatch_to_secondary_decoder(
                        &sess_video,
                        &sec_video,
                        &mut secondary_gates,
                        &neg_video,
                        disp,
                    )
                    .await;
                    continue;
                }
            }

            let is_keyframe = (incoming.header.flags & FrameFlags::KEY_FRAME) != 0;
            let decoder_errored = r_video
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_some_and(ViewerMediaRunner::take_decoder_idr_request);
            let mut request_idr = if decoder_errored && !is_keyframe {
                primary_gate.on_submit_dropped(rtt_ms, now)
            } else {
                false
            };
            let decision = primary_gate.on_multiplexed_frame(is_keyframe, rtt_ms, now);
            request_idr |= decision.request_idr;
            if decision.submit_to_decoder {
                let submitted = r_video
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .is_some_and(|runner| {
                        runner.try_submit_encoded(EncodedFrame {
                            header: incoming.header,
                            payload: incoming.payload,
                        })
                    });
                if submitted {
                    decoded_ts_video.store(now_unix_us(), Ordering::Release);
                } else {
                    request_idr |= primary_gate.on_submit_dropped(rtt_ms, now);
                }
            }
            if request_idr {
                let _ = sess_video
                    .orchestrator
                    .request_idr(IdrReason::PacketLoss)
                    .await;
            }
        }
    }));

    tasks.push(spawn_viewer_control_rx(ViewerControlRxArgs {
        session: Arc::clone(session),
        transport: Arc::clone(&transport),
        runner_arc: Arc::clone(&runner_arc),
        secondary_decoders: Arc::clone(&secondary_decoders),
        active_negotiated: Arc::clone(&active_negotiated),
        hw_decoder: Arc::clone(&hw_decoder),
        reset_recovery_gate: Arc::clone(&reset_recovery_gate),
        last_rtt_us: Arc::clone(&last_rtt_us),
        clock_offset_us: Arc::clone(&clock_offset_us),
        clock_synced: Arc::clone(&clock_synced),
        generation,
        cancel: cancel.clone(),
    }));

    let audio_tx = if session.enable_audio_playback {
        let tx = spawn_viewer_audio_worker(
            session.selected_local_audio_output_device(),
            Arc::clone(&session.aec_reference_tap),
        );
        *session
            .audio_cmd_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(tx.clone());
        Some(tx)
    } else {
        None
    };
    let t_dgram = Arc::clone(&transport);
    let rtt_dgram = Arc::clone(&last_rtt_us);
    let offset_dgram = Arc::clone(&clock_offset_us);
    let synced_dgram = Arc::clone(&clock_synced);
    let enc_dgram = Arc::clone(&last_encode_us);
    let c_dgram = cancel.clone();
    let session_dgram = Arc::clone(session);
    tasks.push(tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = c_dgram.cancelled() => break,
                res = t_dgram.recv_datagram() => match res {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) | Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::OpusAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } => {
                    if !session_dgram.audio_enabled.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Some(tx) = &audio_tx {
                        let _ = tx.try_send(ViewerAudioCommand::Frame(
                            AudioFrame {
                                seq,
                                timestamp_us,
                                sample_rate: nndesk_media::STREAM_AUDIO_SAMPLE_RATE,
                                channels,
                                frame_ms,
                                payload,
                            },
                            session_dgram.audio_volume(),
                        ));
                    }
                }
                DatagramPacket::TelemetryPong {
                    client_ts_us,
                    host_rx_us,
                    host_encode_us,
                    ..
                } => {
                    let now_us = now_unix_us();
                    let rtt_us = now_us.saturating_sub(client_ts_us);
                    rtt_dgram.store(rtt_us, Ordering::Relaxed);
                    if host_encode_us > 0 {
                        enc_dgram.store(host_encode_us, Ordering::Relaxed);
                    }
                    if host_rx_us > 0 {
                        let midpoint = client_ts_us.saturating_add(rtt_us / 2) as i64;
                        offset_dgram.store(host_rx_us as i64 - midpoint, Ordering::Relaxed);
                        synced_dgram.store(true, Ordering::Relaxed);
                    }
                }
                _ => {}
            }
        }
    }));

    if let Some(clipboard) = session.clipboard.clone()
        && snapshot.access_mode == AccessMode::FullControl
    {
        let t_clip = Arc::clone(&transport);
        let c_clip = cancel.clone();
        let sess_clip = Arc::clone(session);
        tasks.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            let mut last_sent_digest: Option<blake3::Hash> = None;
            loop {
                tokio::select! {
                    _ = c_clip.cancelled() => break,
                    _ = interval.tick() => {
                        if !sess_clip.clipboard_sync.load(Ordering::Relaxed) {
                            continue;
                        }
                        match clipboard.read().await {
                            Ok(Some(payload)) => {
                                let digest = nndesk_infrastructure::canonical_clipboard_digest(&payload).ok();
                                if digest.is_some() && digest == last_sent_digest {
                                    continue;
                                }
                                if t_clip.send_control(&ControlMessage::ClipboardUpdate(payload)).await.is_err() {
                                    break;
                                }
                                last_sent_digest = digest;
                            }
                            Ok(None) => last_sent_digest = None,
                            Err(_) => {}
                        }
                    }
                }
            }
        }));
    }

    tasks.push(spawn_telemetry_and_watchdog_task(TelemetryTaskArgs {
        session: Arc::clone(session),
        transport: Arc::clone(&transport),
        runner_arc: Arc::clone(&runner_arc),
        active_negotiated: Arc::clone(&active_negotiated),
        hw_decoder: Arc::clone(&hw_decoder),
        rx_bytes_counter,
        last_rtt_us,
        last_encode_us,
        last_decoded_activity_us,
        generation,
        cancel: cancel.clone(),
    }));

    Ok(ActiveViewerPipelines {
        cancel,
        decoder_runner: runner_arc,
        secondary_decoders,
        tasks,
    })
}
