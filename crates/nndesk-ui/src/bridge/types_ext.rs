//! 硬件编解码、虚拟驱动、后台服务与链路诊断桥接值对象（自 `bridge/types.rs` 拆离）。
//!
//! @author kongweiguang

use nndesk_session_core::{LinkDiagReport, PeerNetEnvSnapshot};

/// 硬件编解码设置失败；服务同步错误保留原操作 revision，本机落盘错误则明确为 None。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareCodecSettingError {
    pub message: String,
    pub config_revision: Option<u64>,
}

impl HardwareCodecSettingError {
    /// 构造不属于配置修订链的本机偏好落盘失败。
    pub fn local(message: String) -> Self {
        Self {
            message,
            config_revision: None,
        }
    }

    /// 构造绑定原失败操作的服务配置同步失败，供 UI 按 revision 精确恢复。
    pub fn service(config_revision: u64, message: String) -> Self {
        Self {
            message,
            config_revision: Some(config_revision),
        }
    }
}

/// 硬件编解码加速当前运行态模式（供「设置 → 常规」诚实呈现就绪、主动关闭或驱动异常自动保护降级态）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HardwareCodecMode {
    /// 硬件编解码正常启用（至少具备硬编或硬解能力）。
    #[default]
    Active,
    /// 已允许硬件加速，但本机未检测到可用硬件编解码器，自动使用软件编解码。
    NoHardwareDetected,
    /// 当前平台尚未实现 GPU 硬件编解码后端，明确区别于未检测到硬件或驱动故障。
    PlatformUnsupported,
    /// 用户在设置中手动关闭硬件编解码加速。
    DisabledByUser,
    /// 外部启动参数或环境变量强制禁用硬件编解码（设置开关置灰只读）。
    DisabledByEnvOrCli,
    /// 后台服务受启动配置或外部管理策略禁用，本机另一角色能力仍应独立展示。
    DisabledByPolicy,
    /// 隔离探针捕获显卡驱动异常，已自动熔断降级至 OpenH264 软件编解码。
    DriverFaultFallback,
    /// 隔离探针本次因超时、启动失败或输出异常等临时因素未完成判定，当前临时使用软件编解码。
    ProbeUnavailable,
}

/// 硬件编解码故障/降级状态的来源侧标识，用于区分本机解码器异常与后台服务编码器异常。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HardwareCodecSource {
    /// 内嵌单进程模式或本机主控端解码器侧。
    #[default]
    Local,
    /// 后台系统服务被控端侧。
    HostService,
    /// 本机与后台系统服务两侧同时存在故障/降级。
    Both,
}

/// 面向「设置 → 常规」与主控制台轻提示的硬件编解码状态快照。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HardwareCodecStatusSnapshot {
    pub mode: HardwareCodecMode,
    pub hw_encoder: bool,
    pub hw_decoder: bool,
    /// 因显卡驱动异常自动熔断时附带的标准化十六进制退出码（如 `0xC0000094`）。
    pub fault_code_hex: Option<String>,
    /// 因显卡驱动异常自动熔断时附带的简明中文原因摘要。
    pub fault_reason: Option<String>,
    /// 是否本次启动刚刚首次捕获到驱动异常，供主控制台展示单次非阻塞提示。
    pub freshly_tripped_fault: bool,
    /// 当前故障/降级状态来源侧（健康或内嵌模式默认为本机）。
    pub source: HardwareCodecSource,
    /// 当前桌面实例是否已进入后台系统服务委派模式。
    pub service_delegated: bool,
    /// 委派模式下是否已与服务控制面连通。
    pub service_connected: bool,
    /// 驱动故障首次落盘记录时间戳（Unix 秒），供主控制台按故障事件去重提示。
    pub fault_recorded_at_unix: Option<u64>,
}

impl Default for HardwareCodecStatusSnapshot {
    /// 返回默认就绪快照（便于纯内存测试桩与无驱动故障场景零样板构造）。
    fn default() -> Self {
        Self {
            mode: HardwareCodecMode::Active,
            hw_encoder: true,
            hw_decoder: true,
            fault_code_hex: None,
            fault_reason: None,
            freshly_tripped_fault: false,
            source: HardwareCodecSource::Local,
            service_delegated: false,
            service_connected: false,
            fault_recorded_at_unix: None,
        }
    }
}

/// 虚拟外设驱动的本机就绪度分层，用于在设置页如实表达就绪、可一键安装/启用或不支持态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DriverReadiness {
    /// 驱动或成对虚拟外设已安装并可立即投入远控会话使用。
    Ready,
    /// 驱动尚未安装或未配置，需引导安装或获取外部驱动。
    #[default]
    NeedsInstall,
    /// 检测到本机已具备可一键启用或修复的官方驱动条件（如 Steam 官方 WHQL 虚拟声卡）。
    ActionAvailable,
    /// 当前操作系统或运行形态暂不支持该外设驱动管理。
    Unsupported,
}

/// 单个可供用户在「设置 → 驱动」下拉框中查看或选定的本机驱动候选项。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverChoiceOption {
    /// 稳定驱动/端点标识（用于持久化与底层路由精确绑定）。
    pub id: String,
    /// 下拉框主展示名称（如 `Virtual Display Driver (MttVDD)` 或 `Steam 虚拟声卡`）。
    pub label: String,
    /// 面向用户的补充说明（如通道配对详情、控制能力或权限受限原因）。
    pub detail: String,
    /// 是否处于完全就绪可选态（`false` 时在下拉中呈现为受限/禁用态，清晰解释原因）。
    pub ready: bool,
}

/// 虚拟显示器驱动状态摘要（如 MttVDD / SudoVDA / Parsec / Amyuni）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualDisplayDriverSummary {
    pub readiness: DriverReadiness,
    pub driver_label: String,
    pub detail: String,
    pub can_install_bundled: bool,
    pub download_url: Option<String>,
    /// 本机探测到的全部虚拟显示器驱动候选列表（按默认优先级排序）。
    pub available_drivers: Vec<DriverChoiceOption>,
    /// 是否存在 NNDesk 托管安装的 MttVDD 标记。
    pub managed_vdd_installed: bool,
}

impl Default for VirtualDisplayDriverSummary {
    /// 返回默认的未安装虚拟显示器驱动摘要，提示安装后可解锁独占虚拟屏与无头远控，并附带官方下载页出口。
    fn default() -> Self {
        Self {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: crate::i18n::t("common.driver.not_installed").to_owned(),
            detail: crate::i18n::t("common.driver.vdd_default_detail").to_owned(),
            can_install_bundled: false,
            download_url: Some(
                "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/latest"
                    .to_owned(),
            ),
            available_drivers: Vec::new(),
            managed_vdd_installed: false,
        }
    }
}

/// 虚拟麦克风（成对渲染+录音虚拟声卡）驱动状态摘要。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualAudioDriverSummary {
    pub readiness: DriverReadiness,
    pub driver_label: String,
    pub detail: String,
    pub can_enable_steam_audio: bool,
    pub vb_cable_url: Option<String>,
    /// 本机探测到的全部成对虚拟麦克风声卡候选列表（按家族优先级排序）。
    pub available_drivers: Vec<DriverChoiceOption>,
}

impl Default for VirtualAudioDriverSummary {
    /// 返回默认的未配置虚拟麦克风摘要，明确告知仍可使用扬声器语音对讲。
    fn default() -> Self {
        Self {
            readiness: DriverReadiness::NeedsInstall,
            driver_label: crate::i18n::t("common.driver.not_configured").to_owned(),
            detail: crate::i18n::t("common.driver.audio_default_detail").to_owned(),
            can_enable_steam_audio: false,
            vb_cable_url: Some("https://vb-audio.com/Cable/".to_owned()),
            available_drivers: Vec::new(),
        }
    }
}

/// 本机虚拟外设与驱动状态聚合快照（含虚拟显示器、虚拟麦克风及最近一次操作反馈）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PeripheralDriverSnapshot {
    pub virtual_display: VirtualDisplayDriverSummary,
    pub virtual_audio: VirtualAudioDriverSummary,
    pub busy_action: Option<String>,
    pub last_error: Option<String>,
}

/// Windows 后台系统服务（`NNDeskHostService`）运行态只读快照，供「设置 → 常规」极简单行控件渲染。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostServiceStatusSnapshot {
    /// 当前平台是否支持后台系统服务管理（仅 Windows 为 `true`，macOS/Linux 自动隐藏该行）。
    pub supported: bool,
    /// Windows SCM 中是否已注册 `NNDeskHostService`。
    pub installed: bool,
    /// Windows SCM 中服务当前是否处于运行或启动中态。
    pub running: bool,
    /// 当前桌面实例是否已成功进入后台系统服务委派模式。
    pub delegated_active: bool,
    /// 委派客户端当前是否与服务控制面保持在线 IPC 连接。
    pub ipc_online: bool,
    /// Windows SCM 报告服务处于 `StartPending` 启动过渡态。
    pub starting: bool,
    /// Windows SCM 报告服务处于 `StopPending` 停用过渡态。
    pub stopping: bool,
    /// 委派 IPC 最近一次连接尝试失败，用于区分初始「连接中…」与失败后的「连接异常」。
    pub ipc_connection_failed: bool,
    /// 客户端当前完整期望配置的单调修订号；旧服务或未跟踪时为 0。
    pub desired_config_revision: u64,
    /// 已经由服务确认的完整配置修订号，只有 Ready 状态才会推进到 desired。
    pub synced_config_revision: u64,
}

/// 主控台「设置 → 网络」单机网络预检快照（严格区分静态未测态与已完成公网 STUN 实测态）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocalNetProbeSnapshot {
    /// 本机网络环境摘要（NAT 类型、公网 IPv6、TUN 虚拟网卡、系统代理）。
    pub env: PeerNetEnvSnapshot,
    /// 是否已完成至少一次公网 STUN 探测（`false` 时 UI 展示中性灰点「待检测」）。
    pub probed: bool,
    /// 最近一次公网 STUN 探测耗时（毫秒）。
    pub probe_elapsed_ms: Option<u32>,
    /// 最近一次 STUN 观测到的公网映射地址（如 `203.0.113.8:54321`）。
    pub reflexive_addr: Option<String>,
    /// 最近一次完成探测的可读时间标签（如 `17:58:02`）。
    pub checked_at_label: Option<String>,
}

/// 主控台点击「无感诊断」返回的活跃双端联合诊断或本机单端预检结果。
#[derive(Clone, Debug, PartialEq)]
pub enum ConsoleLinkDiagOutcome {
    /// 存在活跃远控会话，已完成 1.5 秒双端联合链路吞吐与 NAT 探测。
    ActiveSession(LinkDiagReport),
    /// 当前无活跃远控会话，已完成本机单端 STUN / IPv6 / TUN 真实探测（零伪造对端数据）。
    LocalOnly(LocalNetProbeSnapshot),
}

/// 远端剪贴板显式供给文件的轻量 UI 胶囊摘要（用于会话顶缘展示非阻塞拖出与保存锚点）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OfferedRemoteFilesSummary {
    /// 单调递增供给批次号（点击 `×` 仅收起当前批次，新复制文件自动重现）。
    pub offer_id: u64,
    /// 本批次有效普通文件数量。
    pub file_count: usize,
    /// 首个文件净化后的可读文件名。
    pub primary_file_name: String,
    /// 本批次全部文件总字节数。
    pub total_bytes: u64,
}

/// 从偏好端口出发推荐一个当前未冲突的非特权本地监听端口（供 `UiAppBridge` 与 `SessionCommandBridge` 共用单一实现）。
pub(crate) fn recommend_nonprivileged_port(
    preferred: u16,
    mut is_available: impl FnMut(u16) -> bool,
) -> u16 {
    let base = if preferred < 1024 {
        preferred.saturating_add(10_000)
    } else {
        preferred
    };
    for offset in 0..=200u16 {
        let candidate = base.saturating_add(offset);
        if candidate >= 1024 && is_available(candidate) {
            return candidate;
        }
    }
    18080
}
