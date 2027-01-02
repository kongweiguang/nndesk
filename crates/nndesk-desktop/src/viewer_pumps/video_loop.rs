//! 主控端视频接收与主/副屏解码分流循环子模块。
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use nndesk_application::{IdrReason, StreamNegotiation, ports::media::EncodedFrame};
use nndesk_media::ViewerMediaRunner;
use nndesk_protocol::FrameFlags;
use nndesk_transport::{IrohPeerTransport, VideoRecvEvent};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    recover_stream,
    telemetry::{
        IdrRequestDispatcher, SecondaryFrameDispatch, ViewerFrameRecoveryGate,
        dispatch_to_secondary_decoder, recv_next_video_event, update_frame_encode_timing,
    },
    termination::ViewerTerminationCoordinator,
};
use crate::{
    viewer_clock_sync::{ClockSyncFilter, EncodeTimingTracker},
    viewer_session::LiveViewerSession,
    viewer_wire_seq::DisplayWireSeqTracker,
};

/// 视频帧接收与多屏解码分流任务共享上下文。
pub(super) struct ViewerVideoRxArgs {
    pub(super) transport: Arc<dyn nndesk_application::ports::transport::PeerTransport>,
    pub(super) iroh_peer: Option<Arc<IrohPeerTransport>>,
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) initial_display_id: u16,
    pub(super) runner_arc: Arc<Mutex<Option<ViewerMediaRunner>>>,
    pub(super) secondary_decoders: Arc<Mutex<HashMap<u16, ViewerMediaRunner>>>,
    pub(super) active_negotiated: Arc<Mutex<StreamNegotiation>>,
    pub(super) rx_bytes_counter: Arc<AtomicU64>,
    pub(super) clock_sync: Arc<ClockSyncFilter>,
    pub(super) encode_timing: Arc<EncodeTimingTracker>,
    pub(super) reset_recovery_gate: Arc<AtomicBool>,
    pub(super) idr_dispatcher: IdrRequestDispatcher,
    pub(super) cancel: CancellationToken,
    pub(super) first_frame_stop: CancellationToken,
    pub(super) termination: Arc<ViewerTerminationCoordinator>,
}

/// 启动 Plane 2 视频帧接收泵：负责按 `display_id` 分流至主/副屏解码器、无损静帧旁路与 `StreamReset` 恢复。
pub(super) fn spawn_viewer_video_rx(args: ViewerVideoRxArgs) -> JoinHandle<()> {
    let ViewerVideoRxArgs {
        transport: t_video,
        iroh_peer,
        session: sess_video,
        initial_display_id,
        runner_arc: r_video,
        secondary_decoders: sec_video,
        active_negotiated: neg_video,
        rx_bytes_counter: bytes_video,
        clock_sync: clock_video,
        encode_timing: enc_timing_video,
        reset_recovery_gate: reset_gate_video,
        idr_dispatcher: idr_video,
        cancel: c_video,
        first_frame_stop: first_frame_stop_video,
        termination: termination_video,
    } = args;

    tokio::spawn(async move {
        let mut primary_gate = ViewerFrameRecoveryGate::new();
        let mut secondary_gates: HashMap<u16, ViewerFrameRecoveryGate> = HashMap::new();
        let mut wire_seq = DisplayWireSeqTracker::new();
        loop {
            let recv_event = tokio::select! {
                biased;
                _ = c_video.cancelled() => break,
                res = recv_next_video_event(&t_video, iroh_peer.as_ref()) => match res {
                    Ok(Some(event)) => event,
                    other => {
                        if c_video.is_cancelled()
                            || sess_video.closed_by_user.load(Ordering::Acquire)
                        {
                            break;
                        }
                        let _ = termination_video.handle_video_stream_end(other).await;
                        break;
                    }
                }
            };
            let rtt_ms = clock_video.last_rtt_us() / 1000;
            let now = Instant::now();

            let incoming = match recv_event {
                VideoRecvEvent::StreamReset { display_id } => {
                    let primary_id = sess_video
                        .orchestrator
                        .snapshot()
                        .active_display_id
                        .unwrap_or(initial_display_id);
                    if recover_stream(
                        display_id,
                        primary_id,
                        &mut primary_gate,
                        &mut secondary_gates,
                        &mut wire_seq,
                        rtt_ms,
                        now,
                    ) {
                        let target_display = display_id.or(Some(primary_id));
                        idr_video.request(target_display, IdrReason::PacketLoss);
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
                wire_seq.clear();
            }
            let pkt_display_id = incoming.header.display_id;
            let is_keyframe = (incoming.header.flags & FrameFlags::KEY_FRAME) != 0;
            let is_lossless_still = incoming
                .header
                .frame_flags()
                .is_ok_and(FrameFlags::is_lossless_still);
            let primary_id = sess_video
                .orchestrator
                .snapshot()
                .active_display_id
                .unwrap_or(initial_display_id);
            if !is_lossless_still {
                if wire_seq
                    .observe_frame(pkt_display_id, incoming.header.frame_seq, is_keyframe)
                    .is_gap()
                {
                    // 缺口只归属发生缺口的那块屏：拆出副屏只标记自己的门禁，绝不波及主屏 GoP。
                    if sess_video.is_display_detached(pkt_display_id)
                        && pkt_display_id != primary_id
                    {
                        secondary_gates
                            .entry(pkt_display_id)
                            .or_default()
                            .mark_wire_gap();
                    } else {
                        primary_gate.mark_wire_gap();
                    }
                }
                bytes_video.fetch_add(incoming.payload.len() as u64, Ordering::Relaxed);
                update_frame_encode_timing(&incoming, &enc_timing_video, &clock_video);
            }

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
                        &idr_video,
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
                        &idr_video,
                    )
                    .await;
                    continue;
                }
            }

            if is_lossless_still {
                // 非参考无损静帧直接旁路参考链门禁送入解码线程（由单调水位拦截迟到旧帧）。
                if !primary_gate.is_awaiting_idr() {
                    let _ = r_video
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(|runner| {
                            runner.try_submit_encoded(EncodedFrame {
                                header: incoming.header,
                                payload: incoming.payload,
                            })
                        });
                }
                continue;
            }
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
                if !submitted {
                    request_idr |= primary_gate.on_submit_dropped(rtt_ms, now);
                }
                let decoded_any = !first_frame_stop_video.is_cancelled()
                    && r_video
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(|runner| runner.stats().decoded_frames > 0);
                if decoded_any {
                    first_frame_stop_video.cancel();
                }
            }
            if request_idr {
                idr_video.request(None, IdrReason::PacketLoss);
            }
        }
    })
}
