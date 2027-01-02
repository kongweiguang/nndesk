//! Plane 0 v3 扩展能力值类型：扩展特性位、远端文件供给、移动端窗口适配参数、增强应用目录、
//! WebRTC 信令类型，以及诊断测速用 `xorshift64` 确定性抗压缩填充纯函数。
//!
//! 这些类型只出现在 `ControlMessage` 末尾追加的扩展变体中；一经发布同样严禁增删改字段。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

/// 特性位：支持无感链路诊断探针 `DiagProbeRequest` / `DiagProbeResponse`。
pub const FEAT_DIAG_PROBE: u64 = 1 << 0;
/// 特性位：支持被控端复制文件供给 `RemoteFilesOffered`。
pub const FEAT_REMOTE_FILE_OFFER: u64 = 1 << 1;
/// 特性位：支持移动端窗口就地适配 `MobileViewportFitRequest` / `MobileViewportFitAck`。
pub const FEAT_MOBILE_VIEWPORT_FIT: u64 = 1 << 2;
/// 特性位：支持增强应用目录 `ListAppsCatalogV2` / `AppsCatalogV2`。
pub const FEAT_APPS_CATALOG_V2: u64 = 1 << 3;
/// 特性位：支持 WebRTC P2P 升级信令 `WebRtcSignal`。
pub const FEAT_WEBRTC_SIGNAL: u64 = 1 << 4;
/// 特性位：支持双向虚拟文件/文件夹目录树剪贴板供给 `ClipboardVirtualFilesOffer` 与 8 MiB 窗口流请求 `StreamRangeRequest`。
pub const FEAT_BIDIR_VIRTUAL_FILE_TREE: u64 = 1 << 5;
/// 特性位：双方可经既有控制流协商带外 UDP 直连升级。
pub const FEAT_OOB_P2P_UPGRADE: u64 = 1 << 6;
pub const FEAT_STANDALONE_APP: u64 = 1 << 7;
pub const FEAT_APP_ICONS: u64 = 1 << 8;
/// 特性位：支持按宿主单应用启动规则筛选的独立应用目录。
pub const FEAT_STANDALONE_APP_CATALOG: u64 = 1 << 9;
/// 特性位：双方先交换当前套接字 NAT 观测再提交协同打洞计划（Traversal V2）。
pub const FEAT_TRAVERSAL_V2: u64 = 1 << 10;
/// 特性位：独立应用支持软暂停保活与实时画幅预览，暂停软提示不销毁视频流。
pub const FEAT_STANDALONE_LIVE_PREVIEW: u64 = 1 << 11;
/// 特性位：系统控制支持请求序号关联、实际生效模式与恢复责任回传。
pub const FEAT_SYSTEM_CONTROL_TRACKED_ACK: u64 = 1 << 12;
/// 独立应用输入携带连续重绑 epoch，过期释放不会跨终止边界误伤新持键。
pub const FEAT_STANDALONE_INPUT_EPOCH: u64 = 1 << 13;
/// 光标呈现协商与按流状态同步能力；已并入 `KNOWN_FEATURE_BITS` 作为基线能力。
pub const FEAT_CURSOR_PRESENTATION: u64 = 1 << 14;
/// 特性位：上传握手支持 `FileTransferFrame::AcceptWithPath`，由被控端回传真实落盘路径；已并入 `KNOWN_FEATURE_BITS`。
pub const FEAT_TRANSFER_RESOLVED_PATH: u64 = 1 << 15;
/// 动态特性位：被控端在 `PeerCapabilitiesExt.feature_bits` 中通告真实视频编码能力（17..=19）。
/// 不并入 `KNOWN_FEATURE_BITS`，由宿主组合根按实时 `CodecCapabilities` 动态置位，避免旧版或静态声明误报编码能力。
pub const FEAT_HOST_VIDEO_CAPS: u64 = 1 << 16;
/// 动态特性位：被控端支持 HEVC 编码（仅在同时置位 `FEAT_HOST_VIDEO_CAPS` 时有效）。
pub const FEAT_HOST_HEVC_ENCODE: u64 = 1 << 17;
/// 动态特性位：被控端支持锐利 4:4:4 编码（依赖 HEVC，仅在同时置位哨兵与 HEVC 位时有效）。
pub const FEAT_HOST_YUV444_ENCODE: u64 = 1 << 18;
/// 动态特性位：被控端支持 10-bit HDR 编码（依赖 HEVC，仅在同时置位哨兵与 HEVC 位时有效）。
pub const FEAT_HOST_HDR10_ENCODE: u64 = 1 << 19;
/// 特性位：支持 NAT Traversal V3 四消息协同握手与多出口档案；已并入 `KNOWN_FEATURE_BITS`。
pub const FEAT_TRAVERSAL_V3: u64 = 1 << 20;
/// 特性位：支持 29 字节 `DatagramPacket::VideoDeliveryFeedback` 接收端交付速率反馈；已并入 `KNOWN_FEATURE_BITS`。
pub const FEAT_VIDEO_DELIVERY_FEEDBACK: u64 = 1 << 21;
/// 特性位：支持同账号受信任设备显式接管（`SessionTakeoverRequest` / `SessionTakeoverConflict` / `SessionTakenOver`）；
/// 已并入 `KNOWN_FEATURE_BITS`。
pub const FEAT_SAME_ACCOUNT_TAKEOVER: u64 = 1 << 22;
/// 特性位：支持静止 400ms 后发送无损 RGB24 Fast PNG 静态补帧（`FrameFlags::LOSSLESS_STILL`）；
/// 严禁并入 `KNOWN_FEATURE_BITS`，仅桌面 Host 与 Desktop Viewer 显式宣告，双向同时置位才启用。
pub const FEAT_STILL_REFINEMENT: u64 = 1 << 23;
/// 当前版本已稳定的全部基线特性位（动态硬件视频能力位与桌面专属 `FEAT_STILL_REFINEMENT` 除外）。
pub const KNOWN_FEATURE_BITS: u64 = FEAT_DIAG_PROBE
    | FEAT_REMOTE_FILE_OFFER
    | FEAT_MOBILE_VIEWPORT_FIT
    | FEAT_APPS_CATALOG_V2
    | FEAT_WEBRTC_SIGNAL
    | FEAT_BIDIR_VIRTUAL_FILE_TREE
    | FEAT_OOB_P2P_UPGRADE
    | FEAT_STANDALONE_APP
    | FEAT_APP_ICONS
    | FEAT_STANDALONE_APP_CATALOG
    | FEAT_TRAVERSAL_V2
    | FEAT_STANDALONE_LIVE_PREVIEW
    | FEAT_SYSTEM_CONTROL_TRACKED_ACK
    | FEAT_STANDALONE_INPUT_EPOCH
    | FEAT_CURSOR_PRESENTATION
    | FEAT_TRANSFER_RESOLVED_PATH
    | FEAT_TRAVERSAL_V3
    | FEAT_VIDEO_DELIVERY_FEEDBACK
    | FEAT_SAME_ACCOUNT_TAKEOVER;

pub const MAX_APP_ICONS: usize = 32;
pub const MAX_APP_ICON_BYTES: usize = 64 * 1024;
pub const MAX_APP_PATH_BYTES: usize = 4096;
/// `SessionTakeoverConflict.holder_name` 与 `SessionTakenOver.by_client_name` 的线缆 UTF-8 字节上限。
pub const MAX_TAKEOVER_NAME_BYTES: usize = 256;
/// `SessionTakeoverConflict.reason` 与 `SessionTakenOver.reason` 的线缆 UTF-8 字节上限。
pub const MAX_TAKEOVER_REASON_BYTES: usize = 1024;

/// 同账号会话接管冲突详情：被控端在非接管连接发生交互槽位冲突时返回，
/// 供主控端向用户展示当前占用设备名并决定是否发起二次确认接管。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionTakeoverConflict {
    /// 当前占用交互槽位的远端设备展示名（已清洗）。
    pub holder_name: String,
    /// 当前冲突是否允许发起同账号显式接管（`false` 时主控端严禁展示接管按钮）。
    pub takeover_allowed: bool,
    /// 面向用户的冲突说明文案。
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AppIconPayload {
    pub path: String,
    pub png_bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppLaunchStatus {
    Attached,
    StartedAndAttached,
    MultipleCandidates,
    Cancelled,
    Rejected,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowKind {
    Main,
    Secondary,
    ModalDialog,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowState {
    Streaming,
    PausedMinimized,
    PausedBudget,
    PausedBlocked,
    Closed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteAppWindowDescriptor {
    pub window_id: u64,
    pub parent_window_id: Option<u64>,
    pub app_id: String,
    pub title: String,
    pub kind: RemoteAppWindowKind,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi_scale_percent: u16,
    pub minimized: bool,
    pub maximized: bool,
    pub focused: bool,
    pub stream_slot: Option<u16>,
    pub generation: u64,
    pub state: RemoteAppWindowState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteAppWindowCommand {
    Focus,
    Restore,
    Resize {
        width: u32,
        height: u32,
        commit: bool,
    },
    RestoreOriginalBounds,
    Detach,
    CloseRemoteHint,
    RequestIdr,
}

/// 坐标只在绑定窗口内归一化，不允许注入相对位移或另选桌面显示器。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppWindowInputEvent {
    Pointer {
        pos: crate::protocol::NormalizedCoord,
    },
    Button {
        pos: crate::protocol::NormalizedCoord,
        button: crate::protocol::MouseButton,
        state: crate::protocol::KeyState,
    },
    Wheel {
        pos: crate::protocol::NormalizedCoord,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
    },
    Key {
        scancode: u32,
        hid_usage: Option<u16>,
        state: crate::protocol::KeyState,
        modifiers: crate::protocol::ModifierFlags,
    },
    Text {
        text: String,
    },
    ReleaseAll,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AppWindowPauseReason {
    Minimized,
    Occluded,
    FocusLost,
    UacOrSecureDesktop,
    Locked,
    BudgetSuspended,
    CaptureError,
}

/// 限制一次协商可以提交的候选地址数，约束对端探测开销。
pub const MAX_P2P_UPGRADE_CANDIDATES: usize = 32;
pub(crate) const MAX_CANDIDATE_BYTES: usize = 96;
/// 按 UTF-8 字节限制终止原因，以免诊断文本挤占控制流。
pub const MAX_P2P_UPGRADE_REASON_BYTES: usize = 256;

/// 双方协商的带外探测方式；枚举顺序属于线缆契约。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum PunchMode {
    #[default]
    ConeDirect,
    LinearStride,
    BirthdaySpray,
}

/// 同一轮协商共享随机标识与对端证书指纹；就绪与实际切换分离，避免单侧抢先切流。
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum P2pUpgradeMessage {
    Offer {
        session_nonce: u64,
        nat_kind: crate::domain::NatTopologyKind,
        port_stride: Option<i32>,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
        punch_mode: PunchMode,
    },
    Answer {
        session_nonce: u64,
        nat_kind: crate::domain::NatTopologyKind,
        port_stride: Option<i32>,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
        punch_mode: PunchMode,
    },
    Ready {
        session_nonce: u64,
    },
    DirectSwitchReady {
        session_nonce: u64,
        switch_epoch: u32,
    },
    Abort {
        session_nonce: u64,
        #[serde(deserialize_with = "deserialize_bounded_reason")]
        reason: String,
    },
    /// 累计确认已交付的业务帧，以便断路时只重放未确认尾部。
    ControlReceipt {
        session_nonce: u64,
        delivered: u64,
    },
    /// 主路径上紧跟重放尾部，接收方跳过已交付但确认尚在途的前缀。
    ResumePrimary {
        session_nonce: u64,
        acknowledged: u64,
    },
    /// Traversal V2：携带本轮实际打洞套接字的新鲜 NAT 观测与直连候选（仅双端均声明 V2 时发送）。
    TraversalV2Offer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        profile: crate::domain::NatProfile,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V2 应答：提交应答侧新鲜观测，随后由发起方计算并下发明确计划。
    TraversalV2Answer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        profile: crate::domain::NatProfile,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V2 计划：在双方观测齐备后确定角色、策略与速率/套接字预算。
    TraversalV2Plan {
        session_nonce: u64,
        plan: crate::domain::TraversalPlan,
    },
    /// Traversal V2 就绪：应答方已按计划完成套接字准备，可同时开始打洞。
    TraversalV2Ready {
        session_nonce: u64,
    },
    /// Traversal V3 发起（inner tag 11）：携带多出口档案、资源上限与直连候选（无 `TraversalV3Go`）。
    TraversalV3Offer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_v3_profile")]
        profile: crate::domain::NatProfileV3,
        resource_limit: crate::domain::TraversalResourceLimit,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V3 应答（inner tag 12）：提交应答侧多出口档案与资源上限。
    TraversalV3Answer {
        session_nonce: u64,
        cert_sha256: [u8; 32],
        #[serde(deserialize_with = "deserialize_bounded_v3_profile")]
        profile: crate::domain::NatProfileV3,
        resource_limit: crate::domain::TraversalResourceLimit,
        #[serde(deserialize_with = "deserialize_bounded_candidates")]
        direct_candidates: Vec<String>,
    },
    /// Traversal V3 计划（inner tag 13）：携带发起方预留与应答方请求 socket 数，供双方确定性收敛。
    TraversalV3Plan {
        session_nonce: u64,
        plan: crate::domain::TraversalPlanV3,
    },
    /// Traversal V3 就绪（inner tag 14）：携带应答方实际可用 IPv4 打洞 socket 池总数。
    TraversalV3Ready {
        session_nonce: u64,
        actual_sockets: u16,
    },
}

/// 在反序列化阶段严格限制 `NatProfileV3.egresses` 数量不超过 `MAX_V3_EGRESS_PROFILES`。
fn deserialize_bounded_egresses<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<crate::domain::EgressNatProfile>, D::Error> {
    struct EgressSeq;
    impl<'de> serde::de::Visitor<'de> for EgressSeq {
        type Value = Vec<crate::domain::EgressNatProfile>;

        /// 描述有界出口序列预期，便于解码错误定位。
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("有界 V3 NAT 出口档案列表")
        }

        /// 先校验长度提示再逐项读取，同时兜底未知长度序列。
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let hint = seq.size_hint().unwrap_or(0);
            if hint > crate::domain::MAX_V3_EGRESS_PROFILES {
                return Err(serde::de::Error::custom("V3 NAT 出口数量超出上限"));
            }
            let mut egresses = Vec::with_capacity(hint);
            while egresses.len() < crate::domain::MAX_V3_EGRESS_PROFILES {
                let Some(item) = seq.next_element::<crate::domain::EgressNatProfile>()? else {
                    return Ok(egresses);
                };
                egresses.push(item);
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom("V3 NAT 出口数量超出上限"));
            }
            Ok(egresses)
        }
    }
    de.deserialize_seq(EgressSeq)
}

/// 与 `crate::domain::NatProfileV3` 字段顺序严格一致的反序列化影子结构，用于在分配前拦截超限 `egresses`。
#[derive(Deserialize)]
struct BoundedNatProfileV3 {
    generation: u64,
    global_mapping: crate::domain::MappingBehavior,
    filtering: crate::domain::FilteringBehavior,
    egress_behavior: crate::domain::EgressBehavior,
    preferred_egress: Option<u8>,
    #[serde(deserialize_with = "deserialize_bounded_egresses")]
    egresses: Vec<crate::domain::EgressNatProfile>,
    ipv4_udp: crate::domain::Reachability,
    ipv6_udp: crate::domain::Reachability,
    confidence: u8,
}

/// 将影子结构零拷贝转换为领域 `NatProfileV3`，确保线缆布局 100% 等价且反序列化有界。
fn deserialize_bounded_v3_profile<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<crate::domain::NatProfileV3, D::Error> {
    let raw = BoundedNatProfileV3::deserialize(de)?;
    Ok(crate::domain::NatProfileV3 {
        generation: raw.generation,
        global_mapping: raw.global_mapping,
        filtering: raw.filtering,
        egress_behavior: raw.egress_behavior,
        preferred_egress: raw.preferred_egress,
        egresses: raw.egresses,
        ipv4_udp: raw.ipv4_udp,
        ipv6_udp: raw.ipv6_udp,
        confidence: raw.confidence,
    })
}

struct BoundedText(std::ops::RangeInclusive<usize>);

impl serde::de::Visitor<'_> for BoundedText {
    type Value = String;

    /// 共用字节范围描述，让解码诊断与实际限制保持一致。
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "UTF-8 字节数在 {:?} 范围内的文本", self.0)
    }

    /// postcard 提供借用切片，其他格式可传临时文本，两者均在复制前校验。
    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<String, E> {
        if !self.0.contains(&text.len()) {
            return Err(E::invalid_length(text.len(), &self));
        }
        Ok(text.to_owned())
    }
}

/// 终止原因允许空文本，与发送端使用同一字节预算。
fn deserialize_bounded_reason<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    de.deserialize_str(BoundedText(0..=MAX_P2P_UPGRADE_REASON_BYTES))
}

struct CandidateAt(usize);

impl<'de> serde::de::DeserializeSeed<'de> for CandidateAt {
    type Value = String;

    /// 未知长度序列可在第 32 项后正常结束，但出现第 33 项时连文本都不读取。
    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<String, D::Error> {
        if self.0 >= MAX_P2P_UPGRADE_CANDIDATES {
            return Err(serde::de::Error::custom("直连候选过多"));
        }
        de.deserialize_str(BoundedText(1..=MAX_CANDIDATE_BYTES))
    }
}

/// 数量提示和逐项检查并用，未知长度的序列也只能分配协议预算内的候选。
fn deserialize_bounded_candidates<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<String>, D::Error> {
    struct Candidates;
    impl<'de> serde::de::Visitor<'de> for Candidates {
        type Value = Vec<String>;

        /// 让非 postcard 的诊断工具也能说明失败字段。
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("有界直连候选列表")
        }

        /// postcard 字符串可直接借用，只在元素数量和字节长度均合法后申请所有权。
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let hint = seq.size_hint().unwrap_or(0);
            if hint > MAX_P2P_UPGRADE_CANDIDATES {
                return Err(serde::de::Error::custom("直连候选过多"));
            }
            let mut candidates = Vec::with_capacity(hint);
            while let Some(candidate) = seq.next_element_seed(CandidateAt(candidates.len()))? {
                candidates.push(candidate);
            }
            Ok(candidates)
        }
    }
    de.deserialize_seq(Candidates)
}

pub use crate::protocol::control_ext_tail::{
    AppCatalogEntryV2, HostVideoCapabilities, MAX_DIAG_PROBE_PAYLOAD_BYTES,
    MAX_VIRTUAL_FILE_TREE_ENTRIES, MobileViewportFitParams, OfferedRemoteFile,
    PeerCapabilitiesExtInfo, VirtualClipboardTopItem, VirtualClipboardTreeEntry, WebRtcSignalKind,
    encode_host_video_capability_bits, fill_xorshift64_payload,
    negotiate_virtual_files_offer_for_peer, truncate_utf8_bytes,
    validate_wire_virtual_relative_path, xorshift64_payload,
};
