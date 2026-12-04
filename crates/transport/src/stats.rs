//! QUIC 连接路径观测与滑动窗口链路统计采样（DirectLan / DirectWan / Relay / 微秒浮点 RTT / 丢包 / 码率）。
//!
//! 设计要点：
//! - 将路径 RTT 从 `as_millis()` 整数截断升级为微秒级浮点计算（`rtt_ms_f32`）与非零向上取整毫秒，
//!   彻底根治局域网 `<1ms` RTT 被截断为 `0` 导致视频发送预算退化为 120ms 的缺陷；
//! - 优先基于当前活跃路径的 `PathStats` 扣除 PLPMTUD MTU 探针包计算真实业务丢包率，
//!   并在路径切换时自动重置滑动基线，避免历史旧路径丢包污染新打通路径的 ABR 决策。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::{Duration, Instant},
};

use iroh::{
    TransportAddr,
    endpoint::{Connection, PathId, PathStats},
};
use nndesk_application::ports::transport::PeerConnectionStats;
use nndesk_domain::TransportPathKind;

const MIN_STATS_WINDOW_SECS: f64 = 0.05;
const MIN_RELIABLE_LOSS_SAMPLE_PACKETS: u64 = 5;
/// 滑动丢包统计窗长（1.5 秒）：参考 iroh-live 2s 窗口实践并略作收紧，消除 50ms 微窗单包丢包制造的 20% 伪尖刺。
const LOSS_SLIDING_WINDOW: Duration = Duration::from_millis(1_500);
/// 滑动窗内达到可靠直报的最小总发包数；低于此阈值时按样本占比平滑衰减，避免低频心跳/静态画面单包丢失误杀码率。
const MIN_SLIDING_LOSS_PACKETS: u64 = 20;
/// 单次突发丢包快速直通阈值：同一采样间隔内发出 >= 20 包且丢包 >= 3 包时跳过长窗惯性，立即反映真实网络恶化。
const FAST_BURST_MIN_SENT: u64 = 20;
const FAST_BURST_MIN_LOST: u64 = 3;

/// 活跃连接路径实时快照（保留原始微秒级 `Duration` 与浮点毫秒 RTT）。
#[derive(Clone, Debug)]
pub struct ConnectionPathSnapshot {
    pub path_id: Option<PathId>,
    pub path_kind: TransportPathKind,
    /// 原始路径往返时延（微秒精度，直接来自 QUIC `PathStats::rtt`）。
    pub rtt: Duration,
    /// 微秒级浮点毫秒 RTT（如 `350µs -> 0.35ms`），供 GCC-Lite 排队梯度精密追踪。
    pub rtt_ms_f32: f32,
    /// 非零向上取整的整数毫秒 RTT（亚毫秒 `<1ms` 真实链路记为 `1`，未采样 `ZERO` 记为 `0`）。
    pub rtt_ms: u32,
    pub path_stats: Option<PathStats>,
}

/// 将 `Duration` 精确换算为微秒级浮点毫秒（`f32`），保留局域网亚毫秒分辨率。
///
/// 设计原因：过去使用 `Duration::as_millis()` 会把局域网 `0.2~0.9ms` 直接截断成 `0`，
/// 导致队列超时预算误判链路未初始化并锁死在 120ms 窄预算，同时造成 ABR RTT 梯度阶跃伪抖动。
pub fn duration_to_millis_f32(rtt: Duration) -> f32 {
    if rtt.is_zero() {
        return 0.0;
    }
    let ms = rtt.as_secs_f64() * 1_000.0;
    if ms >= f64::from(f32::MAX) {
        f32::MAX
    } else {
        ms as f32
    }
}

/// 将 `Duration` 转换为对外展示与整数上限计算用的毫秒值：
/// 仅当 `rtt.is_zero()` 时返回 `0`；任何非零亚毫秒微秒值（如 `300µs`）至少计为 `1ms`。
pub fn duration_to_ceil_millis_u32(rtt: Duration) -> u32 {
    if rtt.is_zero() {
        return 0;
    }
    let micros = rtt.as_micros();
    let ceil_ms = micros.saturating_add(999) / 1_000;
    u32::try_from(ceil_ms.max(1)).unwrap_or(u32::MAX)
}

/// 判断给定 IP 地址是否属于局域网/本机直连地址段（环回、RFC1918、链路本地、CGNAT、ULA）。
pub fn classify_ip_path_kind(ip: IpAddr) -> TransportPathKind {
    match ip {
        IpAddr::V4(v4) => {
            if is_lan_ipv4(v4) {
                TransportPathKind::DirectLan
            } else {
                TransportPathKind::DirectWan
            }
        }
        IpAddr::V6(v6) => {
            if is_lan_ipv6(v6) {
                TransportPathKind::DirectLan
            } else {
                TransportPathKind::DirectWan
            }
        }
    }
}

/// 判定 IPv4 是否位于环回、私有内网、链路本地或运营商级内网段。
fn is_lan_ipv4(addr: Ipv4Addr) -> bool {
    let octets = addr.octets();
    addr.is_loopback()
        || addr.is_private()
        || addr.is_link_local()
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 0b0100_0000)
}

/// 判定 IPv6 是否位于环回、唯一本地地址（ULA `fc00::/7`）、链路本地或映射的局域网 IPv4。
fn is_lan_ipv6(addr: Ipv6Addr) -> bool {
    if let Some(mapped) = addr.to_ipv4_mapped() {
        return is_lan_ipv4(mapped);
    }
    let segments = addr.segments();
    addr.is_loopback() || (segments[0] & 0xfe00) == 0xfc00 || (segments[0] & 0xffc0) == 0xfe80
}

/// 从 Iroh `Connection` 采样当前选中的活跃网络路径标识、类型与微秒级 RTT。
pub fn inspect_connection_path(conn: &Connection) -> ConnectionPathSnapshot {
    let paths = conn.paths();
    let selected = paths
        .iter()
        .find(|path| path.is_selected())
        .or_else(|| paths.iter().next());

    let Some(path) = selected else {
        return ConnectionPathSnapshot {
            path_id: None,
            path_kind: TransportPathKind::Connecting,
            rtt: Duration::ZERO,
            rtt_ms_f32: 0.0,
            rtt_ms: 0,
            path_stats: None,
        };
    };

    let path_id = Some(path.id());
    let path_kind = match path.remote_addr() {
        TransportAddr::Ip(socket_addr) => classify_ip_path_kind(socket_addr.ip()),
        TransportAddr::Relay(_) => TransportPathKind::Relay,
        _ => TransportPathKind::Connecting,
    };
    let stats = path.stats();
    let rtt = stats.rtt;
    let rtt_ms_f32 = duration_to_millis_f32(rtt);
    let rtt_ms = duration_to_ceil_millis_u32(rtt);

    ConnectionPathSnapshot {
        path_id,
        path_kind,
        rtt,
        rtt_ms_f32,
        rtt_ms,
        path_stats: Some(stats),
    }
}

/// 提取当前活跃路径扣除 PLPMTUD MTU 探针后的有效已发包与真实丢包计数。
///
/// MTU 探针故意发送超长包检测黑洞，其丢失属于正常探测而非网络拥塞，必须剔除以防 ABR 误降码率。
pub fn effective_path_packet_counters(stats: &PathStats) -> (u64, u64) {
    let sent = stats.sent_packets.saturating_sub(stats.sent_plpmtud_probes);
    let lost = stats.lost_packets.saturating_sub(stats.lost_plpmtud_probes);
    (sent, lost.min(sent))
}

/// 根据单个采样窗口的增量发送/丢包计数计算实时丢包率（百分比 `[0.0, 100.0]`）。
///
/// - 无新发包时按 0.75 平滑衰减并在 `< 0.05%` 时归零，防止静态画面锁死历史丢包；
/// - 极小包样本（`< 5` 包，如低频心跳）采用保守加权避免单包丢失制造 100% 伪尖刺；
/// - 正常流媒体包量（`>= 5` 包）直接反映真实实时丢包比例。
pub fn compute_window_loss_pct(delta_sent: u64, delta_lost: u64, prev_loss_pct: f32) -> f32 {
    let prev = prev_loss_pct.clamp(0.0, 100.0);
    if delta_sent == 0 {
        let decayed = prev * 0.75;
        return if decayed < 0.05 { 0.0 } else { decayed };
    }
    let bounded_lost = delta_lost.min(delta_sent);
    let instant_pct =
        ((bounded_lost as f64) / (delta_sent as f64) * 100.0).clamp(0.0, 100.0) as f32;
    if delta_sent < MIN_RELIABLE_LOSS_SAMPLE_PACKETS {
        (prev * 0.6 + instant_pct * 0.4).clamp(0.0, 100.0)
    } else {
        instant_pct
    }
}

/// 滑动丢包统计桶：记录单次采样周期的增量发包与丢包计数。
#[derive(Clone, Copy, Debug)]
struct LossWindowBucket {
    sampled_at: Instant,
    delta_sent: u64,
    delta_lost: u64,
}

/// 聚合滑动窗口内的累计发包/丢包桶并计算稳健实时丢包率（百分比 `[0.0, 100.0]`）。
///
/// 设计原因与取舍：
/// - 传统 50ms~250ms 单帧微窗在静态桌面或轻度操作期间仅有 5~10 个 UDP 包，1 个乱序/Wi-Fi 重传包就会制造 10%~20%
///   虚假丢包尖刺，诱发 ABR 频繁暴降码率导致画面忽糊忽清；
/// - 改为 1.5 秒滑动窗口汇总（可靠门槛 `>= 20` 包），同时对单周期 `>= 20` 包且丢 `>= 3` 包的真实重度丢包保留即时快通道，
///   在抗误报与真拥塞止血之间取得平衡。
pub fn aggregate_sliding_loss_pct(
    window_sent: u64,
    window_lost: u64,
    recent_delta_sent: u64,
    recent_delta_lost: u64,
    prev_loss_pct: f32,
) -> f32 {
    let prev = prev_loss_pct.clamp(0.0, 100.0);
    if window_sent == 0 {
        let decayed = prev * 0.75;
        return if decayed < 0.05 { 0.0 } else { decayed };
    }
    if recent_delta_sent >= FAST_BURST_MIN_SENT && recent_delta_lost >= FAST_BURST_MIN_LOST {
        let burst_pct = ((recent_delta_lost.min(recent_delta_sent) as f64)
            / (recent_delta_sent as f64)
            * 100.0)
            .clamp(0.0, 100.0) as f32;
        let window_pct = ((window_lost.min(window_sent) as f64) / (window_sent as f64) * 100.0)
            .clamp(0.0, 100.0) as f32;
        return burst_pct.max(window_pct);
    }
    let bounded_lost = window_lost.min(window_sent);
    let raw_pct = ((bounded_lost as f64) / (window_sent as f64) * 100.0).clamp(0.0, 100.0) as f32;
    if window_sent < MIN_SLIDING_LOSS_PACKETS {
        let confidence = (window_sent as f32) / (MIN_SLIDING_LOSS_PACKETS as f32);
        let damped = raw_pct * confidence;
        (prev * (1.0 - confidence * 0.5) + damped * 0.5).clamp(0.0, 100.0)
    } else {
        raw_pct
    }
}

/// 基于连接与活跃路径累计计数器计算实时窗口丢包率、微秒浮点 RTT 与上下行码率的滑动采样器。
#[derive(Debug)]
pub struct ConnectionStatsTracker {
    last_sample_at: Instant,
    last_path_id: Option<PathId>,
    last_path_kind: TransportPathKind,
    last_tx_bytes: u64,
    last_rx_bytes: u64,
    last_sent_packets: u64,
    last_lost_packets: u64,
    loss_buckets: VecDeque<LossWindowBucket>,
    last_tx_kbps: u32,
    last_rx_kbps: u32,
    last_loss_pct: f32,
    last_rtt_ms_f32: f32,
    last_window_sent_packets: u64,
    last_delta_sent_packets: u64,
}

impl ConnectionStatsTracker {
    /// 以连接建立时刻的初始路径与计数器构造统计采样器。
    pub fn new(conn: &Connection) -> Self {
        let path = inspect_connection_path(conn);
        let raw = conn.stats();
        let (sent_packets, lost_packets) = path
            .path_stats
            .as_ref()
            .map(effective_path_packet_counters)
            .unwrap_or((raw.sent_packets, raw.lost_packets));
        Self {
            last_sample_at: Instant::now(),
            last_path_id: path.path_id,
            last_path_kind: path.path_kind,
            last_tx_bytes: raw.udp_tx.bytes,
            last_rx_bytes: raw.udp_rx.bytes,
            last_sent_packets: sent_packets,
            last_lost_packets: lost_packets,
            loss_buckets: VecDeque::with_capacity(32),
            last_tx_kbps: 0,
            last_rx_kbps: 0,
            last_loss_pct: 0.0,
            last_rtt_ms_f32: path.rtt_ms_f32,
            last_window_sent_packets: 0,
            last_delta_sent_packets: 0,
        }
    }

    /// 返回最近一次采样到的微秒级浮点 RTT（毫秒）。
    pub fn last_rtt_ms_f32(&self) -> f32 {
        self.last_rtt_ms_f32
    }

    /// 返回 1.5 秒滑动窗口内的累计有效发包数（供 ABR 感知静默窗口）。
    pub fn last_window_sent_packets(&self) -> u64 {
        self.last_window_sent_packets
    }

    /// 返回最近单个采样间隔内的新增发包数（`window_sent == 0` 判定依据）。
    pub fn last_delta_sent_packets(&self) -> u64 {
        self.last_delta_sent_packets
    }

    /// 采样当前连接最新路径、微秒级 RTT、1.5 秒滑动窗口丢包率与实时上下行码率。
    pub fn sample(&mut self, conn: &Connection) -> PeerConnectionStats {
        let path = inspect_connection_path(conn);
        self.last_rtt_ms_f32 = path.rtt_ms_f32;
        let raw = conn.stats();
        let now = Instant::now();
        let (cur_sent, cur_lost) = path
            .path_stats
            .as_ref()
            .map(effective_path_packet_counters)
            .unwrap_or((raw.sent_packets, raw.lost_packets));

        // 活跃路径切换（如 Relay -> DirectLan）时立即重置滑动丢包桶，避免旧路径历史丢包污染新路径。
        if path.path_id != self.last_path_id || path.path_kind != self.last_path_kind {
            self.last_path_id = path.path_id;
            self.last_path_kind = path.path_kind;
            self.last_sent_packets = cur_sent;
            self.last_lost_packets = cur_lost;
            self.loss_buckets.clear();
            self.last_loss_pct = 0.0;
            self.last_window_sent_packets = 0;
            self.last_delta_sent_packets = 0;
        }

        let elapsed_secs = now
            .saturating_duration_since(self.last_sample_at)
            .as_secs_f64();

        // 采样间隔至少 50ms 再刷新速率与丢包窗口，避免高频轮询产生除零尖刺。
        if elapsed_secs >= MIN_STATS_WINDOW_SECS {
            let delta_tx = raw.udp_tx.bytes.saturating_sub(self.last_tx_bytes);
            let delta_rx = raw.udp_rx.bytes.saturating_sub(self.last_rx_bytes);
            let delta_sent = cur_sent.saturating_sub(self.last_sent_packets);
            let delta_lost = cur_lost
                .saturating_sub(self.last_lost_packets)
                .min(delta_sent);

            self.last_tx_kbps = bytes_to_kbps(delta_tx, elapsed_secs);
            self.last_rx_kbps = bytes_to_kbps(delta_rx, elapsed_secs);
            self.last_delta_sent_packets = delta_sent;

            if delta_sent > 0 {
                self.loss_buckets.push_back(LossWindowBucket {
                    sampled_at: now,
                    delta_sent,
                    delta_lost,
                });
            }
            while let Some(front) = self.loss_buckets.front() {
                if now.saturating_duration_since(front.sampled_at) > LOSS_SLIDING_WINDOW {
                    let _ = self.loss_buckets.pop_front();
                } else {
                    break;
                }
            }
            let (win_sent, win_lost) = self.loss_buckets.iter().fold((0u64, 0u64), |acc, b| {
                (
                    acc.0.saturating_add(b.delta_sent),
                    acc.1.saturating_add(b.delta_lost),
                )
            });
            self.last_window_sent_packets = win_sent;
            self.last_loss_pct = aggregate_sliding_loss_pct(
                win_sent,
                win_lost,
                delta_sent,
                delta_lost,
                self.last_loss_pct,
            );

            self.last_sample_at = now;
            self.last_tx_bytes = raw.udp_tx.bytes;
            self.last_rx_bytes = raw.udp_rx.bytes;
            self.last_sent_packets = cur_sent;
            self.last_lost_packets = cur_lost;
        }

        PeerConnectionStats {
            path_kind: path.path_kind,
            rtt_ms: path.rtt_ms,
            packet_loss_pct: self.last_loss_pct,
            tx_bitrate_kbps: self.last_tx_kbps,
            rx_bitrate_kbps: self.last_rx_kbps,
        }
    }
}

/// 将统计窗口内传输字节数换算为 kbps，并安全饱和到 `u32::MAX`。
fn bytes_to_kbps(bytes: u64, elapsed_secs: f64) -> u32 {
    if elapsed_secs <= 0.0 || bytes == 0 {
        return 0;
    }
    let kbps = ((bytes as f64) * 8.0 / 1000.0) / elapsed_secs;
    if kbps >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        kbps.round() as u32
    }
}
