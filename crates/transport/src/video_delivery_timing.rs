//! 以同屏增量帧的发送时钟区分低产出和慢链路。只存最近 32 个序号、时间和字节计数。
//! @author kongweiguang

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use crate::video_delivery_feedback::{
    DELIVERY_FEEDBACK_MIN_BYTES, DELIVERY_FEEDBACK_MIN_ELAPSED_US, DELIVERY_FEEDBACK_STALE_TIMEOUT,
    DeliveryFeedbackSample, with_delivery_margin,
};
use crate::video_idr_demand::relay_delta_deadline;

const MAX_MARKS: usize = 32;
const FAST_ACK: Duration = Duration::from_millis(100);
const FRESH: Duration = Duration::from_millis(250);
/// 最多用于一次开场突发期。期间仍须有连续且新鲜的增量回执，不能延长反馈的失效期限。
const STARTUP: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
struct Mark {
    seq: u64,
    sent: Instant,
    before: u64,
    bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct Receipt {
    mark: Mark,
    rx_us: u64,
    prompt: bool,
}

/// 大图的完整交付是独立的容量样本。小包回执只用于确认这段路径还通畅，不估算新的峰值。
#[derive(Debug, Clone, Copy)]
struct StartupSample {
    at: Instant,
    rate: u64,
    prompt_count: u8,
    last_prompt: Option<Instant>,
    delayed: bool,
}

impl StartupSample {
    /// 一次稍迟的反馈不能延长有效期。连续迟到或停顿时重新累计，超出硬期限由外层直接丢弃。
    fn confirm(&mut self, prompt: bool, now: Instant) {
        if self
            .last_prompt
            .is_some_and(|prev| now.saturating_duration_since(prev) > FRESH * 2)
            || (!prompt && self.delayed)
        {
            self.prompt_count = 0;
        }
        self.delayed = !prompt;
        if prompt {
            self.last_prompt = Some(now);
            self.prompt_count = self.prompt_count.saturating_add(1);
        }
    }

    /// 至少三次及时且字节匹配的反馈才允许使用当前帧组的首图测量，短包抖动不改变样本本身。
    fn burst(&self, now: Instant) -> Option<u64> {
        (self.prompt_count >= 3
            && now.checked_duration_since(self.at)? <= STARTUP
            && now.checked_duration_since(self.last_prompt?)? <= FRESH)
            .then_some(self.rate)
    }
}

/// 单个完整测速区间的保守交付量。收发两端都要满足最小时间，且取耗时较长的一端。
#[derive(Debug, Clone, Copy)]
struct ServiceWindow {
    at: Instant,
    end: u64,
    rate: u64,
}

impl ServiceWindow {
    /// 从本批尚未确认的某次写入算起，到本机收到整批签收为止，包含正反两程和排队。
    /// 起点之后的字节必须全部落在这段时间内。取保守下界，不能把本批开始前的空闲算进来。
    fn active_batch(mark: Mark, end: u64, now: Instant) -> Option<Self> {
        let bytes = end.checked_sub(mark.before)?;
        let span = now.checked_duration_since(mark.sent)?;
        if bytes < DELIVERY_FEEDBACK_MIN_BYTES || span > DELIVERY_FEEDBACK_STALE_TIMEOUT {
            return None;
        }
        let us = span
            .as_micros()
            .max(u128::from(DELIVERY_FEEDBACK_MIN_ELAPSED_US));
        let rate = with_delivery_margin(u128::from(bytes) * 1_000_000) / us;
        Some(Self {
            at: mark.sent,
            end,
            rate: rate.min(u128::from(u64::MAX)) as u64,
        })
    }

    /// 只使用两份及时、准确的回执。不能靠回程压缩或刻意拉长发送间隔推高测量值。
    fn measure(prev: Receipt, current: Receipt, now: Instant) -> Option<Self> {
        let bytes = current.mark.bytes.checked_sub(prev.mark.bytes)?;
        let sent = current.mark.sent.checked_duration_since(prev.mark.sent)?;
        let rx_us = u128::from(current.rx_us.checked_sub(prev.rx_us)?);
        if !prev.prompt
            || !current.prompt
            || bytes < DELIVERY_FEEDBACK_MIN_BYTES
            || sent > FRESH
            || sent.as_micros().min(rx_us) < u128::from(DELIVERY_FEEDBACK_MIN_ELAPSED_US)
        {
            return None;
        }
        let rate =
            with_delivery_margin(u128::from(bytes) * 1_000_000) / sent.as_micros().max(rx_us);
        Some(Self {
            at: now,
            end: current.mark.bytes,
            rate: rate.min(u128::from(u64::MAX)) as u64,
        })
    }
}

/// 无有效关键帧回执时保持关闭。发送标记不参与交付记账，不能用它消除未发完的字节。
#[derive(Debug, Clone, Default)]
pub(crate) struct DeliveryTiming {
    total: Option<u64>,
    marks: VecDeque<Mark>,
    previous: Option<Receipt>,
    anchor: Option<Receipt>,
    /// 证据时间、两端均达到的每秒字节、能否确认未发满。
    recent: Option<(Instant, u64, bool)>,
    /// 当前大关键帧首次完整交付的时间和保守吞吐量，永不跨帧组。
    initial: Option<StartupSample>,
    service: Option<ServiceWindow>,
    /// 每批最多一份，起算时间为发送时刻。新小包既不能擦掉尚未过期的能力，也不能为旧样本续期。
    batches: VecDeque<ServiceWindow>,
}

impl DeliveryTiming {
    /// 换路、撤销或新关键帧立即清空。完整关键帧的回执是增量累计的唯一可信起点。
    pub(crate) fn reset(&mut self, confirmed: Option<u64>) {
        self.marks.clear();
        self.total = confirmed;
        self.previous = None;
        self.anchor = None;
        self.recent = None;
        self.initial = None;
        self.service = None;
        self.batches.clear();
    }

    /// 计时包含发送、网络排队与回程。只采信同一帧组已验证的完整大图，扣除 15% 余量。
    pub(crate) fn keyframe_delivered(&mut self, bytes: u64, sent: Instant, now: Instant) {
        let us = now.saturating_duration_since(sent).as_micros();
        if self.total.is_some()
            && bytes >= 64 * 1024
            && us >= u128::from(DELIVERY_FEEDBACK_MIN_ELAPSED_US)
        {
            let rate = with_delivery_margin(u128::from(bytes) * 1_000_000) / us;
            self.initial = Some(StartupSample {
                at: now,
                rate: rate.min(u128::from(u64::MAX)) as u64,
                prompt_count: 0,
                last_prompt: None,
                delayed: false,
            });
        }
    }

    /// 本地写入前标记。失败后必有新关键帧，字节不匹配也会使证据失效。
    pub(crate) fn sent(&mut self, seq: u64, bytes: usize, is_keepalive: bool, sent: Instant) {
        let Some(total) = self.total.and_then(|v| v.checked_add(bytes as u64)) else {
            return;
        };
        if is_keepalive {
            // 保留字节进度，截断跨越静止期的测速窗口。恢复首帧不继承空闲前的服务速率。
            self.reset(Some(total));
            return;
        }
        self.total = Some(total);
        if self.marks.len() == MAX_MARKS {
            self.marks.pop_front();
        }
        self.marks.push_back(Mark {
            seq,
            sent,
            before: total - bytes as u64,
            bytes: total,
        });
    }

    /// 三次回执均要对上完整字节。首尾都要在 100 ms 内返回，中间迟到只取实际交付下界。
    /// 比较两端各自的时间差，避免要求时钟同步或把突发到达误判为高带宽。
    pub(crate) fn received(&mut self, sample: DeliveryFeedbackSample, now: Instant) {
        self.recent = None;
        let Some(index) = self.marks.iter().position(|m| {
            m.seq == sample.latest_frame_seq
                && m.bytes == sample.received_wire_bytes
                && m.sent <= now
        }) else {
            self.marks.retain(|m| m.seq > sample.latest_frame_seq);
            self.batches.clear();
            self.previous = None;
            self.anchor = None;
            self.initial = None;
            self.service = None;
            return;
        };
        let mark = self.marks[index];
        let confirmed = self.marks.drain(..=index);
        if now.saturating_duration_since(mark.sent) <= FAST_ACK {
            self.batches.retain(|entry| {
                now.saturating_duration_since(entry.at) <= DELIVERY_FEEDBACK_STALE_TIMEOUT
            });
            if let Some(batch) = confirmed
                .filter_map(|start| ServiceWindow::active_batch(start, mark.bytes, now))
                .max_by_key(|window| window.rate)
            {
                if self.batches.len() == MAX_MARKS {
                    self.batches.pop_front();
                }
                self.batches.push_back(batch);
            }
        } else {
            // 回执变慢时立即放弃最近的增量峰值，不用正常时期的记录掩盖新拥塞。
            self.batches.clear();
        }
        // 未累计到 4 KiB 的样本既不能延长上次有效测量，也不能抹掉它。出现足额新数据即替换。
        self.service = self
            .service
            .filter(|p| mark.bytes.saturating_sub(p.end) < DELIVERY_FEEDBACK_MIN_BYTES);
        if now.saturating_duration_since(mark.sent) > relay_delta_deadline() {
            self.previous = None;
            self.anchor = None;
            self.initial = None;
            return;
        }
        let current = Receipt {
            mark,
            rx_us: sample.receiver_elapsed_us,
            prompt: now.saturating_duration_since(mark.sent) <= FAST_ACK,
        };
        if let Some(start) = &mut self.initial {
            start.confirm(current.prompt, now);
        }
        // 迟到且不足 4 KiB 的片段不成窗。等下一份完整回执再累计，无回执期间不外推。
        if !current.prompt
            && self.previous.is_some_and(|prev| {
                prev.prompt
                    && mark.bytes.saturating_sub(prev.mark.bytes) < DELIVERY_FEEDBACK_MIN_BYTES
            })
        {
            return;
        }
        let Some(prev) = self.previous.replace(current) else {
            return;
        };
        if let Some(window) = ServiceWindow::measure(prev, current, now) {
            self.service = Some(window);
        }
        let interval = mark.sent.saturating_duration_since(prev.mark.sent);
        if interval.as_micros() < u128::from(DELIVERY_FEEDBACK_MIN_ELAPSED_US)
            || interval > FRESH * 2
        {
            self.anchor = None;
            return;
        }
        let Some(first) = self.anchor.replace(prev) else {
            return;
        };
        if !first.prompt || !current.prompt {
            return;
        }
        // 一次稍迟的回执通常紧跟一次短间隔，合并两个窗口后再判断有无持续排队。
        let sent_us = mark
            .sent
            .saturating_duration_since(first.mark.sent)
            .as_micros();
        let rx_us = u128::from(current.rx_us.saturating_sub(first.rx_us));
        // 小包合并后两段可以不等长，观察时长仍不超过原来的两段 250 ms。
        if sent_us > (FRESH * 2).as_micros() {
            return;
        }
        let bytes = mark.bytes.saturating_sub(first.mark.bytes);
        let aligned = prev.prompt && rx_us.abs_diff(sent_us) <= sent_us / 8;
        if aligned
            || (bytes >= DELIVERY_FEEDBACK_MIN_BYTES
                && rx_us >= u128::from(DELIVERY_FEEDBACK_MIN_ELAPSED_US))
        {
            let rate = u128::from(bytes) * 1_000_000 / sent_us.max(rx_us);
            self.recent = Some((now, rate.min(u128::from(u64::MAX)) as u64, aligned));
        }
    }

    /// 三次及时回执确认后，开场用完整大图的保守吞吐。仅超出正常队列预算的独立增量可利用
    /// 已证明的富余量，最多两倍单屏分配。外层继续应用策略、拥塞窗口和多屏上限，不减免排队债务。
    pub(crate) fn rate_floor(&self, r0: u64, now: Instant, over_budget: bool) -> u64 {
        let steady = self.steady_floor(r0, now);
        if !over_budget {
            return steady;
        }
        let peak = self
            .batches
            .iter()
            .filter(|b| {
                now.checked_duration_since(b.at)
                    .is_some_and(|age| age <= DELIVERY_FEEDBACK_STALE_TIMEOUT)
            })
            .map(|b| b.rate)
            .chain(self.initial.and_then(|sample| sample.burst(now)))
            .max()
            .unwrap_or_default();
        steady.max(peak.min(r0.saturating_mul(2)))
    }

    /// 常规估计只使用两端的时间跨度和最近低产出的证据，绝不把一次成功突发视为长期配额。
    fn steady_floor(&self, r0: u64, now: Instant) -> u64 {
        if let Some((at, rate, aligned)) = self.recent
            && now.checked_duration_since(at).is_some_and(|d| d <= FRESH)
        {
            if aligned
                && let Some(initial) = self.initial
                && now
                    .checked_duration_since(initial.at)
                    .is_some_and(|d| d <= STARTUP)
            {
                return initial.rate.min(r0);
            }
            let ceiling = with_delivery_margin(u128::from(r0)) as u64;
            if aligned && rate < ceiling {
                return ceiling;
            }
            return with_delivery_margin(u128::from(rate.min(r0))) as u64;
        }
        // 完整的三次采样尚未恢复时，仅承认上一完整区间在两端都确实交付过的速率。
        self.service
            .filter(|p| {
                now.checked_duration_since(p.at)
                    .is_some_and(|age| age <= DELIVERY_FEEDBACK_STALE_TIMEOUT)
            })
            .map_or(0, |p| p.rate.min(r0))
    }
}

#[cfg(test)]
#[path = "../tests/unit/video_delivery_timing.rs"]
mod tests;
