//! `nndesk-media` 集成测试共享轻量替身（`StubVideoEncoder` / `IdleCapturer` / `StubVideoDecoder`）。
//!
//! 设计原因：收敛散落在 `host_media/` 与 `viewer_media/` 多个测试文件中的重复 `DummyEncoder` /
//! `NoopEncoder` / `FakeEncoder` / `StubEncoder` / `StubCpuDecoder` 等样板桩，保持单处真值。
//! 因 `Cargo.toml` 不在本次改动范围内，暂置于测试支持模块内而非新增跨 crate dev-dep。
//!
//! @author kongweiguang

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nndesk_application::{
    AppError,
    ports::media::{
        CaptureOutcome, CapturedFrame, DecodedFrame, DisplayInfo, EncodedFrame, EncodedPacketMeta,
        EncoderConfig, H264ProfileHint, PixelFormat, ScreenCapturer, VideoDecoder, VideoEncoder,
    },
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

/// 可配置的轻量 `VideoEncoder` 测试桩：覆盖固定关键帧、IDR 请求响应与格式/档次记录。
pub(crate) struct StubVideoEncoder {
    codec: VideoCodecKind,
    hardware: bool,
    force_kf: bool,
    always_keyframe: bool,
    encode_time_us: u32,
    trailing_byte: Option<u8>,
    pub(crate) profile_hint: Option<H264ProfileHint>,
    pub(crate) config: Option<EncoderConfig>,
}

impl StubVideoEncoder {
    /// 创建始终输出 H.264 软编关键帧的最小编码器桩。
    pub(crate) fn h264_sw() -> Self {
        Self::new(VideoCodecKind::H264, false, true, 100)
    }

    /// 创建指定编码标准与硬/软属性的编码器桩。
    pub(crate) fn new(
        codec: VideoCodecKind,
        hardware: bool,
        always_keyframe: bool,
        encode_time_us: u32,
    ) -> Self {
        Self {
            codec,
            hardware,
            force_kf: false,
            always_keyframe,
            encode_time_us,
            trailing_byte: None,
            profile_hint: None,
            config: None,
        }
    }

    /// 设置初始关键帧强制标记（供依赖首帧 IDR 的管线回归测试使用）。
    pub(crate) fn with_force_kf(mut self, force_kf: bool) -> Self {
        self.force_kf = force_kf;
        self
    }

    /// 为模拟码流追加可选尾字节（如 `still_refinement` 使用的 `0xAA` 载荷标记）。
    pub(crate) fn with_trailing_byte(mut self, byte: u8) -> Self {
        self.trailing_byte = Some(byte);
        self
    }

    /// 绑定初始编码配置与 H.264 档次提示（用于回退与选型回归测试）。
    pub(crate) fn with_config_and_hint(
        mut self,
        config: EncoderConfig,
        profile_hint: H264ProfileHint,
    ) -> Self {
        self.config = Some(config);
        self.profile_hint = Some(profile_hint);
        self
    }
}

impl VideoEncoder for StubVideoEncoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.config = Some(cfg.clone());
        Ok(())
    }

    fn set_h264_profile_hint(&mut self, hint: H264ProfileHint) {
        self.profile_hint = Some(hint);
    }

    fn request_keyframe(&mut self) {
        self.force_kf = true;
    }

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = self.always_keyframe || std::mem::take(&mut self.force_kf);
        out.clear();
        out.extend_from_slice(&[0, 0, 0, 1, if is_keyframe { 0x65 } else { 0x41 }]);
        if let Some(byte) = self.trailing_byte {
            out.push(byte);
        }
        let (is_hdr10, is_chroma_444) = match (&self.config, self.codec != VideoCodecKind::H264) {
            (Some(cfg), true) => (
                cfg.color_depth == ColorDepth::Bit10,
                cfg.chroma == ChromaSubsampling::Yuv444,
            ),
            _ => (false, false),
        };
        Ok(EncodedPacketMeta {
            is_keyframe,
            is_hdr10,
            is_chroma_444,
            encode_time_us: self.encode_time_us,
        })
    }
}

/// 始终返回 `Unchanged` 的空闲采集器桩：用于验证后端标签、线程生命周期与无新帧路径。
pub(crate) struct IdleCapturer {
    label: Option<&'static str>,
    sleep: Duration,
}

impl IdleCapturer {
    /// 创建带可选后端标签与单次休眠时长的空闲采集器桩。
    pub(crate) fn new(label: Option<&'static str>, sleep: Duration) -> Self {
        Self { label, sleep }
    }
}

impl ScreenCapturer for IdleCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        if !self.sleep.is_zero() {
            thread::sleep(self.sleep);
        }
        Ok(CaptureOutcome::Unchanged)
    }

    fn backend_label(&self) -> Option<&'static str> {
        self.label
    }
}

/// 可配置的轻量 `VideoDecoder` 测试桩：支持注入解码失败、固定像素填充与 `flush()` 计数。
pub(crate) struct StubVideoDecoder {
    codec: VideoCodecKind,
    hardware: bool,
    width: u32,
    height: u32,
    fill_byte: u8,
    fail_decode: bool,
    flushes: Option<Arc<AtomicUsize>>,
}

impl StubVideoDecoder {
    /// 创建返回固定尺寸纯色 BGRA 帧的最小解码器桩。
    pub(crate) fn solid(
        codec: VideoCodecKind,
        hardware: bool,
        width: u32,
        height: u32,
        fill_byte: u8,
    ) -> Self {
        Self {
            codec,
            hardware,
            width,
            height,
            fill_byte,
            fail_decode: false,
            flushes: None,
        }
    }

    /// 创建可注入失败并记录 `flush()` 调用次数的解码器桩。
    pub(crate) fn scripted(
        codec: VideoCodecKind,
        hardware: bool,
        fail_decode: bool,
        flushes: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            codec,
            hardware,
            width: 64,
            height: 64,
            fill_byte: 0,
            fail_decode,
            flushes: Some(flushes),
        }
    }
}

impl VideoDecoder for StubVideoDecoder {
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn flush(&mut self) {
        if let Some(counter) = &self.flushes {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        if self.fail_decode {
            return Err(AppError::Media("simulated decoder failure".to_owned()));
        }
        let stride = self.width * 4;
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            width: self.width,
            height: self.height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: 90,
            data: vec![self.fill_byte; (stride as usize) * (self.height as usize)],
        }))
    }
}

/// 确保全局静态护盾状态在每次测试退出（含 panic）后可靠复位，避免同进程跨用例污染。
#[cfg(feature = "desktop")]
pub(crate) struct GuardResetOnDrop;

#[cfg(feature = "desktop")]
impl Drop for GuardResetOnDrop {
    fn drop(&mut self) {
        nndesk_media::set_hardware_codec_disabled_by_cli(false);
        nndesk_media::set_hardware_codec_user_enabled(true);
        nndesk_media::set_hardware_codec_driver_fault(None);
        nndesk_media::clear_hardware_codec_probe_unavailable();
        nndesk_media::set_guard_state_snapshot(
            nndesk_media::HardwareCodecGuardState::SoftwareOnlyNoHardware,
        );
    }
}

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// 进程与序号隔离的临时目录守卫：在 `Drop` 时自动清理测试产物。
pub(crate) struct TempTestDir(pub(crate) PathBuf);

impl TempTestDir {
    /// 创建带指定前缀的唯一临时测试目录。
    pub(crate) fn create(prefix: &str) -> Self {
        let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("{prefix}_{}_{}_{}", std::process::id(), seq, nanos));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self(path)
    }

    /// 返回临时目录路径。
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
