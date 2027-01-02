//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::*;

/// 网络变化必须有最小冷却，且等效重复通知不得重置维护节拍（审计 P1-08）。
#[test]
fn network_change_notifications_are_coalesced_by_cooldown() {
    let now = Instant::now();
    assert!(network_change_allowed(None, now), "首次变化必须立即生效");
    assert!(network_change_allowed(
        Some(now - NETWORK_CHANGE_MIN_COOLDOWN),
        now
    ));
    assert!(
        !network_change_allowed(Some(now - Duration::from_secs(1)), now),
        "冷却期内的抖动必须被合并"
    );
}

/// Idle / Cooldown 等待期原生直连接管必须统一清零失败计数与退避节拍，
/// 未来回退 Relay 后重新从自动首试开始；Relay / Connecting 不得误清预算，Active round 不消费等待期证据。
#[test]
fn native_direct_during_idle_or_cooldown_resets_failure_budget_and_backoff() {
    let now = Instant::now();
    let initial_delay = Duration::from_millis(120);
    for stage in [Stage::Idle, Stage::Cooldown] {
        let mut tracker = WaitingPathTracker::default();
        let mut failures = 4usize;
        let mut trigger: &'static str = "维护重试";
        let mut next = now + Duration::from_secs(90);

        assert_eq!(
            reconcile_waiting_path(
                stage,
                &mut tracker,
                ActivePathClass::Relay,
                WaitingRetryBudget {
                    failures: &mut failures,
                    trigger: &mut trigger,
                    next: &mut next,
                },
                now,
                initial_delay,
            ),
            WaitingPathOutcome::Unchanged
        );
        assert_eq!(failures, 4);
        assert_eq!(next, now + Duration::from_secs(90));

        let outcome = reconcile_waiting_path(
            stage,
            &mut tracker,
            ActivePathClass::Direct,
            WaitingRetryBudget {
                failures: &mut failures,
                trigger: &mut trigger,
                next: &mut next,
            },
            now,
            initial_delay,
        );
        assert_eq!(outcome, WaitingPathOutcome::NativeDirect);
        assert_eq!(outcome.diagnostic(), Some("原生直连接管；等待回退自动维护"));
        assert_eq!(failures, 0, "原生直连接管必须清零历史失败计数");
        assert_eq!(trigger, "自动首试");
        assert_eq!(
            next,
            now + initial_delay,
            "长退避窗口必须收敛回自动首试节拍"
        );
    }

    let mut tracker = WaitingPathTracker::default();
    let mut failures = 3usize;
    let mut trigger: &'static str = "维护重试";
    let mut next = now + Duration::from_secs(90);
    assert_eq!(
        reconcile_waiting_path(
            Stage::Probing,
            &mut tracker,
            ActivePathClass::Direct,
            WaitingRetryBudget {
                failures: &mut failures,
                trigger: &mut trigger,
                next: &mut next,
            },
            now,
            initial_delay,
        ),
        WaitingPathOutcome::Unchanged
    );
    assert_eq!(
        failures, 3,
        "Active round 必须由轮次结算处理，不得被等待期逻辑重复消费"
    );
    assert_eq!(next, now + Duration::from_secs(90));
}

/// Direct 快速回落到 Relay 也必须触发收敛：等待期路径证据不能因 Connecting 瞬态或单次快照丢失。
#[test]
fn direct_fallback_to_relay_during_wait_converges_retry_budget() {
    let now = Instant::now();
    let initial_delay = Duration::from_millis(120);
    let mut tracker = WaitingPathTracker::default();
    assert_eq!(
        tracker.observe(ActivePathClass::Direct),
        WaitingPathOutcome::NativeDirect
    );

    let mut failures = 5usize;
    let mut trigger: &'static str = "维护重试";
    let mut next = now + Duration::from_secs(90);
    assert_eq!(
        reconcile_waiting_path(
            Stage::Cooldown,
            &mut tracker,
            ActivePathClass::Connecting,
            WaitingRetryBudget {
                failures: &mut failures,
                trigger: &mut trigger,
                next: &mut next,
            },
            now,
            initial_delay,
        ),
        WaitingPathOutcome::Unchanged
    );
    assert_eq!(failures, 5, "Connecting 瞬态不得清除 Direct 历史证据");

    let outcome = reconcile_waiting_path(
        Stage::Cooldown,
        &mut tracker,
        ActivePathClass::Relay,
        WaitingRetryBudget {
            failures: &mut failures,
            trigger: &mut trigger,
            next: &mut next,
        },
        now,
        initial_delay,
    );
    assert_eq!(outcome, WaitingPathOutcome::ReturnedToRelay);
    assert_eq!(
        outcome.diagnostic(),
        Some("直连已回退中继；等待自动维护"),
        "回落中继必须使用准确文案，绝不能误报原生直连接管"
    );
    assert_eq!(failures, 0, "Direct 回落到 Relay 必须清零历史退避预算");
    assert_eq!(trigger, "自动首试");
    assert_eq!(next, now + initial_delay);

    // 已经收敛到 Relay 后，持续 Relay 不得反复重置节拍。
    let mut steady_failures = 2usize;
    let mut steady_trigger: &'static str = "维护重试";
    let mut steady_next = now + Duration::from_secs(30);
    assert_eq!(
        reconcile_waiting_path(
            Stage::Cooldown,
            &mut tracker,
            ActivePathClass::Relay,
            WaitingRetryBudget {
                failures: &mut steady_failures,
                trigger: &mut steady_trigger,
                next: &mut steady_next,
            },
            now,
            initial_delay,
        ),
        WaitingPathOutcome::Unchanged
    );
    assert_eq!(steady_failures, 2);
    assert_eq!(steady_next, now + Duration::from_secs(30));
}

/// 每次轮询都立即 Ready 的通知分支不得饿死到期的巡检 interval：
/// 等待期 select 必须使用 tokio 默认公平调度，不能恢复 `biased;`。
#[tokio::test]
async fn ready_notification_branch_does_not_starve_reconcile_interval() {
    let mut tick = waiting_path_reconcile_interval();
    // 消耗 interval 的首次立即 tick，之后只统计真正到期的周期 tick。
    tick.tick().await;

    let mut ticks = 0usize;
    let mut ready_polls = 0usize;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            tokio::select! {
                _ = std::future::ready(()), if ready_polls < usize::MAX => {
                    ready_polls += 1;
                }
                _ = tick.tick() => {
                    ticks += 1;
                    if ticks >= 2 {
                        break;
                    }
                }
            }
            // 让运行时推进时间并调度 timer；若 select 被改回 biased，永远 Ready 的分支会饿死 tick，此处超时失败。
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("持续就绪的通知分支不得饿死巡检 interval");

    assert!(ready_polls > 0, "测试必须真实执行了持续就绪分支");
    assert_eq!(ticks, 2, "巡检 interval 必须公平获得两次到期调度");
}

/// 地址集合签名只对真实差异敏感：顺序变化或完全重复的通知不算网络变化。
#[test]
fn address_signature_only_changes_with_effective_address_sets() {
    let id = iroh::SecretKey::generate().public();
    let base = iroh::EndpointAddr::from_parts(
        id,
        [
            iroh::TransportAddr::Ip("192.168.1.20:9000".parse().unwrap()),
            iroh::TransportAddr::Ip("61.183.115.203:40000".parse().unwrap()),
        ],
    );
    let reordered = iroh::EndpointAddr::from_parts(
        id,
        [
            iroh::TransportAddr::Ip("61.183.115.203:40000".parse().unwrap()),
            iroh::TransportAddr::Ip("192.168.1.20:9000".parse().unwrap()),
            iroh::TransportAddr::Ip("192.168.1.20:9000".parse().unwrap()),
        ],
    );
    let changed = iroh::EndpointAddr::from_parts(
        id,
        [iroh::TransportAddr::Ip(
            "61.183.115.203:40008".parse().unwrap(),
        )],
    );
    assert_eq!(address_signature(&base), address_signature(&reordered));
    assert_ne!(address_signature(&base), address_signature(&changed));
}

/// V3 默认维护节奏为 `[3s, 10s, 30s]` / `120s`，有界抖动保持在 ±15% 内。
#[test]
fn v3_default_timing_and_bounded_jitter() {
    let timing = OobUpgradeTimingConfig::default();
    assert_eq!(
        timing.backoff,
        [
            Duration::from_secs(3),
            Duration::from_secs(10),
            Duration::from_secs(30),
        ]
    );
    assert_eq!(timing.maintenance_interval, Duration::from_secs(120));

    let base = Duration::from_secs(120);
    let min = Duration::from_millis(102_000);
    let max = Duration::from_millis(138_000);
    for seed in 0..32u64 {
        let jittered = jittered_retry_delay(base, seed);
        assert!(
            (min..=max).contains(&jittered),
            "抖动后延迟 {jittered:?} 超出 ±15% 范围"
        );
    }
}

/// Sticky healthy OOB：已有健康活跃的直连侧车时不得让原生直连探测盲目切断它。
#[test]
fn sticky_healthy_oob_refuses_blind_native_takeover() {
    assert!(
        !should_yield_active_oob_to_native(Stage::ActiveDirect, true, true),
        "活跃且健康的 OOB 侧车必须保持粘性"
    );
    assert!(
        should_yield_active_oob_to_native(Stage::ActiveDirect, false, true),
        "不健康的 OOB 侧车应允许原生直连接管"
    );
    assert!(
        should_yield_active_oob_to_native(Stage::Probing, false, true),
        "探测阶段发现原生直连应直接收敛"
    );
    assert!(!should_yield_active_oob_to_native(
        Stage::Probing,
        false,
        false
    ));
}
