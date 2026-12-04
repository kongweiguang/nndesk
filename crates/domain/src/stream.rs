//! 串流画质档位、编码格式、色度位深、光标权限模式与端到端实时遥测快照值对象。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::error::DomainError;

/// 视频编解码器类型，按硬件加速优先、通用软解兜底策略协商。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VideoCodecKind {
    H264,
    Hevc,
    Av1,
}

/// 色度抽样格式：`Yuv444` 专治代码与文档小号红蓝字发虚，不支持硬件时优雅回退 `Yuv420`。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ChromaSubsampling {
    Yuv420,
    Yuv444,
}

/// 色彩位深：`Bit10` 用于 HDR10 与高色深画面。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ColorDepth {
    Bit8,
    Bit10,
}

/// 被控端防窥模式：优先采用 `WDA_EXCLUDEFROMCAPTURE` 全屏隐私黑幕（瞬时可逆、不触发 Modern Standby、不阻塞采屏）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PrivacyScreenMode {
    #[default]
    Off,
    /// 在被控端所有物理屏幕上铺设防捕获全屏隐私幕布，物理肉眼见黑幕而远控画面保持流畅。
    BlackoutCurtain,
    /// 尝试关闭被控端物理显示器电源（部分 Modern Standby 机型或远端输入可能唤醒屏幕）。
    MonitorPowerOff,
}

/// 光标交互模式：桌面模式使用 0ms 本地硬件光标叠加，游戏模式锁定并透传相对位移。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CursorMode {
    DesktopLocal,
    GameRelativeLocked,
}

/// 远控会话操作权限级别，`ViewOnly` 强制屏蔽一切远端键鼠注入。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AccessMode {
    FullControl,
    ViewOnly,
}

/// 预设画质档位，映射到推荐帧率、码率上限与色度模式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum QualityPreset {
    UltraHdr,
    OfficeTrueColor,
    Balanced,
    LowLatencyGame,
    Custom,
}

/// 实时网络传输路径类型，用于顶栏信号格与性能 HUD 如实展示。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum TransportPathKind {
    #[default]
    Connecting,
    DirectLan,
    DirectWan,
    Relay,
}

/// 远程桌面串流参数配置，支持运行中热切换且无需断开重连。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamProfile {
    pub quality_preset: QualityPreset,
    pub target_fps: u16,
    pub min_bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub preferred_codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub cursor_mode: CursorMode,
    pub audio_enabled: bool,
    pub clipboard_sync: bool,
}

impl StreamProfile {
    /// 返回默认均衡画质配置（60fps、HEVC 4:2:0 8-bit，最高 45 Mbps），
    /// 为 1440p/4K 局域网直连提供充足清晰度余量，公网/中继仍由 ABR 按链路自动收紧。
    pub fn balanced() -> Self {
        Self {
            quality_preset: QualityPreset::Balanced,
            target_fps: 60,
            min_bitrate_kbps: 2_000,
            max_bitrate_kbps: 45_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// 返回超清办公真彩配置（60fps、HEVC 4:4:4），消除代码编辑器与文档小字色度模糊。
    pub fn office_true_color() -> Self {
        Self {
            quality_preset: QualityPreset::OfficeTrueColor,
            target_fps: 60,
            min_bitrate_kbps: 4_000,
            max_bitrate_kbps: 50_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv444,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// 返回高刷游戏低延迟配置（144fps、游戏相对锁鼠、高码率上限）。
    pub fn high_refresh_game() -> Self {
        Self {
            quality_preset: QualityPreset::LowLatencyGame,
            target_fps: 144,
            min_bitrate_kbps: 8_000,
            max_bitrate_kbps: 120_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit8,
            cursor_mode: CursorMode::GameRelativeLocked,
            audio_enabled: true,
            clipboard_sync: false,
        }
    }

    /// 返回原画 10-bit HDR 配置，在支持的 GPU 上启用 P010 / HDR10 管线。
    pub fn ultra_hdr() -> Self {
        Self {
            quality_preset: QualityPreset::UltraHdr,
            target_fps: 120,
            min_bitrate_kbps: 10_000,
            max_bitrate_kbps: 150_000,
            preferred_codec: VideoCodecKind::Hevc,
            chroma: ChromaSubsampling::Yuv420,
            color_depth: ColorDepth::Bit10,
            cursor_mode: CursorMode::DesktopLocal,
            audio_enabled: true,
            clipboard_sync: true,
        }
    }

    /// 校验帧率与码率区间合法，避免把非法参数直接交给硬件编码器导致初始化失败。
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.target_fps == 0 || self.target_fps > 240 {
            return Err(DomainError::invalid_argument(
                "target_fps",
                "目标帧率必须在 1 到 240 Hz 之间",
            ));
        }
        if self.min_bitrate_kbps < 256 {
            return Err(DomainError::invalid_argument(
                "min_bitrate_kbps",
                "最低码率不能低于 256 kbps",
            ));
        }
        if self.max_bitrate_kbps < self.min_bitrate_kbps {
            return Err(DomainError::invalid_argument(
                "max_bitrate_kbps",
                "最高码率不能低于最低码率",
            ));
        }
        if self.max_bitrate_kbps > 250_000 {
            return Err(DomainError::invalid_argument(
                "max_bitrate_kbps",
                "最高码率不能超过 250000 kbps",
            ));
        }
        Ok(())
    }
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self::balanced()
    }
}

/// 端到端实时遥测快照，直接驱动会话顶栏信号格与性能监控 HUD。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub path_kind: TransportPathKind,
    pub rtt_ms: u32,
    pub encode_ms: f32,
    pub decode_ms: f32,
    pub e2e_est_ms: u32,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub packet_loss_pct: f32,
    pub width: u32,
    pub height: u32,
    pub codec: Option<VideoCodecKind>,
    pub hw_accelerated: bool,
    pub chroma: Option<ChromaSubsampling>,
}
