//! 单连接多屏从属编码器注册表（`SubordinateDisplayMap`）、免视频轻量会话空输入注入器、
//! Plane 1 Datagram 泵与双向剪贴板发送泵（`host_pumps` 子模块）：
//! - 按 `SubscribeDisplay` / `UnsubscribeDisplay` 在单条会话内维护从属 `HostMediaRunner`；
//! - 严格保证同一 `display_id` 绝不重复创建第二个 `DuplicateOutput`！
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, ReliableInputEvent, ShutdownDeadline,
    ports::{
        media::{AudioFrame, AudioPlayer, DisplayInfo, EncoderConfig, InputInjector},
        system::ClipboardPort,
        transport::PeerTransport,
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::{AccessMode, StreamProfile, VideoCodecKind};
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, FrameBufferPool, HostMediaConfig, HostMediaRunner,
    STREAM_AUDIO_SAMPLE_RATE,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    host_service::{HostRuntimeDeps, start_host_media_runner},
    shared_peer::now_unix_us,
};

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

impl SubordinateDisplayMap {
    /// 创建空白从属副屏运行器映射表。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 为主屏与全部拆出副屏统一分配严格单调递增的连接级 `frame_seq` 并入队发送，防止多屏复用单连接时序号回退误丢 P 帧。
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

    /// 对指定 `display_id` 的从属运行器请求立即输出 IDR 关键帧，返回是否命中。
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

    /// 对全部已订阅的从属副屏编码器广播 IDR 请求（供 `peer.set_on_idr_needed` 调用）。
    pub(crate) fn request_idr_all(&self) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in guard.values() {
            entry.runner.request_idr();
        }
    }

    /// 订阅指定副屏 `display_id`：若已存在则仅补发 IDR，否则启动独立 `HostMediaRunner` 与 Plane 2 发送泵。
    pub(crate) async fn subscribe_display(
        &self,
        deps: &HostRuntimeDeps,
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
        let hint = resolve_h264_profile_hint(peer_caps);
        let runner =
            start_host_media_runner(&effective_deps, codec, enc_cfg, hint, media_config, pool)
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
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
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
                    cancel: sub_cancel,
                    tasks: vec![bridge_task, send_task],
                })
            } else {
                guard.insert(
                    display_id,
                    SubordinateEntry {
                        runner,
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

    /// 退订并回收指定 `display_id` 的从属副屏编码器与发送泵（幂等）。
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

    /// 会话关闭时并行回收全部从属副屏运行器。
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

/// 生成单会话 Plane 1 Datagram 接收泵（回传真实 `host_encode_us`）。
pub(super) fn spawn_datagram_rx_task(
    peer_dgram: Arc<IrohPeerTransport>,
    injector_dgram: Arc<Mutex<Box<dyn InputInjector>>>,
    runner_dgram: Arc<Mutex<Option<HostMediaRunner>>>,
    mic_enabled_dgram: Arc<AtomicBool>,
    mic_player_dgram: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    granted_mode: AccessMode,
    cancel_dgram: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let pkt = tokio::select! {
                _ = cancel_dgram.cancelled() => break,
                received = peer_dgram.recv_datagram() => match received {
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
                    let mut inj = injector_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_move(display_id, x_norm, y_norm);
                }
                DatagramPacket::MouseRelative { dx, dy, .. }
                    if granted_mode == AccessMode::FullControl =>
                {
                    let mut inj = injector_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = inj.inject_mouse_relative(dx, dy);
                }
                DatagramPacket::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                } if granted_mode == AccessMode::FullControl
                    && mic_enabled_dgram.load(Ordering::Relaxed) =>
                {
                    let frame = AudioFrame {
                        seq,
                        timestamp_us,
                        sample_rate: STREAM_AUDIO_SAMPLE_RATE,
                        channels,
                        frame_ms,
                        payload,
                    };
                    let mut guard = mic_player_dgram.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(player) = guard.as_mut() {
                        let _ = player.play(&frame);
                    }
                }
                DatagramPacket::TelemetryPing { seq, client_ts_us } => {
                    let host_encode_us = runner_dgram
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .map_or(0, |r| r.stats().last_encode_time_us);
                    let _ = peer_dgram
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

/// 生成 250ms 被控端剪贴板变化轮询发送泵。
pub(super) fn spawn_clipboard_tx_task(
    clipboard: Arc<dyn ClipboardPort>,
    peer_clip: Arc<IrohPeerTransport>,
    clip_enabled: Arc<AtomicBool>,
    cancel_clip: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_sent_digest: Option<blake3::Hash> = None;
        loop {
            tokio::select! {
                _ = cancel_clip.cancelled() => break,
                _ = interval.tick() => {
                    if !clip_enabled.load(Ordering::Relaxed) {
                        continue;
                    }
                    match clipboard.read().await {
                        Ok(Some(payload)) => {
                            let digest = nndesk_infrastructure::canonical_clipboard_digest(&payload).ok();
                            if digest.is_some() && digest == last_sent_digest {
                                continue;
                            }
                            if peer_clip
                                .send_control(&ControlMessage::ClipboardUpdate(payload))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            last_sent_digest = digest;
                        }
                        Ok(None) => {
                            last_sent_digest = None;
                        }
                        Err(_) => {
                            debug!("读取被控端剪贴板失败，等待下一轮重试");
                        }
                    }
                }
            }
        }
    })
}

/// 生成 250ms 静止感知 ABR 自适应码率调节循环。
pub(super) fn spawn_abr_loop_task(
    peer_abr: Arc<IrohPeerTransport>,
    runner_abr: Arc<Mutex<Option<HostMediaRunner>>>,
    abr: Arc<Mutex<AbrController>>,
    cfg_abr: Arc<Mutex<EncoderConfig>>,
    cancel_abr: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel_abr.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = runner_abr
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(HostMediaRunner::is_in_keepalive);
                    let (sample, activity) = peer_abr.sample_abr_inputs(is_keepalive);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe_with_activity(&sample, activity)
                    };
                    let maybe_new_cfg = {
                        let mut cfg = cfg_abr.lock().unwrap_or_else(|p| p.into_inner());
                        let diff = cfg.bitrate_kbps.abs_diff(decision.recommended_bitrate_kbps);
                        let min_diff = (cfg.bitrate_kbps / 12).clamp(250, 1_500);
                        if diff >= min_diff || cfg.target_fps != decision.recommended_fps {
                            cfg.bitrate_kbps = decision.recommended_bitrate_kbps;
                            cfg.target_fps = decision.recommended_fps;
                            Some(cfg.clone())
                        } else {
                            None
                        }
                    };
                    let trigger_idr = decision.should_request_idr
                        && last_abr_idr_at.is_none_or(|prev| {
                            prev.elapsed() >= Duration::from_millis(1_500)
                        });
                    if (maybe_new_cfg.is_some() || trigger_idr)
                        && let Some(runner) = runner_abr
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        if let Some(new_cfg) = maybe_new_cfg {
                            let _ = runner.reconfigure(new_cfg);
                        }
                        if trigger_idr {
                            last_abr_idr_at = Some(Instant::now());
                            runner.request_idr();
                        }
                    }
                }
            }
        }
    })
}
