//! 控制协议扩展：剪贴板虚拟文件树、应用目录 V2、WebRTC 信令与诊断测速载荷辅助。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::protocol::{
    control::ControlMessage,
    control_ext::{
        FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_HOST_HDR10_ENCODE, FEAT_HOST_HEVC_ENCODE,
        FEAT_HOST_VIDEO_CAPS, FEAT_HOST_YUV444_ENCODE, FEAT_REMOTE_FILE_OFFER,
    },
    error::ProtocolError,
};

/// 单次虚拟文件目录树供给允许携带的最大条目数，防止异常目录树撑爆 4 MiB 控制帧。
pub const MAX_VIRTUAL_FILE_TREE_ENTRIES: usize = 32_768;

/// 诊断探针单向测速填充上限（512 KiB），远低于 4 MiB 控制帧上限，避免挤占 Plane 0。
pub const MAX_DIAG_PROBE_PAYLOAD_BYTES: usize = 512 * 1024;

/// 被控端剪贴板中可供主控端按需拉取的单个远端文件描述。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct OfferedRemoteFile {
    /// 仅文件名（不含目录），主控端落盘前仍须净化防路径穿越。
    pub file_name: String,
    /// 被控端绝对路径，主控端经 Plane 3 `FileTransferFrame::DownloadRequest` 拉取时原样回传。
    pub remote_path: String,
    pub size_bytes: u64,
}

/// 双向虚拟文件剪贴板供给中的顶层条目摘要（供状态胶囊文案与 macOS `NSPasteboardItem` 槽位构建使用）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct VirtualClipboardTopItem {
    /// 经过单级文件名净化的顶层文件或文件夹名（不含任何路径分隔符）。
    pub name: String,
    /// `true` 表示顶层文件夹，`false` 表示顶层普通文件。
    pub is_dir: bool,
}

/// 双向虚拟文件剪贴板目录树节点（目录先序排列，统一使用 `/` 分隔净化后的安全相对路径）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct VirtualClipboardTreeEntry {
    /// 相对于复制根目录的安全相对路径（`/` 分隔，严禁前导 `/`、`\`、`..`、盘符或 NUL）。
    pub relative_path: String,
    /// 发送端本地源路径（普通文件在接收端发起 `StreamRangeRequest` / `DownloadRequest` 时原样回传）。
    pub remote_path: String,
    /// `true` 表示文件夹（含空目录），`false` 表示普通文件。
    pub is_dir: bool,
    /// 普通文件声明字节数；目录恒为 `0`。
    pub size_bytes: u64,
    /// 最近修改时间（Unix 纪元秒，未知时为 `None`）。
    pub modified_unix_secs: Option<u64>,
}

/// 校验线缆层虚拟剪贴板相对路径是否满足零穿越安全契约（编解码双侧共用）。
///
/// 设计原因：在协议编解码入口直接拦截 `..`、反斜杠、前导/尾随 `/`、盘符 `:` 与控制字符，
/// 从源头保证任何通过解码的 `VirtualClipboardTreeEntry` 都不具备越出粘贴目标目录的路径成分。
pub fn validate_wire_virtual_relative_path(relative_path: &str) -> Result<(), ProtocolError> {
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.ends_with('/')
        || relative_path.contains('\\')
        || relative_path.contains('\0')
    {
        return Err(ProtocolError::InvalidPayload {
            reason: format!("虚拟文件目录树相对路径格式非法：{relative_path}"),
        });
    }
    for segment in relative_path.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains(':')
            || segment.chars().any(|ch| (ch as u32) < 0x20 || ch == '\x7f')
        {
            return Err(ProtocolError::InvalidPayload {
                reason: format!("虚拟文件目录树相对路径包含禁止段：{relative_path}"),
            });
        }
    }
    Ok(())
}

/// 按对端协商能力将虚拟文件目录树供给自动协商或降级为对端可安全解码的 `ControlMessage`。
///
/// 取舍与兼容契约：
/// - 对端声明 `FEAT_BIDIR_VIRTUAL_FILE_TREE` 时：直接生成支持文件夹、空目录与空列表撤回的 `ClipboardVirtualFilesOffer`；
/// - 对端未声明该位但支持旧版 `FEAT_REMOTE_FILE_OFFER`（旧版主控端/移动端）且方向为 `host_to_viewer = true` 时：
///   仅筛选**顶层普通文件**（`!is_dir` 且 `relative_path` 绝不含 `/` 或 `\`）降级为 `RemoteFilesOffered`，
///   彻底杜绝向旧端发送未知枚举变体或注入带路径分隔符的 `file_name`；若仅含文件夹或无法安全降级则返回 `None`。
pub fn negotiate_virtual_files_offer_for_peer(
    peer_caps: &PeerCapabilitiesExtInfo,
    host_to_viewer: bool,
    offer_id: u64,
    withdrawn: bool,
    top_items: Vec<VirtualClipboardTopItem>,
    entries: Vec<VirtualClipboardTreeEntry>,
    stats: (Option<u32>, Option<u64>),
) -> Option<ControlMessage> {
    if peer_caps.supports(FEAT_BIDIR_VIRTUAL_FILE_TREE) {
        let is_withdrawn = withdrawn || (top_items.is_empty() && entries.is_empty());
        return Some(ControlMessage::ClipboardVirtualFilesOffer {
            offer_id,
            withdrawn: is_withdrawn,
            top_items: if is_withdrawn { Vec::new() } else { top_items },
            entries: if is_withdrawn { Vec::new() } else { entries },
            total_file_count: if is_withdrawn { None } else { stats.0 },
            total_bytes: if is_withdrawn { None } else { stats.1 },
        });
    }

    if host_to_viewer && peer_caps.supports(FEAT_REMOTE_FILE_OFFER) {
        if withdrawn || entries.is_empty() {
            return Some(ControlMessage::RemoteFilesOffered {
                offer_id,
                files: Vec::new(),
            });
        }
        let legacy_files: Vec<OfferedRemoteFile> = entries
            .into_iter()
            .filter(|entry| {
                !entry.is_dir
                    && !entry.relative_path.is_empty()
                    && !entry.relative_path.contains('/')
                    && !entry.relative_path.contains('\\')
                    && entry.relative_path != "."
                    && entry.relative_path != ".."
                    && !entry.relative_path.contains(':')
            })
            .map(|entry| OfferedRemoteFile {
                file_name: entry.relative_path,
                remote_path: entry.remote_path,
                size_bytes: entry.size_bytes,
            })
            .collect();
        if legacy_files.is_empty() {
            return None;
        }
        return Some(ControlMessage::RemoteFilesOffered {
            offer_id,
            files: legacy_files,
        });
    }

    None
}

/// 增强应用目录条目（V2）：在 `InstalledAppDescriptor` 基础上补充英文名、运行态与可见窗口标题。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct AppCatalogEntryV2 {
    pub name: String,
    pub english_name: Option<String>,
    pub executable_path: String,
    pub icon_key: Option<String>,
    pub is_running: bool,
    pub window_titles: Vec<String>,
}

/// WebRTC P2P 升级信令类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum WebRtcSignalKind {
    /// SDP Offer（浏览器/主控端 → 被控端），`payload` 为完整 SDP。
    Offer,
    /// SDP Answer（被控端 → 主控端），`payload` 为完整 SDP。
    Answer,
    /// Trickle ICE 候选，`payload` 为 `candidate:...` 行，`mid` / `mline_index` 标识所属媒体段。
    IceCandidate,
    /// ICE 候选收集结束。
    EndOfCandidates,
    /// 三条 DataChannel 均已打开，可把媒体切到 P2P 通道（`payload` 可附路径描述）。
    UpgradeReady,
    /// ICE 失败或断开，回退 iroh-relay QUIC 四平面（`payload` 为原因）。
    FallbackRelay,
}

/// 被控端通过 `PeerCapabilitiesExt.feature_bits` 动态通告的视频编码能力摘要（不改变线缆结构体布局）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostVideoCapabilities {
    pub supports_hevc: bool,
    pub supports_yuv444: bool,
    pub supports_hdr10: bool,
}

/// 将被控端实时 `CodecCapabilities` 编码为 `PeerCapabilitiesExt.feature_bits` 的动态视频能力位。
///
/// 设计原因与约束：
/// - 恒置 `FEAT_HOST_VIDEO_CAPS` 哨兵位，使主控端严格区分“旧版未通告（`None`）”与“新版明确仅支持 H.264”；
/// - 4:4:4 与 HDR10 依赖 HEVC 编码器，缺少 `VideoCodecKind::Hevc` 时绝不置位二者，杜绝矛盾能力位组合。
pub fn encode_host_video_capability_bits(
    caps: &crate::protocol::control_types::CodecCapabilities,
) -> u64 {
    let mut bits = FEAT_HOST_VIDEO_CAPS;
    let has_hevc = caps
        .supported_codecs
        .contains(&crate::domain::VideoCodecKind::Hevc);
    if has_hevc {
        bits |= FEAT_HOST_HEVC_ENCODE;
        if caps.supports_yuv444 {
            bits |= FEAT_HOST_YUV444_ENCODE;
        }
        if caps.supports_hdr10 {
            bits |= FEAT_HOST_HDR10_ENCODE;
        }
    }
    bits
}

/// 扩展能力握手内容（`ControlMessage::PeerCapabilitiesExt` 的值对象形态，便于在会话状态中存储）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PeerCapabilitiesExtInfo {
    pub feature_bits: u64,
    pub hw_encode: bool,
    pub capture_backend: String,
}

impl PeerCapabilitiesExtInfo {
    /// 判断对端是否声明支持指定特性位（`0` 表示基础能力，恒为 `true`）。
    pub fn supports(&self, feature_bit: u64) -> bool {
        feature_bit == 0 || self.feature_bits & feature_bit == feature_bit
    }

    /// 解析对端动态通告的视频编码能力；缺少 `FEAT_HOST_VIDEO_CAPS` 哨兵位时一律返回 `None`，
    /// 即使低阶能力位被意外置位也不得误判。同时强制要求 HEVC 为 4:4:4 与 HDR10 的前置条件。
    pub fn host_video_capabilities(&self) -> Option<HostVideoCapabilities> {
        if (self.feature_bits & FEAT_HOST_VIDEO_CAPS) == 0 {
            return None;
        }
        let supports_hevc = self.supports(FEAT_HOST_HEVC_ENCODE);
        Some(HostVideoCapabilities {
            supports_hevc,
            supports_yuv444: supports_hevc && self.supports(FEAT_HOST_YUV444_ENCODE),
            supports_hdr10: supports_hevc && self.supports(FEAT_HOST_HDR10_ENCODE),
        })
    }

    /// 从控制消息中提取扩展能力；非 `PeerCapabilitiesExt` 变体返回 `None`。
    pub fn from_message(message: &ControlMessage) -> Option<Self> {
        match message {
            ControlMessage::PeerCapabilitiesExt {
                feature_bits,
                hw_encode,
                capture_backend,
            } => Some(Self {
                feature_bits: *feature_bits,
                hw_encode: *hw_encode,
                capture_backend: capture_backend.clone(),
            }),
            _ => None,
        }
    }

    /// 转换为待发送的 `ControlMessage::PeerCapabilitiesExt`。
    pub fn to_message(&self) -> ControlMessage {
        ControlMessage::PeerCapabilitiesExt {
            feature_bits: self.feature_bits,
            hw_encode: self.hw_encode,
            capture_backend: self.capture_backend.clone(),
        }
    }
}

/// 移动端窗口就地适配请求参数（`ControlMessage::MobileViewportFitRequest` 的值对象形态，供端口 Trait 传参）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MobileViewportFitParams {
    pub enabled: bool,
    pub canvas_width_pt: u32,
    pub canvas_height_pt: u32,
    pub device_pixel_ratio_x100: u16,
    pub is_tablet: bool,
    pub font_zoom_delta: i8,
    pub force_restore_all: bool,
}

impl MobileViewportFitParams {
    /// 从控制消息中提取窗口适配参数；非 `MobileViewportFitRequest` 变体返回 `None`。
    pub fn from_message(message: &ControlMessage) -> Option<Self> {
        match message {
            ControlMessage::MobileViewportFitRequest {
                enabled,
                canvas_width_pt,
                canvas_height_pt,
                device_pixel_ratio_x100,
                is_tablet,
                font_zoom_delta,
                force_restore_all,
            } => Some(Self {
                enabled: *enabled,
                canvas_width_pt: *canvas_width_pt,
                canvas_height_pt: *canvas_height_pt,
                device_pixel_ratio_x100: *device_pixel_ratio_x100,
                is_tablet: *is_tablet,
                font_zoom_delta: *font_zoom_delta,
                force_restore_all: *force_restore_all,
            }),
            _ => None,
        }
    }

    /// 转换为待发送的 `ControlMessage::MobileViewportFitRequest`。
    pub fn to_message(self) -> ControlMessage {
        ControlMessage::MobileViewportFitRequest {
            enabled: self.enabled,
            canvas_width_pt: self.canvas_width_pt,
            canvas_height_pt: self.canvas_height_pt,
            device_pixel_ratio_x100: self.device_pixel_ratio_x100,
            is_tablet: self.is_tablet,
            font_zoom_delta: self.font_zoom_delta,
            force_restore_all: self.force_restore_all,
        }
    }

    /// 计算画布像素尺寸（pt × DPR），DPR 为 0 时按 1.0 处理，结果饱和防溢出。
    pub fn canvas_pixels(&self) -> (u32, u32) {
        let ratio = if self.device_pixel_ratio_x100 == 0 {
            100
        } else {
            u64::from(self.device_pixel_ratio_x100)
        };
        let scale = |pt: u32| u32::try_from(u64::from(pt) * ratio / 100).unwrap_or(u32::MAX);
        (scale(self.canvas_width_pt), scale(self.canvas_height_pt))
    }
}

/// 生成长度为 `len`（饱和到 512 KiB）的 `xorshift64` 确定性伪随机填充。
///
/// 设计原因：测速填充必须不可压缩（防止中继/代理链路上的透明压缩让测速虚高），同时要求
/// 双端可按同一 `seed` 复现以便校验；`seed` 为 0 时替换为固定非零常量（xorshift 零点不动）。
pub fn xorshift64_payload(seed: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0_u8; len.min(MAX_DIAG_PROBE_PAYLOAD_BYTES)];
    fill_xorshift64_payload(seed, &mut buf);
    buf
}

/// 用 `xorshift64` 序列原地填充缓冲区（每 8 字节取一次状态的小端字节），返回最终状态供续写。
pub fn fill_xorshift64_payload(seed: u64, buf: &mut [u8]) -> u64 {
    let mut state = if seed == 0 {
        0x9E37_79B9_7F4A_7C15
    } else {
        seed
    };
    for chunk in buf.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bytes = state.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
    state
}

/// 按 UTF-8 字符边界将文本安全截断至不超过 `max_bytes` 字节，避免多字节字符被截断或突破线缆长度上限。
///
/// 设计原因：展示名可能来自按字符数限长的入口或未来直传字段，在构造线缆消息前统一按字节边界收口，
/// 确保输出恒为合法 UTF-8 且可通过 `ControlMessage` 编码校验。
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}
