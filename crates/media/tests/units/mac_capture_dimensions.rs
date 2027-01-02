//! 普通 Mac 采集的真实尺寸与实际编码尺寸，复用虚拟屏测试的合成采集器。
//! @author kongweiguang

use super::*;
use nndesk_core::host::auth::fit_dimensions_within_caps;
use nndesk_core::ports::media::{CursorInfo, EncodedPacketMeta, EncoderConfig, VideoEncoder};
use nndesk_proto::{CodecCapabilities, VideoCodecKind};

/// 只在测试里记录实际送入编码器的宽高，独立核对原始屏幕与输出码流的尺寸。
struct SizeProbe;

impl VideoEncoder for SizeProbe {
    /// 复用现有测试编码器的虚拟格式。
    fn kind(&self) -> VideoCodecKind {
        DummyEncoder::h264_sw().kind()
    }

    /// 无需真实硬编或屏幕录制权限。
    fn is_hardware(&self) -> bool {
        false
    }

    /// 配置热更新不改变测试记录的观测来源。
    fn reconfigure(&mut self, _: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    /// 合成帧已全部标记为关键帧，不依赖硬件编码器状态。
    fn request_keyframe(&mut self) {}

    /// 将编码器输入直接写入本地测试包，不发往网络。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let meta = DummyEncoder::h264_sw().encode(frame, out)?;
        out.extend_from_slice(&frame.width.to_be_bytes());
        out.extend_from_slice(&frame.height.to_be_bytes());
        Ok(meta)
    }
}

/// 4K 屏幕协商 1440p 后，监视器元数据仍是 4K，但视频编码器必须收到 1440p 的像素。
#[test]
fn mac_capture_limit_keeps_monitor_size_distinct_from_encoder_input() {
    let capturer = FixedDimCapturer {
        display_id: 1,
        width: 3840,
        height: 2160,
        emitted: Arc::new(AtomicUsize::new(0)),
    };
    let mut runner = HostMediaRunner::spawn(
        Box::new(capturer),
        Box::new(SizeProbe),
        HostMediaConfig {
            initial_display_id: 1,
            mac_capture_limit: Some((2560, 1440)),
            ..HostMediaConfig::default()
        },
        None,
    )
    .unwrap();
    let frame = runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    let observed = runner.captured_display_dimensions();
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(observed, Some((1, 3840, 2160)));
    let data = &frame.payload[5..];
    assert_eq!(u32::from_be_bytes(data[..4].try_into().unwrap()), 2560);
    assert_eq!(u32::from_be_bytes(data[4..].try_into().unwrap()), 1440);
}

const SCREENS: [(u32, u32); 4] = [(1920, 1080), (3840, 2160), (1080, 1920), (3456, 2234)];

/// 在同一个运行器内切换分辨率和方向，避免重建编码器掩盖首屏上限泄漏。
struct SwitchableCapture(FixedDimCapturer);

impl ScreenCapturer for SwitchableCapture {
    /// 上报每个模拟屏幕的真实尺寸，不预先套用视频尺寸。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(SCREENS
            .iter()
            .enumerate()
            .map(|(id, &(w, h))| make_virtual_display(id as u16, "display", 0, 0, w, h))
            .collect())
    }

    /// 每次切屏允许底层合成器再发一帧，严格由运行器的切换命令驱动。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        (self.0.width, self.0.height) = SCREENS[usize::from(display_id)];
        self.0.emitted.store(0, Ordering::Relaxed);
        self.0.select_display(display_id)
    }

    /// 使用普通采集路径和真实的缩放操作，不需要录屏权限。
    fn capture_next(&mut self, timeout: u32) -> Result<CaptureOutcome, AppError> {
        self.0.capture_next(timeout)
    }

    /// 静止画面仅移动鼠标到右下角，模拟采集器单独上报的物理像素坐标。
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        (self.0.emitted.load(Ordering::Relaxed) == 2).then_some(CursorInfo {
            x: self.0.width as i32 - 1,
            y: self.0.height as i32 - 1,
            visible: true,
            shape_update: None,
        })
    }
}

/// 没有新视频帧时，旧版光标通道也必须沿用编码画布的坐标系。
#[test]
fn cursor_only_update_stays_inside_the_scaled_frame() {
    let capturer = SwitchableCapture(FixedDimCapturer {
        display_id: 1,
        width: 3840,
        height: 2160,
        emitted: Arc::new(AtomicUsize::new(0)),
    });
    let mut runner = HostMediaRunner::spawn(
        Box::new(capturer),
        Box::new(SizeProbe),
        HostMediaConfig {
            initial_display_id: 1,
            mac_capture_limit: Some((2560, 1440)),
            ..HostMediaConfig::default()
        },
        None,
    )
    .unwrap();
    let cursor = runner
        .cursor_receiver()
        .recv_timeout(Duration::from_secs(3))
        .unwrap();
    let observed = runner.captured_display_dimensions();
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(observed, Some((1, 3840, 2160)));
    assert_eq!((cursor.x, cursor.y), (2559, 1439));
}

/// 客户端和主机中的较小上限持续生效；首屏实际尺寸不可阻止后续切到更大的屏幕。
#[test]
fn switching_screens_tracks_negotiated_bounds_not_first_screen_size() {
    for (host_limit, peer_limit) in [
        ((3840, 2160), (3840, 2160)),
        ((3840, 2160), (2560, 1440)),
        ((1920, 1080), (3840, 2160)),
    ] {
        let mut host = CodecCapabilities::baseline();
        let mut peer = CodecCapabilities::baseline();
        (host.max_width, host.max_height) = host_limit;
        (peer.max_width, peer.max_height) = peer_limit;
        let max_w = host.max_width.min(peer.max_width);
        let max_h = host.max_height.min(peer.max_height);
        let cfg = HostMediaConfig::default().with_mac_capture_capabilities(&host, &peer);
        let capturer = SwitchableCapture(FixedDimCapturer {
            display_id: 0,
            width: SCREENS[0].0,
            height: SCREENS[0].1,
            emitted: Arc::new(AtomicUsize::new(0)),
        });
        let mut runner =
            HostMediaRunner::spawn(Box::new(capturer), Box::new(SizeProbe), cfg, None).unwrap();
        for (id, (w, h)) in SCREENS.into_iter().enumerate() {
            let id = id as u16;
            if id != 0 {
                assert_eq!(runner.switch_display_confirmed(id).unwrap(), id);
            }
            let frame = runner
                .encoded_receiver()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            assert_eq!(runner.captured_display_dimensions(), Some((id, w, h)));
            let data = &frame.payload[5..];
            let actual = (
                u32::from_be_bytes(data[..4].try_into().unwrap()),
                u32::from_be_bytes(data[4..].try_into().unwrap()),
            );
            assert_eq!(
                actual,
                fit_dimensions_within_caps(w, h, max_w, max_h),
                "屏幕 {id}，双端上限 {host_limit:?}/{peer_limit:?}"
            );
        }
        runner
            .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
            .unwrap();
    }
}
