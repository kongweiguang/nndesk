//! 主控端解码、编解码探测、色彩转换、帧缓冲池与零拷贝 `DecodedSurface` 集成测试子模块集合。
//!
//! @author kongweiguang

mod annex_b_parameter_sets;
mod codec_probe;
mod color_conversion;
mod encode_decode_loopback;
mod encoder_bitrate_budget;
mod encoder_fallback;
mod encoder_runtime_recovery;
mod frame_pool;
mod hw_codec_guard_and_isolated_probe;
mod hw_guard_atomic_replace;
mod mac_vt_policy_and_scaling;
mod native_nvenc_admission;
mod platform_hw_codec_support;
mod viewer_codec_resilience;
#[cfg(feature = "desktop")]
mod win_hevc_d3d11va_and_lifecycle;
#[cfg(all(feature = "desktop", windows))]
mod win_hevc_gpu_support;

#[cfg(feature = "desktop")]
mod decoded_surface_regression {
    use std::time::Duration;

    use nndesk_application::{
        AppError, ShutdownDeadline,
        ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
    };
    use nndesk_domain::VideoCodecKind;
    use nndesk_media::{
        frame_pool::{AtomicLatestFrameSlot, DecodedSurface, FrameBufferPool},
        pipeline::ViewerMediaRunner,
    };
    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

    struct StubCpuDecoder;

    impl VideoDecoder for StubCpuDecoder {
        fn kind(&self) -> VideoCodecKind {
            VideoCodecKind::H264
        }

        fn is_hardware(&self) -> bool {
            false
        }

        fn flush(&mut self) {}

        fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
            Ok(Some(DecodedFrame {
                frame_seq: packet.header.frame_seq,
                width: 8,
                height: 8,
                stride: 32,
                pixel_format: PixelFormat::Bgra8,
                capture_timestamp_us: packet.header.capture_timestamp_us,
                decode_time_us: 120,
                data: vec![0x5A; 8 * 8 * 4],
            }))
        }
    }

    /// 验证 `DecodedSurface::CpuBgra` 回退路径保留完整元数据并可无泄漏回收像素缓冲。
    #[test]
    fn cpu_bgra_decoded_surface_recycles_buffer() {
        let pool = FrameBufferPool::new(2, 1024 * 1024);
        let mut buf = pool.acquire_sized(16 * 16 * 4);
        buf[0] = 0xAB;
        let frame = DecodedFrame {
            frame_seq: 42,
            capture_timestamp_us: 123_456,
            decode_time_us: 900,
            width: 16,
            height: 16,
            stride: 64,
            pixel_format: PixelFormat::Bgra8,
            data: buf.into_vec(),
        };
        let surface = DecodedSurface::CpuBgra(frame);
        assert_eq!(surface.frame_seq(), 42);
        assert_eq!(surface.width(), 16);
        assert_eq!(surface.height(), 16);
        assert_eq!(surface.decode_time_us(), 900);
        assert!(!surface.is_gpu_surface());

        let slot = AtomicLatestFrameSlot::<DecodedSurface>::new();
        assert!(slot.push(surface).is_none());
        let popped = slot.take_latest();
        assert!(popped.is_some());
        if let Some(item) = popped
            && let Some(raw) = item.into_recyclable_cpu_buf()
        {
            assert_eq!(raw[0], 0xAB);
            pool.recycle(raw);
        }
        assert_eq!(pool.stats().available, 1);
    }

    /// 验证 `ViewerMediaRunner::latest_surface_slot()` 零拷贝直投 `DecodedSurface::CpuBgra` 且 flush/shutdown 正确清理关闭。
    #[test]
    fn viewer_runner_latest_surface_slot_delivers_and_closes() {
        let mut runner =
            ViewerMediaRunner::spawn(Box::new(StubCpuDecoder), 8, None).expect("spawn runner");
        let surface_slot = runner.latest_surface_slot();
        let pkt = EncodedFrame {
            header: VideoFrameHeader::new(
                7,
                1_000,
                0,
                WireVideoCodec::H264,
                FrameFlags::empty()
                    .with(FrameFlags::KEY_FRAME)
                    .with(FrameFlags::END_OF_ACCESS_UNIT),
                5,
            ),
            payload: vec![0, 0, 0, 1, 0x65],
        };
        assert!(runner.try_submit_encoded(pkt));
        let surface = surface_slot
            .wait_latest(Duration::from_secs(2))
            .expect("surface delivered");
        assert_eq!(surface.frame_seq(), 7);
        assert_eq!((surface.width(), surface.height()), (8, 8));
        assert!(!surface.is_gpu_surface());
        assert!(runner.latest_frame_slot().take_latest().is_none());

        runner.request_flush();
        assert!(surface_slot.take_latest().is_none());
        runner
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .expect("shutdown");
        assert!(surface_slot.is_closed());
    }
}
