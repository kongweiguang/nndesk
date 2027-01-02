//! 桌面端被控能力扩展（`PeerCapabilitiesExt`）、进程级零阻塞网络环境缓存与 `DiagProbeRequest` 微秒级回执助手。
//!
//! 根因设计约束（#86 P0-1 / P0-4 / P0-6）：
//! - **UI 渲染期零网络请求**：`read_local_net_env_fast` 与 `read_local_net_probe_fast` 仅读取/刷新本机网卡与内核路由信息
//!   （IPv6 + TUN 虚拟网卡识别），**绝不在 GPUI `render()` 中隐式触发公网 STUN 探测**，避免冷启动离线/沙箱/DNS 受限时刷出虚假告警；
//! - **实测态显式区分**：`CachedEnvSlot` 独立记录 `stun_probed`、探测耗时、公网反射地址与检测时间戳；仅当用户点击
//!   「无感诊断」或被控端收到对端真实 `DiagProbeRequest` 时才执行异步公网 STUN 探测；
//! - **WebRTC P2P 优先回包**：`reply_diag_probe_request` 优先经活跃 `WebRtcSessionSlot` 回传，使浏览器端测得真实 P2P RTT 与下行吞吐。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::Local;
use nndesk_application::ports::transport::PeerTransport;
use nndesk_domain::{NatTopologyKind, PeerNetEnvSnapshot};
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_media::CaptureBackendKind;
use nndesk_protocol::ControlMessage;
use nndesk_transport::{
    IrohPeerTransport, build_diag_probe_response, detect_local_interface_env,
    detect_local_network_env, probe_stun_topology,
};
use nndesk_ui::LocalNetProbeSnapshot;

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 桌面内嵌被控端对外声明支持的扩展特性位全集（含穿透 V3、视频交付速率反馈、同账号显式接管与静止无损补帧，仅活跃远控会话）。
pub const HOST_EXT_FEATURE_BITS: u64 = nndesk_protocol::KNOWN_FEATURE_BITS
    | nndesk_protocol::FEAT_CURSOR_PRESENTATION
    | nndesk_protocol::FEAT_TRANSFER_RESOLVED_PATH
    | nndesk_protocol::FEAT_TRAVERSAL_V3
    | nndesk_protocol::FEAT_VIDEO_DELIVERY_FEEDBACK
    | nndesk_protocol::FEAT_SAME_ACCOUNT_TAKEOVER
    | nndesk_protocol::FEAT_STILL_REFINEMENT;

/// 能力与 ALPN 监听保持一致，锁屏只影响实时授权而不改变协议支持。
pub fn interactive_app_desktop() -> bool {
    cfg!(windows) && crate::virtual_clip_bridge::is_interactive_desktop_session()
}

/// 每次握手重新检查交互桌面，防止稳定能力位放开锁屏或安全桌面。
pub fn standalone_app_authorized() -> bool {
    standalone_app_authorized_with(
        interactive_app_desktop(),
        crate::host_pumps::app::interactive,
    )
}

/// 把协议支持与实时检查分开注入，确保锁屏时保留能力而拒绝授权。
pub fn standalone_app_authorized_with(
    supported: bool,
    desktop_ready: impl FnOnce() -> bool,
) -> bool {
    supported && desktop_ready()
}

const STATIC_NIC_REFRESH_TTL: Duration = Duration::from_secs(15);
const STUN_ENV_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedEnvSlot {
    snapshot: PeerNetEnvSnapshot,
    nic_checked_at: Instant,
    stun_updated_at: Option<Instant>,
    last_probe_ms: Option<u32>,
    reflexive_addr: Option<String>,
    checked_at_label: Option<String>,
}

static LOCAL_NET_ENV_CACHE: OnceLock<RwLock<CachedEnvSlot>> = OnceLock::new();
static LOCAL_NET_ENV_REFRESHING: AtomicBool = AtomicBool::new(false);

/// 后台网络环境单飞标记 RAII 守卫：在任务完成、取消、panic 或运行时析构时自动复位，
/// 防止 `LOCAL_NET_ENV_REFRESHING` 永久卡死在 `true`。
struct RefreshFlagGuard(&'static AtomicBool);

impl Drop for RefreshFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 初始化使用与刷新相同的零发包采样，确保首次展示也包含内核路由信息。
fn env_cache() -> &'static RwLock<CachedEnvSlot> {
    LOCAL_NET_ENV_CACHE.get_or_init(|| {
        let fast = detect_local_interface_env();
        RwLock::new(CachedEnvSlot {
            snapshot: PeerNetEnvSnapshot {
                nat_kind: NatTopologyKind::Unknown,
                has_global_ipv6: fast.has_global_ipv6,
                tun_interface: fast.tun_interface,
                proxy_detected: false,
                hw_encode: false,
                capture_backend: String::new(),
                missing_permissions: Vec::new(),
            },
            nic_checked_at: Instant::now(),
            stun_updated_at: None,
            last_probe_ms: None,
            reflexive_addr: None,
            checked_at_label: None,
        })
    })
}

/// 将 `nndesk-media` 的屏幕采集后端枚举映射为面向协议与诊断面板的精简短标签。
pub const fn capture_backend_short_label(kind: CaptureBackendKind) -> &'static str {
    kind.short_label()
}

/// 返回当前宿主操作系统默认采用的屏幕采集后端短标签。
pub fn default_platform_capture_backend_label() -> &'static str {
    #[cfg(windows)]
    {
        "DXGI"
    }
    #[cfg(target_os = "macos")]
    {
        "SCK"
    }
    #[cfg(target_os = "linux")]
    {
        match nndesk_media::capture::linux_session::detect_current_linux_display_backend() {
            Ok(nndesk_media::capture::linux_session::LinuxDisplayBackend::Wayland) => "PipeWire",
            _ => "X11",
        }
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        "Stub"
    }
}

/// 主控端握手期能力决定软暂停是否走原地预览恢复，避免支持新版的主控端被误判为旧版而重建流。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn peer_supports_live_preview(
    caps: Option<&nndesk_protocol::PeerCapabilitiesExtInfo>,
) -> bool {
    caps.is_some_and(|info| info.supports(nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW))
}

/// 构造被控端握手完成后或软硬编热切后向主控端发送的权威 `ControlMessage::PeerCapabilitiesExt`。
///
/// 设计原因：动态编码能力位由实时 `host_caps` 派生并叠加在静态协议能力位之上，
/// 使主控端能区分“当前处于软编回退”与“宿主机本身不支持 HEVC/4:4:4/HDR10 编码”。
pub fn build_host_peer_capabilities_ext(
    hw_encode: bool,
    capture_backend: &str,
    host_caps: &nndesk_protocol::CodecCapabilities,
) -> ControlMessage {
    let base_bits = if interactive_app_desktop() {
        HOST_EXT_FEATURE_BITS
    } else {
        HOST_EXT_FEATURE_BITS
            & !(nndesk_protocol::FEAT_STANDALONE_APP
                | nndesk_protocol::FEAT_STANDALONE_APP_CATALOG
                | nndesk_protocol::FEAT_STANDALONE_LIVE_PREVIEW
                | nndesk_protocol::FEAT_STANDALONE_INPUT_EPOCH)
    };
    ControlMessage::PeerCapabilitiesExt {
        feature_bits: base_bits | nndesk_protocol::encode_host_video_capability_bits(host_caps),
        hw_encode,
        capture_backend: capture_backend.to_owned(),
    }
}

/// 缓存到期按完整诊断的接口与路由规则重采，避免刷新把有效 IPv6 覆盖为无。
pub fn read_local_net_probe_fast() -> LocalNetProbeSnapshot {
    let nic_stale = {
        let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
        guard.nic_checked_at.elapsed() >= STATIC_NIC_REFRESH_TTL
    };
    if nic_stale {
        let fast = detect_local_interface_env();
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot.has_global_ipv6 = fast.has_global_ipv6;
        guard.snapshot.tun_interface = fast.tun_interface;
        guard.nic_checked_at = Instant::now();
    }
    let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
    LocalNetProbeSnapshot {
        env: guard.snapshot.clone(),
        probed: guard.stun_updated_at.is_some(),
        probe_elapsed_ms: guard.last_probe_ms,
        reflexive_addr: guard.reflexive_addr.clone(),
        checked_at_label: guard.checked_at_label.clone(),
    }
}

/// 0ms 零网络开销读取本机 `PeerNetEnvSnapshot`（保持既有签名兼容，不再隐式拉起后台公网 STUN）。
pub fn read_local_net_env_fast(_runtime: Option<&tokio::runtime::Handle>) -> PeerNetEnvSnapshot {
    read_local_net_probe_fast().env
}

/// 在后台异步单飞预热本机完整网络环境（仅在收到远端 `DiagProbeRequest` 等显式诊断事件且缓存过期时调用）。
pub fn warm_local_net_env_async(runtime: &tokio::runtime::Handle) {
    let stale = {
        let guard = env_cache().read().unwrap_or_else(|p| p.into_inner());
        guard
            .stun_updated_at
            .is_none_or(|ts| ts.elapsed() >= STUN_ENV_CACHE_TTL)
    };
    if !stale || LOCAL_NET_ENV_REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    let flag_guard = RefreshFlagGuard(&LOCAL_NET_ENV_REFRESHING);
    runtime.spawn(async move {
        let _flag_guard = flag_guard;
        let _ = refresh_local_net_probe_full().await;
    });
}

/// 完整诊断汇总代理与 STUN，后台网卡任务异常时采用快缓存同源的接口快照。
pub async fn refresh_local_net_probe_full() -> LocalNetProbeSnapshot {
    let started = Instant::now();
    let local_fut = tokio::task::spawn_blocking(detect_local_network_env);
    let stun_fut = probe_stun_topology();
    let (local_res, stun) = tokio::join!(local_fut, stun_fut);
    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
    let local = local_res.unwrap_or_else(|_| detect_local_interface_env());
    let reflexive_addr = stun
        .external_addr
        .or_else(|| stun.observations.first().map(|obs| obs.mapped_addr))
        .map(|addr| addr.to_string());
    let checked_at_label = Some(Local::now().format("%H:%M:%S").to_string());
    let fresh = PeerNetEnvSnapshot {
        nat_kind: stun.topology.into_domain(),
        has_global_ipv6: local.has_global_ipv6,
        tun_interface: local.tun_interface,
        proxy_detected: local.proxy_detected,
        hw_encode: false,
        capture_backend: String::new(),
        missing_permissions: Vec::new(),
    };
    {
        let mut guard = env_cache().write().unwrap_or_else(|p| p.into_inner());
        guard.snapshot = fresh.clone();
        guard.nic_checked_at = Instant::now();
        guard.stun_updated_at = Some(Instant::now());
        guard.last_probe_ms = Some(elapsed_ms);
        guard.reflexive_addr = reflexive_addr.clone();
        guard.checked_at_label = checked_at_label.clone();
    }
    LocalNetProbeSnapshot {
        env: fresh,
        probed: true,
        probe_elapsed_ms: Some(elapsed_ms),
        reflexive_addr,
        checked_at_label,
    }
}

/// 执行完整本机网络环境探测并返回 `PeerNetEnvSnapshot`（兼容既有调用点）。
pub async fn refresh_local_net_env_full() -> PeerNetEnvSnapshot {
    refresh_local_net_probe_full().await.env
}

/// `DiagProbeRequest` 被控端回包参数包。
pub(crate) struct DiagProbeReplyArgs<'a> {
    pub probe_id: u64,
    pub client_send_us: u64,
    pub echo_bytes: u32,
    pub hw_encode: bool,
    pub capture_backend: &'a str,
    pub missing_permissions: Vec<String>,
}

/// 被控端收到 `ControlMessage::DiagProbeRequest` 时零阻塞填充 `host_env` 并优先沿活跃 WebRTC P2P 通道回传。
pub(crate) fn reply_diag_probe_request(
    peer: &Arc<IrohPeerTransport>,
    webrtc_slot: Option<&WebRtcSessionSlot>,
    args: DiagProbeReplyArgs<'_>,
) {
    if let Ok(current) = tokio::runtime::Handle::try_current() {
        warm_local_net_env_async(&current);
    }
    let mut host_env = read_local_net_env_fast(None);
    host_env.hw_encode = args.hw_encode;
    host_env.capture_backend = args.capture_backend.to_owned();
    host_env.missing_permissions = args.missing_permissions;
    let resp = build_diag_probe_response(
        args.probe_id,
        args.client_send_us,
        args.echo_bytes,
        host_env,
    );
    if let Some(slot) = webrtc_slot
        && slot.try_send_control_p2p(&resp)
    {
        return;
    }
    if !peer.try_enqueue_control(resp.clone()) {
        let peer_async = Arc::clone(peer);
        let slot_async = webrtc_slot.cloned();
        tokio::spawn(async move {
            if let Some(slot) = slot_async {
                let _ = slot.send_control_prefer_p2p(&peer_async, &resp).await;
            } else {
                let _ = peer_async.send_control(&resp).await;
            }
        });
    }
}

/// 慢读取/目录树枚举结束后是否允许提交剪贴板状态或继续发送的裁决结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardPostReadGate {
    /// 实时状态有效且序列号未漂移，可提交并发送。
    Proceed,
    /// 剪贴板序列号在慢读取期间已变化，跳过本次结果并保留旧游标等待下一拍读最新内容。
    RetryLater,
    /// 会话已取消、关闭同步、失去归属或关闭文件传输，必须拦截提交且不推进游标。
    Cancelled,
}

/// 统一复核慢读取结束后的实时状态与剪贴板序列号（状态失配优先取消，防止陈旧代次覆写）。
pub fn evaluate_clipboard_slow_read_gate(
    live_ok: bool,
    seq_before: Option<u64>,
    seq_after: Option<u64>,
) -> ClipboardPostReadGate {
    if !live_ok {
        ClipboardPostReadGate::Cancelled
    } else if seq_after != seq_before {
        ClipboardPostReadGate::RetryLater
    } else {
        ClipboardPostReadGate::Proceed
    }
}

/// 在成功发送文件供给后统一提交两级游标并清空文本/图像出站去重缓存，确保 `文本 A → 文件 → 文本 A` 再次发送。
pub fn commit_file_offer_sent(
    last_files_cursor: &mut nndesk_infrastructure::ClipboardFilesCursor,
    last_polled_seq: &mut Option<u64>,
    last_sent: &mut Option<(u64, blake3::Hash)>,
    candidate_files_cursor: nndesk_infrastructure::ClipboardFilesCursor,
    seq_before: Option<u64>,
) {
    *last_files_cursor = candidate_files_cursor;
    *last_polled_seq = seq_before;
    *last_sent = None;
}

/// 判断当前轮询序列号是否已被同会话消费（如已成功供给文件），避免混合格式剪贴板重放同序列文本。
pub fn should_skip_poll_for_same_seq(
    seq_before: Option<u64>,
    last_polled_seq: Option<u64>,
) -> bool {
    matches!(seq_before, Some(seq) if seq != 0 && last_polled_seq == Some(seq))
}

/// 判断当前剪贴板序列号是否命中已成功供给文件的批次；命中时跳过粘贴前抢同步，避免同序列混合文本撤回对端挂载。
pub fn should_skip_pre_paste_for_offered_files(
    current_seq: Option<u64>,
    last_offered_file_seq: u64,
) -> bool {
    matches!(current_seq, Some(seq) if seq != 0 && last_offered_file_seq == seq)
}

/// 旧版 `FEAT_REMOTE_FILE_OFFER` 剪贴板文件采集结果。
#[derive(Debug, PartialEq, Eq)]
pub enum LegacyClipboardFilesOutcome {
    /// 成功采集并登记白名单的顶层普通文件列表。
    Offered(Vec<nndesk_protocol::OfferedRemoteFile>),
    /// 剪贴板仍持有同一批文件或处于回声/隐私/虚源跳过态，调用方不得落入文本/图像轮询。
    UnchangedActive,
    /// 当前剪贴板不含可供给的顶层普通文件（或已全部被安全策略过滤）。
    Empty,
    /// 读取失败（例如剪贴板瞬时占用），调用方不得推进游标并应下一拍重试。
    RetryLater,
}

/// 锁外准备完成的旧版剪贴板普通文件清单；尚未写入 `HostFileAccessGuard` 白名单。
#[derive(Debug)]
pub struct PreparedLegacyClipboardFiles {
    prepared_paths: Vec<PathBuf>,
    files: Vec<nndesk_protocol::OfferedRemoteFile>,
}

impl PreparedLegacyClipboardFiles {
    /// 返回即将下发给对端的顶层普通文件元数据列表。
    pub fn files(&self) -> &[nndesk_protocol::OfferedRemoteFile] {
        &self.files
    }

    /// 返回待在短临界区内写入白名单的已规范化文件路径。
    pub fn prepared_paths(&self) -> &[PathBuf] {
        &self.prepared_paths
    }

    /// 消费自身取出待发送的旧版文件列表。
    pub fn into_files(self) -> Vec<nndesk_protocol::OfferedRemoteFile> {
        self.files
    }

    /// 仅在状态复核通过后执行纯内存白名单原子提交。
    pub fn commit_whitelist(&self, file_guard: Option<&HostFileAccessGuard>) {
        let _ = self.commit_whitelist_with_rollback(file_guard);
    }

    /// 执行纯内存白名单提交并返回修订号绑定的回滚令牌，供发送前漂移或发送失败时精确撤销候选。
    pub fn commit_whitelist_with_rollback(
        &self,
        file_guard: Option<&HostFileAccessGuard>,
    ) -> Option<nndesk_infrastructure::ClipboardOfferRollback> {
        file_guard.and_then(|guard| {
            guard.commit_clipboard_offered_files_with_rollback(&self.prepared_paths)
        })
    }
}

/// 两阶段旧版剪贴板文件采集准备结果，使调用方能把慢 I/O 与 `ClipGate` 提交锁完全解耦。
#[derive(Debug)]
pub enum PreparedLegacyClipboardFilesOutcome {
    /// 至少存在一个通过安全校验的顶层普通文件，等待短临界区提交白名单后发送。
    Prepared(PreparedLegacyClipboardFiles),
    /// 读到了剪贴板文件列表，但全部被安全策略过滤或非普通文件；提交阶段应清空旧白名单且不得退回文本通道。
    AllFiltered,
    /// 剪贴板仍持有同一批文件或处于回声/隐私/虚源跳过态；调用方必须跳过文本/图像轮询并保留当前状态。
    UnchangedActive,
    /// 当前剪贴板不含文件列表。
    Empty,
    /// 读取失败，调用方应保持旧游标并在下一拍重试。
    RetryLater,
}

/// 在锁外完成旧版 `FEAT_REMOTE_FILE_OFFER` 剪贴板文件读取、规范化、黑名单过滤与元数据收集（不修改白名单）。
pub fn prepare_offered_clipboard_files_since(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
    cursor: &mut nndesk_infrastructure::ClipboardFilesCursor,
    file_guard: Option<&HostFileAccessGuard>,
) -> PreparedLegacyClipboardFilesOutcome {
    let prev_cursor = *cursor;
    let raw_paths: Vec<PathBuf> = match clipboard.poll_changed_files_state_since(cursor) {
        Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(paths)) if !paths.is_empty() => {
            paths.into_iter().take(64).collect()
        }
        Ok(nndesk_infrastructure::ClipboardFilesPoll::UnchangedActive) => {
            return PreparedLegacyClipboardFilesOutcome::UnchangedActive;
        }
        Ok(nndesk_infrastructure::ClipboardFilesPoll::Changed(_))
        | Ok(nndesk_infrastructure::ClipboardFilesPoll::Absent) => {
            return PreparedLegacyClipboardFilesOutcome::Empty;
        }
        Err(err) => {
            *cursor = prev_cursor;
            tracing::warn!(%err, "桌面被控端读取旧版剪贴板文件列表失败，等待下一拍重试");
            return PreparedLegacyClipboardFilesOutcome::RetryLater;
        }
    };
    let candidate_paths = match file_guard {
        Some(guard) => guard.prepare_clipboard_offered_files(&raw_paths),
        None => raw_paths,
    };
    let mut accepted_paths = Vec::new();
    let mut offered = Vec::new();
    for path in candidate_paths {
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        offered.push(nndesk_protocol::OfferedRemoteFile {
            file_name: name.to_owned(),
            remote_path: path.to_string_lossy().into_owned(),
            size_bytes: meta.len(),
        });
        accepted_paths.push(path);
    }
    if offered.is_empty() {
        PreparedLegacyClipboardFilesOutcome::AllFiltered
    } else {
        PreparedLegacyClipboardFilesOutcome::Prepared(PreparedLegacyClipboardFiles {
            prepared_paths: accepted_paths,
            files: offered,
        })
    }
}

/// 使用外部独立游标增量提取可供主控端按需拉取的普通文件列表（上限 64 个），返回四态结果并同步维护白名单。
pub fn collect_offered_clipboard_files_since(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
    cursor: &mut nndesk_infrastructure::ClipboardFilesCursor,
    file_guard: Option<&HostFileAccessGuard>,
) -> LegacyClipboardFilesOutcome {
    match prepare_offered_clipboard_files_since(clipboard, cursor, file_guard) {
        PreparedLegacyClipboardFilesOutcome::Prepared(prepared) => {
            prepared.commit_whitelist(file_guard);
            LegacyClipboardFilesOutcome::Offered(prepared.into_files())
        }
        PreparedLegacyClipboardFilesOutcome::AllFiltered => {
            if let Some(guard) = file_guard {
                guard.commit_clipboard_offered_files(&[]);
            }
            LegacyClipboardFilesOutcome::Empty
        }
        PreparedLegacyClipboardFilesOutcome::UnchangedActive => {
            LegacyClipboardFilesOutcome::UnchangedActive
        }
        PreparedLegacyClipboardFilesOutcome::Empty => LegacyClipboardFilesOutcome::Empty,
        PreparedLegacyClipboardFilesOutcome::RetryLater => LegacyClipboardFilesOutcome::RetryLater,
    }
}

/// 从被控端系统剪贴板增量提取普通文件列表（兼容旧签名：以临时游标薄包装 `collect_offered_clipboard_files_since`）。
pub fn collect_offered_clipboard_files(
    clipboard: &nndesk_infrastructure::SystemClipboardPort,
    file_guard: Option<&HostFileAccessGuard>,
) -> Option<Vec<nndesk_protocol::OfferedRemoteFile>> {
    let mut cursor = nndesk_infrastructure::ClipboardFilesCursor::default();
    match collect_offered_clipboard_files_since(clipboard, &mut cursor, file_guard) {
        LegacyClipboardFilesOutcome::Offered(files) => Some(files),
        LegacyClipboardFilesOutcome::UnchangedActive
        | LegacyClipboardFilesOutcome::Empty
        | LegacyClipboardFilesOutcome::RetryLater => None,
    }
}
