//! 硬编偏好代次与迟到探测结果的并发回归。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_host::HeadlessHostRuntime;
#[cfg(any(windows, target_os = "macos"))]
use nndesk_media::{
    CodecBackendKind, CodecDescriptor, CodecProbeReport, build_capabilities_from_descriptors,
};
use nndesk_media::{HardwareCodecGuardState, IsolatedCodecProbeOutcome};
use nndesk_platform::{
    DataDirLayout, HostHardwareCodecModeDto, HostServiceConfigPatch, HostServiceRequest,
    HostServiceResponse,
};
#[cfg(any(windows, target_os = "macos"))]
use nndesk_proto::VideoCodecKind;
use tempfile::tempdir;

use super::{CONTROL_IPC_TEST_LOCK, execute_wire, shutdown, test_config};

/// 测试退出或断言 panic 时自动放行后台探测线程的 `Condvar` 屏障，防止挂死阻塞全局锁。
#[cfg(any(windows, target_os = "macos"))]
struct ReleaseProbeOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

#[cfg(any(windows, target_os = "macos"))]
impl Drop for ReleaseProbeOnDrop {
    /// 离开作用域时无条件置位并唤醒等待中的探测线程。
    fn drop(&mut self) {
        *self.0.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.0.1.notify_all();
    }
}

/// 构造确定性硬件 Active 报告，避免并发回归依赖本机真实 GPU。
#[cfg(any(windows, target_os = "macos"))]
fn hardware_probe_report() -> CodecProbeReport {
    let encoders = vec![
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::NvencNative,
            friendly_name: "Test NVENC H.264".to_owned(),
            is_hardware: true,
            score: CodecBackendKind::NvencNative.priority_score(),
        },
        CodecDescriptor {
            codec: VideoCodecKind::H264,
            backend: CodecBackendKind::OpenH264Software,
            friendly_name: "OpenH264 Software Encoder".to_owned(),
            is_hardware: false,
            score: CodecBackendKind::OpenH264Software.priority_score(),
        },
    ];
    let decoders = vec![CodecDescriptor {
        codec: VideoCodecKind::H264,
        backend: CodecBackendKind::D3d11vaNative,
        friendly_name: "Test D3D11VA H.264".to_owned(),
        is_hardware: true,
        score: CodecBackendKind::D3d11vaNative.priority_score(),
    }];
    let capabilities = build_capabilities_from_descriptors(&encoders, &decoders);
    CodecProbeReport {
        encoders,
        decoders,
        capabilities,
        preprobed_format_support: None,
    }
}

/// 每个并发用例结束时恢复进程级护盾，失败 panic 也不会污染后续测试。
pub(super) struct CodecGuardReset;

impl CodecGuardReset {
    pub(super) fn new() -> Self {
        Self::reset();
        Self
    }

    fn reset() {
        nndesk_media::set_hardware_codec_driver_fault(None);
        nndesk_media::set_hardware_codec_disabled_by_cli(false);
        nndesk_media::set_hardware_codec_user_enabled(true);
        nndesk_media::clear_hardware_codec_probe_unavailable();
        nndesk_media::set_guard_state_snapshot(HardwareCodecGuardState::SoftwareOnlyNoHardware);
        nndesk_media::clear_admitted_native_nvenc_codecs();
    }
}

impl Drop for CodecGuardReset {
    fn drop(&mut self) {
        Self::reset();
    }
}

/// 仅 Windows/macOS 支持 GPU 硬件编解码探测；Linux 固定短路为 `SoftwareOnlyNoHardware`，由下方 Linux 专属测试覆盖。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn stale_active_probe_cannot_override_disable_and_ordinary_update_stays_unblocked() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = CodecGuardReset::new();
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _release_on_drop = ReleaseProbeOnDrop(Arc::clone(&release));
    let probe_entered = Arc::clone(&entered);
    let probe_release = Arc::clone(&release);
    config.codec_probe_override = Some(Arc::new(move |_| {
        probe_entered.notify_one();
        let (lock, cvar) = &*probe_release;
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let res = cvar.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done);
        assert!(
            !res.unwrap_or_else(|p| p.into_inner()).1.timed_out(),
            "等待测试放行后台 Active 探测屏障超时"
        );
        let report = hardware_probe_report();
        let guard_state = HardwareCodecGuardState::Active {
            hw_encoder: report.has_hardware_encoder(),
            hw_decoder: report.has_hardware_decoder(),
        };
        IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        }
    }));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");

    // 先形成明确的关闭态，随后开启才会启动受 Notify+Condvar 控制的后台 Active 探测。
    let (initial_disable, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(initial_disable, HostServiceResponse::Ok);
    let (enabling, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(enabling, HostServiceResponse::Ok);
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("等待后台 Active 探测进入屏障超时");

    // 正常开启是软件过渡态，不是失败的 ProbeUnavailable，也不得弹出故障阶段。
    let (transition, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(transition) = transition else {
        panic!("expected snapshot");
    };
    let transition_hw = transition.hardware_codec.expect("transition codec DTO");
    assert!(transition_hw.user_enabled);
    assert_eq!(
        transition_hw.mode,
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware
    );
    assert_eq!(transition_hw.fault_stage, None);
    assert_eq!(transition_hw.fault_reason, None);

    let ordinary = tokio::time::timeout(
        Duration::from_secs(1),
        execute_wire(
            &host,
            HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
                device_name: Some("Unblocked-Name".to_owned()),
                keep_virtual_displays_on_disconnect: Some(true),
                ..HostServiceConfigPatch::default()
            }),
        ),
    )
    .await
    .expect("普通 UpdateConfig 被硬编探测阻塞");
    assert_eq!(ordinary.0, HostServiceResponse::Ok);

    // 探测仍在屏障内时并发关闭；关闭必须立即完成软件态收敛。
    let (disabled, _) = tokio::time::timeout(
        Duration::from_secs(1),
        execute_wire(
            &host,
            HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
                hardware_codec_enabled: Some(false),
                ..HostServiceConfigPatch::default()
            }),
        ),
    )
    .await
    .expect("并发关闭被旧探测阻塞");
    assert_eq!(disabled, HostServiceResponse::Ok);
    let expected_software_caps =
        nndesk_media::software_only_codec_probe_report().host_capabilities();
    assert_eq!(
        host.orchestrator().host_capabilities(),
        expected_software_caps
    );
    assert!(!host.prefer_hardware_encoder());
    assert!(!nndesk_media::is_native_nvenc_admitted_for(
        VideoCodecKind::H264
    ));

    // 释放迟到的 Active 报告并等待后台发布彻底结束，所有状态都不得被旧代次污染。
    *release.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    release.1.notify_all();
    host.wait_for_codec_mutation_idle().await;
    assert!(!host.prefer_hardware_encoder());
    assert_eq!(
        host.orchestrator().host_capabilities(),
        expected_software_caps
    );
    assert!(!nndesk_media::is_native_nvenc_admitted_for(
        VideoCodecKind::H264
    ));
    let (final_response, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(final_snapshot) = final_response else {
        panic!("expected snapshot");
    };
    assert_eq!(final_snapshot.host_name, "Unblocked-Name");
    let final_hw = final_snapshot.hardware_codec.expect("final codec DTO");
    assert!(!final_hw.user_enabled);
    assert_eq!(final_hw.mode, HostHardwareCodecModeDto::DisabledByUser);
    assert!(!final_hw.hw_encoder);
    assert_eq!(final_hw.fault_stage, None);
    assert_eq!(final_hw.fault_reason, None);
    shutdown(&host).await;
}

/// 回归：开启硬编非阻塞返回 transitional `SoftwareOnlyNoHardware` 后，
/// `AwaitHardwareCodecProbe` 必须等待在途后台探测落定并使紧随其后的 `GetSnapshot` 返回权威 `Active`。
#[cfg(any(windows, target_os = "macos"))]
#[tokio::test]
async fn await_hardware_codec_probe_waits_for_inflight_probe_and_exposes_settled_snapshot() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = CodecGuardReset::new();
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let _release_on_drop = ReleaseProbeOnDrop(Arc::clone(&release));
    let probe_entered = Arc::clone(&entered);
    let probe_release = Arc::clone(&release);
    config.codec_probe_override = Some(Arc::new(move |_| {
        probe_entered.notify_one();
        let (lock, cvar) = &*probe_release;
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let res = cvar.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done);
        assert!(
            !res.unwrap_or_else(|p| p.into_inner()).1.timed_out(),
            "等待测试放行在途后台探测屏障超时"
        );
        let report = hardware_probe_report();
        let guard_state = HardwareCodecGuardState::Active {
            hw_encoder: report.has_hardware_encoder(),
            hw_decoder: report.has_hardware_decoder(),
        };
        IsolatedCodecProbeOutcome {
            report,
            guard_state,
            freshly_tripped_fault: false,
        }
    }));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");

    let (initial_disable, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(initial_disable, HostServiceResponse::Ok);

    let (enabling, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(enabling, HostServiceResponse::Ok);

    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("等待后台探测进入屏障超时");

    let host_for_await = Arc::clone(&host);
    let await_task = tokio::spawn(async move {
        execute_wire(&host_for_await, HostServiceRequest::AwaitHardwareCodecProbe).await
    });
    tokio::task::yield_now().await;
    assert!(
        !await_task.is_finished(),
        "在途硬件探测尚未完成前 AwaitHardwareCodecProbe 不得提前返回"
    );

    *release.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
    release.1.notify_all();

    let (await_resp, _) = tokio::time::timeout(Duration::from_secs(3), await_task)
        .await
        .expect("AwaitHardwareCodecProbe completes")
        .expect("await_task join");
    assert_eq!(await_resp, HostServiceResponse::Ok);

    let (final_resp, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(final_snap) = final_resp else {
        panic!("expected snapshot");
    };
    let final_hw = final_snap.hardware_codec.expect("final codec DTO");
    assert_eq!(final_hw.mode, HostHardwareCodecModeDto::Active);
    assert!(final_hw.hw_encoder);
    shutdown(&host).await;
}

/// Linux 真实契约：不支持 GPU 硬件编解码时，重新启用硬编必须直接短路而不调用后台探测。
#[cfg(not(any(windows, target_os = "macos")))]
#[tokio::test]
async fn linux_hardware_codec_reenable_short_circuits_without_invoking_probe() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = CodecGuardReset::new();
    let dir = tempdir().expect("tempdir");
    let layout = DataDirLayout::from_root(dir.path().to_path_buf()).expect("layout");
    let mut config = test_config(&layout);
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_probe = Arc::clone(&probe_calls);
    config.codec_probe_override = Some(Arc::new(move |_| {
        calls_for_probe.fetch_add(1, Ordering::SeqCst);
        IsolatedCodecProbeOutcome {
            report: nndesk_media::software_only_codec_probe_report(),
            guard_state: HardwareCodecGuardState::PlatformUnsupported,
            freshly_tripped_fault: false,
        }
    }));
    let host = HeadlessHostRuntime::start(&tokio::runtime::Handle::current(), config)
        .await
        .expect("start host");

    let (initial_disable, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(false),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(initial_disable, HostServiceResponse::Ok);

    let (enabling, _) = execute_wire(
        &host,
        HostServiceRequest::UpdateConfig(HostServiceConfigPatch {
            hardware_codec_enabled: Some(true),
            ..HostServiceConfigPatch::default()
        }),
    )
    .await;
    assert_eq!(enabling, HostServiceResponse::Ok);
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        0,
        "Linux 重新启用硬编必须短路，不得调用后台探测"
    );

    let (await_resp, _) = tokio::time::timeout(
        Duration::from_secs(3),
        execute_wire(&host, HostServiceRequest::AwaitHardwareCodecProbe),
    )
    .await
    .expect("AwaitHardwareCodecProbe must return immediately on Linux");
    assert_eq!(await_resp, HostServiceResponse::Ok);

    let (final_resp, _) = execute_wire(&host, HostServiceRequest::GetSnapshot).await;
    let HostServiceResponse::Snapshot(final_snap) = final_resp else {
        panic!("expected snapshot");
    };
    let final_hw = final_snap.hardware_codec.expect("final codec DTO");
    assert_eq!(
        final_hw.mode,
        HostHardwareCodecModeDto::SoftwareOnlyNoHardware
    );
    assert_eq!(final_hw.platform_unsupported, Some(true));
    assert!(!final_hw.hw_encoder);
    shutdown(&host).await;
}

/// 回归：零拷贝 VRAM 通路门卫依赖 `is_hardware_codec_allowed()`，用户或策略禁用硬编后必须立即拒入。
#[tokio::test]
async fn hardware_codec_allowed_guard_blocks_when_user_disabled() {
    let _lock = CONTROL_IPC_TEST_LOCK.lock().await;
    let _guard_reset = CodecGuardReset::new();
    nndesk_media::set_hardware_codec_user_enabled(true);
    assert!(nndesk_media::is_hardware_codec_allowed());
    nndesk_media::set_hardware_codec_user_enabled(false);
    assert!(!nndesk_media::is_hardware_codec_allowed());
}
