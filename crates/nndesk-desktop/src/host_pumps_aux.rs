//! 桌面内嵌被控端 Plane 1 Datagram 接收泵、250ms 双向剪贴板轮询泵与静止感知 ABR 循环（`host_pumps` 辅助子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    ControlMessage,
    ports::{
        media::{AudioFrame, AudioPlayer, EncoderConfig, InputInjector},
        system::ClipboardPort,
        transport::PeerTransport,
    },
};
use nndesk_domain::AccessMode;
use nndesk_media::{
    AudioCapturerFactory, HostMediaRunner, STREAM_AUDIO_SAMPLE_RATE, has_audio_capture_endpoint,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::shared_peer::now_unix_us;

/// 生成单会话 Plane 1 Datagram 接收泵（回传真实 `host_encode_us`）。
pub(crate) fn spawn_datagram_rx_task(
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
pub(crate) fn spawn_clipboard_tx_task(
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
pub(crate) fn spawn_abr_loop_task(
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

/// 生成可热切换系统环回声卡的 Opus 音频采集与 Plane 1 Datagram 发送泵。
pub(crate) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    rebind_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过音频发送泵");
            return;
        }
        let mut idle_tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = rebind_notify.notified() => continue,
                    _ = idle_tick.tick() => continue,
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            if let Some(ref dev) = *selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner())
            {
                let _ = capturer.select_device(Some(dev.as_str()));
            }
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioFrame>(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::Relaxed) {
                    match capturer.capture_next(20) {
                        Ok(Some(f)) => {
                            if tx.blocking_send(f).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });
            let mut fatal_send = false;
            while audio_enabled.load(Ordering::Relaxed) {
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
                    _ = rebind_notify.notified() => break,
                    maybe = rx.recv() => match maybe {
                        Some(frame) => {
                            let pkt = DatagramPacket::OpusAudio {
                                seq: frame.seq,
                                timestamp_us: frame.timestamp_us,
                                channels: frame.channels,
                                frame_ms: frame.frame_ms,
                                payload: frame.payload,
                            };
                            if peer_audio.send_datagram(&pkt).await.is_err() {
                                fatal_send = true;
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            audio_stop.cancel();
            drop(rx);
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            if fatal_send {
                return;
            }
        }
    })
}
