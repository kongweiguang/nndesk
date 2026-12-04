//! 无头被控端媒体运行器启动（三级显存零拷贝回退）、帧桥接、静止感知 ABR 与音频环回发送任务（`session_pumps` 子模块）。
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
    AppError, CodecCapabilities,
    ports::{
        media::{CursorInfo, EncodedFrame, EncoderConfig},
        transport::PeerTransport,
    },
    resolve_h264_profile_hint,
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    AudioCapturerFactory, EncoderFactory, FrameBufferPool, HostMediaConfig, HostMediaRunner,
    has_audio_capture_endpoint,
};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::{AbrController, IrohPeerTransport};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;
#[cfg(windows)]
use tracing::{info, warn};

use super::SessionPumpDeps;

/// 在后台阻塞线程拉起无头被控端媒体运行器（Windows NVENC 零拷贝 -> MF 零拷贝 -> 标准编码工厂）。
pub(crate) async fn start_host_media_runner(
    deps: &SessionPumpDeps,
    codec: VideoCodecKind,
    enc_cfg: EncoderConfig,
    media_config: HostMediaConfig,
    pool: FrameBufferPool,
    peer_capabilities: &CodecCapabilities,
) -> Result<HostMediaRunner, AppError> {
    let prefer_hw = deps.prefer_hardware_encoder;
    #[cfg(windows)]
    let prefer_vram = deps.prefer_vram_zero_copy;
    let capturer_factory = Arc::clone(&deps.capturer_factory);
    let h264_hint = resolve_h264_profile_hint(peer_capabilities);

    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        if prefer_vram && prefer_hw {
            if nndesk_media::is_native_nvenc_dll_available() {
                match nndesk_media::NvencNativeEncoder::new_with_profile_hint(
                    codec,
                    enc_cfg.clone(),
                    h264_hint,
                ) {
                    Ok(native_encoder) => {
                        match HostMediaRunner::spawn_native_nvenc_zero_copy(
                            native_encoder,
                            media_config.clone(),
                            pool.clone(),
                        ) {
                            Ok(runner) => {
                                info!(
                                    ?codec,
                                    width = enc_cfg.width,
                                    height = enc_cfg.height,
                                    fps = enc_cfg.target_fps,
                                    "无头被控端已启用原生 NVIDIA NVENC 显存零拷贝编码管线"
                                );
                                return Ok(runner);
                            }
                            Err(err) => {
                                warn!(
                                    "原生 NVENC 显存零拷贝管线启动失败，回退 MF 硬件零拷贝：{err}"
                                );
                            }
                        }
                    }
                    Err(err) => warn!("原生 NVENC 初始化失败，回退 MF 硬件零拷贝：{err}"),
                }
            }

            match nndesk_media::MfHardwareEncoder::new_with_profile_hint(
                codec,
                enc_cfg.clone(),
                h264_hint,
            ) {
                Ok(hw_encoder) => {
                    match HostMediaRunner::spawn_vram_zero_copy(
                        hw_encoder,
                        media_config.clone(),
                        pool.clone(),
                    ) {
                        Ok(runner) => {
                            info!(
                                ?codec,
                                width = enc_cfg.width,
                                height = enc_cfg.height,
                                fps = enc_cfg.target_fps,
                                "无头被控端已启用 Windows MF 硬件 MFT 显存零拷贝编码管线"
                            );
                            return Ok(runner);
                        }
                        Err(err) => {
                            warn!("MF 硬件 MFT 零拷贝管线启动失败，回退标准采集编码路径：{err}");
                        }
                    }
                }
                Err(err) => warn!("Media Foundation 硬件编码器初始化失败，回退标准编码工厂：{err}"),
            }
        }

        let capturer = (capturer_factory)(media_config.initial_display_id, pool.clone())?;
        let (_, mut encoder) = EncoderFactory::create(codec, enc_cfg, prefer_hw)?;
        encoder.set_h264_profile_hint(h264_hint);
        HostMediaRunner::spawn(capturer, encoder, media_config, Some(pool))
    })
    .await
    .map_err(|err| AppError::Internal(format!("后台启动无头被控端媒体管线异常：{err}")))?
}

/// 为单个 `HostMediaRunner` 挂载编码帧与光标增量桥接任务。
pub(crate) fn spawn_runner_bridges(
    runner: &HostMediaRunner,
    video_tx: mpsc::Sender<EncodedFrame>,
    cursor_tx: mpsc::Sender<CursorInfo>,
    bridge_cancel: CancellationToken,
) -> (JoinHandle<()>, JoinHandle<()>) {
    let encoded_rx = runner.encoded_receiver().clone();
    let cursor_rx = runner.cursor_receiver().clone();
    let video_cancel = bridge_cancel.clone();
    let video_bridge = tokio::task::spawn_blocking(move || {
        while !video_cancel.is_cancelled() {
            match encoded_rx.recv_timeout(Duration::from_millis(25)) {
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

    let cursor_bridge = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            tokio::select! {
                _ = bridge_cancel.cancelled() => break,
                _ = interval.tick() => {
                    while let Ok(cursor) = cursor_rx.try_recv() {
                        if cursor_tx.send(cursor).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    (video_bridge, cursor_bridge)
}

/// 生成 250ms 静止感知 ABR 调节循环。
pub(super) fn spawn_abr_task(
    peer: Arc<IrohPeerTransport>,
    media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    abr: Arc<Mutex<AbrController>>,
    active_enc_cfg: Arc<Mutex<EncoderConfig>>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut last_abr_idr_at: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let is_keepalive = media_runner
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                        .is_some_and(HostMediaRunner::is_in_keepalive);
                    let (sample, activity) = peer.sample_abr_inputs(is_keepalive);
                    let decision = {
                        let mut guard = abr.lock().unwrap_or_else(|p| p.into_inner());
                        guard.observe_with_activity(&sample, activity)
                    };
                    let maybe_cfg = {
                        let mut cfg = active_enc_cfg.lock().unwrap_or_else(|p| p.into_inner());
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
                    if (maybe_cfg.is_some() || trigger_idr)
                        && let Some(runner) = media_runner
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_ref()
                    {
                        if let Some(new_cfg) = maybe_cfg {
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

/// 生成支持会话中热启停与设备热切换的系统音频环回采集发送任务。
pub(super) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    audio_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过无头宿主音频发送泵");
            return;
        }
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::SeqCst) {
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            let target_dev = selected_output_device
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if target_dev.is_some() {
                let _ = capturer.select_device(target_dev.as_deref());
            }
            let audio_stop = session_cancel.child_token();
            let (tx, mut rx) = mpsc::channel(8);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::SeqCst) {
                    match capturer.capture_next(20) {
                        Ok(Some(frame)) => {
                            if tx.blocking_send(frame).is_err() {
                                break;
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });

            let mut transport_closed = false;
            loop {
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = audio_stop.cancelled() => break,
                    _ = notified => break,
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
                                transport_closed = true;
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
            if transport_closed {
                break;
            }
        }
    })
}
