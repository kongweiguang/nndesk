//! 确定性双端内存链路仿真器（`SimPeerPair`），替代零散的 `impl PeerTransport` 手抄 Mock。
//!
//! 设计原因：网络拥塞、乱序、丢包与 2.6Mbps 窄带中继退化在真实套接字测试中难以稳定复现；
//! 本模块使用 `xorshift64` 固定种子伪随机发生器 + `VirtualClock` + 有界队列，
//! 以 100% 可复现的方式模拟延迟、抖动、丢包、乱序与带宽序列化瓶颈。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use nndesk_proto::{ControlMessage, DatagramPacket, VideoFrameHeader};

use crate::virtual_clock::VirtualClock;

/// 链路注入的逻辑消息类别。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SimPacketKind {
    Control,
    Datagram,
    Video,
}

/// 确定性弱网与中继带宽画像配置。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SimLinkProfile {
    /// 单向基础传输延迟（微秒）。
    pub base_latency_us: u64,
    /// 单向随机抖动上限（微秒，实际取 `0..=jitter_us`）。
    pub jitter_us: u64,
    /// 非可靠通道（Datagram / Video）丢包率，单位为万分比（`0..=10_000`）。
    pub drop_rate_bps: u16,
    /// 乱序概率（万分比），命中时额外附加抖动以制造后发先至。
    pub reorder_rate_bps: u16,
    /// 链路带宽上限（bit/s）；`0` 表示不限制带宽。
    pub bandwidth_bps: u64,
    /// 单方向在途与待取队列硬上限，用于测试背压与断流语义。
    pub max_queue_depth: usize,
    /// 确定性 PRNG 种子。
    pub seed: u64,
}

impl Default for SimLinkProfile {
    fn default() -> Self {
        Self::lan()
    }
}

impl SimLinkProfile {
    /// 理想低延迟局域网画像（1ms 往返、零丢包、不限带宽）。
    pub const fn lan() -> Self {
        Self {
            base_latency_us: 500,
            jitter_us: 0,
            drop_rate_bps: 0,
            reorder_rate_bps: 0,
            bandwidth_bps: 0,
            max_queue_depth: 512,
            seed: 0x5EED_CAFE_BABE_1234,
        }
    }

    /// 模拟 2.6Mbps 弱网中继 VPS 瓶颈画像（45ms 单向延迟 + 12ms 抖动）。
    pub const fn constrained_relay_2_6mbps() -> Self {
        Self {
            base_latency_us: 45_000,
            jitter_us: 12_000,
            drop_rate_bps: 0,
            reorder_rate_bps: 0,
            bandwidth_bps: 2_600_000,
            max_queue_depth: 256,
            seed: 0x2600_0000_0000_0001,
        }
    }

    /// 模拟高乱序有损移动网络（3% 丢包、10% 乱序）。
    pub const fn lossy_reorder_mobile() -> Self {
        Self {
            base_latency_us: 35_000,
            jitter_us: 25_000,
            drop_rate_bps: 300,
            reorder_rate_bps: 1_000,
            bandwidth_bps: 10_000_000,
            max_queue_depth: 256,
            seed: 0xBAD0_5EED_0000_0002,
        }
    }
}

/// 链路累计统计快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SimStats {
    pub sent: u64,
    pub delivered: u64,
    pub dropped_loss: u64,
    pub dropped_overflow: u64,
    pub reordered: u64,
    pub bytes_sent: u64,
    pub bytes_delivered: u64,
}

#[derive(Clone, Debug)]
struct InFlightItem<T> {
    deliver_at_us: u64,
    wire_bytes: usize,
    payload: T,
}

#[derive(Debug)]
struct SimDirection {
    control_in_flight: Vec<InFlightItem<ControlMessage>>,
    datagram_in_flight: Vec<InFlightItem<DatagramPacket>>,
    video_in_flight: Vec<InFlightItem<(VideoFrameHeader, Vec<u8>)>>,
    control_ready: VecDeque<ControlMessage>,
    datagram_ready: VecDeque<DatagramPacket>,
    video_ready: VecDeque<(VideoFrameHeader, Vec<u8>)>,
    next_serial_free_us: u64,
    rng_state: u64,
    stats: SimStats,
}

impl SimDirection {
    fn new(seed: u64) -> Self {
        Self {
            control_in_flight: Vec::new(),
            datagram_in_flight: Vec::new(),
            video_in_flight: Vec::new(),
            control_ready: VecDeque::new(),
            datagram_ready: VecDeque::new(),
            video_ready: VecDeque::new(),
            next_serial_free_us: 0,
            rng_state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
            stats: SimStats::default(),
        }
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    fn compute_delivery_us(
        &mut self,
        now_us: u64,
        wire_bytes: usize,
        profile: &SimLinkProfile,
        allow_reorder: bool,
    ) -> (u64, bool) {
        let serial_us = if profile.bandwidth_bps > 0 {
            let bits = (wire_bytes as u128).saturating_mul(8);
            let denom = u128::from(profile.bandwidth_bps);
            ((bits.saturating_mul(1_000_000)) / denom) as u64
        } else {
            0
        };
        let tx_start = now_us.max(self.next_serial_free_us);
        let tx_end = tx_start.saturating_add(serial_us);
        self.next_serial_free_us = tx_end;

        let jitter = if profile.jitter_us > 0 {
            self.next_rand() % (profile.jitter_us.saturating_add(1))
        } else {
            0
        };
        let mut reordered = false;
        let extra = if allow_reorder
            && profile.reorder_rate_bps > 0
            && (self.next_rand() % 10_000) < u64::from(profile.reorder_rate_bps)
        {
            reordered = true;
            profile.jitter_us.max(20_000)
        } else {
            0
        };
        let deliver_at = tx_end
            .saturating_add(profile.base_latency_us)
            .saturating_add(jitter)
            .saturating_add(extra);
        (deliver_at, reordered)
    }

    fn should_drop_loss(&mut self, profile: &SimLinkProfile) -> bool {
        profile.drop_rate_bps > 0 && (self.next_rand() % 10_000) < u64::from(profile.drop_rate_bps)
    }

    fn drain_ready(&mut self, now_us: u64) {
        drain_vec_into_queue(
            &mut self.control_in_flight,
            &mut self.control_ready,
            now_us,
            &mut self.stats,
        );
        drain_vec_into_queue(
            &mut self.datagram_in_flight,
            &mut self.datagram_ready,
            now_us,
            &mut self.stats,
        );
        drain_vec_into_queue(
            &mut self.video_in_flight,
            &mut self.video_ready,
            now_us,
            &mut self.stats,
        );
    }
}

fn drain_vec_into_queue<T>(
    in_flight: &mut Vec<InFlightItem<T>>,
    ready: &mut VecDeque<T>,
    now_us: u64,
    stats: &mut SimStats,
) {
    let mut arrived = Vec::new();
    let mut remaining = Vec::with_capacity(in_flight.len());
    for item in in_flight.drain(..) {
        if item.deliver_at_us <= now_us {
            arrived.push(item);
        } else {
            remaining.push(item);
        }
    }
    *in_flight = remaining;
    arrived.sort_by_key(|item| item.deliver_at_us);
    for item in arrived {
        stats.delivered = stats.delivered.saturating_add(1);
        stats.bytes_delivered = stats.bytes_delivered.saturating_add(item.wire_bytes as u64);
        ready.push_back(item.payload);
    }
}

#[derive(Debug)]
struct SimCore {
    profile: SimLinkProfile,
    disconnected: bool,
    a_to_b: SimDirection,
    b_to_a: SimDirection,
}

impl SimCore {
    fn lock_unpoisoned(mutex: &Mutex<Self>) -> std::sync::MutexGuard<'_, Self> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn dir_mut(&mut self, from_a: bool) -> &mut SimDirection {
        if from_a {
            &mut self.a_to_b
        } else {
            &mut self.b_to_a
        }
    }
}

/// 仿真链路单端句柄（A 端或 B 端）。
#[derive(Clone, Debug)]
pub struct SimPeerEnd {
    core: Arc<Mutex<SimCore>>,
    clock: VirtualClock,
    is_a: bool,
}

impl SimPeerEnd {
    /// 发送可靠有序控制消息（不适用 `drop_rate_bps`，但仍受断连与有界队列约束）。
    pub fn send_control(&self, msg: ControlMessage) -> Result<(), &'static str> {
        let now = self.clock.now_us();
        let mut core = SimCore::lock_unpoisoned(&self.core);
        if core.disconnected {
            return Err("sim link disconnected");
        }
        let profile = core.profile.clone();
        let dir = core.dir_mut(self.is_a);
        if dir.control_in_flight.len() + dir.control_ready.len() >= profile.max_queue_depth {
            dir.stats.dropped_overflow = dir.stats.dropped_overflow.saturating_add(1);
            return Err("sim control queue full");
        }
        let wire_bytes = 64;
        let (deliver_at_us, _) = dir.compute_delivery_us(now, wire_bytes, &profile, false);
        dir.stats.sent = dir.stats.sent.saturating_add(1);
        dir.stats.bytes_sent = dir.stats.bytes_sent.saturating_add(wire_bytes as u64);
        dir.control_in_flight.push(InFlightItem {
            deliver_at_us,
            wire_bytes,
            payload: msg,
        });
        Ok(())
    }

    /// 接收本端已到期的控制消息。
    pub fn recv_control(&self) -> Option<ControlMessage> {
        let now = self.clock.now_us();
        let mut core = SimCore::lock_unpoisoned(&self.core);
        let dir = core.dir_mut(!self.is_a);
        dir.drain_ready(now);
        dir.control_ready.pop_front()
    }

    /// 发送低延迟 Datagram（支持确定性丢包与乱序注入）。
    pub fn send_datagram(
        &self,
        pkt: DatagramPacket,
        wire_bytes: usize,
    ) -> Result<(), &'static str> {
        let now = self.clock.now_us();
        let mut core = SimCore::lock_unpoisoned(&self.core);
        if core.disconnected {
            return Err("sim link disconnected");
        }
        let profile = core.profile.clone();
        let dir = core.dir_mut(self.is_a);
        dir.stats.sent = dir.stats.sent.saturating_add(1);
        dir.stats.bytes_sent = dir.stats.bytes_sent.saturating_add(wire_bytes as u64);
        if dir.should_drop_loss(&profile) {
            dir.stats.dropped_loss = dir.stats.dropped_loss.saturating_add(1);
            return Ok(());
        }
        if dir.datagram_in_flight.len() + dir.datagram_ready.len() >= profile.max_queue_depth {
            dir.stats.dropped_overflow = dir.stats.dropped_overflow.saturating_add(1);
            return Ok(());
        }
        let (deliver_at_us, reordered) = dir.compute_delivery_us(now, wire_bytes, &profile, true);
        if reordered {
            dir.stats.reordered = dir.stats.reordered.saturating_add(1);
        }
        dir.datagram_in_flight.push(InFlightItem {
            deliver_at_us,
            wire_bytes,
            payload: pkt,
        });
        Ok(())
    }

    /// 接收本端已到期的 Datagram。
    pub fn recv_datagram(&self) -> Option<DatagramPacket> {
        let now = self.clock.now_us();
        let mut core = SimCore::lock_unpoisoned(&self.core);
        let dir = core.dir_mut(!self.is_a);
        dir.drain_ready(now);
        dir.datagram_ready.pop_front()
    }

    /// 发送一帧视频（包含 28B 帧头开销计入带宽序列化模型，支持丢包与乱序）。
    pub fn send_video_frame(
        &self,
        header: VideoFrameHeader,
        payload: Vec<u8>,
    ) -> Result<(), &'static str> {
        let now = self.clock.now_us();
        let mut core = SimCore::lock_unpoisoned(&self.core);
        if core.disconnected {
            return Err("sim link disconnected");
        }
        let profile = core.profile.clone();
        let wire_bytes = nndesk_proto::VIDEO_FRAME_HEADER_SIZE.saturating_add(payload.len());
        let dir = core.dir_mut(self.is_a);
        dir.stats.sent = dir.stats.sent.saturating_add(1);
        dir.stats.bytes_sent = dir.stats.bytes_sent.saturating_add(wire_bytes as u64);
        if dir.should_drop_loss(&profile) {
            dir.stats.dropped_loss = dir.stats.dropped_loss.saturating_add(1);
            return Ok(());
        }
        if dir.video_in_flight.len() + dir.video_ready.len() >= profile.max_queue_depth {
            dir.stats.dropped_overflow = dir.stats.dropped_overflow.saturating_add(1);
            return Ok(());
        }
        let (deliver_at_us, reordered) = dir.compute_delivery_us(now, wire_bytes, &profile, true);
        if reordered {
            dir.stats.reordered = dir.stats.reordered.saturating_add(1);
        }
        dir.video_in_flight.push(InFlightItem {
            deliver_at_us,
            wire_bytes,
            payload: (header, payload),
        });
        Ok(())
    }

    /// 接收本端已到期的视频帧。
    pub fn recv_video_frame(&self) -> Option<(VideoFrameHeader, Vec<u8>)> {
        let now = self.clock.now_us();
        let mut core = SimCore::lock_unpoisoned(&self.core);
        let dir = core.dir_mut(!self.is_a);
        dir.drain_ready(now);
        dir.video_ready.pop_front()
    }

    /// 返回该端发送方向的累计统计快照。
    pub fn outbound_stats(&self) -> SimStats {
        let core = SimCore::lock_unpoisoned(&self.core);
        if self.is_a {
            core.a_to_b.stats
        } else {
            core.b_to_a.stats
        }
    }
}

/// 双向确定性仿真链路控制器，持有虚拟时钟与 A/B 双端句柄。
#[derive(Clone, Debug)]
pub struct SimPeerPair {
    core: Arc<Mutex<SimCore>>,
    clock: VirtualClock,
    pub client: SimPeerEnd,
    pub host: SimPeerEnd,
}

impl SimPeerPair {
    /// 创建共享指定 `VirtualClock` 与弱网画像的双端仿真链路。
    pub fn new(clock: VirtualClock, profile: SimLinkProfile) -> Self {
        let seed_a = profile.seed;
        let seed_b = profile.seed ^ 0xA5A5_5A5A_1234_5678;
        let core = Arc::new(Mutex::new(SimCore {
            profile,
            disconnected: false,
            a_to_b: SimDirection::new(seed_a),
            b_to_a: SimDirection::new(seed_b),
        }));
        let client = SimPeerEnd {
            core: Arc::clone(&core),
            clock: clock.clone(),
            is_a: true,
        };
        let host = SimPeerEnd {
            core: Arc::clone(&core),
            clock: clock.clone(),
            is_a: false,
        };
        Self {
            core,
            clock,
            client,
            host,
        }
    }

    /// 推进虚拟时钟并刷新双端到期包。
    pub fn step(&self, duration: Duration) {
        let now = self.clock.advance(duration).0;
        let mut core = SimCore::lock_unpoisoned(&self.core);
        core.a_to_b.drain_ready(now);
        core.b_to_a.drain_ready(now);
    }

    /// 模拟断链，后续发送均返回错误。
    pub fn disconnect(&self) {
        SimCore::lock_unpoisoned(&self.core).disconnected = true;
    }

    /// 恢复连通状态。
    pub fn reconnect(&self) {
        SimCore::lock_unpoisoned(&self.core).disconnected = false;
    }
}
