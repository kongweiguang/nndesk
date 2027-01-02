//! 窗口捕获与编码共享线程工作循环（拆离自 `win_window_host.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

use nndesk_session_core::{
    AppError, WindowCaptureOutcome as Outcome, WindowCapturer,
    ports::media::{EncodedFrame, EncoderConfig},
};

use super::{
    Control, WindowMediaSpec, WindowMediaStatus,
    picker::{Encoder, Frame, WindowEncoderPicker, window_video_frame_header},
};
use crate::{
    capture::win_wgc::WinWgcWindowCapturer, codec::EffectiveVideoFormat,
    pipeline::DECODER_REBUILD_ERROR_THRESHOLD,
};

/// 统一两种帧租约的生命周期信号，设备丢失绝不转向屏幕采集。
fn capture<Raw>(
    outcome: Outcome<Raw>,
    wrap: impl FnOnce(Raw) -> Frame,
) -> Result<Option<Frame>, WindowMediaStatus> {
    match outcome {
        Outcome::Frame(frame) => Ok(Some(wrap(frame))),
        Outcome::Timeout => Ok(None),
        Outcome::WindowMinimized => Err(WindowMediaStatus::Minimized),
        Outcome::WindowClosed => Err(WindowMediaStatus::Closed),
        Outcome::AccessDeniedOrUac => Err(WindowMediaStatus::Denied),
        Outcome::NeedsRecreate => Err(WindowMediaStatus::Failed),
    }
}

/// 构造与当前编码器 GPU 共享要求匹配的 WGC 采集器；替换编码器时旧采集器已先释放。
fn create_capturer(
    spec: &WindowMediaSpec,
    encoder: &Encoder,
) -> Result<WinWgcWindowCapturer, AppError> {
    let device = match encoder {
        Encoder::Gpu(gpu) => gpu.d3d11_device().cloned(),
        Encoder::Cpu(_) => None,
    };
    let mut capturer = WinWgcWindowCapturer::new(spec.discovery.clone(), device);
    let media_error =
        |error: nndesk_session_core::WindowCaptureError| AppError::Media(error.to_string());
    capturer.attach(spec.target.clone()).map_err(media_error)?;
    Ok(capturer)
}

/// 先释放旧编码器与采集器，再安装下一候选，保证硬件会话名额先归还再申请。
fn replace_encoder(
    spec: &WindowMediaSpec,
    picker: &mut WindowEncoderPicker,
    encoder: &mut Option<Encoder>,
    capturer: &mut Option<WinWgcWindowCapturer>,
    config: &EncoderConfig,
    allow_gpu: bool,
    last: &mut Option<Frame>,
) -> Result<EffectiveVideoFormat, AppError> {
    encoder.take();
    capturer.take();
    // 新旧编码器输入域变化后绝不复用旧纹理/CPU 帧，必须等新采集器首帧。
    *last = None;
    let built = picker.next(config, allow_gpu)?;
    let new_capturer = create_capturer(spec, &built.encoder)?;
    *encoder = Some(built.encoder);
    *capturer = Some(new_capturer);
    Ok(built.effective)
}

/// 每个绑定只接受一种物理尺寸，新尺寸经编排器重新分槽后才能进入视频队列。
pub(super) fn run(
    spec: &WindowMediaSpec,
    control: &Control,
) -> Result<WindowMediaStatus, AppError> {
    let mut picker = WindowEncoderPicker::new(spec);
    let initial = picker.next(&spec.config, true)?;
    let mut encoder = Some(initial.encoder);
    let mut effective = initial.effective;
    let Some(enc_ref) = encoder.as_ref() else {
        return Err(AppError::InvalidState("窗口编码器初始化后缺失".to_owned()));
    };
    let mut capturer = Some(create_capturer(spec, enc_ref)?);
    let mut last: Option<Frame> = None;

    // 初始显存编码器依赖 GPU 共享；采集器不支持时先释放硬件会话，再回退同代码的 CPU 输入硬件候选。
    if matches!(encoder.as_ref(), Some(Encoder::Gpu(_)))
        && capturer
            .as_ref()
            .is_some_and(|cap| !cap.supports_gpu_sharing())
    {
        encoder.take();
        capturer.take();
        picker.allow_gpu = false;
        picker.cursor = 0;
        let built = picker.next(&spec.config, false).map_err(|err| {
            AppError::Media(format!("窗口 GPU 共享不可用且 CPU 编码回退失败：{err}"))
        })?;
        effective = built.effective;
        capturer = Some(create_capturer(spec, &built.encoder)?);
        encoder = Some(built.encoder);
    }

    let mut current = spec.config.clone();
    // 当前配置持久保存实际生效格式，后续 ABR/Resize 不得把已拒绝的 4:4:4/10-bit 重新写回编码器。
    current.chroma = effective.chroma;
    current.color_depth = effective.color_depth;
    let mut sequence = 0u64;
    let mut last_change = Instant::now();
    let mut next = Instant::now();
    let mut consecutive_encode_errors = 0u32;
    let mut consecutive_empty_outputs = 0u32;

    while !control.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now < next && !control.idr.load(Ordering::Acquire) {
            thread::park_timeout(next - now);
            continue;
        }
        if !(spec.allowed)() {
            return Ok(WindowMediaStatus::Denied);
        }
        let mut desired = control
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        // 归一化热重配请求到当前已生效编码格式，同时保留新预算/尺寸/帧率。
        desired.chroma = effective.chroma;
        desired.color_depth = effective.color_depth;
        if desired != current {
            let Some(active_enc) = encoder.as_mut() else {
                return Err(AppError::InvalidState("窗口编码器热重配前缺失".to_owned()));
            };
            let reconfigured = active_enc.reconfigure(&desired).is_ok();
            if reconfigured {
                current = desired;
                consecutive_encode_errors = 0;
            } else {
                tracing::warn!("窗口编码器热重配失败，切换至下一候选");
                match replace_encoder(
                    spec,
                    &mut picker,
                    &mut encoder,
                    &mut capturer,
                    &desired,
                    true,
                    &mut last,
                ) {
                    Ok(next_effective) => {
                        effective = next_effective;
                        current = desired;
                        current.chroma = effective.chroma;
                        current.color_depth = effective.color_depth;
                        consecutive_empty_outputs = 0;
                        consecutive_encode_errors = 0;
                        control.idr.store(true, Ordering::Release);
                    }
                    Err(err) => {
                        tracing::warn!("窗口编码器热重配失败且候选已耗尽：{err}");
                        return Ok(WindowMediaStatus::Failed);
                    }
                }
            }
        }
        next = now + Duration::from_secs_f64(1.0 / f64::from(current.target_fps.max(1)));
        let Some(active) = encoder.as_ref() else {
            return Err(AppError::InvalidState("窗口编码器缺失".to_owned()));
        };
        let active_is_gpu = matches!(active, Encoder::Gpu(_));
        let Some(cap) = capturer.as_mut() else {
            return Err(AppError::InvalidState("窗口采集器缺失".to_owned()));
        };
        let result = match active_is_gpu {
            true => capture(
                cap.capture_next_gpu(16)
                    .map_err(|error| AppError::Media(error.to_string()))?,
                Frame::Gpu,
            ),
            false => capture(
                cap.capture_next(16)
                    .map_err(|error| AppError::Media(error.to_string()))?,
                Frame::Cpu,
            ),
        };
        let frame = match result {
            Ok(frame) => frame,
            Err(status) => return Ok(status),
        };
        let force = control.idr.swap(false, Ordering::AcqRel);
        let changed = match (&last, &frame) {
            (_, None) => false,
            (Some(Frame::Cpu(old)), Some(Frame::Cpu(new))) => old.data != new.data,
            (Some(Frame::Gpu(_)), Some(Frame::Gpu(_))) => true,
            _ => true,
        };
        if changed {
            last_change = now;
            last = frame;
        }
        control.idle.store(
            last_change.elapsed() >= Duration::from_millis(500),
            Ordering::Release,
        );
        if !changed && !force {
            continue;
        }
        let Some(frame) = &last else {
            control.idr.store(force, Ordering::Release);
            continue;
        };
        let (width, height, timestamp) = match frame {
            Frame::Cpu(raw) => (raw.width, raw.height, raw.capture_timestamp_us),
            Frame::Gpu(raw) => (raw.width, raw.height, raw.capture_timestamp_us),
        };
        if (width, height) != (current.width, current.height) {
            return Ok(WindowMediaStatus::Resized(width, height));
        }
        let mut payload = Vec::new();
        let Some(active) = encoder.as_mut() else {
            return Err(AppError::InvalidState("窗口编码器编码前缺失".to_owned()));
        };
        let meta = match (active, frame, force) {
            (Encoder::Gpu(gpu), Frame::Gpu(raw), force) => {
                if force {
                    gpu.request_keyframe();
                }
                gpu.encode_d3d11_texture(raw.texture(), timestamp, &mut payload)
            }
            (Encoder::Cpu(cpu), Frame::Cpu(raw), force) => {
                if force {
                    cpu.request_keyframe();
                }
                cpu.encode(raw, &mut payload)
            }
            _ => {
                return Err(AppError::Media(
                    "窗口采集帧类型与当前编码器不匹配".to_owned(),
                ));
            }
        };
        let meta = match meta {
            Ok(meta) if !payload.is_empty() => {
                consecutive_encode_errors = 0;
                consecutive_empty_outputs = 0;
                meta
            }
            Ok(_) => {
                // MFT 异步输出超时会返回 Ok 空包；连续接受输入却长时间无可用输出视为静默卡死。
                consecutive_empty_outputs = consecutive_empty_outputs.saturating_add(1);
                if consecutive_empty_outputs >= 3 {
                    match replace_encoder(
                        spec,
                        &mut picker,
                        &mut encoder,
                        &mut capturer,
                        &current,
                        false,
                        &mut last,
                    ) {
                        Ok(next_effective) => {
                            effective = next_effective;
                            current.chroma = effective.chroma;
                            current.color_depth = effective.color_depth;
                            consecutive_empty_outputs = 0;
                            control.idr.store(true, Ordering::Release);
                            continue;
                        }
                        Err(switch_err) => {
                            tracing::warn!("窗口编码器连续无输出且候选耗尽：{switch_err}");
                            return Ok(WindowMediaStatus::Failed);
                        }
                    }
                }
                control.idr.store(true, Ordering::Release);
                continue;
            }
            Err(err) => {
                consecutive_encode_errors = consecutive_encode_errors.saturating_add(1);
                tracing::warn!(
                    errors = consecutive_encode_errors,
                    "窗口单帧编码失败：{err}"
                );
                if consecutive_encode_errors >= DECODER_REBUILD_ERROR_THRESHOLD {
                    match replace_encoder(
                        spec,
                        &mut picker,
                        &mut encoder,
                        &mut capturer,
                        &current,
                        false,
                        &mut last,
                    ) {
                        Ok(next_effective) => {
                            effective = next_effective;
                            current.chroma = effective.chroma;
                            current.color_depth = effective.color_depth;
                            consecutive_empty_outputs = 0;
                            consecutive_encode_errors = 0;
                            control.idr.store(true, Ordering::Release);
                            continue;
                        }
                        Err(switch_err) => {
                            tracing::warn!("窗口编码器候选已耗尽：{switch_err}");
                            return Ok(WindowMediaStatus::Failed);
                        }
                    }
                }
                control.idr.store(true, Ordering::Release);
                continue;
            }
        };
        if control.stop.load(Ordering::Acquire) {
            continue;
        }
        // 编码完成到入队之间可能发生锁屏或安全桌面切换，必须临门复核授权而不投递陈旧帧。
        if !(spec.allowed)() {
            return Ok(WindowMediaStatus::Denied);
        }
        let Some(active_enc) = encoder.as_ref() else {
            return Err(AppError::InvalidState(
                "窗口编码器读取类型前缺失".to_owned(),
            ));
        };
        let active_kind = active_enc.kind();
        let header = window_video_frame_header(
            sequence,
            timestamp,
            spec.slot,
            active_kind,
            &effective,
            meta,
            payload.len() as u32,
        );
        sequence = sequence.saturating_add(1);
        if !(spec.send)(EncodedFrame { header, payload }) {
            control.idr.store(true, Ordering::Release);
        }
    }
    Ok(WindowMediaStatus::Closed)
}
