//! 主控端解码、编解码探测、色彩转换、帧缓冲池与零拷贝 `DecodedSurface` 统一集成测试入口。
//!
//! 设计原因（P7）：将原 15 个独立 codec/viewer 集成测试可执行文件收敛为单个 `viewer_media_it` 二进制，
//! 大幅降低增量编译与链接开销，同时 100% 保留原有回归用例覆盖。
//!
//! @author kongweiguang

/// 串行化共享进程级硬件护盾/准入全局状态的测试模块（原各自独立二进制，合流后防并发互相污染）。
pub(crate) static GLOBAL_CODEC_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[path = "viewer_media/annex_b_parameter_sets.rs"]
mod annex_b_parameter_sets;
#[path = "viewer_media/codec_probe.rs"]
mod codec_probe;
#[path = "viewer_media/color_conversion.rs"]
mod color_conversion;
#[path = "viewer_media/encode_decode_loopback.rs"]
mod encode_decode_loopback;
#[path = "viewer_media/encoder_bitrate_budget.rs"]
mod encoder_bitrate_budget;
#[path = "viewer_media/encoder_fallback.rs"]
mod encoder_fallback;
#[path = "viewer_media/encoder_runtime_recovery.rs"]
mod encoder_runtime_recovery;
#[path = "viewer_media/frame_pool.rs"]
mod frame_pool;
#[path = "viewer_media/hw_codec_guard_and_isolated_probe.rs"]
mod hw_codec_guard_and_isolated_probe;
#[path = "viewer_media/hw_guard_atomic_replace.rs"]
mod hw_guard_atomic_replace;
#[path = "viewer_media/mac_vt_policy_and_scaling.rs"]
mod mac_vt_policy_and_scaling;
#[path = "viewer_media/native_nvenc_admission.rs"]
mod native_nvenc_admission;
#[path = "viewer_media/platform_hw_codec_support.rs"]
mod platform_hw_codec_support;
#[path = "viewer_media/viewer_codec_resilience.rs"]
mod viewer_codec_resilience;
#[path = "viewer_media/win_hevc_d3d11va_and_lifecycle.rs"]
mod win_hevc_d3d11va_and_lifecycle;

#[cfg(feature = "desktop")]
mod decoded_surface_regression {
    use nndesk_application::ports::media::{DecodedFrame, PixelFormat};
    use nndesk_media::frame_pool::{AtomicLatestFrameSlot, DecodedSurface, FrameBufferPool};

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
        let stats = pool.stats();
        assert_eq!(stats.available, 1);
    }
}
