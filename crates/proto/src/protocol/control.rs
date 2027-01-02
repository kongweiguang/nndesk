//! Plane 0 最高优可靠控制流消息定义与长度前缀 `postcard` 编解码（v3 契约）。
//!
//! 辅助值类型迁至 `control_types`、扩展能力类型位于 `control_ext`，此处统一重导出保持既有路径兼容。
//!
//! **postcard 铁律**：枚举变体顺序即线缆标签，既有变体与结构体字段严禁增删改；
//! 新能力只能在 `ControlMessage` 末尾追加变体，旧版对端遇未知变体由传输层跳过单帧。
//!
//! @author kongweiguang

use crate::domain::{
    AccessMode, AudioDeviceBrief, DeviceOs, PeerNetEnvSnapshot, PrivacyScreenMode, StreamProfile,
    VirtualDisplayMode,
};
use serde::{Deserialize, Serialize};

pub use crate::protocol::control_ext::{
    AppCatalogEntryV2, AppIconPayload, AppLaunchStatus, AppWindowInputEvent, AppWindowPauseReason,
    FEAT_APP_ICONS, FEAT_APPS_CATALOG_V2, FEAT_BIDIR_VIRTUAL_FILE_TREE, FEAT_CURSOR_PRESENTATION,
    FEAT_DIAG_PROBE, FEAT_HOST_HDR10_ENCODE, FEAT_HOST_HEVC_ENCODE, FEAT_HOST_VIDEO_CAPS,
    FEAT_HOST_YUV444_ENCODE, FEAT_MOBILE_VIEWPORT_FIT, FEAT_OOB_P2P_UPGRADE,
    FEAT_REMOTE_FILE_OFFER, FEAT_SAME_ACCOUNT_TAKEOVER, FEAT_STANDALONE_APP,
    FEAT_STANDALONE_APP_CATALOG, FEAT_STANDALONE_INPUT_EPOCH, FEAT_STANDALONE_LIVE_PREVIEW,
    FEAT_STILL_REFINEMENT, FEAT_SYSTEM_CONTROL_TRACKED_ACK, FEAT_TRANSFER_RESOLVED_PATH,
    FEAT_TRAVERSAL_V2, FEAT_TRAVERSAL_V3, FEAT_VIDEO_DELIVERY_FEEDBACK, FEAT_WEBRTC_SIGNAL,
    HostVideoCapabilities, KNOWN_FEATURE_BITS, MAX_APP_ICON_BYTES, MAX_APP_ICONS,
    MAX_APP_PATH_BYTES, MAX_DIAG_PROBE_PAYLOAD_BYTES, MAX_P2P_UPGRADE_CANDIDATES,
    MAX_P2P_UPGRADE_REASON_BYTES, MAX_TAKEOVER_NAME_BYTES, MAX_TAKEOVER_REASON_BYTES,
    MAX_VIRTUAL_FILE_TREE_ENTRIES, MobileViewportFitParams, OfferedRemoteFile, P2pUpgradeMessage,
    PeerCapabilitiesExtInfo, PunchMode, RemoteAppWindowCommand, RemoteAppWindowDescriptor,
    RemoteAppWindowKind, RemoteAppWindowState, SessionTakeoverConflict, VirtualClipboardTopItem,
    VirtualClipboardTreeEntry, WebRtcSignalKind, encode_host_video_capability_bits,
    fill_xorshift64_payload, negotiate_virtual_files_offer_for_peer, truncate_utf8_bytes,
    validate_wire_virtual_relative_path, xorshift64_payload,
};
pub use crate::protocol::control_types::{
    AuthMethod, AuthProof, ClipboardPayload, CodecCapabilities, CursorShapeUpdate,
    DisplayDescriptor, DisplayModeDescriptor, HandshakeHello, HostPlatformCapabilities, IdrReason,
    InstalledAppDescriptor, RemotePowerAction, StreamNegotiation, SystemControlKind,
};
pub use crate::protocol::cursor::{
    CursorBitmap, CursorPresentationUpdate, CursorStateUpdate, CursorStreamScope,
    MAX_CURSOR_DIMENSION, MAX_CURSOR_RGBA_BYTES,
};
use crate::protocol::input::ReliableInputEvent;

/// Plane 0 单条控制帧长度上限（4 MiB），足以覆盖大图剪贴板与光标图像同时防止 OOM。
pub const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// 当前 `ControlMessage` 最后一个已知变体的 0-based `postcard` 判别子序号。
/// 以后每次在末尾追加新变体时同步递增，供 `try_decode_control_frame_tolerant` 精确区分「新版未知变体」与「已知变体内部载荷损坏」。
pub const MAX_CONTROL_MESSAGE_DISCRIMINANT: u32 = 78;
pub(crate) const LENGTH_PREFIX_BYTES: usize = 4;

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
    /// 按槽位挂载或更新虚拟显示器（扩展虚拟屏上限 3 块、物理+虚拟总屏上限 5 块，或独占超级屏模式）。
    AttachVirtualDisplay {
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u32,
        mode: VirtualDisplayMode,
    },
    /// 单独拔除并销毁指定 `display_id` 的虚拟显示器，不影响其他已挂载虚拟屏或主屏。
    DetachVirtualDisplay {
        display_id: u16,
    },
    RestoreDisplays,
    /// 单连接多屏独立分窗：在同一会话内订阅额外显示器的独立视频流。
    SubscribeDisplay {
        display_id: u16,
        profile: StreamProfile,
    },
    /// 关闭拆出的独立副屏窗口时退订该显示器视频流，不断开主会话也不触发自动锁屏。
    UnsubscribeDisplay {
        display_id: u16,
    },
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
    MuteHostAudio {
        muted: bool,
    },
    HostInfo {
        host_os: DeviceOs,
        host_name: String,
        capabilities: HostPlatformCapabilities,
    },
    SystemControlAck {
        action: SystemControlKind,
        accepted: bool,
        detail: Option<String>,
    },
    SetPrivacyMode {
        mode: PrivacyScreenMode,
    },
    SetRestoreHostAudio {
        restore_on_disconnect: bool,
    },
    /// 切换主控端本地麦克风向被控端成对虚拟声卡的直通注入（无虚拟声卡时拒绝，不降级公放）。
    SetMicPassthrough {
        enabled: bool,
    },
    SetHardwareCodec {
        enabled: bool,
    },
    ListDisplayModes {
        display_id: u16,
    },
    DisplayModesList {
        display_id: u16,
        modes: Vec<DisplayModeDescriptor>,
    },
    SetDisplayMode {
        display_id: u16,
        width: u32,
        height: u32,
        refresh_hz: u16,
    },
    SetDisplayScale {
        display_id: u16,
        scale_percent: u16,
    },
    /// 调节指定远端显示器的系统 DPI 缩放比例（100% / 125% / 150% / 175% / 200%）。
    SetDisplayDpiScale {
        display_id: u16,
        scale_percent: u16,
    },
    /// 仅针对本次远控会话强制切换加密安全中转连接（Relay）以改善弱网跨网丢包卡顿。
    SetForceRelay {
        enabled: bool,
    },
    /// 热切换被控端系统音频环回采集的目标输出设备（`None` 表示跟随系统默认播放设备）。
    SelectAudioOutputDevice {
        device_id: Option<String>,
    },
    /// 热切换被控端接收主控麦克风注入的目标输入/虚拟声卡设备（`None` 表示自动优选默认虚拟麦）。
    SelectAudioInputDevice {
        device_id: Option<String>,
    },
    /// 被控端音频输出/输入设备热插拔列表更新通知。
    AudioDevicesUpdated {
        output_devices: Vec<AudioDeviceBrief>,
        input_devices: Vec<AudioDeviceBrief>,
    },
    ListInstalledApps,
    InstalledAppsList {
        apps: Vec<InstalledAppDescriptor>,
    },
    LaunchRemoteApp {
        name: String,
        executable_path: String,
        args: Vec<String>,
    },
    /// 切换主控端通过被控端扬声器实时发声的显式语音对讲通道（与 `SetMicPassthrough` 互斥）。
    SetVoiceIntercom {
        enabled: bool,
    },
    /// 请求被控端安装或启用高权限系统服务以解除 UIPI / 安全桌面键鼠输入拦截
    /// （回执使用结构化 `SystemControlKind::EnableHostService` 或 `SystemControlKind::HostServiceTakeover`）。
    RequestInputElevation,
    // ===== v3 扩展变体（只许在此之后继续末尾追加；发送方须先确认对端 `feature_bits` 声明支持） =====
    /// 扩展能力握手：双端在 `NegotiateStream` 之后各发送一次，声明特性位、真实硬编状态与采集后端。
    PeerCapabilitiesExt {
        feature_bits: u64,
        hw_encode: bool,
        capture_backend: String,
    },
    /// 无感链路诊断探针请求：主控端携带发送时间戳、期望回显字节数与上行测速填充。
    DiagProbeRequest {
        probe_id: u64,
        client_send_us: u64,
        echo_bytes: u32,
        uplink_payload: Vec<u8>,
    },
    /// 无感链路诊断探针响应：回显时间戳、被控端网络/采集环境快照与下行测速填充。
    DiagProbeResponse {
        probe_id: u64,
        client_send_us: u64,
        host_env: PeerNetEnvSnapshot,
        downlink_payload: Vec<u8>,
    },
    /// 被控端复制了文件：主控端可据此挂载虚拟文件实现本地直粘/拖出（内容经 Plane 3 按需拉取）。
    RemoteFilesOffered {
        offer_id: u64,
        files: Vec<OfferedRemoteFile>,
    },
    /// 移动端请求被控端前台窗口就地适配手机画布（或 `force_restore_all` 一键还原全部窗口）。
    MobileViewportFitRequest {
        enabled: bool,
        canvas_width_pt: u32,
        canvas_height_pt: u32,
        device_pixel_ratio_x100: u16,
        is_tablet: bool,
        font_zoom_delta: i8,
        force_restore_all: bool,
    },
    /// 被控端窗口适配回执（`user_overridden` 表示宿主机前有人手动拖拽，已让出几何控制权）。
    MobileViewportFitAck {
        active: bool,
        user_overridden: bool,
        detail: Option<String>,
    },
    /// 请求被控端增强应用目录（含英文名、运行态与窗口标题，供拼音/首字母搜索）。
    ListAppsCatalogV2,
    /// 被控端增强应用目录响应。
    AppsCatalogV2 {
        apps: Vec<AppCatalogEntryV2>,
    },
    /// WebRTC P2P 升级信令（SDP / ICE 候选 / 升级就绪 / 回退中继），浏览器恒为 offerer。
    WebRtcSignal {
        kind: WebRtcSignalKind,
        payload: String,
        mid: Option<String>,
        mline_index: Option<u16>,
    },
    /// 双向虚拟文件与文件夹目录树剪贴板供给（C↔H 对称，`withdrawn = true` 或空列表表示撤回远端虚拟文件挂载）。
    ClipboardVirtualFilesOffer {
        offer_id: u64,
        withdrawn: bool,
        top_items: Vec<VirtualClipboardTopItem>,
        entries: Vec<VirtualClipboardTreeEntry>,
        total_file_count: Option<u32>,
        total_bytes: Option<u64>,
    },
    /// 带外 P2P 升级信令仅可发往声明了对应能力位的对端。
    P2pUpgradeSignal(P2pUpgradeMessage),
    SessionReconnectClaim {
        logical_session_id: uuid::Uuid,
        session_generation: u64,
    },
    GetAppIcons {
        paths: Vec<String>,
    },
    AppIconsResponse {
        icons: Vec<AppIconPayload>,
    },
    AppLaunchOrAttach {
        request_id: u64,
        app_id: String,
        executable_path: String,
        args: Vec<String>,
        target_window_id: Option<u64>,
    },
    AppLaunchResult {
        request_id: u64,
        status: AppLaunchStatus,
        windows: Vec<RemoteAppWindowDescriptor>,
        message: Option<String>,
    },
    AppWindowCatalogUpdate {
        windows: Vec<RemoteAppWindowDescriptor>,
    },
    AppWindowStreamBound {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        width: u32,
        height: u32,
        dpi_scale_percent: u16,
    },
    AppWindowCommand {
        window_id: u64,
        generation: u64,
        command: RemoteAppWindowCommand,
    },
    AppWindowInput {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        event: AppWindowInputEvent,
    },
    AppWindowPauseNotice {
        window_id: u64,
        generation: u64,
        reason: AppWindowPauseReason,
    },
    AppCancelLaunch {
        request_id: u64,
    },
    AppReattach {
        request_id: u64,
        app_id: String,
        executable_path: String,
    },
    ListStandaloneApps {
        request_id: u64,
    },
    StandaloneApps {
        request_id: u64,
        apps: Vec<AppCatalogEntryV2>,
        error: Option<String>,
    },
    /// 带操作序号的隐私屏模式请求（仅向声明 `FEAT_SYSTEM_CONTROL_TRACKED_ACK` 的新端发送）。
    TrackedSetPrivacyMode {
        mode: PrivacyScreenMode,
        request_seq: u64,
    },
    /// 带操作序号的物理键鼠锁定请求（仅向声明 `FEAT_SYSTEM_CONTROL_TRACKED_ACK` 的新端发送）。
    TrackedLockRemoteInput {
        locked: bool,
        request_seq: u64,
    },
    /// 系统控制带序号回执：回传实际生效模式、物理输入锁真实状态与恢复责任，供主控端对账。
    SystemControlAckTracked {
        action: SystemControlKind,
        request_seq: u64,
        accepted: bool,
        effective_privacy_mode: PrivacyScreenMode,
        input_locked: bool,
        recovery_pending: bool,
        detail: Option<String>,
    },
    /// 带输入连续 epoch 的单应用输入；仅在两端协商 `FEAT_STANDALONE_INPUT_EPOCH` 后使用。
    AppWindowInputEpoch {
        window_id: u64,
        stream_slot: u16,
        generation: u64,
        input_epoch: u64,
        event: AppWindowInputEvent,
    },
    /// 光标采集/呈现迁移通知（判别子 74），仅向声明新能力的对端发送。
    CursorPresentationChanged(CursorPresentationUpdate),
    /// 按流隔离的光标位置、可见性与形状状态（判别子 75）。
    CursorState(CursorStateUpdate),
    /// 同账号受信任设备显式接管请求（判别子 76）：仅在收到被控端 `SessionTakeoverConflict { takeover_allowed: true }`
    /// 并经用户确认（或调用方显式启用 `force_takeover`）后，于 `UpdateProfile` 前发送。
    SessionTakeoverRequest {
        /// `true` 时同时优雅顶替当前活跃的同账号桌面视频会话；`false` 时仅顶替冲突槽位。
        force_replace_desktop: bool,
    },
    /// 被控端返回的会话冲突与接管许可详情（判别子 77）：冲突拒绝时先于 `AuthResult { accepted: false }` 发送，
    /// 新版主控端可读取结构化占用信息，旧版主控端通过容错解码跳过未知判别子并继续读取后续 `AuthResult`。
    SessionTakeoverConflict(SessionTakeoverConflict),
    /// 被控端向被顶替的旧会话发送的终止通知（判别子 78）：旧端收到后必须展示原因并彻底抑制自动重连。
    SessionTakenOver {
        by_client_name: String,
        reason: String,
    },
}

pub use crate::protocol::control_codec::{
    decode_control_frame, encode_control_frame, try_decode_control_frame,
    try_decode_control_frame_tolerant,
};
