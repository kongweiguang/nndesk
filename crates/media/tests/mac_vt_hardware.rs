//! 仅在具备 VideoToolbox 硬件编码能力的真机上单独运行，不采集屏幕。
//! @author kongweiguang
#![cfg(all(target_os = "macos", feature = "desktop"))]

use nndesk_application::ports::media::{
    CapturedFrame, EncoderConfig, H264ProfileHint, PixelFormat, VideoEncoder,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_media::{
    CodecBackendKind, EncoderSelectionRequest, MacVtEncoder, MacVtZeroCopyEncoder, select_encoder,
};

/// Mac 文字模式的实际启动参数，覆盖普通帧和零拷贝两条路径所共用的会话创建流程。
fn text_mode() -> EncoderConfig {
    EncoderConfig {
        width: 2560,
        height: 1440,
        target_fps: 30,
        bitrate_kbps: 1800,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: true,
    }
}

/// 强制硬编创建成功的低延迟主屏不得被软件回退策略误拒。
#[test]
#[ignore = "需有可用 H.264 硬编的 Mac"]
fn h264_hardware_survives_candidate_selection() {
    let request = EncoderSelectionRequest::new(
        VideoCodecKind::H264,
        text_mode(),
        true,
        vec![VideoCodecKind::H264],
        H264ProfileHint::High,
    );
    let selected = select_encoder(&request, None, None).unwrap();
    assert_eq!(selected.backend, CodecBackendKind::VideoToolbox);
    assert_eq!(selected.effective.codec, VideoCodecKind::H264);
    assert!(selected.effective.hw_accelerated && selected.encoder.is_hardware());
}

/// 真机的屏幕纹理编码器也必须报告相同的硬件身份。
#[test]
#[ignore = "需有可用 H.264 硬编的 Mac"]
fn h264_zero_copy_reports_hardware() {
    let encoder = MacVtZeroCopyEncoder::new(
        VideoCodecKind::H264,
        text_mode(),
        H264ProfileHint::High,
        None,
    )
    .unwrap();
    assert!(encoder.is_hardware());
}

/// 用高对比细笔画产生一张较大的首帧，验证芯片主动跳帧不会被上报为编码器损坏。
#[test]
#[ignore = "需有可用 H.264 硬编的 Mac"]
fn h264_fine_text_keeps_encoding_after_large_idr() {
    let cfg = text_mode();
    let mut frame = CapturedFrame {
        display_id: 0,
        width: cfg.width,
        height: cfg.height,
        stride: cfg.width * 4,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 0,
        dirty_rects: vec![],
        data: [31, 31, 31, 255].repeat((cfg.width * cfg.height) as usize),
        cursor: None,
    };
    for y in 0..484usize {
        for x in 0..960usize {
            let index = (y + 128) * frame.stride as usize + (1280 + x) * 4;
            if x % 16 < 10
                && y % 22 < 14
                && ((x / 2) ^ (y / 2) ^ (x / 16 * (y / 22))).is_multiple_of(3)
            {
                frame.data[index..index + 3].fill(221);
            }
        }
    }
    let mut encoder = MacVtEncoder::new(VideoCodecKind::H264, cfg).unwrap();
    let mut payload = Vec::new();
    let (mut idrs, mut deltas, mut skipped, mut failures) = (0, 0, 0, Vec::new());
    for n in 0..48 {
        frame.capture_timestamp_us = n * 33_333;
        frame.data[..48 * 4].fill(n as u8 * 5);
        match encoder.encode(&frame, &mut payload) {
            Err(e) => failures.push((n, e.to_string())),
            Ok(meta) if payload.is_empty() => {
                assert!(!meta.is_keyframe);
                skipped += 1;
            }
            Ok(meta) if meta.is_keyframe => idrs += 1,
            Ok(_) => deltas += 1,
        }
    }
    eprintln!(
        "idrs={idrs} deltas={deltas} skipped={skipped} errors={}",
        failures.len()
    );
    assert!(failures.is_empty(), "首次失败 {:?}", failures.first());
    assert!(idrs > 0 && deltas > 0 && encoder.is_hardware());
}

/// 只降码率时，保留参考链，不能为清除旧会话的限速历史而强制整屏刷新。
#[test]
#[ignore = "需可用的 4K HEVC VideoToolbox 硬件"]
fn hevc_large_rate_cut_keeps_pictures_moving() {
    exercise_hevc_rate_cut(false);
}

/// 远端显式请求刷新仍要兑现，但这一帧不能继续按旧的 45 Mbps 生成。
#[test]
#[ignore = "需可用的 4K HEVC VideoToolbox 硬件"]
fn hevc_keyframe_after_large_rate_cut_uses_new_budget() {
    exercise_hevc_rate_cut(true);
}

/// 同一份滚动文字须同时通过原生屏幕的异步送编路径，降档后的显式刷新也不能丢。
#[test]
#[ignore = "需可用的 4K HEVC VideoToolbox 硬件"]
fn hevc_zero_copy_keeps_delta_chain_and_honours_refresh_after_cut() {
    use nndesk_media::codec::mac_vt_ffi::create_pixel_buffer_from_frame;
    use std::{
        sync::{Arc, mpsc},
        time::Duration,
    };

    for request_idr in [false, true] {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut encoder = MacVtZeroCopyEncoder::new(
            VideoCodecKind::Hevc,
            scrolling_config(),
            H264ProfileHint::High,
            Some(Arc::new(move || {
                // 回调不能阻塞。单帧在途，测试提前退出时接收端可能已经销毁。
                let _ = tx.try_send(());
            })),
        )
        .unwrap();
        assert!(encoder.is_hardware());
        let mut scratch = Vec::new();
        check_rate_cut(request_idr, |frame, update| {
            if let Some(cfg) = update {
                encoder.reconfigure(cfg).unwrap();
                if request_idr {
                    encoder.request_keyframe();
                }
            }
            let surface =
                create_pixel_buffer_from_frame(frame, false, false, &mut scratch).unwrap();
            // SAFETY: surface 的引用保留至回调结束，每次仅提交一个在途帧。
            unsafe {
                encoder
                    .submit_pixel_buffer(surface.as_mut_ptr(), 0, frame.capture_timestamp_us, false)
                    .unwrap();
            }
            rx.recv_timeout(Duration::from_secs(2))
                .expect("等待异步硬件编码完成");
            let mut packets = encoder.drain_completed_outputs();
            assert_eq!(encoder.in_flight_count(), 0);
            assert!(packets.len() <= 1);
            let Some(packet) = packets.pop() else {
                return (0, false);
            };
            let packet = packet.unwrap();
            assert_eq!(packet.capture_timestamp_us, frame.capture_timestamp_us);
            (packet.payload.len(), packet.meta.is_keyframe)
        });
    }
}

/// 模拟 4K 自动档降到 3 Mbps，保留采集尺寸、帧率和像素格式。
fn scrolling_config() -> EncoderConfig {
    EncoderConfig {
        width: 3840,
        height: 2160,
        target_fps: 60,
        bitrate_kbps: 45_000,
        ..text_mode()
    }
}

/// 同步入口使用原生编码器，不能用测试替身吞掉编码失败或主动跳帧。
fn exercise_hevc_rate_cut(request_idr: bool) {
    let mut encoder = MacVtEncoder::new(VideoCodecKind::Hevc, scrolling_config()).unwrap();
    assert!(encoder.is_hardware());
    let mut bytes = Vec::new();
    check_rate_cut(request_idr, |frame, update| {
        if let Some(cfg) = update {
            encoder.reconfigure(cfg).unwrap();
            if request_idr {
                encoder.request_keyframe();
            }
        }
        let meta = encoder.encode(frame, &mut bytes).unwrap();
        (bytes.len(), meta.is_keyframe)
    });
}

/// 以同样的合成滚屏充满旧限速窗口，按媒体时间检查连续跳帧和码率，不依赖系统调度速度。
fn check_rate_cut(
    request_idr: bool,
    mut submit: impl FnMut(&CapturedFrame, Option<&EncoderConfig>) -> (usize, bool),
) {
    const SWITCH: usize = 64;
    const END: usize = SWITCH + 90;
    const TARGET_KBPS: u32 = 3_000;
    let limit = nndesk_media::codec::mac_vt_policy::data_rate_limit_bytes_per_sec(TARGET_KBPS);
    let cfg = EncoderConfig {
        bitrate_kbps: TARGET_KBPS,
        ..scrolling_config()
    };
    let mut frame = CapturedFrame {
        display_id: 0,
        width: cfg.width,
        height: cfg.height,
        stride: cfg.width * 4,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 0,
        dirty_rects: vec![],
        data: [0, 0, 0, 255].repeat((cfg.width * cfg.height) as usize),
        cursor: None,
    };
    // 五列内容以不同速度滚动。用非重复的合成细笔画，让初始关键帧和增量帧均有一定体积。
    let page_width = 1024;
    let page_height = 2240;
    let mut page = [31, 31, 31, 255u8].repeat(page_width * page_height);
    for y in 0..page_height {
        for x in 0..page_width {
            if x % 16 < 11
                && y % 22 < 14
                && ((x / 2) ^ (y / 2) ^ (x / 16 * (y / 22))).is_multiple_of(3)
            {
                let offset = (y * page_width + x) * 4;
                page[offset..offset + 3].fill(220);
            }
        }
    }
    let mut gap = 0;
    let mut longest = 0;
    let mut output_frames = 0;
    let mut tail = 0;
    for n in 0..END {
        frame.capture_timestamp_us = n as u64 * 16_667;
        for (y, row) in frame
            .data
            .chunks_exact_mut(frame.stride as usize)
            .enumerate()
        {
            for (col, speed) in [335, 526, 891, 410, 727].into_iter().enumerate() {
                let sy = (y + n * 18 * speed / 1000) % page_height;
                let sx = (n * (col + 1) + col * 97) % (page_width - 752);
                let offset = (sy * page_width + sx) * 4;
                let dst = (col * 768 + 8) * 4;
                row[dst..dst + 752 * 4].copy_from_slice(&page[offset..offset + 752 * 4]);
            }
        }
        let (size, key) = submit(&frame, (n == SWITCH).then_some(&cfg));
        if n < SWITCH {
            continue;
        }
        if size == 0 {
            assert!(!key);
            gap += 1;
            longest = longest.max(gap);
        } else {
            output_frames += 1;
            if output_frames == 1 {
                assert_eq!(key, request_idr);
                assert!(
                    size as i64 <= limit,
                    "首帧 {} B 超出降档后整秒的突发预算 {limit} B",
                    size
                );
            }
            gap = 0;
        }
        if n >= END - 60 {
            tail += size;
        }
    }
    eprintln!("最大连续空输出 {longest} 帧，末秒共 {tail} 字节");
    assert!(
        output_frames > 0 && longest < 6,
        "60 fps 下连续 6 个空包意味着至少 100 ms 没有画面"
    );
    assert!(
        tail > 0 && tail as i64 <= limit,
        "不能靠反复强制关键帧超过码率预算"
    );
}
