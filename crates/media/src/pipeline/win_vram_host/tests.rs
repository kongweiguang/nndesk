//! VRAM 零拷贝运行期中段 DXGI 失败降级回归测试（内联自 `tests/suites/vram_host_fallback.rs`）。
//!
//! @author kongweiguang

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use nndesk_session_core::AppError;
use tokio::sync::watch;

use super::try_degrade_vram_capture_failure;
use crate::pipeline::host_runner::{
    MAX_MISSING_DISPLAY_TRANSITION_RETRIES, MAX_MISSING_DISPLAY_TRANSITION_WINDOW,
    should_retry_missing_display_transition,
};

/// 验证确定性 DXGI 不支持错误可透明降级 GDI：更新后端标签且不发送 `fatal_exit`。
#[test]
fn vram_unsupported_dxgi_error_degrades_without_fatal_exit() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));
    let mut builder_called = false;

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_UNSUPPORTED (0x887A0004)".to_owned()),
        7,
        &label,
        &fatal_tx,
        |display_id| {
            assert_eq!(display_id, 7);
            builder_called = true;
            Ok(42u32)
        },
    );

    assert_eq!(degraded, Some(42), "可降级 DXGI 失败必须构造 GDI 采集器");
    assert!(builder_called);
    assert_eq!(
        *label.lock().unwrap_or_else(|p| p.into_inner()),
        Some("GDI")
    );
    assert!(
        fatal_rx.borrow().is_none(),
        "成功降级 GDI 时严禁写入 fatal_exit 触发 SessionClosing"
    );
}

/// 验证 GDI 降级构造失败时写入友好致命原因，原始错误码只进入日志，不泄漏给主控端。
#[test]
fn vram_gdi_fallback_failure_emits_friendly_fatal_reason_without_raw_error() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_UNSUPPORTED (0x887A0004)".to_owned()),
        3,
        &label,
        &fatal_tx,
        |_| -> Result<u32, AppError> { Err(AppError::Media("模拟 GDI 不可用".to_owned())) },
    );

    assert!(degraded.is_none());
    assert_eq!(
        *label.lock().unwrap_or_else(|p| p.into_inner()),
        Some("DXGI")
    );
    let reason = fatal_rx
        .borrow()
        .clone()
        .expect("GDI 降级失败必须通知 fatal_exit");
    assert!(
        reason.contains("重新连接"),
        "致命原因应提供面向用户的下一步: {reason}"
    );
    assert!(
        !reason.contains("0x887A0004") && !reason.contains("模拟 GDI 不可用"),
        "原始错误必须只进入 tracing，不得泄漏到 SessionClosing: {reason}"
    );
}

/// 验证锁屏/访问拒绝等不可降级错误不会误降级 GDI，且直接发送不泄漏原始错误的友好原因。
#[test]
fn vram_non_degradable_error_skips_gdi_fallback_and_notifies_safely() {
    let (fatal_tx, fatal_rx) = watch::channel(None::<String>);
    let label = Mutex::new(Some("DXGI"));
    let mut builder_called = false;

    let degraded = try_degrade_vram_capture_failure(
        &AppError::Media("DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned()),
        0,
        &label,
        &fatal_tx,
        |_| -> Result<u32, AppError> {
            builder_called = true;
            Ok(1)
        },
    );

    assert!(degraded.is_none());
    assert!(!builder_called, "不可降级错误不得尝试 GDI 降级");
    let reason = fatal_rx
        .borrow()
        .clone()
        .expect("不可降级错误仍必须通知 fatal_exit");
    assert!(
        !reason.contains("0x80070005") && !reason.contains("ACCESS_DENIED"),
        "原始错误必须只进入 tracing: {reason}"
    );
}

/// 验证独占超级屏切屏期间旧物理显示器消失享有有界重试窗口，且耗尽预算后返回 `false`。
#[test]
fn vram_missing_display_transition_retries_are_bounded_and_scoped_to_not_found() {
    let mut retries = 0;
    let mut retry_since = None;
    let t0 = Instant::now();
    let not_found = AppError::NotFound("未找到 DXGI 显示器 #0".to_owned());
    let access_denied = AppError::Media("DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned());

    assert!(!should_retry_missing_display_transition(
        &access_denied,
        &mut retries,
        &mut retry_since,
        t0,
    ));
    assert_eq!(retries, 0);
    assert_eq!(retry_since, None);

    for expected in 1..=MAX_MISSING_DISPLAY_TRANSITION_RETRIES {
        assert!(should_retry_missing_display_transition(
            &not_found,
            &mut retries,
            &mut retry_since,
            t0 + Duration::from_millis(u64::from(expected - 1) * 50),
        ));
        assert_eq!(retries, expected);
        assert_eq!(retry_since, Some(t0));
    }
    assert!(
        !should_retry_missing_display_transition(
            &not_found,
            &mut retries,
            &mut retry_since,
            t0 + Duration::from_millis(u64::from(MAX_MISSING_DISPLAY_TRANSITION_RETRIES + 1) * 50),
        ),
        "耗尽拓扑切换重试预算后必须停止退避并交由上层收敛"
    );
}

/// 验证即便重试次数尚未耗尽，墙钟耗时超过 5 秒上限也必须立即停止重试。
#[test]
fn vram_missing_display_transition_window_caps_elapsed_wall_clock_without_sleep() {
    let mut retries = 0;
    let mut retry_since = None;
    let t0 = Instant::now();
    let not_found = AppError::NotFound("未找到 DXGI 显示器 #0".to_owned());

    assert!(should_retry_missing_display_transition(
        &not_found,
        &mut retries,
        &mut retry_since,
        t0,
    ));
    assert_eq!(retries, 1);
    assert_eq!(retry_since, Some(t0));

    assert!(should_retry_missing_display_transition(
        &not_found,
        &mut retries,
        &mut retry_since,
        t0 + MAX_MISSING_DISPLAY_TRANSITION_WINDOW,
    ));
    assert_eq!(retries, 2);

    assert!(
        !should_retry_missing_display_transition(
            &not_found,
            &mut retries,
            &mut retry_since,
            t0 + MAX_MISSING_DISPLAY_TRANSITION_WINDOW + Duration::from_millis(1),
        ),
        "超过 5 秒墙钟上限后必须终止 NotFound 退避"
    );
    assert_eq!(retries, 2);

    retries = 0;
    retry_since = None;
    let t1 = t0 + MAX_MISSING_DISPLAY_TRANSITION_WINDOW + Duration::from_secs(1);
    assert!(should_retry_missing_display_transition(
        &not_found,
        &mut retries,
        &mut retry_since,
        t1,
    ));
    assert_eq!(retries, 1);
    assert_eq!(retry_since, Some(t1));
}

/// 验证显式切换独占虚拟屏时，`reset_and_update_displays` 允许新虚拟屏合法接管 `display_id = 0`。
#[test]
fn explicit_topology_reset_allows_exclusive_virtual_display_to_reuse_display_id_zero() {
    use nndesk_session_core::ports::media::DisplayInfo;

    use crate::input::{DesktopRect, DisplayInputTopologyCache, VirtualDesktopBounds};

    let phys = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY1".to_owned(),
        model_name: None,
        width: 3840,
        height: 2160,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 150,
        dpi_scale_percent: 150,
    };
    let virt = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY5".to_owned(),
        model_name: Some("MttVDD".to_owned()),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    };
    let virt_bounds = VirtualDesktopBounds {
        left: 0,
        top: 0,
        width: 1920,
        height: 1080,
    };

    let mut cache = DisplayInputTopologyCache::default();
    cache.update_displays(vec![phys.clone()]);
    cache.update_displays(vec![virt.clone()]);
    assert_eq!(cache.resolve_input_target(0, virt_bounds), None);

    cache.reset_and_update_displays(vec![virt]);
    assert_eq!(
        cache.resolve_input_target(0, virt_bounds),
        Some(DesktopRect {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        })
    );

    cache.update_displays(vec![phys]);
    assert_eq!(cache.resolve_input_target(0, virt_bounds), None);
}

/// 显式切屏或合法 `GdiOnly` 目标回退 GDI 时严禁回落主屏兜底构造器。
#[test]
fn vram_gdi_fallback_never_falls_back_to_primary_on_explicit_switch_or_gdi_only_target() {
    use super::build_gdi_fallback_for_vram_error;

    let mut primary_called = false;
    let res = build_gdi_fallback_for_vram_error(
        1,
        true,
        false,
        |id| {
            assert_eq!(id, 1);
            Err::<u16, AppError>(AppError::NotFound("target missing".to_owned()))
        },
        || {
            primary_called = true;
            Ok(0)
        },
    );
    assert!(matches!(res, Err(AppError::NotFound(_))));
    assert!(
        !primary_called,
        "显式切屏回退 GDI 失败时严禁静默抓 primary/None"
    );

    let mut primary_called = false;
    let res = build_gdi_fallback_for_vram_error(
        2,
        false,
        true,
        |id| {
            assert_eq!(id, 2);
            Err::<u16, AppError>(AppError::Media("gdi init failed".to_owned()))
        },
        || {
            primary_called = true;
            Ok(0)
        },
    );
    assert!(res.is_err());
    assert!(
        !primary_called,
        "GdiOnly 目标回退失败时严禁静默抓 primary/None"
    );

    let mut primary_called = false;
    let res = build_gdi_fallback_for_vram_error(1, true, true, Ok, || {
        primary_called = true;
        Ok(0)
    });
    assert_eq!(res.expect("exact target"), 1);
    assert!(!primary_called);

    let mut primary_called = false;
    let res = build_gdi_fallback_for_vram_error(
        1,
        false,
        false,
        |_| Err::<u16, AppError>(AppError::NotFound("gone".to_owned())),
        || {
            primary_called = true;
            Ok(0)
        },
    );
    assert_eq!(res.expect("primary fallback"), 0);
    assert!(primary_called);

    let mut primary_called = false;
    let target_device_name: Option<&str> = None;
    let res = build_gdi_fallback_for_vram_error(
        1,
        true,
        false,
        |exact_id| {
            let Some(name) = target_device_name.filter(|n| !n.trim().is_empty()) else {
                return Err::<u16, AppError>(AppError::NotFound(format!(
                    "missing device name for #{exact_id}"
                )));
            };
            assert!(!name.is_empty());
            Ok(exact_id)
        },
        || {
            primary_called = true;
            Ok(0)
        },
    );
    assert!(matches!(res, Err(AppError::NotFound(_))));
    assert!(!primary_called);
}

/// VRAM 运行期首帧前已重开 DXGI 至 `1` 但已发布 ID 为 `0`，降级同设备 GDI 须从 `0` 发布恢复事件。
#[test]
fn vram_gdi_handoff_publishes_recovery_from_published_id_when_dxgi_reopened_before_first_frame() {
    use std::sync::atomic::{AtomicU16, Ordering};

    use super::publish_vram_gdi_handoff_display_state;
    use crate::pipeline::still_keepalive::SharedHostCounters;

    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(55);
    let active_display_id = AtomicU16::new(0);

    let recovery_gen = publish_vram_gdi_handoff_display_state(
        &counters,
        &active_display_id,
        0,
        1,
        Some(r"\\.\DISPLAY1"),
        Some(r"\\.\DISPLAY1"),
    )
    .expect("must publish recovery event from published_display_id=0");
    assert!(recovery_gen > 0);
    let (evt, live_gen, live_id) = counters.snapshot_runtime_display_recovery(&active_display_id);
    assert_eq!(live_gen, recovery_gen);
    assert_eq!(live_id, 1);
    let evt = evt.expect("recovery event present");
    assert_eq!(evt.previous_display_id, 0);
    assert_eq!(evt.prior_display_ids, vec![0]);
    assert_eq!(evt.recovered_display_id, 1);
    assert_eq!(evt.device_name, r"\\.\DISPLAY1");
    assert_eq!(evt.runner_instance_id, 55);
    assert_eq!(active_display_id.load(Ordering::Acquire), 1);
}

/// VRAM 降级至 CPU GDI 若兜底选中了另一物理设备，不得伪造旧设备恢复事件且须清除遗留事件。
#[test]
fn vram_gdi_handoff_primary_fallback_device_replacement_does_not_fabricate_old_device_event() {
    use std::sync::atomic::{AtomicU16, Ordering};

    use super::publish_vram_gdi_handoff_display_state;
    use crate::pipeline::still_keepalive::SharedHostCounters;

    let counters = SharedHostCounters::new(1);
    counters.set_runner_instance_id(56);
    let active_display_id = AtomicU16::new(0);
    let stale_gen =
        counters.publish_runtime_display_recovery(&active_display_id, 0, 1, r"\\.\DISPLAY1");
    assert_eq!(stale_gen, 1);

    let result = publish_vram_gdi_handoff_display_state(
        &counters,
        &active_display_id,
        0,
        2,
        Some(r"\\.\DISPLAY1"),
        Some(r"\\.\DISPLAY2"),
    );
    assert_eq!(result, None, "跨物理设备兜底不得伪造旧设备恢复事件");
    let (evt, live_gen, live_id) = counters.snapshot_runtime_display_recovery(&active_display_id);
    assert_eq!(evt, None, "遗留旧设备恢复事件必须被清除");
    assert_eq!(live_gen, 2, "清除遗留事件必须递增 recovery_generation");
    assert_eq!(live_id, 2);
    assert_eq!(active_display_id.load(Ordering::Acquire), 2);
}
