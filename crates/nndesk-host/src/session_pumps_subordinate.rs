//! 无头被控端单连接多屏从属编码器注册表（`SubordinateDisplayMap`）、免视频轻量会话空注入器与 Plane 1 Datagram 泵。
//!
//! @author kongweiguang

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, CodecCapabilities, ReliableInputEvent, ShutdownDeadline,
    ports::{
        media::{AudioFrame, AudioPlayer, DisplayInfo, EncoderConfig, InputInjector},
        transport::PeerTransport,
    },
};
use nndesk_domain::{AccessMode, StreamProfile, VideoCodecKind};
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig, HostMediaRunner,
    STREAM_AUDIO_SAMPLE_RATE,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{SessionPumpDeps, start_host_media_runner};
use crate::shared_peer::now_unix_us;

/// 免视频流轻量 Plane 0+3 会话专用零副作用输入注入器。
pub(crate) struct NoopInputInjector;

impl InputInjector for NoopInputInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}

struct SubordinateEntry {
    runner: HostMediaRunner,
    codec: VideoCodecKind,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

/// 单会话内按 `display_id` 去重托管的从属副屏 `HostMediaRunner` 映射表与单调连接级视频序号分配器。
#[derive(Clone)]
pub(crate) struct SubordinateDisplayMap {
    inner: Arc<Mutex<HashMap<u16, SubordinateEntry>>>,
    wire_seq: Arc<tokio::sync::Mutex<u64>>,
}

impl Default for SubordinateDisplayMap {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            wire_seq: Arc::new(tokio::sync::Mutex::new(1)),
        }
    }
}

/// 单连接从属副屏订阅请求参数包。
pub(crate) struct SubscribeDisplayRequest<'a> {
    pub display_id: u16,
    pub codec: VideoCodecKind,
    pub profile: Option<&'a StreamProfile>,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

/// 主会话画质或软硬编解码偏好变更时同步全量从属副屏运行器的参数包。
pub(crate) struct SyncSubordinatesRequest<'a> {
    pub codec: VideoCodecKind,
    pub base_cfg: &'a EncoderConfig,
    pub peer_caps: &'a CodecCapabilities,
    pub displays: &'a [nndesk_application::DisplayDescriptor],
    pub prefer_hw: bool,
}

impl SubordinateDisplayMap {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) async fn send_sequenced_video_frame(
        &self,
        peer: &IrohPeerTransport,
        mut header: nndesk_protocol::VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        let mut next_seq = self.wire_seq.lock().await;
        header.frame_seq = *next_seq;
        *next_seq = next_seq.saturating_add(1);
        peer.send_video_frame(&header, payload).await
    }

    pub(crate) fn request_idr_for(&self, display_id: u16) -> bool {
        if let Some(entry) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
        {
            entry.runner.request_idr();
            true
        } else {
            false
        }
    }

    pub(crate) fn request_idr_all(&self) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in guard.values() {
            entry.runner.request_idr();
        }
    }

    pub(crate) async fn subscribe_display(
        &self,
        deps: &SessionPumpDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SubscribeDisplayRequest<'_>,
    ) -> Result<(), AppError> {
        let SubscribeDisplayRequest {
            display_id,
            codec,
            profile,
            base_cfg,
            peer_caps,
            displays,
            prefer_hw,
        } = req;
        if self.request_idr_for(display_id) {
            return Ok(());
        }

        let (disp_w, disp_h) = displays
            .iter()
            .find(|d| d.id == display_id)
            .map_or((base_cfg.width, base_cfg.height), |d| (d.width, d.height));
        let mut enc_cfg = base_cfg.clone();
        enc_cfg.width = disp_w.min(peer_caps.max_width).max(64);
        enc_cfg.height = disp_h.min(peer_caps.max_height).max(64);
        if let Some(p) = profile {
            enc_cfg.target_fps = p.target_fps.clamp(1, peer_caps.max_fps.max(1));
            enc_cfg.bitrate_kbps = ((p.min_bitrate_kbps + p.max_bitrate_kbps) / 2).max(500);
        }

        let mut effective_deps = deps.clone();
        effective_deps.prefer_hardware_encoder = prefer_hw;
        effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && prefer_hw;

        let media_config = HostMediaConfig {
            initial_display_id: display_id,
            target_fps: enc_cfg.target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 4,
            ..HostMediaConfig::default()
        };
        let pool = FrameBufferPool::new(4, DEFAULT_FRAME_POOL_MAX_BYTES);
        let runner = start_host_media_runner(
            &effective_deps,
            codec,
            enc_cfg.clone(),
            media_config,
            pool,
            peer_caps,
        )
        .await?;
        runner.request_idr();

        let sub_cancel = session_cancel.child_token();
        let rx = runner.encoded_receiver().clone();
        let (video_tx, mut video_rx) = tokio::sync::mpsc::channel(4);
        let c_bridge = sub_cancel.clone();
        let bridge_task = tokio::task::spawn_blocking(move || {
            while !c_bridge.is_cancelled() {
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(frame) => {
                        if video_tx.blocking_send(frame).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.is_timeout() => {}
                    Err(_) => break,
                }
            }
        });
        let peer_video = Arc::clone(peer);
        let seq_sender = self.clone();
        let c_send = sub_cancel.clone();
        let send_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = c_send.cancelled() => break,
                    maybe_frame = video_rx.recv() => match maybe_frame {
                        Some(mut frame) => {
                            frame.header.display_id = display_id;
                            if seq_sender
                                .send_sequenced_video_frame(&peer_video, frame.header, &frame.payload)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
        });

        let duplicate = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(existing) = guard.get(&display_id) {
                existing.runner.request_idr();
                Some(SubordinateEntry {
                    runner,
                    codec,
                    prefer_hw,
                    enc_cfg,
                    cancel: sub_cancel,
                    tasks: vec![bridge_task, send_task],
                })
            } else {
                guard.insert(
                    display_id,
                    SubordinateEntry {
                        runner,
                        codec,
                        prefer_hw,
                        enc_cfg,
                        cancel: sub_cancel,
                        tasks: vec![bridge_task, send_task],
                    },
                );
                None
            }
        };
        if let Some(dup) = duplicate {
            stop_entry(dup, ShutdownDeadline::from_timeout(Duration::from_secs(2))).await;
        }
        Ok(())
    }

    /// 主会话执行 `UpdateProfile` 或 `SetHardwareCodec` 时同步热更新或重建全部活跃从属副屏运行器。
    pub(crate) async fn sync_all_runners(
        &self,
        deps: &SessionPumpDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SyncSubordinatesRequest<'_>,
    ) {
        let display_ids: Vec<u16> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        for display_id in display_ids {
            let (disp_w, disp_h) = req
                .displays
                .iter()
                .find(|d| d.id == display_id)
                .map_or((req.base_cfg.width, req.base_cfg.height), |d| {
                    (d.width, d.height)
                });
            let mut next_cfg = req.base_cfg.clone();
            next_cfg.width = disp_w.min(req.peer_caps.max_width).max(64);
            next_cfg.height = disp_h.min(req.peer_caps.max_height).max(64);

            let reconfigured = {
                let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = guard.get_mut(&display_id) {
                    if entry.codec == req.codec && entry.prefer_hw == req.prefer_hw {
                        let fmt_changed = entry.enc_cfg.chroma != next_cfg.chroma
                            || entry.enc_cfg.color_depth != next_cfg.color_depth;
                        let _ = entry.runner.reconfigure(next_cfg.clone());
                        if fmt_changed {
                            entry.runner.request_idr();
                        }
                        entry.enc_cfg = next_cfg.clone();
                        true
                    } else {
                        false
                    }
                } else {
                    true
                }
            };
            if reconfigured {
                continue;
            }
            self.unsubscribe_display(display_id).await;
            let _ = self
                .subscribe_display(
                    deps,
                    peer,
                    session_cancel,
                    SubscribeDisplayRequest {
                        display_id,
                        codec: req.codec,
                        profile: None,
                        base_cfg: &next_cfg,
                        peer_caps: req.peer_caps,
                        displays: req.displays,
                        prefer_hw: req.prefer_hw,
                    },
                )
                .await;
        }
    }

    /// 拔除虚拟屏或恢复物理拓扑后自动清理已移除显示器的从属运行器。
    pub(crate) async fn prune_removed_displays(&self, active_ids: &HashSet<u16>) {
        let stale: Vec<SubordinateEntry> = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let keys: Vec<u16> = guard
                .keys()
                .copied()
                .filter(|id| !active_ids.contains(id))
                .collect();
            keys.into_iter()
                .filter_map(|id| guard.remove(&id))
                .collect()
        };
        for entry in stale {
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    pub(crate) async fn unsubscribe_display(&self, display_id: u16) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        if let Some(entry) = removed {
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    pub(crate) async fn shutdown_all(&self, deadline: ShutdownDeadline) {
        let entries: Vec<SubordinateEntry> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .map(|(_, e)| e)
            .collect();
        for entry in entries {
            stop_entry(entry, deadline).await;
        }
    }
}

async fn stop_entry(mut entry: SubordinateEntry, deadline: ShutdownDeadline) {
    entry.cancel.cancel();
    let remaining = deadline.remaining();
    let stop_runner = tokio::task::spawn_blocking(move || {
        let _ = entry.runner.shutdown(deadline);
    });
    if !remaining.is_zero() {
        let _ = tokio::time::timeout(remaining, stop_runner).await;
    }
    for mut handle in entry.tasks {
        let grace = deadline.remaining().min(Duration::from_millis(200));
        if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
            continue;
        }
        handle.abort();
    }
}

/// 生成单会话 Plane 1 Datagram 接收任务（在 `TelemetryPong` 中回传真实 `host_encode_us`）。
pub(super) fn spawn_datagram_rx_task(
    peer: Arc<IrohPeerTransport>,
    injector: Arc<Mutex<Box<dyn InputInjector>>>,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    mic_passthrough_enabled: Arc<AtomicBool>,
    mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    granted_mode: AccessMode,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = cancel.cancelled() => break,
                received = peer.recv_datagram() => match received {
                    Ok(Some(pkt)) => pkt,
                    Ok(None) | Err(_) => break,
                }
            };
            match pkt {
                DatagramPacket::MouseMove {
                    display_id,
                    x_norm,
                    y_norm,
                    ..
                } if granted_mode == AccessMode::FullControl => {
                    let mut inj = injector.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_move(display_id, x_norm, y_norm);
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if granted_mode == AccessMode::FullControl =>
                {
                    let mut inj = injector.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_relative(dx, dy);
                }
                DatagramPacket::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } if granted_mode == AccessMode::FullControl
                    && mic_passthrough_enabled.load(Ordering::Relaxed) =>
                {
                    let frame = AudioFrame {
                        seq,
                        timestamp_us,
                        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                        channels,
                        frame_ms,
                        payload,
                    };
                    let mut guard = mic_player.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(player) = guard.as_mut() {
                        let _ = player.play(&frame);
                    }
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let host_encode_us = media_runner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or(0, |r| r.stats().last_encode_time_us);
                    let _ = peer
                        .send_datagram(&DatagramPacket::TelemetryPong {
                            seq,
                            client_ts_us,
                            host_rx_us: now_unix_us(),
                            host_encode_us,
                        })
                        .await;
                }
                _ => {}
            }
        }
    })
}
