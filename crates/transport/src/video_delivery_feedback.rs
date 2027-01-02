//! 视频接收端交付速率反馈（`R_b`）估计器与路径/代际失效状态机。
//!
//! 设计约束（对应冻结架构第 3 节第 6 项）：
//! - 反馈缺失、过期、乱序、未协商或样本不足时，一律回退至保守常规单屏服务速率 `R_0`；
//! - `R_b` 受策略上限、拥塞窗口速率上限与多屏聚合分配上限共同钳位；
//! - 任何显示器重启、流代际/连接代际/`route_epoch` 变化，或 **native Iroh 活跃路径身份变化**
//!   （即使 sidecar `route_epoch` 未递增），均立即失效旧 `R_b` 与历史采样窗口。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use iroh::endpoint::PathId;
use nndesk_protocol::DatagramPacket;

pub(crate) use crate::video_epoch::to_wire_epoch;

/// 接收端交付反馈过期门限（600ms）：超过该时长未收到有效样本即退回保守 `R_0`。
pub const DELIVERY_FEEDBACK_STALE_TIMEOUT: Duration = Duration::from_millis(600);
/// 接收端发送交付反馈的默认节流周期（100ms），兼顾反馈实时性与 Datagram 开销。
pub const DELIVERY_FEEDBACK_EMIT_INTERVAL: Duration = Duration::from_millis(100);
/// 有效交付速率估算窗口的最短接收端历时（40ms），过滤微秒突发包导致的虚高尖峰。
pub const DELIVERY_FEEDBACK_MIN_ELAPSED_US: u64 = 40_000;
/// 有效交付速率估算窗口的最少新增线缆字节数（4 KiB），防止极小保活帧误推高 `R_b`。
pub const DELIVERY_FEEDBACK_MIN_BYTES: u64 = 4_096;
/// 接收端实测交付速率的保守安全系数（0.85），为 TCP/QUIC 重传与协议头抖动留出余量。
const SAFETY_FACTOR_NUM: u128 = 85;
const SAFETY_FACTOR_DEN: u128 = 100;

/// 用于标识交付反馈有效域的完整路径身份。
///
/// 除 `route_epoch` 与 `display_id` 外，显式包含 `connection_generation`、`stream_incarnation`
/// 与 `native_path_id`（例如 Iroh `PathId` 底层数值），确保底层物理网卡切换或重连即使未递增
/// `route_epoch` 也能立即失效旧 `R_b` 与旧采样基线。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryPathIdentity {
    pub route_epoch: u16,
    pub connection_generation: u64,
    pub stream_incarnation: u64,
    pub native_path_id: Option<PathId>,
    pub display_id: u16,
}

/// 单条解码并校验后的视频接收端交付反馈样本。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryFeedbackSample {
    pub route_epoch: u16,
    pub display_id: u16,
    pub latest_frame_seq: u64,
    pub received_wire_bytes: u64,
    pub receiver_elapsed_us: u64,
}

impl DeliveryFeedbackSample {
    /// 转换为精确 29 字节大端线缆 Datagram；若 `route_epoch == 0` 则返回 `None`。
    pub fn into_datagram(self) -> Option<DatagramPacket> {
        (self.route_epoch > 0).then_some(DatagramPacket::VideoDeliveryFeedback {
            route_epoch: self.route_epoch,
            display_id: self.display_id,
            latest_frame_seq: self.latest_frame_seq,
            received_wire_bytes: self.received_wire_bytes,
            receiver_elapsed_us: self.receiver_elapsed_us,
        })
    }

    /// 从 `DatagramPacket::VideoDeliveryFeedback` 提取反馈样本并拒绝 `route_epoch == 0`。
    pub fn from_datagram(packet: &DatagramPacket) -> Option<Self> {
        match packet {
            DatagramPacket::VideoDeliveryFeedback {
                route_epoch,
                display_id,
                latest_frame_seq,
                received_wire_bytes,
                receiver_elapsed_us,
            } if *route_epoch > 0 => Some(Self {
                route_epoch: *route_epoch,
                display_id: *display_id,
                latest_frame_seq: *latest_frame_seq,
                received_wire_bytes: *received_wire_bytes,
                receiver_elapsed_us: *receiver_elapsed_us,
            }),
            _ => None,
        }
    }
}

/// 约束单屏突发服务速率 `R_b` 的多源上限包（全部单位：字节/秒）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeliveryRateBounds {
    /// 保守常规单屏服务速率 `R_0`。
    pub r0_bps: u64,
    /// 当前策略上限（如 Relay cap / Direct cap）。
    pub policy_cap_bps: u64,
    /// 当前拥塞窗口速率估算上限（`cwnd / srtt`）。
    pub cwnd_cap_bps: Option<u64>,
    /// 多屏聚合分配约束的单屏上限。
    pub aggregate_display_cap_bps: Option<u64>,
}

impl DeliveryRateBounds {
    /// 计算 `R_b` 允许的联合硬上限。
    pub fn effective_upper_bound_bps(&self) -> u64 {
        let mut cap = self.policy_cap_bps.max(1);
        if let Some(cwnd) = self.cwnd_cap_bps {
            cap = cap.min(cwnd.max(1));
        }
        if let Some(agg) = self.aggregate_display_cap_bps {
            cap = cap.min(agg.max(1));
        }
        cap.max(1)
    }
}

/// 区分基线重锚定原因，避免保活脉冲刷新过期计时或抹除上一窗口的应用受限托底证据。
#[derive(Clone, Copy, Eq, PartialEq)]
enum ReanchorMode {
    InitialBaseline,
    StaleGap,
    Keepalive,
}

/// 发送端单屏视频交付速率 `R_b` 估计器（纯内存状态机，支持确定性回归测试）。
#[derive(Clone, Debug, Default)]
pub struct VideoDeliveryFeedbackEstimator {
    enabled: bool,
    identity: Option<DeliveryPathIdentity>,
    last_frame_seq: u64,
    last_received_wire_bytes: u64,
    last_receiver_elapsed_us: u64,
    has_baseline: bool,
    estimated_rb_bps: Option<u64>,
    last_updated_at: Option<Instant>,
    /// 当前路径身份下接收端已单调确认的最大视频帧序号（独立于 `R_b` 40ms/4KiB 采样窗口）。
    confirmed_frame_seq: Option<u64>,
    /// 静止保活脉冲推进到的最大帧号；覆盖或跨越该序号的反馈窗口须重新锚定基线。
    idle_through_seq: Option<u64>,
    /// 发送端是否已上报过真实发送/保活活动；保持默认 `false` 以兼容仅喂入样本的调用方。
    sender_tracking_active: bool,
    window_had_pressure: bool,
    window_sent_bytes: u64,
    last_window_had_pressure: bool,
    last_window_sent_bytes: u64,
    last_window_delta_us: u64,
}

impl VideoDeliveryFeedbackEstimator {
    /// 创建初始未启用且无历史样本的交付速率估计器。
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    /// 返回交付反馈能力是否处于已协商启用态。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 返回当前路径身份下接收端已单调确认的最大视频帧序号（不受 `R_b` 采样窗口门槛抑制）。
    pub fn confirmed_frame_seq(&self) -> Option<u64> {
        self.confirmed_frame_seq
    }

    /// 更新特征位协商状态；关闭时立即清空全部缓存样本与 `R_b` 回退至 `R_0`。
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            if !enabled {
                self.invalidate();
            }
        }
    }

    /// 同步当前发送端路径身份；任意维度变化（含 native Iroh 路径身份变化）均立即失效旧 `R_b`。
    pub fn sync_identity(&mut self, identity: DeliveryPathIdentity) -> bool {
        if self.identity == Some(identity) {
            return false;
        }
        self.invalidate();
        self.identity = Some(identity);
        true
    }

    /// 主动失效当前 `R_b` 估值与基线样本（如显示器重启、流重建或路径切换）。
    pub fn invalidate(&mut self) {
        self.last_frame_seq = 0;
        self.last_received_wire_bytes = 0;
        self.last_receiver_elapsed_us = 0;
        self.has_baseline = false;
        self.estimated_rb_bps = None;
        self.last_updated_at = None;
        self.confirmed_frame_seq = None;
        self.idle_through_seq = None;
        self.sender_tracking_active = false;
        self.window_had_pressure = false;
        self.window_sent_bytes = 0;
        self.last_window_had_pressure = false;
        self.last_window_sent_bytes = 0;
        self.last_window_delta_us = 0;
    }

    /// 标记发送端发出了静止保活脉冲帧，确保跨越或包含该帧号的反馈窗口重新锚定基线而不压塌 `R_b`。
    pub(crate) fn note_keepalive_frame(&mut self, frame_seq: u64) {
        self.sender_tracking_active = true;
        self.idle_through_seq = Some(
            self.idle_through_seq
                .map_or(frame_seq, |prev| prev.max(frame_seq)),
        );
    }

    /// 累计当前反馈窗口内已完整写出的线缆字节数与拥塞压力状态，用于区分应用受限与真实链路饱和。
    pub(crate) fn note_sent_frame(&mut self, wire_bytes: usize, had_pressure: bool) {
        self.sender_tracking_active = true;
        self.window_sent_bytes = self.window_sent_bytes.saturating_add(wire_bytes as u64);
        self.window_had_pressure |= had_pressure;
    }

    /// 将采样基线重新锚定至 `sample` 并清空当前窗口累计，避免跨保活或超长静默期平均低吞吐。
    ///
    /// - `StaleGap`：超过过期门限时同步清空 `estimated_rb_bps` 与上一窗口证明并刷新 `last_updated_at`，
    ///   确保严格回退 `R_0` 而不复活过期估值；
    /// - `Keepalive`：仅推进帧号/字节/时长锚点并清理当前窗口，刻意**不刷新** `last_updated_at` 也
    ///   **不清空** `last_window_*`，防止保活脉冲永久续期旧低估值或复活被应用受限抑制的冷启动估值。
    fn reanchor_baseline(
        &mut self,
        sample: DeliveryFeedbackSample,
        now: Instant,
        mode: ReanchorMode,
    ) {
        self.has_baseline = true;
        self.last_frame_seq = sample.latest_frame_seq;
        self.last_received_wire_bytes = sample.received_wire_bytes;
        self.last_receiver_elapsed_us = sample.receiver_elapsed_us;
        self.window_had_pressure = false;
        self.window_sent_bytes = 0;
        if mode != ReanchorMode::Keepalive {
            self.last_updated_at = Some(now);
            self.last_window_had_pressure = false;
            self.last_window_sent_bytes = 0;
            self.last_window_delta_us = 0;
        }
        if mode == ReanchorMode::StaleGap {
            self.estimated_rb_bps = None;
        }
        if self
            .idle_through_seq
            .is_some_and(|idle_seq| sample.latest_frame_seq >= idle_seq)
        {
            self.idle_through_seq = None;
        }
    }

    /// 吸收一条接收端交付反馈样本。
    ///
    /// 返回 `true` 表示本次成功更新了有效 `R_b` 估值；首条基线样本、未启用、代际不匹配、
    /// 乱序倒退、超过过期门限的静默间隔重锚定、跨越保活脉冲重锚定、应用受限无压力下行抑制，
    /// 以及窗口字节/时长不足时均返回 `false`。
    pub fn ingest(&mut self, sample: DeliveryFeedbackSample, now: Instant) -> bool {
        if !self.enabled || sample.route_epoch == 0 {
            return false;
        }
        let Some(identity) = self.identity else {
            return false;
        };
        if identity.route_epoch != sample.route_epoch || identity.display_id != sample.display_id {
            return false;
        }
        // 只要路径身份与代际校验通过即单调推进已确认帧号，使首帧基线、短窗口与关键帧回执都能及时核销借债；
        // 返回值仍严格表示 `estimated_rb_bps` 是否更新，不改变原有速率估算契约。
        self.confirmed_frame_seq = Some(
            self.confirmed_frame_seq
                .map_or(sample.latest_frame_seq, |prev| {
                    prev.max(sample.latest_frame_seq)
                }),
        );
        if !self.has_baseline {
            self.reanchor_baseline(sample, now, ReanchorMode::InitialBaseline);
            return false;
        }
        // 严格拒绝乱序、重复或倒退样本，绝不污染 `R_b`。
        if sample.latest_frame_seq < self.last_frame_seq
            || sample.received_wire_bytes < self.last_received_wire_bytes
            || sample.receiver_elapsed_us <= self.last_receiver_elapsed_us
        {
            return false;
        }
        // 使用发送端单调时钟拦截跨长静默期样本，保留 receiver_elapsed_us 极值溢出保护测试语义。
        if self.last_updated_at.is_some_and(|prev| {
            now.saturating_duration_since(prev) > DELIVERY_FEEDBACK_STALE_TIMEOUT
        }) {
            self.reanchor_baseline(sample, now, ReanchorMode::StaleGap);
            return false;
        }
        if let Some(idle_seq) = self.idle_through_seq
            && (self.last_frame_seq < idle_seq || sample.latest_frame_seq <= idle_seq)
        {
            self.reanchor_baseline(sample, now, ReanchorMode::Keepalive);
            return false;
        }

        let delta_bytes = sample
            .received_wire_bytes
            .saturating_sub(self.last_received_wire_bytes);
        let delta_us = sample
            .receiver_elapsed_us
            .saturating_sub(self.last_receiver_elapsed_us);
        if delta_us < DELIVERY_FEEDBACK_MIN_ELAPSED_US || delta_bytes < DELIVERY_FEEDBACK_MIN_BYTES
        {
            // 样本不足：不覆盖基线累计起点，等待后续窗口跨过最小字节与时长阈值。
            return false;
        }

        let sent_bytes = self.window_sent_bytes;
        let had_pressure = self.window_had_pressure;
        self.last_frame_seq = sample.latest_frame_seq;
        self.last_received_wire_bytes = sample.received_wire_bytes;
        self.last_receiver_elapsed_us = sample.receiver_elapsed_us;
        self.last_updated_at = Some(now);
        self.window_sent_bytes = 0;
        self.window_had_pressure = false;
        self.last_window_sent_bytes = sent_bytes;
        self.last_window_had_pressure = had_pressure;
        self.last_window_delta_us = delta_us;

        // 宽整数计算：delta_bytes * 1_000_000 / delta_us * 0.85，零溢出与浮点误差。
        let raw_bps = ((delta_bytes as u128) * 1_000_000u128) / (delta_us as u128);
        let safe_bps = (raw_bps * SAFETY_FACTOR_NUM) / SAFETY_FACTOR_DEN;
        let measured = safe_bps.clamp(1, u64::MAX as u128) as u64;

        // 无队列积压且无未偿还借债时吞吐下降属于应用受限轻负载，不拉低已有链路容量估值。
        if self.sender_tracking_active
            && !had_pressure
            && self.estimated_rb_bps.is_some_and(|prev| measured < prev)
        {
            return false;
        }

        let smoothed = match self.estimated_rb_bps {
            None => measured,
            Some(prev) if measured < prev => {
                // 吞吐下降快收敛（0.65 新样本 + 0.35 历史），及时收缩大帧借债上限。
                ((u128::from(measured) * 65 + u128::from(prev) * 35) / 100) as u64
            }
            Some(prev) => {
                // 吞吐上升慢收敛（0.30 新样本 + 0.70 历史），防止突发微窗口虚高。
                ((u128::from(measured) * 30 + u128::from(prev) * 70) / 100) as u64
            }
        };
        self.estimated_rb_bps = Some(smoothed.max(1));
        true
    }

    /// 计算当前生效的突发服务速率 `R_b`（字节/秒）。
    ///
    /// 若反馈关闭、无估值或已超时过期，严格回退至 `R_0`；存在发送压力时允许估值低于 `R_0`
    /// （最低 1 B/s）以保留慢速受限链路保护，应用受限且窗口发送字节低于 `r0 * delta_us` 时
    /// 不跌破 `min(R_0, upper)`，避免轻负载把 50 Mbps 自建中继压塌。
    pub fn effective_rb_bps(&self, bounds: DeliveryRateBounds, now: Instant) -> u64 {
        let r0 = bounds.r0_bps.max(1);
        if !self.enabled {
            return r0;
        }
        let Some(rb) = self.estimated_rb_bps else {
            return r0;
        };
        let Some(updated_at) = self.last_updated_at else {
            return r0;
        };
        if now.saturating_duration_since(updated_at) > DELIVERY_FEEDBACK_STALE_TIMEOUT {
            return r0;
        }
        let upper = bounds.effective_upper_bound_bps();
        // 仅当本窗口确有发送端上报的轻负载写入（`last_window_sent_bytes > 0`）且无压力时才按
        // `r0 * delta_us` 托底至 `min(R_0, upper)`；`sent_bytes == 0` 说明接收字节来自基线前已
        // 在途的慢链路积压帧，不能误判为应用受限而屏蔽真实瓶颈下探。
        if self.sender_tracking_active
            && !self.last_window_had_pressure
            && self.last_window_sent_bytes > 0
            && self.last_window_delta_us > 0
        {
            let r0_window_bytes =
                (u128::from(r0) * u128::from(self.last_window_delta_us)) / 1_000_000u128;
            if u128::from(self.last_window_sent_bytes) < r0_window_bytes {
                let floor = r0.min(upper);
                return rb.clamp(floor, upper);
            }
        }
        rb.clamp(1, upper)
    }
}

pub use crate::video_delivery_tracker::VideoDeliveryFeedbackTracker;

#[cfg(test)]
mod tests;
