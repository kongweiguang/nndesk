//! 媒体与输入输出端口 Trait：屏幕采集、硬软视频编解码、音频采集播放、键鼠注入与多槽位虚拟显示器。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_proto::{ChromaSubsampling, ColorDepth, CursorCaptureMode, VirtualDisplayMode};
use nndesk_proto::{CursorBitmap, CursorShapeUpdate, DisplayDescriptor, VideoFrameHeader};
use serde::{Deserialize, Serialize};

/// 本机可采集物理或虚拟显示器信息（包含 EDID 真实显示器型号与系统 DPI 缩放百分比）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u16,
    pub name: String,
    #[serde(default)]
    pub model_name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub x: i32,
    pub y: i32,
    pub is_primary: bool,
    pub is_virtual: bool,
    pub scale_percent: u16,
    #[serde(default)]
    pub dpi_scale_percent: u16,
}

impl Default for DisplayInfo {
    fn default() -> Self {
        Self {
            id: 0,
            name: "显示屏 1".to_owned(),
            model_name: None,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }
    }
}

impl DisplayInfo {
    /// 返回生效的系统 DPI 缩放比例（优先读取 `dpi_scale_percent`，未设置时回退 `scale_percent` 或 `100`）。
    pub fn effective_dpi_scale_percent(&self) -> u16 {
        if self.dpi_scale_percent > 0 {
            self.dpi_scale_percent
        } else if self.scale_percent > 0 {
            self.scale_percent
        } else {
            100
        }
    }

    /// 转换为协议层 `DisplayDescriptor` 以便直接通过 `ControlMessage::DisplayTopology` 广播。
    pub fn to_descriptor(&self) -> DisplayDescriptor {
        let dpi = self.effective_dpi_scale_percent();
        DisplayDescriptor {
            id: self.id,
            name: self.name.clone(),
            model_name: self.model_name.clone(),
            width: self.width,
            height: self.height,
            refresh_hz: self.refresh_hz,
            x: self.x,
            y: self.y,
            is_primary: self.is_primary,
            is_virtual: self.is_virtual,
            scale_percent: if self.scale_percent > 0 {
                self.scale_percent
            } else {
                dpi
            },
            dpi_scale_percent: dpi,
        }
    }

    /// 从协议层 `DisplayDescriptor` 还原应用层 `DisplayInfo`。
    pub fn from_descriptor(desc: &DisplayDescriptor) -> Self {
        let dpi = desc.effective_dpi_scale_percent();
        Self {
            id: desc.id,
            name: desc.name.clone(),
            model_name: desc.model_name.clone(),
            width: desc.width,
            height: desc.height,
            refresh_hz: desc.refresh_hz,
            x: desc.x,
            y: desc.y,
            is_primary: desc.is_primary,
            is_virtual: desc.is_virtual,
            scale_percent: if desc.scale_percent > 0 {
                desc.scale_percent
            } else {
                dpi
            },
            dpi_scale_percent: dpi,
        }
    }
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

/// 将显示器内像素坐标映射到 `0..=65535`，负值、越界及零尺寸均安全夹紧。
///
/// 使用 `extent - 1` 作为分母与现有输入反向映射一致，整数四舍五入避免浮点 DPI 漂移。
pub fn normalize_cursor_coord(coord: i32, extent: u32) -> u16 {
    if extent <= 1 || coord <= 0 {
        return 0;
    }
    let max_coord = extent - 1;
    if coord as u32 >= max_coord {
        return u16::MAX;
    }
    let numerator = coord as u64 * u64::from(u16::MAX) + u64::from(max_coord / 2);
    (numerator / u64::from(max_coord)) as u16
}

/// 新光标管线的零拷贝观测快照；旧 `CursorInfo` 保持原样供既有适配器继续编译。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CursorObservation {
    pub x_norm: u16,
    pub y_norm: u16,
    pub visible: bool,
    pub shape_id: u64,
    pub shape: Option<Arc<CursorBitmap>>,
    /// 仅记录采集侧观察；协商状态变更必须经 `HostCursorCoordinator::commit_capture_mode` 推进 epoch。
    pub capture_mode: Option<CursorCaptureMode>,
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

/// 非阻塞/短超时抓取屏幕的三种显式结果，静态画面返回 `Unchanged` 以进入低频保活态。
#[derive(Clone, Debug)]
pub enum CaptureOutcome {
    Frame(CapturedFrame),
    Unchanged,
    /// DXGI 遇到安全桌面/UAC/分辨率切换等导致桌面句柄失效，提示管线立即重建采集器。
    AccessLost,
}

/// 跨适配器共享自注入标识，使输入钩子也能过滤窗口缩放按键。
pub const NNDESK_INJECTED_EXTRA_INFO: usize = 0x4E4E_4453;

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

/// H.264 编码档次协商提示：当对端仅具备 OpenH264 软解等受限解码器时切换 `ConstrainedBaseline`。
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

/// 真 Opus / PCM 音频帧载体。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioFrame {
    pub seq: u32,
    pub timestamp_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_ms: u8,
    pub payload: Vec<u8>,
}

/// 虚拟显示器（扩展虚拟屏槽位或独占超级屏）创建规格。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplaySpec {
    pub slot: u8,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub make_primary: bool,
    pub mode: VirtualDisplayMode,
}

impl Default for VirtualDisplaySpec {
    fn default() -> Self {
        Self {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            make_primary: false,
            mode: VirtualDisplayMode::Extend,
        }
    }
}

impl VirtualDisplaySpec {
    /// 构造指定槽位（`0..3`）的扩展虚拟显示器规格。
    pub const fn extend(slot: u8, width: u32, height: u32, refresh_hz: u16) -> Self {
        Self {
            slot,
            width,
            height,
            refresh_hz,
            make_primary: false,
            mode: VirtualDisplayMode::Extend,
        }
    }

    /// 构造独占超级屏规格（作为主桌面接管渲染）。
    pub const fn super_screen(width: u32, height: u32, refresh_hz: u16) -> Self {
        Self {
            slot: 0,
            width,
            height,
            refresh_hz,
            make_primary: true,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        }
    }
}

/// 已激活虚拟显示器的还原句柄，携带槽位与工作模式以便单独拔除或崩溃看门狗精确恢复物理拓扑。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplayHandle {
    pub display_id: u16,
    pub slot: u8,
    pub mode: VirtualDisplayMode,
    pub token: String,
}

impl VirtualDisplayHandle {
    /// 使用默认扩展槽位 0 构造虚拟显示器句柄，兼容轻量实现与测试替身。
    pub fn new(display_id: u16, token: impl Into<String>) -> Self {
        Self {
            display_id,
            slot: 0,
            mode: VirtualDisplayMode::Extend,
            token: token.into(),
        }
    }

    /// 按明确槽位与工作模式构造虚拟显示器句柄。
    pub fn with_slot_mode(
        display_id: u16,
        slot: u8,
        mode: VirtualDisplayMode,
        token: impl Into<String>,
    ) -> Self {
        Self {
            display_id,
            slot,
            mode,
            token: token.into(),
        }
    }

    /// 从句柄复合令牌（如 `slot=0;device=\\.\DISPLAY2`）中提取底层显示设备名。
    ///
    /// 设计意图：跨 Windows DXGI/GDI 与 macOS 拓扑刷新时，`display_id` 会随系统活跃输出列表动态重排，
    /// 通过稳定的设备名令牌可在编排层自动对齐真实 `display_id`，防止拔除虚拟屏时出现误报「未找到」。
    pub fn device_name(&self) -> Option<&str> {
        let trimmed = self.token.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(dev) = trimmed
            .split(';')
            .find_map(|segment| segment.trim().strip_prefix("device=").map(str::trim))
        {
            return (!dev.is_empty()).then_some(dev);
        }
        (!trimmed.starts_with("slot=")).then_some(trimmed)
    }
}

mod traits;
pub use traits::{
    AudioCapturer, AudioPlayer, InputInjector, ScreenCapturer, VideoDecoder, VideoEncoder,
    VirtualDisplayPort,
};
