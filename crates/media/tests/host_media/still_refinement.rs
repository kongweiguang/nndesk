//! Wave A CPU 内容级静帧去重与 Wave B 静止 400ms 无损 RGB24 Fast PNG 补帧回归测试。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use image::{
    ColorType, ImageEncoder,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, CursorInfo, DecodedFrame, DisplayInfo, EncodedFrame,
        EncodedPacketMeta, EncoderConfig, PixelFormat, ScreenCapturer, VideoDecoder, VideoEncoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, CursorCaptureMode, VideoCodecKind};
use nndesk_media::{
    HostMediaConfig, StillRefinementLinkHealth, StillRefinementLinkProbe, ViewerMediaRunner,
    decode_lossless_still_to_bgra, encode_frame_to_lossless_still_png, frames_visually_identical,
    pipeline::HostMediaRunner, should_bypass_still_refinement,
};
use nndesk_protocol::{
    FrameFlags, LOSSLESS_STILL_SUBFORMAT_RGB24_PNG, MAX_LOSSLESS_STILL_BYTES, VideoFrameHeader,
    WireVideoCodec,
};

fn make_bgra_frame(
    display_id: u16,
    w: u32,
    h: u32,
    stride: u32,
    pixel: [u8; 4],
    pad_byte: u8,
) -> CapturedFrame {
    let row_bytes = (w * 4) as usize;
    let s = stride as usize;
    let mut data = vec![pad_byte; s * h as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let off = y * s + x * 4;
            data[off..off + 4].copy_from_slice(&pixel);
        }
    }
    let _ = row_bytes;
    CapturedFrame {
        display_id,
        width: w,
        height: h,
        stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1000,
        dirty_rects: Vec::new(),
        data,
        cursor: None,
    }
}

#[test]
fn frames_visually_identical_ignores_stride_padding_and_detects_diffs() {
    let a = make_bgra_frame(0, 8, 4, 48, [10, 20, 30, 255], 0xAA);
    let b = make_bgra_frame(0, 8, 4, 64, [10, 20, 30, 255], 0x55);
    assert!(
        frames_visually_identical(&a, &b),
        "应忽略 stride 行尾填充差异"
    );

    let mut c = b.clone();
    c.data[0] = 11;
    assert!(!frames_visually_identical(&a, &c));

    let mut diff_display = a.clone();
    diff_display.display_id = 1;
    assert!(!frames_visually_identical(&a, &diff_display));

    // NV12 忽略 stride 行尾填充
    let w = 8u32;
    let h = 4u32;
    let s1 = 16usize;
    let s2 = 12usize;
    let mut nv1 = vec![0xEEu8; s1 * (h as usize + (h / 2) as usize)];
    let mut nv2 = vec![0x11u8; s2 * (h as usize + (h / 2) as usize)];
    for y in 0..h as usize {
        nv1[y * s1..y * s1 + w as usize].fill(80);
        nv2[y * s2..y * s2 + w as usize].fill(80);
    }
    for y in 0..(h / 2) as usize {
        nv1[s1 * h as usize + y * s1..s1 * h as usize + y * s1 + w as usize].fill(128);
        nv2[s2 * h as usize + y * s2..s2 * h as usize + y * s2 + w as usize].fill(128);
    }
    let f1 = CapturedFrame {
        display_id: 0,
        width: w,
        height: h,
        stride: s1 as u32,
        pixel_format: PixelFormat::Nv12,
        capture_timestamp_us: 1,
        dirty_rects: Vec::new(),
        data: nv1,
        cursor: None,
    };
    let f2 = CapturedFrame {
        stride: s2 as u32,
        data: nv2,
        ..f1.clone()
    };
    assert!(frames_visually_identical(&f1, &f2));

    // I420 有效字节一致与差异检测
    let y_len = (w * h) as usize;
    let uv_len = ((w / 2) * (h / 2)) as usize;
    let i1 = CapturedFrame {
        display_id: 0,
        width: w,
        height: h,
        stride: w,
        pixel_format: PixelFormat::I420,
        capture_timestamp_us: 1,
        dirty_rects: Vec::new(),
        data: vec![64u8; y_len + uv_len * 2],
        cursor: None,
    };
    let mut i2 = i1.clone();
    assert!(frames_visually_identical(&i1, &i2));
    i2.data[y_len + uv_len] = 65;
    assert!(!frames_visually_identical(&i1, &i2));
}

#[test]
fn png_roundtrip_size_cap_and_decompression_bomb_defense() {
    let frame = make_bgra_frame(0, 16, 8, 80, [40, 120, 200, 255], 0xFE);
    let encoded = encode_frame_to_lossless_still_png(&frame).expect("小图 PNG 应成功编码");
    assert_eq!(encoded[0], LOSSLESS_STILL_SUBFORMAT_RGB24_PNG);
    assert!(encoded.len() <= MAX_LOSSLESS_STILL_BYTES);

    let (w, h, bgra) = decode_lossless_still_to_bgra(&encoded).expect("合法 PNG 应成功解码");
    assert_eq!((w, h), (16, 8));
    assert_eq!(&bgra[0..4], &[40, 120, 200, 255]);

    // 不可压缩伪随机高噪大图必须因 > 1.5 MiB 被直接跳过。
    let noise_w = 1280u32;
    let noise_h = 720u32;
    let mut seed = 0x1234_5678_9ABC_DEF0u64;
    let mut noise_data = vec![0u8; (noise_w * noise_h * 4) as usize];
    for px in noise_data.as_chunks_mut::<4>().0 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        *px = [seed as u8, (seed >> 8) as u8, (seed >> 16) as u8, 255];
    }
    let noise_frame = CapturedFrame {
        display_id: 0,
        width: noise_w,
        height: noise_h,
        stride: noise_w * 4,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: 1,
        dirty_rects: Vec::new(),
        data: noise_data,
        cursor: None,
    };
    assert!(
        encode_frame_to_lossless_still_png(&noise_frame).is_none(),
        "超过 1.5 MiB 的高噪画面必须跳过"
    );

    // 伪造非法子格式前缀必须拒绝。
    let mut bad_prefix = encoded.clone();
    bad_prefix[0] = 0x02;
    assert!(decode_lossless_still_to_bgra(&bad_prefix).is_err());

    // 伪造 RGBA8 颜色类型必须拒绝。
    let mut rgba_payload = vec![LOSSLESS_STILL_SUBFORMAT_RGB24_PNG];
    PngEncoder::new_with_quality(
        &mut rgba_payload,
        CompressionType::Fast,
        FilterType::NoFilter,
    )
    .write_image(&[1u8; 4 * 4 * 4], 4, 4, ColorType::Rgba8.into())
    .unwrap();
    assert!(decode_lossless_still_to_bgra(&rgba_payload).is_err());

    // 构造超大尺寸头（16384x16384 解压炸弹）验证解码端尺寸/内存守卫拦截。
    let mut bomb = vec![LOSSLESS_STILL_SUBFORMAT_RGB24_PNG];
    bomb.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature
    let mut ihdr = Vec::with_capacity(17);
    ihdr.extend_from_slice(b"IHDR");
    ihdr.extend_from_slice(&16_384u32.to_be_bytes());
    ihdr.extend_from_slice(&16_384u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    bomb.extend_from_slice(&13u32.to_be_bytes());
    bomb.extend_from_slice(&ihdr);
    bomb.extend_from_slice(&[0u8; 4]);
    assert!(decode_lossless_still_to_bgra(&bomb).is_err());
}

#[test]
fn bypass_gate_respects_all_negotiation_and_link_conditions() {
    let healthy = StillRefinementLinkProbe::new(|| StillRefinementLinkHealth {
        is_direct_p2p: true,
        rtt_ms: 25,
        packet_loss_pct: 0.2,
        backpressured: false,
        target_bitrate_kbps: 4_000,
    });
    assert!(!should_bypass_still_refinement(
        true,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
        Some(&healthy),
    ));
    assert!(should_bypass_still_refinement(
        false,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit8,
        Some(&healthy),
    ));
    assert!(should_bypass_still_refinement(
        true,
        ChromaSubsampling::Yuv444,
        ColorDepth::Bit8,
        Some(&healthy),
    ));
    assert!(should_bypass_still_refinement(
        true,
        ChromaSubsampling::Yuv420,
        ColorDepth::Bit10,
        Some(&healthy),
    ));
    for bad in [
        StillRefinementLinkHealth {
            is_direct_p2p: false,
            ..healthy.sample()
        },
        StillRefinementLinkHealth {
            rtt_ms: 101,
            ..healthy.sample()
        },
        StillRefinementLinkHealth {
            packet_loss_pct: 1.0,
            ..healthy.sample()
        },
        StillRefinementLinkHealth {
            packet_loss_pct: f32::NAN,
            ..healthy.sample()
        },
        StillRefinementLinkHealth {
            backpressured: true,
            ..healthy.sample()
        },
        StillRefinementLinkHealth {
            target_bitrate_kbps: 1_999,
            ..healthy.sample()
        },
    ] {
        let probe = StillRefinementLinkProbe::new(move || bad);
        assert!(should_bypass_still_refinement(
            true,
            ChromaSubsampling::Yuv420,
            ColorDepth::Bit8,
            Some(&probe),
        ));
    }
}

struct DuplicateVmCapturer {
    frame: CapturedFrame,
    emitted: u32,
}

impl ScreenCapturer for DuplicateVmCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "VM".to_owned(),
            model_name: None,
            is_virtual: false,
            x: 0,
            y: 0,
            scale_percent: 100,
            dpi_scale_percent: 100,
            width: self.frame.width,
            height: self.frame.height,
            refresh_hz: 60,
            is_primary: true,
        }])
    }
    fn select_display(&mut self, _id: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn set_cursor_capture_mode(
        &mut self,
        mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        Ok(mode)
    }
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if self.emitted > 0 {
            std::thread::sleep(Duration::from_millis(35));
        }
        self.emitted += 1;
        Ok(CaptureOutcome::Frame(self.frame.clone()))
    }
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        None
    }
}

struct StubEncoder {
    force_kf: bool,
}

impl VideoEncoder for StubEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }
    fn is_hardware(&self) -> bool {
        false
    }
    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }
    fn request_keyframe(&mut self) {
        self.force_kf = true;
    }
    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = std::mem::take(&mut self.force_kf);
        out.clear();
        out.extend_from_slice(&[0, 0, 0, 1, if is_keyframe { 0x65 } else { 0x41 }, 0xAA]);
        Ok(EncodedPacketMeta {
            is_keyframe,
            is_hdr10: false,
            is_chroma_444: false,
            encode_time_us: 100,
        })
    }
}

#[test]
fn cpu_duplicate_frames_dedup_into_keepalive_and_emit_lossless_still_once() {
    let base_frame = make_bgra_frame(0, 16, 8, 80, [15, 30, 45, 255], 0x33);
    let probe = StillRefinementLinkProbe::new(|| StillRefinementLinkHealth {
        is_direct_p2p: true,
        rtt_ms: 15,
        packet_loss_pct: 0.0,
        backpressured: false,
        target_bitrate_kbps: 8_000,
    });
    let runner = HostMediaRunner::spawn(
        Box::new(DuplicateVmCapturer {
            frame: base_frame,
            emitted: 0,
        }),
        Box::new(StubEncoder { force_kf: true }),
        HostMediaConfig {
            target_fps: 30,
            keepalive_interval: Duration::from_millis(650),
            ..HostMediaConfig::default()
        }
        .with_still_refinement(true, probe),
        None,
    )
    .expect("spawn host runner");

    let start = Instant::now();
    let mut still_packets = Vec::new();
    let mut saw_keepalive = false;
    while start.elapsed() < Duration::from_millis(1200) {
        if let Ok(pkt) = runner
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(40))
        {
            let flags = pkt.header.frame_flags().unwrap();
            if flags.is_lossless_still() {
                still_packets.push(pkt);
            } else if flags.is_still_keepalive() {
                saw_keepalive = true;
            }
        }
    }
    let stats = runner.stats();
    assert!(
        stats.unchanged_polls >= 5,
        "重复 VM 帧必须被去重计入 unchanged_polls，实际 {}",
        stats.unchanged_polls
    );
    assert!(
        saw_keepalive,
        "重复 VM 帧去重后必须能够收敛进入 STILL_KEEPALIVE"
    );
    assert_eq!(
        still_packets.len(),
        1,
        "每次动转静满 400ms 必须且仅发送 1 帧 LOSSLESS_STILL"
    );
    assert!(
        !still_packets[0]
            .header
            .frame_flags()
            .unwrap()
            .is_key_frame()
    );
    assert_eq!(
        still_packets[0].header.codec_kind().unwrap(),
        VideoCodecKind::H264
    );
    assert_eq!(
        still_packets[0].payload[0],
        LOSSLESS_STILL_SUBFORMAT_RGB24_PNG
    );
}

#[test]
fn unnegotiated_host_emits_zero_lossless_still_packets() {
    let base_frame = make_bgra_frame(0, 16, 8, 64, [20, 40, 60, 255], 0);
    let runner = HostMediaRunner::spawn(
        Box::new(DuplicateVmCapturer {
            frame: base_frame,
            emitted: 0,
        }),
        Box::new(StubEncoder { force_kf: true }),
        HostMediaConfig {
            target_fps: 30,
            keepalive_interval: Duration::from_millis(650),
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("spawn host runner");

    let start = Instant::now();
    let mut still_count = 0usize;
    while start.elapsed() < Duration::from_millis(650) {
        if let Ok(pkt) = runner
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(30))
            && pkt.header.frame_flags().unwrap().is_lossless_still()
        {
            still_count += 1;
        }
    }
    assert_eq!(still_count, 0, "未协商 FEAT_STILL_REFINEMENT 时必须零补帧");
}

#[test]
fn late_still_refinement_flag_enables_emission_after_spawn() {
    let base_frame = make_bgra_frame(0, 16, 8, 80, [18, 36, 54, 255], 0x44);
    let enabled_flag = Arc::new(AtomicBool::new(false));
    let probe = StillRefinementLinkProbe::new(|| StillRefinementLinkHealth {
        is_direct_p2p: true,
        rtt_ms: 10,
        packet_loss_pct: 0.0,
        backpressured: false,
        target_bitrate_kbps: 8_000,
    });
    let runner = HostMediaRunner::spawn(
        Box::new(DuplicateVmCapturer {
            frame: base_frame,
            emitted: 0,
        }),
        Box::new(StubEncoder { force_kf: true }),
        HostMediaConfig {
            target_fps: 30,
            keepalive_interval: Duration::from_millis(900),
            ..HostMediaConfig::default()
        }
        .with_still_refinement_flag(Arc::clone(&enabled_flag), probe),
        None,
    )
    .expect("spawn host runner");

    // 模拟握手后尚未收到 `PeerCapabilitiesExt`：前 500ms 必须零补帧。
    let phase1 = Instant::now();
    let mut still_before = 0usize;
    while phase1.elapsed() < Duration::from_millis(500) {
        if let Ok(pkt) = runner
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(30))
            && pkt.header.frame_flags().unwrap().is_lossless_still()
        {
            still_before += 1;
        }
    }
    assert_eq!(still_before, 0, "迟到能力到达前必须零补帧");

    // 模拟 `handle_peer_capabilities` 动态置位：无需重启运行器即刻发出 1 帧补帧。
    enabled_flag.store(true, Ordering::Release);
    let phase2 = Instant::now();
    let mut still_after = 0usize;
    while phase2.elapsed() < Duration::from_millis(400) {
        if let Ok(pkt) = runner
            .encoded_receiver()
            .recv_timeout(Duration::from_millis(30))
            && pkt.header.frame_flags().unwrap().is_lossless_still()
        {
            still_after += 1;
        }
    }
    assert_eq!(
        still_after, 1,
        "动态置位 FEAT_STILL_REFINEMENT 后必须补发 1 帧"
    );
}

struct StubDecoder {
    rebuilt: Arc<Mutex<Vec<u8>>>,
    queue: Arc<Mutex<VecDeque<[u8; 4]>>>,
}

impl VideoDecoder for StubDecoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }
    fn is_hardware(&self) -> bool {
        true
    }
    fn decode(&mut self, _packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let px = self
            .queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or([1, 2, 3, 255]);
        let _ = &self.rebuilt;
        Ok(Some(DecodedFrame {
            frame_seq: 10,
            width: 4,
            height: 4,
            stride: 16,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1,
            decode_time_us: 100,
            data: px.repeat(16),
        }))
    }
    fn flush(&mut self) {}
}

#[test]
fn viewer_bypasses_hw_decoder_for_lossless_still_and_enforces_monotonic_watermark() {
    let rebuild_called = Arc::new(AtomicBool::new(false));
    let rebuild_flag = Arc::clone(&rebuild_called);
    let runner = ViewerMediaRunner::spawn_with_rebuilder(
        Box::new(StubDecoder {
            rebuilt: Arc::new(Mutex::new(Vec::new())),
            queue: Arc::new(Mutex::new(VecDeque::from([[10, 10, 10, 255]]))),
        }),
        8,
        None,
        Box::new(move |_codec, _hw| {
            rebuild_flag.store(true, Ordering::SeqCst);
            Err(AppError::Media("不得重建解码器".to_owned()))
        }),
    )
    .expect("spawn viewer runner");

    let slot = runner.latest_frame_slot();

    // 1. 先解码并呈现常规视频帧 seq = 10。
    let motion_10 = EncodedFrame {
        header: VideoFrameHeader::new(
            10,
            100,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            6,
        ),
        payload: vec![0, 0, 0, 1, 0x65, 1],
    };
    assert!(runner.try_submit_encoded(motion_10));
    std::thread::sleep(Duration::from_millis(60));
    let stats_after_motion = runner.stats();
    assert_eq!(stats_after_motion.active_codec, Some(VideoCodecKind::H264));
    assert_eq!(
        stats_after_motion.active_chroma,
        Some(ChromaSubsampling::Yuv420)
    );
    assert_eq!(stats_after_motion.decoder_rebuilds, 0);

    // 2. 迟到的旧静帧 seq = 10 必须被单调水位拦截，绝不覆盖运动帧 10。
    let stale_png =
        encode_frame_to_lossless_still_png(&make_bgra_frame(0, 4, 4, 16, [255, 0, 0, 255], 0))
            .unwrap();
    let stale_still = EncodedFrame {
        header: VideoFrameHeader::new(
            10,
            110,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::LOSSLESS_STILL)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            stale_png.len() as u32,
        ),
        payload: stale_png,
    };
    assert!(runner.try_submit_encoded(stale_still));
    std::thread::sleep(Duration::from_millis(60));
    let after_stale = slot.take_latest().expect("槽位仍应保留运动帧 10");
    assert_eq!(&after_stale.data[0..4], &[10, 10, 10, 255]);

    // 3. 合法新静帧 seq = 11 应绕过硬件解码器直接解码呈现在槽位中，不改遥测不重建解码器。
    let fresh_png =
        encode_frame_to_lossless_still_png(&make_bgra_frame(0, 4, 4, 16, [0, 200, 50, 255], 0))
            .unwrap();
    let fresh_still = EncodedFrame {
        header: VideoFrameHeader::new(
            11,
            200,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::LOSSLESS_STILL)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            fresh_png.len() as u32,
        ),
        payload: fresh_png,
    };
    assert!(runner.try_submit_encoded(fresh_still));
    std::thread::sleep(Duration::from_millis(80));
    let after_fresh = slot.take_latest().expect("槽位应包含新无损静帧 11");
    assert_eq!(&after_fresh.data[0..4], &[0, 200, 50, 255]);

    let stats_after_still = runner.stats();
    assert_eq!(stats_after_still.decoder_rebuilds, 0);
    assert_eq!(stats_after_still.active_codec, Some(VideoCodecKind::H264));
    assert_eq!(
        stats_after_still.active_chroma,
        Some(ChromaSubsampling::Yuv420)
    );
    assert!(!rebuild_called.load(Ordering::SeqCst));

    // 4. Flush 清零单调水位后，较小编号 seq = 1 的新静帧应能正常解码呈现。
    runner.request_flush();
    std::thread::sleep(Duration::from_millis(40));
    let post_flush_png =
        encode_frame_to_lossless_still_png(&make_bgra_frame(0, 4, 4, 16, [50, 80, 220, 255], 0))
            .unwrap();
    let post_flush_still = EncodedFrame {
        header: VideoFrameHeader::new(
            1,
            300,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::LOSSLESS_STILL)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            post_flush_png.len() as u32,
        ),
        payload: post_flush_png,
    };
    assert!(runner.try_submit_encoded(post_flush_still));
    std::thread::sleep(Duration::from_millis(80));
    let after_flush = slot
        .take_latest()
        .expect("Flush 后水位清零应接收 seq=1 新静帧");
    assert_eq!(&after_flush.data[0..4], &[50, 80, 220, 255]);
}

#[test]
fn encode_lossless_still_bypasses_yuv420_sources() {
    let w = 8u32;
    let h = 4u32;
    let nv12 = CapturedFrame {
        display_id: 0,
        width: w,
        height: h,
        stride: w,
        pixel_format: PixelFormat::Nv12,
        capture_timestamp_us: 1,
        dirty_rects: Vec::new(),
        data: vec![128u8; (w * h * 3 / 2) as usize],
        cursor: None,
    };
    let i420 = CapturedFrame {
        pixel_format: PixelFormat::I420,
        ..nv12.clone()
    };
    assert!(
        encode_frame_to_lossless_still_png(&nv12).is_none(),
        "NV12 4:2:0 源不得伪上采样为 LOSSLESS_STILL"
    );
    assert!(
        encode_frame_to_lossless_still_png(&i420).is_none(),
        "I420 4:2:0 源不得伪上采样为 LOSSLESS_STILL"
    );
}

#[test]
fn still_keepalive_does_not_overwrite_active_lossless_still_until_motion_frame() {
    let decoded_queue = Arc::new(Mutex::new(VecDeque::from([
        [10, 10, 10, 255],
        [20, 20, 20, 255],
        [30, 30, 30, 255],
    ])));
    let pool = nndesk_media::FrameBufferPool::new(4, 1024 * 1024);
    let runner = ViewerMediaRunner::spawn_with_rebuilder(
        Box::new(StubDecoder {
            rebuilt: Arc::new(Mutex::new(Vec::new())),
            queue: decoded_queue,
        }),
        8,
        Some(pool),
        Box::new(|_codec, _hw| Err(AppError::Media("不得重建解码器".to_owned()))),
    )
    .expect("spawn viewer runner");
    let slot = runner.latest_frame_slot();

    // 1. 呈现初始运动帧 seq = 1。
    let motion_1 = EncodedFrame {
        header: VideoFrameHeader::new(
            1,
            100,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::KEY_FRAME)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            6,
        ),
        payload: vec![0, 0, 0, 1, 0x65, 1],
    };
    assert!(runner.try_submit_encoded(motion_1));
    std::thread::sleep(Duration::from_millis(50));
    let _ = slot.take_latest().expect("初始运动帧应呈现");

    // 2. 呈现无损静帧 seq = 2（绿色 [0, 200, 50, 255]）。
    let still_png =
        encode_frame_to_lossless_still_png(&make_bgra_frame(0, 4, 4, 16, [0, 200, 50, 255], 0))
            .unwrap();
    let still_2 = EncodedFrame {
        header: VideoFrameHeader::new(
            2,
            200,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::LOSSLESS_STILL)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            still_png.len() as u32,
        ),
        payload: still_png,
    };
    assert!(runner.try_submit_encoded(still_2));
    std::thread::sleep(Duration::from_millis(50));

    // 3. 紧随其后的同分辨率 STILL_KEEPALIVE seq = 3 必须被解码以维持 DPB 但不得覆盖 slot 中的无损静帧。
    let before_keepalive = runner.stats().decoded_frames;
    let keepalive_3 = EncodedFrame {
        header: VideoFrameHeader::new(
            3,
            650,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty()
                .with(FrameFlags::STILL_KEEPALIVE)
                .with(FrameFlags::END_OF_ACCESS_UNIT),
            6,
        ),
        payload: vec![0, 0, 0, 1, 0x41, 2],
    };
    assert!(runner.try_submit_encoded(keepalive_3));
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        runner.stats().decoded_frames > before_keepalive,
        "STILL_KEEPALIVE 仍应正常解码以保持 DPB 预热"
    );
    let retained = slot.take_latest().expect("槽位应保留无损静帧 2");
    assert_eq!(&retained.data[0..4], &[0, 200, 50, 255]);

    // 4. 随后收到常规非保活运动帧 seq = 4 时必须解除保护并正常呈现新画面。
    let motion_4 = EncodedFrame {
        header: VideoFrameHeader::new(
            4,
            900,
            0,
            WireVideoCodec::H264,
            FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT),
            6,
        ),
        payload: vec![0, 0, 0, 1, 0x41, 3],
    };
    assert!(runner.try_submit_encoded(motion_4));
    std::thread::sleep(Duration::from_millis(50));
    let motion_frame = slot.take_latest().expect("常规运动帧 4 应覆盖旧无损静帧");
    assert_eq!(&motion_frame.data[0..4], &[30, 30, 30, 255]);
}
