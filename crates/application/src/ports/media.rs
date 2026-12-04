//! 媒体与输入输出端口 Trait：屏幕采集、硬软视频编解码、音频采集播放、键鼠注入与虚拟显示器。
//!
//! @author kongweiguang

use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};
use nndesk_protocol::{CursorShapeUpdate, ReliableInputEvent, VideoFrameHeader};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

/// 本机可采集显示器信息。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u16,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
    pub is_virtual: bool,
    pub scale_percent: u16,
}

/// 采集与解码帧的像素存储格式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8,
    Nv12,
    P010,
    Yuv444,
    I420,
}

/// 屏幕变化脏区矩形（供部分更新编码与渲染优化）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// 采集侧最新光标元信息，用于 0ms 本地硬件光标叠加。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CursorInfo {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_update: Option<CursorShapeUpdate>,
}

/// 单帧屏幕采集结果（CPU 缓冲区或 GPU 句柄索引由具体适配层承载）。
#[derive(Clone, Debug)]
pub struct CapturedFrame {
    pub display_id: u16,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: PixelFormat,
    pub capture_timestamp_us: u64,
    pub dirty_rects: Vec<DirtyRect>,
    pub data: Vec<u8>,
    pub cursor: Option<CursorInfo>,
}

/// 非阻塞/短超时抓取屏幕的三种显式结果，静态画面返回 `Unchanged` 以实现 0-1fps 节能。
#[derive(Clone, Debug)]
pub enum CaptureOutcome {
    Frame(CapturedFrame),
    Unchanged,
    /// DXGI 遇到安全桌面/UAC/分辨率切换等导致桌面句柄失效，提示管线立即重建采集器。
    AccessLost,
}

/// 视频编码器热重配参数。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub bitrate_kbps: u32,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub intra_refresh: bool,
}

/// H.264 编码档次协商提示：当对端仅具备 OpenH264 软解等受限解码器时切换 `ConstrainedBaseline`，
/// 自动避开 High Profile 8x8 DCT / CABAC 等不兼容特性。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum H264ProfileHint {
    #[default]
    High,
    ConstrainedBaseline,
}

/// 单帧编码完成后的元数据摘要。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedPacketMeta {
    pub is_keyframe: bool,
    pub encode_time_us: u32,
    pub is_hdr10: bool,
    pub is_chroma_444: bool,
}

/// 送往解码器的单帧编码数据包。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedFrame {
    pub header: VideoFrameHeader,
    pub payload: Vec<u8>,
}

/// 解码器输出的可呈现帧。
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub decode_time_us: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixel_format: PixelFormat,
    pub data: Vec<u8>,
}

/// PCM / Opus 音频帧载体。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioFrame {
    pub seq: u32,
    pub timestamp_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_ms: u8,
    pub payload: Vec<u8>,
}

/// 虚拟显示器（超级屏）创建规格。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplaySpec {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub make_primary: bool,
}

/// 已激活虚拟显示器的还原句柄，用于会话结束或崩溃看门狗精确恢复物理拓扑。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplayHandle {
    pub display_id: u16,
    pub token: String,
}

/// 屏幕采集端口（DXGI Desktop Duplication / WGC 等实现）。
pub trait ScreenCapturer: Send {
    /// 枚举当前主机所有物理与虚拟显示器。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError>;

    /// 切换目标采集显示器，热切换后下一帧应触发 IDR 同步。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError>;

    /// 非阻塞或带短超时抓取下一帧；无画面变化返回 `Ok(CaptureOutcome::Unchanged)` 以触发 0fps 节能。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError>;

    /// 拉取在 `Unchanged` 仅光标变化周期中缓存的最新光标形状更新，避免静态桌面上光标形状冻结不刷新。
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        None
    }
}

/// 视频编码器策略端口（Windows MF MFT / Native NVENC / OpenH264 等实现）。
pub trait VideoEncoder: Send {
    /// 返回编码器对应的视频标准类型。
    fn kind(&self) -> VideoCodecKind;

    /// 返回当前编码器是否运行在 GPU 硬件加速路径。
    fn is_hardware(&self) -> bool;

    /// 热更新分辨率、帧率、码率或色度配置，尽可能不中断既有会话。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError>;

    /// 根据对端解码能力动态提示 H.264 档次约束（默认空实现以保持非 H.264 及轻量实现零负担）。
    fn set_h264_profile_hint(&mut self, _hint: H264ProfileHint) {}

    /// 标记下一帧强制输出带 SPS/PPS 的 IDR 关键帧，用于丢包恢复或切屏同步。
    fn request_keyframe(&mut self);

    /// 将单帧采集画面编码并写入调用方复用的 `out` 缓冲区，返回耗时与关键帧元数据。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError>;
}

/// 视频解码器策略端口（D3D11VA / VideoToolbox / VA-API / OpenH264 软解兜底）。
pub trait VideoDecoder: Send {
    /// 返回解码器支持的视频标准类型。
    fn kind(&self) -> VideoCodecKind;

    /// 返回当前解码器是否运行在硬件加速路径。
    fn is_hardware(&self) -> bool;

    /// 解码单个视频帧；若当前输入为参考帧尚未齐备可返回 `Ok(None)`。
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError>;

    /// 清空解码器内部参考帧缓冲，用于切屏或断线重连后立即接受新 IDR。
    fn flush(&mut self);

    /// 消费一次底层解码器（如 macOS VideoToolbox）内部上报的急需 IDR 关键帧恢复信号。
    fn take_idr_request(&mut self) -> bool {
        false
    }
}

/// 被控端系统音频采集端口（WASAPI Loopback 等）。
pub trait AudioCapturer: Send {
    /// 返回采样率（典型为 48000 Hz）。
    fn sample_rate(&self) -> u32;

    /// 返回声道数（典型为 2）。
    fn channels(&self) -> u8;

    /// 抓取下一帧音频，超时无数据时返回 `Ok(None)`。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError>;
}

/// 主控端低延迟音频播放端口（Opus 解码 + cpal 播放）。
pub trait AudioPlayer: Send {
    /// 提交一帧待播放音频。
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError>;

    /// 开关本地静音而不销毁音频设备。
    fn set_muted(&mut self, muted: bool);

    /// 设置播放音量（`0.0..=1.0`）。
    fn set_volume(&mut self, volume: f32);
}

/// 被控端键鼠事件注入端口（SendInput 扫描码 + Unicode + Raw 相对鼠标）。
pub trait InputInjector: Send {
    /// 注入可靠通道送达的按键、点击、滚轮、Unicode 或修饰键全释放事件。
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError>;

    /// 注入桌面模式下的归一化绝对鼠标移动。
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError>;

    /// 注入游戏锁鼠模式下的未加速相对位移增量。
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError>;

    /// 热更新被控端显示器拓扑（切屏、DPI 变更、虚拟显示器激活或物理恢复后同步坐标映射基准）。
    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}

    /// 强制释放所有可能卡住的修饰键（Shift/Ctrl/Alt/Win）。
    fn release_all_modifiers(&mut self) -> Result<(), AppError>;
}

/// 虚拟显示器（超级屏）生命周期管理端口，强制要求异常退出也可全量还原物理显示器拓扑。
pub trait VirtualDisplayPort: Send + Sync {
    /// 按客户端请求创建或激活虚拟显示器。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError>;

    /// 还原指定虚拟显示器句柄并恢复原物理主屏拓扑。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError>;

    /// 紧急全量还原所有由 NNDesk 创建的虚拟显示器，防止异常断开导致用户物理屏黑屏。
    fn restore_all(&self) -> Result<(), AppError>;
}
