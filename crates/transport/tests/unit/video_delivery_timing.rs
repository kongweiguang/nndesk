//! 用确定性串行链路验证稀疏突发估算的上限和有效期。
//! @author kongweiguang

use super::*;

/// 先发送一个小包，空闲后再连续写两帧。回程时延固定，发送端和接收端无需对时。
fn sparse_burst(kbps: u64, payload: u64, rtt_ms: u64, gap_ms: u64) -> u64 {
    let mut timing = DeliveryTiming::default();
    let start = Instant::now();
    let time = |us| start + Duration::from_micros(us);
    let cost = |bytes: u64| (bytes * 1_000_000).div_ceil(kbps * 125);
    let rtt = rtt_ms * 1_000;
    timing.reset(Some(32_000));
    timing.keyframe_delivered(32_000, start, time(cost(32_000) + rtt));
    let confirm = |seq, bytes, rx_us, state: &mut DeliveryTiming| {
        state.received(
            DeliveryFeedbackSample {
                route_epoch: 1,
                display_id: 0,
                latest_frame_seq: seq,
                received_wire_bytes: bytes,
                receiver_elapsed_us: rx_us,
            },
            time(rx_us + rtt),
        );
    };
    let t0 = 2_000_000;
    timing.sent(2, 900, false, time(t0));
    confirm(2, 32_900, t0 + cost(900), &mut timing);
    let first = t0 + gap_ms * 1_000;
    let second = first + cost(payload / 2);
    let end = second + cost(payload - payload / 2);
    timing.sent(3, (payload / 2) as usize, false, time(first));
    timing.sent(4, (payload - payload / 2) as usize, false, time(second));
    confirm(4, 32_900 + payload, end, &mut timing);

    let now = time(end + rtt);
    let expired = now + DELIVERY_FEEDBACK_STALE_TIMEOUT + Duration::from_millis(1);
    assert_eq!(timing.rate_floor(50_000_000, expired, true), 0);
    timing.rate_floor(50_000_000, now, true)
}

/// 组合不同载荷、带宽和延迟。样本不足可拒绝估计，但不可超过物理串行速率的 85%。
#[test]
fn sparse_burst_never_exceeds_the_serial_link_margin() {
    let mut has_estimate = false;
    let mut has_fallback = false;
    for kbps in [
        350, 500, 800, 1000, 1500, 3000, 5000, 8000, 16000, 32000, 50000,
    ] {
        for payload in [4096, 8000, 19000, 23689, 28000, 35672, 58000, 80000] {
            for rtt in [5, 15, 30, 55, 80, 120, 200] {
                for gap in [1000, 3500] {
                    let rate = sparse_burst(kbps, payload, rtt, gap);
                    assert!(
                        rate <= kbps * 125 * 85 / 100,
                        "{rate} {kbps} {payload} {rtt} {gap}"
                    );
                    has_estimate |= rate != 0;
                    has_fallback |= rate == 0;
                }
            }
        }
    }
    assert!(has_estimate && has_fallback);
}
