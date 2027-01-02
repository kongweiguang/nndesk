//! 无头被控端 WebRTC P2P 数据面升级桥与 `nndesk-bulk` 异步背压子流分发器。
//!
//! 根因设计约束（#86 P0-3 / P0-4 / P1-1 / P0-6）：
//! - **`nndesk-bulk` 端到端异步背压**：`WebRtcSubstreamBulkAdapter::send_frame` 直接 `.await`
//!   `bridge.send_bulk_frame(...)`（`ChannelBufferedAmountLow` 水位挂起唤醒），严禁 `try_send` 丢块断流；
//! - **有界子流与防 OOM 限流（B02）**：见子模块 `substreams`；
//! - **控制面与 ABR P2P 优先**：`send_control_prefer_p2p`、`try_enqueue_or_p2p` 与 `sample_abr_inputs` 全量优先走活跃 WebRTC P2P。
//!
//! @author kongweiguang

#[path = "../host_ext_ops.rs"]
mod ext_ops;
mod substreams;

/// 供上层薄门面复用的 WebRTC `nndesk-bulk` 子流开流首帧校验。
pub use ext_ops::is_valid_bulk_opening_frame;
pub(crate) use ext_ops::{
    spawn_list_apps_catalog_v2_op, spawn_list_standalone_apps_op, spawn_mobile_viewport_fit_op,
};
pub use substreams::{
    BULK_SUBSTREAM_CHANNEL_CAPACITY, BoundedBulkSubstreams, BulkDispatchOutcome,
    MAX_ACTIVE_BULK_SUBSTREAMS,
};
use substreams::{SubstreamCloseHook, WebRtcSubstreamBulkAdapter};

use std::sync::{Arc, Mutex};

use nndesk_media::HostMediaRunner;
use nndesk_net::{
    AbrLinkActivity, AbrSample, DisplayIdrNeededCallback, IrohPeerTransport, WebRtcHostBridge,
    WebRtcHostBridgeConfig, WebRtcInboundEvent,
};
use nndesk_platform::HostFileAccessGuard;
use nndesk_proto::{DatagramPacket, WebRtcSignalKind};
use nndesk_session_core::{
    AppError, BulkChannelKind, ControlMessage, ports::transport::PeerTransport,
    tools::VirtualClipboardShelf,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{
    bulk_handler::{BulkRxDeps, handle_bulk_stream},
    session_pumps::{SessionPumpDeps, subordinate::SubordinateDisplayMap},
};

/// 供桌面端与无头端复用的 WebRTC `nndesk-bulk` 新子流异步派发回调。
pub type WebRtcBulkSpawner = Arc<
    dyn Fn(
            BulkChannelKind,
            Box<dyn nndesk_session_core::ports::transport::BulkStream>,
            CancellationToken,
        ) + Send
        + Sync,
>;

/// 跨宿主的 WebRTC `Offer` 接入参数包（解除桌面端与无头端的重复 `WebRtcSessionSlot` 定义）。
pub struct GenericWebRtcOfferDeps {
    pub peer: Arc<IrohPeerTransport>,
    pub session_id: nndesk_proto::SessionId,
    pub on_idr: DisplayIdrNeededCallback,
    pub on_fallback_to_relay: Arc<dyn Fn() + Send + Sync>,
    pub spawn_bulk: WebRtcBulkSpawner,
    pub cancel: CancellationToken,
}

/// 单会话持有的可选 WebRTC P2P 数据面升级槽（由无头服务与桌面内嵌被控端 100% 共享）。
#[derive(Clone)]
pub struct WebRtcSessionSlot {
    bridge: Arc<Mutex<Option<WebRtcHostBridge>>>,
    pending_signals: Arc<Mutex<Vec<(WebRtcSignalKind, String)>>>,
    ctrl_inject_tx: mpsc::Sender<ControlMessage>,
    dgram_inject_tx: mpsc::Sender<DatagramPacket>,
}

impl WebRtcSessionSlot {
    pub fn new() -> (
        Self,
        mpsc::Receiver<ControlMessage>,
        mpsc::Receiver<DatagramPacket>,
    ) {
        let (ctrl_tx, ctrl_rx) = mpsc::channel(128);
        let (dgram_tx, dgram_rx) = mpsc::channel(256);
        (
            Self {
                bridge: Arc::new(Mutex::new(None)),
                pending_signals: Arc::new(Mutex::new(Vec::new())),
                ctrl_inject_tx: ctrl_tx,
                dgram_inject_tx: dgram_tx,
            },
            ctrl_rx,
            dgram_rx,
        )
    }

    pub fn bridge_arc(&self) -> Arc<Mutex<Option<WebRtcHostBridge>>> {
        Arc::clone(&self.bridge)
    }

    pub fn current_bridge(&self) -> Option<WebRtcHostBridge> {
        self.bridge
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 非阻塞尝试经已升级的 WebRTC `nndesk-ctrl` 无损发送队列投递控制帧（`WebRtcSignal` 除外）。
    pub fn try_send_control_p2p(&self, msg: &ControlMessage) -> bool {
        if matches!(msg, ControlMessage::WebRtcSignal { .. }) {
            return false;
        }
        self.current_bridge()
            .is_some_and(|bridge| bridge.try_send_control(msg).unwrap_or(false))
    }

    /// 非阻塞入队控制帧：WebRTC P2P 就绪时优先入队 `nndesk-ctrl`，否则入队 QUIC Plane 0 FIFO 写队列。
    pub fn try_enqueue_or_p2p(&self, peer: &IrohPeerTransport, msg: ControlMessage) -> bool {
        if self.try_send_control_p2p(&msg) {
            return true;
        }
        peer.try_enqueue_control(msg)
    }

    /// 异步背压发送控制帧：优先经已升级的 WebRTC `nndesk-ctrl` 发送，未升级或已回退时走 QUIC Plane 0。
    pub async fn send_control_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        msg: &ControlMessage,
    ) -> Result<(), AppError> {
        if !matches!(msg, ControlMessage::WebRtcSignal { .. })
            && let Some(bridge) = self.current_bridge()
            && bridge.send_control(msg).await.unwrap_or(false)
        {
            return Ok(());
        }
        peer.send_control(msg).await
    }

    /// 优先经已升级的 WebRTC `nndesk-media` 发送音频或 `TelemetryPong` Datagram，否则走 QUIC Plane 1。
    pub async fn send_datagram_prefer_p2p(
        &self,
        peer: &IrohPeerTransport,
        pkt: &DatagramPacket,
    ) -> Result<(), AppError> {
        if let Some(bridge) = self.current_bridge()
            && bridge.try_send_datagram(pkt).await.unwrap_or(false)
        {
            return Ok(());
        }
        peer.send_datagram(pkt).await
    }

    /// 采样 ABR 实时输入：当 WebRTC P2P 处于活跃态时采用 `bridge.stats_with_jitter()` 的真实 P2P RTT 与吞吐。
    pub fn sample_abr_inputs(
        &self,
        peer: &IrohPeerTransport,
        is_keepalive: bool,
    ) -> (AbrSample, AbrLinkActivity) {
        let (mut sample, mut activity) = peer.sample_abr_inputs(is_keepalive);
        if let Some(bridge) = self.current_bridge()
            && let Some((p2p_stats, _jitter_ms)) = bridge.stats_with_jitter()
        {
            activity.rtt_ms_f32 = (p2p_stats.rtt_ms > 0).then_some(p2p_stats.rtt_ms as f32);
            sample.stats = p2p_stats;
        }
        (sample, activity)
    }

    pub fn shutdown(&self) {
        self.pending_signals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        if let Some(bridge) = self.bridge.lock().unwrap_or_else(|p| p.into_inner()).take() {
            bridge.shutdown();
        }
    }

    /// 跨宿主统一信令入口：处理 `Offer` / `IceCandidate` / `FallbackRelay` 并按 B02 有界子流策略派发。
    pub fn handle_signal_generic(
        &self,
        kind: WebRtcSignalKind,
        payload: String,
        deps: GenericWebRtcOfferDeps,
    ) {
        match kind {
            WebRtcSignalKind::Offer => {
                let slot = self.clone();
                tokio::spawn(async move {
                    slot.accept_browser_offer_generic(payload, deps).await;
                });
            }
            WebRtcSignalKind::IceCandidate | WebRtcSignalKind::FallbackRelay => {
                if let Some(bridge) = self.current_bridge() {
                    bridge.handle_signal(kind, &payload);
                } else {
                    let mut pending = self
                        .pending_signals
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if pending.len() < 64 {
                        pending.push((kind, payload));
                    }
                }
            }
            _ => {}
        }
    }

    async fn accept_browser_offer_generic(&self, offer_sdp: String, deps: GenericWebRtcOfferDeps) {
        self.shutdown();
        let (sig_tx, mut sig_rx) = mpsc::channel::<ControlMessage>(64);
        let (in_tx, mut in_rx) = mpsc::channel::<WebRtcInboundEvent>(256);

        let peer_sig = Arc::clone(&deps.peer);
        let cancel_sig = deps.cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_sig.cancelled() => break,
                    maybe = sig_rx.recv() => match maybe {
                        Some(sig) => {
                            if peer_sig.send_control(&sig).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        });

        let (bridge, _) = match WebRtcHostBridge::accept_offer(
            &offer_sdp,
            sig_tx,
            in_tx,
            deps.on_idr,
            WebRtcHostBridgeConfig::default(),
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                warn!("被控端接受 WebRTC SDP Offer 失败，自动回退 iroh-relay：{err}");
                let _ = deps
                    .peer
                    .send_control(&ControlMessage::WebRtcSignal {
                        kind: WebRtcSignalKind::FallbackRelay,
                        payload: err.to_string(),
                        mid: None,
                        mline_index: None,
                    })
                    .await;
                return;
            }
        };

        if deps.cancel.is_cancelled() {
            bridge.shutdown();
            return;
        }
        let queued: Vec<(WebRtcSignalKind, String)> = {
            let mut bridge_guard = self.bridge.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = bridge_guard.replace(bridge.clone()) {
                prev.shutdown();
            }
            std::mem::take(
                &mut *self
                    .pending_signals
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            )
        };
        for (sig_kind, sig_payload) in queued {
            bridge.handle_signal(sig_kind, &sig_payload);
        }
        let ctrl_tx = self.ctrl_inject_tx.clone();
        let dgram_tx = self.dgram_inject_tx.clone();
        let substreams = Arc::new(Mutex::new(BoundedBulkSubstreams::new()));
        let cancel_in = deps.cancel;
        let on_fallback = deps.on_fallback_to_relay;
        let spawn_bulk = deps.spawn_bulk;
        let session_id = deps.session_id;

        tokio::spawn(async move {
            loop {
                let ev = tokio::select! {
                    _ = cancel_in.cancelled() => break,
                    maybe = in_rx.recv() => match maybe {
                        Some(ev) => ev,
                        None => break,
                    }
                };
                match ev {
                    WebRtcInboundEvent::Control(msg) => {
                        let _ = ctrl_tx.send(msg).await;
                    }
                    WebRtcInboundEvent::Datagram(pkt) => {
                        let _ = dgram_tx.try_send(pkt);
                    }
                    WebRtcInboundEvent::Bulk {
                        kind,
                        stream_id,
                        frame,
                    } => {
                        let valid_opening = is_valid_bulk_opening_frame(kind, &frame);
                        let (outcome, maybe_rx) = substreams
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .dispatch_with_overflow(stream_id, frame, valid_opening);
                        let (rx, overflowed) = match (outcome, maybe_rx) {
                            (BulkDispatchOutcome::Opened, Some(pair)) => pair,
                            (BulkDispatchOutcome::ResetAndTombstoned(reason), _) => {
                                warn!(
                                    session_id = %session_id,
                                    stream_id,
                                    reason,
                                    "WebRTC nndesk-bulk 子流触发有界限流/复位保护"
                                );
                                continue;
                            }
                            _ => continue,
                        };
                        let subs_for_close = Arc::clone(&substreams);
                        let close_hook: SubstreamCloseHook = Arc::new(move |sid| {
                            subs_for_close
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .close_and_tombstone(sid);
                        });
                        let cleanup_hook = Arc::clone(&close_hook);
                        let adapter = Box::new(WebRtcSubstreamBulkAdapter {
                            bridge: bridge.clone(),
                            kind,
                            stream_id,
                            rx: AsyncMutex::new(rx),
                            overflowed,
                            on_close: close_hook,
                        });
                        let child_cancel = cancel_in.child_token();
                        let spawner = Arc::clone(&spawn_bulk);
                        tokio::spawn(async move {
                            (spawner)(kind, adapter, child_cancel);
                            (cleanup_hook)(stream_id);
                        });
                    }
                    WebRtcInboundEvent::FallbackToRelay { reason } => {
                        debug!("WebRTC P2P 热回退至 iroh-relay QUIC 四平面：{reason}");
                        (on_fallback)();
                    }
                    WebRtcInboundEvent::Video(_) => {}
                }
            }
            substreams.lock().unwrap_or_else(|p| p.into_inner()).clear();
        });
    }

    pub(crate) fn handle_signal(
        &self,
        kind: WebRtcSignalKind,
        payload: String,
        deps: WebRtcOfferDeps,
    ) {
        let primary_idr = Arc::clone(&deps.primary_runner);
        let sub_idr = deps.subordinate_runners.clone();
        let on_idr: DisplayIdrNeededCallback = Arc::new(move |display_id| {
            let hit_sub = sub_idr.request_idr_for(display_id);
            if !hit_sub
                && let Some(runner) = primary_idr
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
            {
                runner.request_idr();
            }
        });
        let primary_fallback = Arc::clone(&deps.primary_runner);
        let sub_fallback = deps.subordinate_runners.clone();
        let on_fallback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(runner) = primary_fallback
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                runner.request_idr();
            }
            sub_fallback.request_idr_all();
        });
        let host_deps = deps.host_deps;
        let peer_bulk = Arc::clone(&deps.peer);
        let file_guard = deps.file_guard;
        let virtual_clip_shelf = deps.virtual_clip_shelf;
        let granted_mode = deps.granted_mode;
        let session_id = deps.session_id;
        let spawn_bulk: WebRtcBulkSpawner = Arc::new(move |kind, adapter, cancel| {
            let orch_webrtc = Arc::clone(&host_deps.orchestrator);
            let bulk_deps = BulkRxDeps {
                peer: Arc::clone(&peer_bulk),
                file_transfer: Arc::clone(&host_deps.file_transfer),
                download_dir: host_deps.download_dir.clone(),
                file_guard: Some(Arc::clone(&file_guard)),
                virtual_clip_shelf: Some(Arc::clone(&virtual_clip_shelf)),
                terminal_backend: host_deps.terminal_backend.clone(),
                granted_mode,
                allow_file_transfer: host_deps.allow_file_transfer,
                peer_supports_resolved_path: Some(Arc::new(move || {
                    orch_webrtc
                        .peer_capabilities_ext(session_id)
                        .is_some_and(|c| c.supports(nndesk_proto::FEAT_TRANSFER_RESOLVED_PATH))
                })),
                cancel,
            };
            tokio::spawn(async move {
                handle_bulk_stream(kind, adapter, bulk_deps).await;
            });
        });
        self.handle_signal_generic(
            kind,
            payload,
            GenericWebRtcOfferDeps {
                peer: deps.peer,
                session_id,
                on_idr,
                on_fallback_to_relay: on_fallback,
                spawn_bulk,
                cancel: deps.cancel,
            },
        );
    }
}

pub(crate) struct WebRtcOfferDeps {
    pub peer: Arc<IrohPeerTransport>,
    pub session_id: nndesk_proto::SessionId,
    pub host_deps: SessionPumpDeps,
    pub file_guard: Arc<HostFileAccessGuard>,
    pub virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub primary_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub granted_mode: nndesk_proto::AccessMode,
    pub cancel: CancellationToken,
}
