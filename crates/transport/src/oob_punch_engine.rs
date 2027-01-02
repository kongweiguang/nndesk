//! 一轮探测由一个 future 独占全部 socket；读、写、限速与交接共享生命周期。
//! 角色在双方观测交换后确定：稳定端单套接字有界猜端口/预测，困难端多套接字集中访问稳定端点。
//! @author kongweiguang

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use crate::{IpAddressScope, classify_ip_address_scope};
use nndesk_application::AppError;
use nndesk_domain::{
    EffectiveTraversalPlanV3, MAX_V3_PPS, MAX_V3_SOCKETS, PunchRole,
};
use nndesk_protocol::{MAX_P2P_UPGRADE_CANDIDATES, PunchMode};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;

use crate::udp_socket::bind_resilient_udp_socket;

/// IPv4 打洞池硬上限（含主 IPv4 socket），与 V3 桌面端预算 160 一致。
const MAX_SOCKETS: usize = MAX_V3_SOCKETS as usize;
/// 允许附带少量 IPv6 / 辅助 socket 与 160 条 IPv4 池同时存在。
const MAX_ENGINE_SOCKETS: usize = MAX_SOCKETS + 4;
pub(crate) const MAX_RATE: u32 = MAX_V3_PPS as u32;
pub(crate) const GRACE: Duration = Duration::from_millis(50);
/// 提名应答宽限期：失败方必须至少跨过一个完整提名重传周期才能离场，
/// 否则提名 Pong 丢包时两侧会给出不一致结果（审计 P1-06）。
pub(crate) const NOMINATION_GRACE_MIN: Duration = Duration::from_millis(120);
pub(crate) const NOMINATION_GRACE_MAX: Duration = Duration::from_millis(400);
/// 提名宽限覆盖的探测节拍倍数：配合 1/4 探测让位于备选扫描的调度，约覆盖 1.5 轮提名重传。
pub(crate) const NOMINATION_GRACE_TICKS: u32 = 6;
/// 单候选若在窗口内收不到可确认证据即降权，继续扫描备选，防止单向候选垄断整轮。
pub(crate) const TENTATIVE_DEADLINE: Duration = Duration::from_millis(320);
pub(crate) const CHALLENGE_INTERVAL: Duration = Duration::from_millis(120);
// 协调端选定一条实测路径后才置位，解决多对端口同时命中时双端各自选胜的问题。
pub(crate) const NOMINATED: u16 = 1 << 15;
// 同一公网地址下可能收到自己的探测，以发起方向区分 NAT 回环与有效对端。
pub(crate) const FOLLOWER: u16 = 1 << 14;
pub(crate) const REPLY_QUEUE_CAP: usize = 64;
pub(crate) type Path = (usize, SocketAddr);

pub struct OobPunchConfig {
    pub session_nonce: u64,
    pub local_id: String,
    pub remote_id: String,
    pub local_cert_sha256: [u8; 32],
    pub remote_cert_sha256: [u8; 32],
    pub mode: PunchMode,
    pub remote_candidates: Vec<SocketAddr>,
    pub remote_port_stride: Option<i32>,
    pub timeout: Duration,
    pub birthday_socket_count: usize,
    pub max_packets_per_sec: u32,
    pub enable_low_ttl_prewarm: bool,
    /// 双端观测交换后由规划器确定的显式计划；旧协议兼容路径为 `None`。
    pub plan: Option<nndesk_domain::TraversalPlan>,
    /// 本端在本轮计划中的角色，必须由会话层按计划填写。
    pub role: Option<PunchRole>,
    /// 由远端 NAT 档案推导出的预测端口窗口（最多 64 个，仅对公网 IPv4 展开）。
    pub remote_predicted_ports: Vec<u16>,
    /// 远端实测公网 IPv4 观测 IP（可覆盖测试/模拟器入口，正常由 NAT 档案填充）。
    pub remote_public_ipv4: Vec<Ipv4Addr>,
    /// 允许测试在环回别名上验证端口预测/生日调度；生产与默认均关闭。
    pub allow_loopback: bool,
    /// V3 四消息握手确定性推导出的最终执行计划；存在时优先驱动预算与两阶段调度。
    pub effective_plan_v3: Option<EffectiveTraversalPlanV3>,
    /// 主动探测阶段时长（不含 nomination grace）；为 `None` 时取 `effective_plan_v3` 或 `timeout`。
    pub probe_duration: Option<Duration>,
    /// 提名应答宽限时长；为 `None` 时取 `effective_plan_v3` 或 `nomination_grace(interval)`。
    pub nomination_grace: Option<Duration>,
    /// 估算信令单向/往返偏移，仅用于 `AsymmetricBirthday` 稳定端起喷延迟估算。
    pub signaling_skew: Duration,
}

impl Default for OobPunchConfig {
    /// 默认禁用无条件低 TTL 预热，速率与预算落在生产安全范围。
    fn default() -> Self {
        Self {
            session_nonce: 0,
            local_id: String::new(),
            remote_id: String::new(),
            local_cert_sha256: [0; 32],
            remote_cert_sha256: [0; 32],
            mode: PunchMode::ConeDirect,
            remote_candidates: Vec::new(),
            remote_port_stride: None,
            timeout: Duration::from_secs(3),
            birthday_socket_count: MAX_SOCKETS,
            max_packets_per_sec: 80,
            enable_low_ttl_prewarm: false,
            plan: None,
            role: None,
            remote_predicted_ports: Vec::new(),
            remote_public_ipv4: Vec::new(),
            allow_loopback: false,
            effective_plan_v3: None,
            probe_duration: None,
            nomination_grace: None,
            signaling_skew: Duration::ZERO,
        }
    }
}

pub struct OobPunchSuccess {
    pub socket: std::net::UdpSocket,
    pub local_addr: SocketAddr,
    pub remote_addr: SocketAddr,
    pub rtt: Duration,
    pub mode: PunchMode,
}

/// 生日模式使用独立端口维持多个 NAT 映射，其他模式复用单端口；池受限时按可用数量优雅降级。
pub async fn bind_punch_sockets(
    mode: PunchMode,
    birthday_count: usize,
    bind_v6: bool,
) -> Result<Vec<UdpSocket>, AppError> {
    let count = if mode == PunchMode::BirthdaySpray {
        birthday_count.clamp(1, MAX_SOCKETS)
    } else {
        1
    };
    let addr = if bind_v6 {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };
    let mut sockets = Vec::with_capacity(count);
    for _ in 0..count {
        match bind_resilient_udp_socket(addr).await {
            Ok(socket) => sockets.push(socket),
            Err(err) if !sockets.is_empty() => {
                tracing::warn!(
                    desired = count,
                    bound = sockets.len(),
                    %err,
                    "NAT 套接字池受系统限制已降级，继续使用已绑定套接字"
                );
                break;
            }
            Err(err) => return Err(transport(err)),
        }
    }
    Ok(sockets)
}

/// 保留系统错误文本供控制流诊断。
pub(crate) fn transport(error: io::Error) -> AppError {
    AppError::Transport(error.to_string())
}

/// 直接候选优先级：LAN/环回优先、其次公网 IPv6 与普通公网 IPv4 Reflexive，最后 CGNAT。
pub(crate) fn direct_target_priority(ip: IpAddr) -> u8 {
    match classify_ip_address_scope(ip) {
        IpAddressScope::Loopback => 0,
        IpAddressScope::PrivateLan | IpAddressScope::LinkLocal => 1,
        IpAddressScope::GlobalUnicast if ip.is_ipv6() => 2,
        IpAddressScope::GlobalUnicast => 3,
        IpAddressScope::CarrierGradeNat => 4,
        IpAddressScope::TunnelFake => 5,
    }
}

/// 判断候选是否可作为端口扩张目标；只允许公网 IPv4（测试显式允许环回别名）。
pub(crate) fn is_expansion_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_link_local()
                && (matches!(
                    classify_ip_address_scope(IpAddr::V4(v4)),
                    IpAddressScope::GlobalUnicast
                ) || (allow_loopback && v4.is_loopback()))
        }
        IpAddr::V6(_) => false,
    }
}

pub use crate::oob_punch_targets::{PunchSchedule, nomination_grace};
use crate::oob_punch_drive::drive;

/// 统一入口：直接网络 socket 发送。
pub async fn execute_oob_punch(
    local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
) -> Result<OobPunchSuccess, AppError> {
    type DirectHook = fn(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>;
    execute_oob_punch_internal::<DirectHook>(local_sockets, config, cancel, None).await
}

/// 可注入确定性发送钩子的入口：钩子参数为（套接字下标、本机源地址、报文、目标地址）。
/// 生产路径使用直接 socket，NAT 模拟器用它转发到网关状态机而不改变引擎调度与收包路径。
pub async fn execute_oob_punch_with_sender<F>(
    local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
    send_hook: F,
) -> Result<OobPunchSuccess, AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    execute_oob_punch_internal(local_sockets, config, cancel, Some(send_hook)).await
}

async fn execute_oob_punch_internal<F>(
    mut local_sockets: Vec<UdpSocket>,
    config: OobPunchConfig,
    cancel: CancellationToken,
    send_hook: Option<F>,
) -> Result<OobPunchSuccess, AppError>
where
    F: FnMut(usize, SocketAddr, &[u8], SocketAddr) -> io::Result<usize>,
{
    let ipv4_count = local_sockets
        .iter()
        .filter(|s| s.local_addr().is_ok_and(|a| a.is_ipv4()))
        .count();
    if local_sockets.is_empty()
        || local_sockets.len() > MAX_ENGINE_SOCKETS
        || ipv4_count > MAX_SOCKETS
        || config.remote_candidates.is_empty()
        || config.remote_candidates.len() > MAX_P2P_UPGRADE_CANDIDATES
        || config.local_id.is_empty()
        || config.remote_id.is_empty()
        || config.local_id == config.remote_id
        || config.local_cert_sha256 == [0; 32]
        || config.remote_cert_sha256 == [0; 32]
        || config.max_packets_per_sec == 0
        || config.remote_candidates.iter().any(|addr| {
            addr.port() == 0
                || addr.ip().is_unspecified()
                || addr.ip().is_multicast()
                || addr.ip() == IpAddr::V4(Ipv4Addr::BROADCAST)
        })
    {
        return Err(AppError::InvalidState("无效的打洞身份、候选或预算".into()));
    }
    if let Some(plan) = &config.plan
        && let Err(reason) = plan.validate()
    {
        return Err(AppError::InvalidState(format!("无效打洞计划：{reason}")));
    }
    let (path, rtt) = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(AppError::Cancelled("带外打洞".into())),
        result = drive(&local_sockets, &config, send_hook) => result?,
    };
    let socket = local_sockets
        .swap_remove(path.0)
        .into_std()
        .map_err(transport)?;
    drop(local_sockets);
    Ok(OobPunchSuccess {
        local_addr: socket.local_addr().map_err(transport)?,
        remote_addr: path.1,
        mode: config.mode,
        rtt,
        socket,
    })
}

