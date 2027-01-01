//! 应用层虚拟屏原地改分辨率错误传播与 `PendingDisplayAttach` 超时回滚回归测试（覆盖 B4 + B7）。
//!
//! @author kongweiguang

#[allow(dead_code)]
#[path = "support/reconnect_harness.rs"]
mod reconnect_harness;
#[allow(dead_code)]
#[path = "support/mod.rs"]
mod support;

use std::sync::{Arc, Mutex};

use chrono::Utc;
use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, DefaultHostAuthVerifier, DisplayDescriptor,
    HostSessionConfig, HostSessionOrchestrator, SessionVirtualDisplaySlots,
    host::host_orchestrator::PendingDisplayAttach,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_domain::{AccessPolicy, DeviceOs, StreamProfile, VirtualDisplayMode};

use crate::{
    reconnect_harness::{
        NoopInjector, connect_pair_with_host_transport, endpoint_id, physical_display,
    },
    support::MemoryPeerTransport,
};

#[derive(Default)]
struct MockResizePortState {
    next_id: u16,
    resize_result: Option<Result<Option<VirtualDisplayHandle>, AppError>>,
    resize_calls: Vec<(String, u32, u32, u16)>,
    detach_calls: Vec<String>,
}

struct MockResizePort {
    state: Mutex<MockResizePortState>,
}

impl MockResizePort {
    fn new() -> Self {
        Self {
            state: Mutex::new(MockResizePortState {
                next_id: 1,
                ..Default::default()
            }),
        }
    }
}

impl VirtualDisplayPort for MockResizePort {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let mut g = self.state.lock().expect("mock port lock");
        let id = g.next_id;
        g.next_id += 1;
        Ok(VirtualDisplayHandle {
            display_id: id,
            token: format!("slot={};device=\\\\.\\DISPLAY84", spec.slot),
            mode: spec.mode,
            slot: spec.slot,
        })
    }

    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.state
            .lock()
            .expect("mock port lock")
            .detach_calls
            .push(handle.token.clone());
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        Ok(())
    }

    fn resize_virtual_display(
        &self,
        handle: &VirtualDisplayHandle,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        let mut g = self.state.lock().expect("mock port lock");
        g.resize_calls
            .push((handle.token.clone(), width, height, refresh_hz));
        match g.resize_result.take() {
            Some(res) => res,
            None => Ok(Some(handle.clone())),
        }
    }
}

/// 回归验证（B4）：原地改分辨率返回 `Err` 时必须直接传播错误，绝不得静默转为破坏性 detach+recreate。
#[test]
fn resize_error_propagates_without_detaching_existing_super_screen() {
    let port = MockResizePort::new();
    let mut slots = SessionVirtualDisplaySlots::default();

    let initial = slots
        .attach_virtual_display(&port, 1, VirtualDisplaySpec::super_screen(1920, 1080, 60))
        .expect("initial attach");
    assert!(slots.is_super_screen_active());

    port.state.lock().expect("mock port lock").resize_result = Some(Err(AppError::Internal(
        "模拟 ChangeDisplaySettingsExW 失败".to_owned(),
    )));

    let err = slots
        .attach_virtual_display(&port, 1, VirtualDisplaySpec::super_screen(2560, 1440, 60))
        .expect_err("resize Err must propagate");
    assert!(err.to_string().contains("ChangeDisplaySettingsExW"));

    // 现有独占屏绝对不能被卸载，且槽位里仍保留原句柄。
    assert!(
        port.state
            .lock()
            .expect("mock port lock")
            .detach_calls
            .is_empty()
    );
    assert_eq!(slots.active_handles(), vec![initial]);
}

struct InPlaceResizeFixture {
    port: Arc<MockResizePort>,
    host: Arc<HostSessionOrchestrator>,
    sid: nndesk_domain::SessionId,
    initial_handle: VirtualDisplayHandle,
    current_handle: VirtualDisplayHandle,
    negotiated_before: nndesk_protocol::StreamNegotiation,
    attempt: PendingDisplayAttach,
}

/// 搭建已提交初始独占屏（DISPLAY84 1920x1080@60）并发起原地改分辨率（DISPLAY86 2560x1440@60）的共用夹具。
async fn setup_in_place_resize_fixture(
    viewer_name: &str,
) -> Result<InPlaceResizeFixture, AppError> {
    let port = Arc::new(MockResizePort::new());
    let mut caps = CodecCapabilities::baseline();
    caps.supports_virtual_display = true;
    caps.max_width = 3840;
    caps.max_height = 2400;
    caps.max_fps = 144;
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "desk-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: caps.clone(),
                displays: vec![physical_display(0, true)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(Arc::clone(&port) as Arc<dyn VirtualDisplayPort>),
        )?
        .with_interactive_desktop(|| true),
    );

    let pin = host
        .rotate_temporary_pin([2, 7, 1, 8, 2, 8, 1, 8], Utc::now(), 600, false)
        .expect("pin");
    let viewer_id = endpoint_id(viewer_name);
    let host_id = endpoint_id("desk_host");
    let (viewer_transport, host_transport) =
        MemoryPeerTransport::pair(viewer_id.clone(), host_id.clone());
    let (_viewer, record_res) = connect_pair_with_host_transport(
        &host,
        viewer_id,
        host_id,
        Box::new(viewer_transport),
        Box::new(host_transport),
        pin.code(),
        caps,
    )
    .await;
    let record = record_res?;
    let sid = record.session_id;
    let mut injector = NoopInjector;

    // 1. 先挂载初始独占屏（DISPLAY84）并提交到拓扑，使其成为已确认在线虚拟屏（1920x1080@60）。
    host.handle_control_message(
        sid,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )?;
    let (base_gen, initial_handle) = host
        .active_display_attachment(sid)
        .expect("initial attachment");
    let mut live = host.displays();
    live.push(DisplayDescriptor {
        id: initial_handle.display_id,
        name: r"\\.\DISPLAY84".to_owned(),
        model_name: Some("MttVDD".to_owned()),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        x: 1920,
        y: 0,
        is_primary: false,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    });
    host.try_commit_control_displays(
        sid,
        base_gen,
        live,
        Some((&initial_handle, initial_handle.display_id)),
    )
    .expect("commit initial virtual display");
    let negotiated_before = host
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == sid)
        .expect("session before resize")
        .negotiated;

    // 2. 发起原地改分辨率（2560x1440@60）并模拟经校验的 PnP 改名（DISPLAY84 -> DISPLAY86）。
    port.state.lock().expect("mock port lock").resize_result =
        Some(Ok(Some(VirtualDisplayHandle {
            display_id: initial_handle.display_id,
            token: r"slot=0;device=\\.\DISPLAY86".to_owned(),
            mode: VirtualDisplayMode::SuperScreenExclusive,
            slot: 0,
        })));
    let mut attempt = PendingDisplayAttach::begin(&host, sid);
    host.handle_control_message(
        sid,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )?;
    attempt.observe_attached(&host, sid);
    assert!(attempt.is_in_place_resize());
    let (resized_gen, current_handle) = host
        .active_display_attachment(sid)
        .expect("resized attachment");
    attempt.observe_attachment(resized_gen, current_handle.clone());

    Ok(InPlaceResizeFixture {
        port,
        host,
        sid,
        initial_handle,
        current_handle,
        negotiated_before,
        attempt,
    })
}

/// 将原地改分辨率后的 PnP 改名屏幕（DISPLAY86 2560x1440@60）提交到拓扑，并使用与临时句柄不同的真实 DXGI 编号。
fn commit_renamed_resize_topology(fixture: &mut InPlaceResizeFixture) -> (u64, u16) {
    let (base_gen, current_handle) = fixture
        .host
        .active_display_attachment(fixture.sid)
        .expect("active resized handle");
    let real_dxgi_id = if current_handle.display_id == 2 { 3 } else { 2 };
    let mut live: Vec<DisplayDescriptor> = fixture
        .host
        .displays()
        .into_iter()
        .filter(|d| !d.is_virtual)
        .collect();
    live.push(DisplayDescriptor {
        id: real_dxgi_id,
        name: r"\\.\DISPLAY86".to_owned(),
        model_name: Some("MttVDD".to_owned()),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        x: 1920,
        y: 0,
        is_primary: false,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    });
    let visible_gen = fixture
        .host
        .try_commit_control_displays(
            fixture.sid,
            base_gen,
            live,
            Some((&current_handle, real_dxgi_id)),
        )
        .expect("commit renamed virtual display");
    fixture
        .attempt
        .observe_topology_visibility(Some(visible_gen));
    (visible_gen, real_dxgi_id)
}

/// 回归验证（B7）：原地改分辨率（含经校验的 PnP 改名）轮询超时触发 `PendingDisplayAttach::rollback` 时：
/// 1. 绝不调用 `detach_virtual_display` 拆掉已有正常虚拟屏；
/// 2. 尽力将虚拟屏切回操作前的旧分辨率，并恢复会话 `active_display_id` 与协商参数。
#[tokio::test]
async fn pending_display_attach_rollback_preserves_screen_on_in_place_resize_timeout()
-> Result<(), AppError> {
    let fixture = setup_in_place_resize_fixture("resize_rollback_viewer").await?;

    // 超时回滚：绝不拆屏、尽力切回旧分辨率 1920x1080@60、恢复会话协商参数。
    fixture.attempt.rollback(&fixture.host, fixture.sid)?;

    let g = fixture.port.state.lock().expect("mock port lock");
    assert!(
        g.detach_calls.is_empty(),
        "原地改分辨率超时回滚不得拆屏，但调用了 detach: {:?}",
        g.detach_calls
    );
    assert_eq!(
        g.resize_calls.last(),
        Some(&(r"slot=0;device=\\.\DISPLAY86".to_owned(), 1920, 1080, 60))
    );
    drop(g);

    let handles = fixture.host.session_virtual_displays(fixture.sid);
    assert_eq!(handles.len(), 1);
    assert_eq!(
        handles[0].display_id, fixture.initial_handle.display_id,
        "回滚后槽位句柄 display_id 必须还原，不得滞留为高位保留占位号"
    );
    assert!(
        fixture
            .host
            .active_display_attachment(fixture.sid)
            .is_some(),
        "回滚后 active_display_id 与 display_slots 必须保持一致"
    );
    assert_eq!(
        fixture
            .host
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == fixture.sid)
            .expect("session after rollback")
            .negotiated,
        fixture.negotiated_before
    );
    Ok(())
}

/// 回归验证（三态 + InPlaceResize）：改分辨率后拓扑已可见并重绑编号、但采集 runner 绑定失败时，
/// 回滚必须按 `(slot, mode, token)` 命中设备、不拆屏、将驱动与缓存拓扑同步回切到旧模式，
/// 并经 `current.device_name()` 回退将 `active_display_id` 与协商参数对齐至新 DXGI 编号。
#[tokio::test]
async fn in_place_resize_visible_but_unbound_rolls_back_mode_and_displays_without_detaching()
-> Result<(), AppError> {
    let mut fixture = setup_in_place_resize_fixture("resize_visible_unbound_viewer").await?;
    let (visible_gen, real_dxgi_id) = commit_renamed_resize_topology(&mut fixture);
    assert_ne!(real_dxgi_id, fixture.current_handle.display_id);
    fixture.attempt.observe_capture_binding(false);

    fixture.attempt.rollback(&fixture.host, fixture.sid)?;

    let g = fixture.port.state.lock().expect("mock port lock");
    assert!(
        g.detach_calls.is_empty(),
        "拓扑已可见但未绑定的原地改分辨率回滚不得拆屏: {:?}",
        g.detach_calls
    );
    assert_eq!(
        g.resize_calls.last(),
        Some(&(r"slot=0;device=\\.\DISPLAY86".to_owned(), 1920, 1080, 60))
    );
    drop(g);

    let virtual_display = fixture
        .host
        .displays()
        .into_iter()
        .find(|d| d.is_virtual && d.name.eq_ignore_ascii_case(r"\\.\DISPLAY86"))
        .expect("renamed virtual display remains in cache");
    assert_eq!(
        (
            virtual_display.id,
            virtual_display.width,
            virtual_display.height,
            virtual_display.refresh_hz
        ),
        (real_dxgi_id, 1920, 1080, 60),
        "topology_visible 且 resized_back 后缓存拓扑必须同步还原旧分辨率"
    );
    let handles = fixture.host.session_virtual_displays(fixture.sid);
    assert_eq!(handles.len(), 1);
    assert_eq!(
        handles[0].display_id, real_dxgi_id,
        "拓扑已可见时不得将已重绑的真实 DXGI 编号退回临时编号"
    );
    assert_eq!(
        fixture.host.active_display_id(fixture.sid),
        Some(real_dxgi_id),
        "PnP 改名后应回退匹配 current.device_name() 保持活跃屏指向改名屏"
    );
    let mut expected_negotiated = fixture.negotiated_before;
    expected_negotiated.display_id = real_dxgi_id;
    assert_eq!(
        fixture
            .host
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == fixture.sid)
            .expect("session after rollback")
            .negotiated,
        expected_negotiated
    );
    assert!(fixture.host.displays_with_generation().0 > visible_gen);
    Ok(())
}

/// 回归验证（三态 + InPlaceResize）：采集 runner 已成功绑定新分辨率后，即便对端送达失败，
/// `rollback` 也必须完全跳过（不拆屏、不回切分辨率、不改缓存拓扑或代际）。
#[tokio::test]
async fn in_place_resize_capture_bound_survives_peer_delivery_failure() -> Result<(), AppError> {
    let mut fixture = setup_in_place_resize_fixture("resize_bound_delivery_fail_viewer").await?;
    let (visible_gen, real_dxgi_id) = commit_renamed_resize_topology(&mut fixture);
    fixture.attempt.observe_capture_binding(true);
    fixture.attempt.observe_peer_delivery(false);

    let resize_count_before = fixture
        .port
        .state
        .lock()
        .expect("mock port lock")
        .resize_calls
        .len();
    let displays_before = fixture.host.displays();

    fixture.attempt.rollback(&fixture.host, fixture.sid)?;

    assert!(fixture.attempt.is_topology_visible());
    assert!(fixture.attempt.is_capture_bound());
    assert!(!fixture.attempt.is_peer_delivered());
    let g = fixture.port.state.lock().expect("mock port lock");
    assert!(g.detach_calls.is_empty());
    assert_eq!(
        g.resize_calls.len(),
        resize_count_before,
        "已绑定采集的屏幕在送达失败时不得回切旧分辨率"
    );
    drop(g);
    assert_eq!(fixture.host.displays(), displays_before);
    assert_eq!(fixture.host.displays_with_generation().0, visible_gen);
    assert_eq!(
        fixture.host.active_display_id(fixture.sid),
        Some(real_dxgi_id)
    );
    Ok(())
}

/// 回归验证（三态 + InPlaceResize）：拓扑代际已推进后迟到的原地改分辨率回滚必须被忽略，
/// 不得触发额外 resize、拆屏或覆盖最新会话状态。
#[tokio::test]
async fn in_place_resize_stale_topology_generation_rollback_is_ignored() -> Result<(), AppError> {
    let mut fixture = setup_in_place_resize_fixture("resize_stale_gen_viewer").await?;
    let (_visible_gen, real_dxgi_id) = commit_renamed_resize_topology(&mut fixture);
    fixture.attempt.observe_capture_binding(false);

    // 模拟并发更新推进了拓扑代际，使当前 attempt 持有过期代际。
    fixture.host.update_displays(fixture.host.displays());
    let gen_after_update = fixture.host.displays_with_generation().0;
    let resize_count_before = fixture
        .port
        .state
        .lock()
        .expect("mock port lock")
        .resize_calls
        .len();
    let displays_before = fixture.host.displays();
    let active_before = fixture.host.active_display_id(fixture.sid);
    let negotiated_before_rollback = fixture
        .host
        .active_sessions()
        .into_iter()
        .find(|r| r.session_id == fixture.sid)
        .expect("session before stale rollback")
        .negotiated;

    fixture.attempt.rollback(&fixture.host, fixture.sid)?;

    let g = fixture.port.state.lock().expect("mock port lock");
    assert!(g.detach_calls.is_empty());
    assert_eq!(
        g.resize_calls.len(),
        resize_count_before,
        "过期代际回滚不得触发回切旧分辨率的 OS 调用"
    );
    drop(g);
    assert_eq!(fixture.host.displays(), displays_before);
    assert_eq!(fixture.host.displays_with_generation().0, gen_after_update);
    assert_eq!(active_before, Some(real_dxgi_id));
    assert_eq!(fixture.host.active_display_id(fixture.sid), active_before);
    assert_eq!(
        fixture
            .host
            .active_sessions()
            .into_iter()
            .find(|r| r.session_id == fixture.sid)
            .expect("session after stale rollback")
            .negotiated,
        negotiated_before_rollback
    );
    Ok(())
}
