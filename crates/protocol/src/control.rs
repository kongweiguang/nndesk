//! Plane 0 最高优可靠控制流消息定义与长度前缀 `postcard` 编解码。
//!
//! @author kongweiguang

use nndesk_domain::{
    AccessMode, ChromaSubsampling, ColorDepth, DeviceOs, PrivacyScreenMode, StreamProfile,
    VideoCodecKind,
};
use serde::{Deserialize, Serialize};

use crate::{error::ProtocolError, input::ReliableInputEvent};

/// Plane 0 单条控制帧长度上限（4 MiB），足以覆盖大图剪贴板与光标图像同时防止 OOM。
pub const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
const LENGTH_PREFIX_BYTES: usize = 4;

/// 远控会话支持的鉴权方式。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AuthMethod {
    TemporaryPin,
    UnattendedPassword,
    TrustedPeerKey,
}

/// 编解码与显示能力声明，用于建链时求交集与 4:4:4 / HDR10 / H.264 Profile 优雅降级。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodecCapabilities {
    pub supported_codecs: Vec<VideoCodecKind>,
    pub supports_yuv444: bool,
    pub supports_hdr10: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u16,
    pub supports_virtual_display: bool,
    pub supports_opus_audio: bool,
    /// 对端仅具备 OpenH264 软解等受限解码器时置 `true`，指示编码端自动回落 Constrained Baseline（避开 High Profile 8x8 DCT）。
    pub prefers_constrained_baseline: bool,
}

impl CodecCapabilities {
    /// 返回通用基线能力（H.264/HEVC 4:2:0 8-bit 1080p60），用于默认构建与测试基准。
    pub fn baseline() -> Self {
        Self {
            supported_codecs: vec![VideoCodecKind::Hevc, VideoCodecKind::H264],
            supports_yuv444: false,
            supports_hdr10: false,
            max_width: 1920,
            max_height: 1080,
            max_fps: 60,
            supports_virtual_display: false,
            supports_opus_audio: true,
            prefers_constrained_baseline: false,
        }
    }
}

/// 被控端操作系统平台能力与缺失权限声明，供主控端按真实能力控制工具栏与权限提示。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostPlatformCapabilities {
    pub supports_privacy_screen: bool,
    pub supports_lock_input: bool,
    pub supports_host_mute: bool,
    pub supports_virtual_display: bool,
    pub supports_ctrl_alt_del: bool,
    pub supports_system_audio: bool,
    pub supports_clipboard: bool,
    #[serde(default)]
    pub supports_mic_passthrough: bool,
    #[serde(default)]
    pub supports_display_mode_switch: bool,
    #[serde(default)]
    pub supports_display_scale_switch: bool,
    #[serde(default)]
    pub supports_quick_launch: bool,
    pub missing_permissions: Vec<String>,
}

/// 远端显示器支持的可选分辨率与刷新率档位描述。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct DisplayModeDescriptor {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
}

/// 被控端可快速启动的已安装桌面应用描述。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InstalledAppDescriptor {
    pub name: String,
    pub executable_path: String,
    #[serde(default)]
    pub icon_key: Option<String>,
}

/// 客户端握手首包，携带协议版本、设备信息、能力矩阵与期望控制模式。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandshakeHello {
    pub protocol_version: u16,
    pub client_name: String,
    pub os: DeviceOs,
    pub capabilities: CodecCapabilities,
    pub requested_mode: AccessMode,
}

/// 客户端针对服务端随机 `nonce` 提交的鉴权证明。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuthProof {
    pub method: AuthMethod,
    pub proof_bytes: Vec<u8>,
    pub client_nonce: [u8; 16],
}

/// 双方协商确认后的最终串流参数。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StreamNegotiation {
    pub selected_codec: VideoCodecKind,
    pub chroma: ChromaSubsampling,
    pub color_depth: ColorDepth,
    pub width: u32,
    pub height: u32,
    pub target_fps: u16,
    pub initial_bitrate_kbps: u32,
    pub display_id: u16,
    pub audio_enabled: bool,
}

/// 请求远端立即编码 IDR 关键帧的触发原因，便于诊断丢包与切屏恢复时延。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum IdrReason {
    InitialSync,
    PacketLoss,
    DisplaySwitch,
    ManualRefresh,
    DecoderReset,
}

/// 远端物理或虚拟显示器拓扑描述。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DisplayDescriptor {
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

/// 远端硬件光标形状与热点增量同步载荷，用于本地 0ms 光标叠加渲染。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorShapeUpdate {
    pub shape_id: u64,
    pub visible: bool,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba_pixels: Vec<u8>,
}

impl CursorShapeUpdate {
    /// 校验光标图像字节数与 RGBA32 尺寸一致，防止解码端渲染越界。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if !self.visible || (self.width == 0 && self.height == 0) {
            return Ok(());
        }
        let expected = usize::from(self.width)
            .checked_mul(usize::from(self.height))
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| ProtocolError::InvalidPayload {
                reason: "光标尺寸计算溢出".to_owned(),
            })?;
        if self.rgba_pixels.len() != expected {
            return Err(ProtocolError::InvalidPayload {
                reason: format!(
                    "光标 RGBA 像素长度不匹配：期望 {expected}，实际 {}",
                    self.rgba_pixels.len()
                ),
            });
        }
        Ok(())
    }
}

/// 双向剪贴板同步内容。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

/// 远端系统电源与安全组合键动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum RemotePowerAction {
    LockScreen,
    SignOut,
    Restart,
    Shutdown,
    SendCtrlAltDel,
}

/// 系统控制指令分类，用于 `ControlMessage::SystemControlAck` 精确回执每项操作结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum SystemControlKind {
    PrivacyScreen,
    LockRemoteInput,
    MuteHostAudio,
    VirtualDisplay,
    RestoreDisplays,
    PowerAction(RemotePowerAction),
    MicPassthrough,
    DisplayMode,
    DisplayScale,
    LaunchApp,
    HardwareCodec,
}

/// Plane 0 可靠控制消息枚举，使用 4 字节大端长度前缀 + `postcard` 编码。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello(HandshakeHello),
    AuthChallenge {
        nonce: [u8; 32],
        methods: Vec<AuthMethod>,
    },
    AuthResponse(AuthProof),
    AuthResult {
        accepted: bool,
        reason: Option<String>,
        granted_mode: AccessMode,
    },
    NegotiateStream(StreamNegotiation),
    UpdateProfile(StreamProfile),
    RequestIdr {
        display_id: u16,
        reason: IdrReason,
    },
    DisplayTopology(Vec<DisplayDescriptor>),
    SwitchDisplay {
        display_id: u16,
    },
    RequestVirtualDisplay {
        width: u32,
        height: u32,
        refresh_hz: u16,
        make_primary: bool,
    },
    RestoreDisplays,
    CursorShape(CursorShapeUpdate),
    InputReliable(ReliableInputEvent),
    ClipboardUpdate(ClipboardPayload),
    PrivacyScreen {
        enabled: bool,
    },
    LockRemoteInput {
        locked: bool,
    },
    PowerAction(RemotePowerAction),
    SessionClosing {
        reason: String,
    },
    Ping {
        seq: u64,
        client_ts_us: u64,
    },
    Pong {
        seq: u64,
        client_ts_us: u64,
        host_rx_us: u64,
    },
    /// 切换被控端宿主机物理扬声器静音状态（仅控制被控端本机外放，不影响主控端收听静音）。
    MuteHostAudio {
        muted: bool,
    },
    /// 被控端握手认证通过后主动下发的宿主操作系统、主机名与平台能力矩阵。
    HostInfo {
        host_os: DeviceOs,
        host_name: String,
        capabilities: HostPlatformCapabilities,
    },
    /// 被控端对隐私屏、锁输入、宿主机静音、虚拟屏、分辨率或电源动作的执行回执。
    SystemControlAck {
        action: SystemControlKind,
        accepted: bool,
        detail: Option<String>,
    },
    /// 精细切换被控端防窥模式（关闭 / 防捕获黑幕 / 关闭显示器）。
    SetPrivacyMode {
        mode: PrivacyScreenMode,
    },
    /// 控制远控断开后是否恢复被控端会前扬声器静音状态。
    SetRestoreHostAudio {
        restore_on_disconnect: bool,
    },
    /// 开关控制端到被控端的反向麦克风音频透传。
    SetMicPassthrough {
        enabled: bool,
    },
    /// 仅针对本次会话切换硬件编解码偏好（关闭时回退软件编解码）。
    SetHardwareCodec {
        enabled: bool,
    },
    /// 查询被控端指定显示器支持的可选分辨率与刷新率列表。
    ListDisplayModes {
        display_id: u16,
    },
    /// 被控端返回指定显示器支持的分辨率档位列表。
    DisplayModesList {
        display_id: u16,
        modes: Vec<DisplayModeDescriptor>,
    },
    /// 调整被控端指定显示器的分辨率与刷新率（用于自适应窗口、匹配控制端或切换分辨率）。
    SetDisplayMode {
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    },
    /// 调整被控端指定显示器的系统 DPI 缩放比例（如 100/125/150/175/200）。
    SetDisplayScale {
        display_id: u16,
        scale_percent: u16,
    },
    /// 查询被控端已安装的常用桌面应用列表，供主控制台“快速启动 -> 添加应用”选择。
    ListInstalledApps,
    /// 被控端返回已安装的常用桌面应用列表。
    InstalledAppsList {
        apps: Vec<InstalledAppDescriptor>,
    },
    /// 在被控端活动用户桌面启动指定快速启动应用。
    LaunchRemoteApp {
        name: String,
        executable_path: String,
        args: Vec<String>,
    },
}

/// 将 `ControlMessage` 编码为带 4 字节大端长度前缀的线缆帧，并强制检查上限。
pub fn encode_control_frame(message: &ControlMessage) -> Result<Vec<u8>, ProtocolError> {
    if let ControlMessage::CursorShape(cursor) = message {
        cursor.validate()?;
    }
    let payload =
        postcard::to_allocvec(message).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload.len(),
        });
    }
    let mut framed = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从完整单帧字节切片解码 `ControlMessage`，拒绝截断与尾随多余字节。
pub fn decode_control_frame(bytes: &[u8]) -> Result<ControlMessage, ProtocolError> {
    match try_decode_control_frame(bytes)? {
        Some((message, consumed)) if consumed == bytes.len() => Ok(message),
        Some((_, consumed)) => Err(ProtocolError::InvalidPayload {
            reason: format!(
                "控制帧存在多余尾随字节：已消费 {consumed}，总长 {}",
                bytes.len()
            ),
        }),
        None => Err(ProtocolError::BufferTooShort {
            expected: expected_frame_len(bytes),
            actual: bytes.len(),
        }),
    }
}

/// 面向流式缓冲区的非破坏性尝试解码：半包返回 `Ok(None)`，完整包返回 `Ok(Some((msg, consumed)))`。
pub fn try_decode_control_frame(
    bytes: &[u8],
) -> Result<Option<(ControlMessage, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_CONTROL_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let message: ControlMessage = postcard::from_bytes(&bytes[LENGTH_PREFIX_BYTES..total])
        .map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if let ControlMessage::CursorShape(cursor) = &message {
        cursor.validate()?;
    }
    Ok(Some((message, total)))
}

/// 计算长度前缀指示的完整帧长度，供报错信息给出准确期望值。
fn expected_frame_len(bytes: &[u8]) -> usize {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        LENGTH_PREFIX_BYTES
    } else {
        let len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
        LENGTH_PREFIX_BYTES.saturating_add(len)
    }
}
