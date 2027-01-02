//! Windows 虚拟屏原地改分辨率与 PnP 重命名事务回归测试（覆盖 B1–B5 基础设施层约束）。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_application::ports::media::{
    VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec,
};
use nndesk_domain::{VirtualDisplayDriverKind, VirtualDisplayMode};
use nndesk_infrastructure::{
    DisplayAdapterInfo, IddDriverProtocol, InfraError, PluggedIddSlot, SystemVirtualDisplayPort,
    VirtualDisplayDriverBackend,
};
use tempfile::tempdir;

#[derive(Default)]
struct MockRenameResizeState {
    adapters: Vec<DisplayAdapterInfo>,
    fail_enumerate: bool,
    resize_return: Option<VirtualDisplayHandle>,
    synced_renames: Vec<(u8, String, String)>,
    resize_calls: Vec<(String, u32, u32, u16)>,
    destroyed_tokens: Vec<String>,
    corrupt_state_path_on_first_sync: Option<std::path::PathBuf>,
}

struct MockRenameResizeBackend {
    state: Mutex<MockRenameResizeState>,
}

impl MockRenameResizeBackend {
    fn new(adapters: Vec<DisplayAdapterInfo>) -> Self {
        Self {
            state: Mutex::new(MockRenameResizeState {
                adapters,
                ..Default::default()
            }),
        }
    }
}

impl VirtualDisplayDriverBackend for MockRenameResizeBackend {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        let g = self.state.lock().expect("mock lock");
        if g.fail_enumerate {
            return Err(InfraError::VirtualDisplay {
                reason: "模拟适配器枚举失败".to_owned(),
            });
        }
        Ok(g.adapters.clone())
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        Ok(VirtualDisplayHandle {
            display_id: 1,
            token: format!("slot={};device=\\\\.\\DISPLAY84", spec.slot),
            mode: spec.mode,
            slot: spec.slot,
        })
    }

    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        _mode: nndesk_infrastructure::VirtualDisplayMountMode,
        _claimed_devices: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let handle = VirtualDisplayHandle {
            display_id: u16::from(slot) + 1,
            token: format!("slot={slot};device=\\\\.\\DISPLAY84"),
            mode: spec.mode,
            slot,
        };
        let plugged = PluggedIddSlot {
            slot,
            protocol: IddDriverProtocol::MttVdd,
            driver_index: u16::from(slot),
            device_name: r"\\.\DISPLAY84".to_owned(),
            mode: nndesk_infrastructure::VirtualDisplayMountMode::SuperScreenExclusive,
        };
        Ok((handle, Some(plugged)))
    }

    fn destroy_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        self.state
            .lock()
            .expect("mock lock")
            .destroyed_tokens
            .push(handle.token.clone());
        Ok(())
    }

    fn resize_virtual_display_in_place(
        &self,
        handle: &VirtualDisplayHandle,
        width: u32,
        height: u32,
        refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, InfraError> {
        let mut g = self.state.lock().expect("mock lock");
        g.resize_calls
            .push((handle.token.clone(), width, height, refresh_hz));
        Ok(g.resize_return.clone())
    }

    fn sync_renamed_slot_device(
        &self,
        slot: u8,
        old_device: &str,
        new_device: &str,
    ) -> Result<(), InfraError> {
        let mut g = self.state.lock().expect("mock lock");
        g.synced_renames
            .push((slot, old_device.to_owned(), new_device.to_owned()));
        if let Some(path) = g.corrupt_state_path_on_first_sync.take() {
            let _ = std::fs::remove_file(&path);
            std::fs::create_dir(&path).expect("replace state file with dir");
        }
        Ok(())
    }
}

fn make_mtt_adapter(device_name: &str, active: bool) -> DisplayAdapterInfo {
    DisplayAdapterInfo {
        device_name: device_name.to_owned(),
        device_string: "Virtual Display Driver".to_owned(),
        device_id: "ROOT\\MTTVDD".to_owned(),
        active,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
    }
}

fn make_physical_adapter(device_name: &str) -> DisplayAdapterInfo {
    DisplayAdapterInfo {
        device_name: device_name.to_owned(),
        device_string: "NVIDIA GeForce RTX".to_owned(),
        device_id: "PCI\\VEN_10DE".to_owned(),
        active: true,
        primary: true,
        mirroring_driver: false,
        detected_virtual_driver: None,
    }
}

/// 回归验证（B2 + B3）：
/// 1. Windows PnP 将受管虚拟屏从 `DISPLAY84` 改名为 `DISPLAY86` 时，必须同步调用控制器
///    `sync_renamed_slot_device`，并用更新后的句柄调用 `resize_virtual_display_in_place`；
/// 2. 即使 `take_device_rebindings()` 已被会话层消费，resize 返回 `Ok(None)` 后上层持旧句柄
///    回退调用 `restore_physical_topology` 仍能通过独立的槽位别名精准命中 `DISPLAY86` 完成卸载。
#[test]
fn renamed_virtual_device_syncs_controller_and_decouples_fallback_detach_from_rebind_queue() {
    let dir = tempdir().expect("tempdir");
    let state_path = dir.path().join("virtual_display_state.json");
    let backend = Arc::new(MockRenameResizeBackend::new(vec![make_physical_adapter(
        r"\\.\DISPLAY1",
    )]));
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), state_path);

    let attached = port
        .attach_virtual_display(VirtualDisplaySpec::super_screen(1920, 1080, 60))
        .expect("attach super screen");
    assert_eq!(attached.device_name(), Some(r"\\.\DISPLAY84"));

    // 模拟 Windows PnP 重排：DISPLAY84 消失，唯一同驱动族在线虚拟屏变为 DISPLAY86；
    // 且本次 resize 目标分辨率不在模式表里（返回 Ok(None)）。
    {
        let mut g = backend.state.lock().expect("mock lock");
        g.adapters = vec![
            make_physical_adapter(r"\\.\DISPLAY1"),
            make_mtt_adapter(r"\\.\DISPLAY86", true),
        ];
        g.resize_return = None;
    }

    let resized = port
        .resize_virtual_display(&attached, 2560, 1440, 60)
        .expect("resize after rename");
    assert!(resized.is_none());

    // 控制器内部槽位表必须已同步收到改名事务，且 resize 收到的是更新后的 DISPLAY86 句柄。
    {
        let g = backend.state.lock().expect("mock lock");
        assert_eq!(
            g.synced_renames,
            vec![(0, r"\\.\DISPLAY84".to_owned(), r"\\.\DISPLAY86".to_owned())]
        );
        assert_eq!(
            g.resize_calls,
            vec![(r"slot=0;device=\\.\DISPLAY86".to_owned(), 2560, 1440, 60)]
        );
    }

    // 即使通知队列已被消费，持旧句柄 DISPLAY84 回退卸载仍须精准命中 DISPLAY86。
    let drained = port.take_device_rebindings();
    assert_eq!(
        drained,
        vec![(r"\\.\DISPLAY84".to_owned(), r"\\.\DISPLAY86".to_owned())]
    );
    assert!(port.take_device_rebindings().is_empty());

    port.restore_physical_topology(&attached)
        .expect("fallback detach using stale handle after rebind queue drained");
    let destroyed = backend
        .state
        .lock()
        .expect("mock lock")
        .destroyed_tokens
        .clone();
    assert_eq!(destroyed, vec![r"slot=0;device=\\.\DISPLAY86".to_owned()]);
}

/// 回归验证（B3 + B4）：
/// 1. 非法规格（尺寸/刷新率越界）在进入驱动前即被 `validate_virtual_display_spec` 拒绝；
/// 2. 适配器枚举失败必须显式向上传播，不得被 `.ok().flatten()` 吞掉；
/// 3. 空 token 不得误匹配任何活跃句柄。
#[test]
fn resize_validates_spec_propagates_enumerate_error_and_rejects_empty_token() {
    let dir = tempdir().expect("tempdir");
    let state_path = dir.path().join("virtual_display_state.json");
    let backend = Arc::new(MockRenameResizeBackend::new(vec![make_physical_adapter(
        r"\\.\DISPLAY1",
    )]));
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), state_path);

    let attached = port
        .attach_virtual_display(VirtualDisplaySpec::super_screen(1920, 1080, 60))
        .expect("attach super screen");

    // 越界尺寸与越界刷新率均必须报错。
    assert!(
        port.resize_virtual_display(&attached, 320, 240, 60)
            .is_err()
    );
    assert!(
        port.resize_virtual_display(&attached, 1920, 1080, 10)
            .is_err()
    );

    // 空 token 必须返回 Ok(None) 且不得触发后端 resize。
    let empty_handle = VirtualDisplayHandle {
        display_id: attached.display_id,
        token: "   ".to_owned(),
        mode: VirtualDisplayMode::SuperScreenExclusive,
        slot: 0,
    };
    assert_eq!(
        port.resize_virtual_display(&empty_handle, 1920, 1080, 60)
            .expect("empty token returns None"),
        None
    );

    // 适配器枚举失败必须显式传播 Err，绝不静默降级。
    backend.state.lock().expect("mock lock").fail_enumerate = true;
    assert!(
        port.resize_virtual_display(&attached, 1920, 1080, 60)
            .is_err()
    );
}

/// 回归验证（B2 + B3 阶段 4 原子回滚）：当重命名事务落盘持久化失败时，
/// 必须显式返回 `Err`、将底层驱动控制器与端口内存态同步回滚为原设备名，且不入队重绑通知。
#[test]
fn rename_persistence_failure_rolls_back_controller_and_memory_state() {
    let dir = tempdir().expect("tempdir");
    let state_path = dir.path().join("virtual_display_state.json");
    let backend = Arc::new(MockRenameResizeBackend::new(vec![make_physical_adapter(
        r"\\.\DISPLAY1",
    )]));
    let port =
        SystemVirtualDisplayPort::with_backend_and_state_file(backend.clone(), state_path.clone());

    let attached = port
        .attach_virtual_display(VirtualDisplaySpec::super_screen(1920, 1080, 60))
        .expect("attach super screen");

    // 在阶段 2 控制器同步后把状态文件替换为同名目录，使 `merge_persisted` 正常通过而阶段 4 `sync_persisted` 失败。
    {
        let mut g = backend.state.lock().expect("mock lock");
        g.corrupt_state_path_on_first_sync = Some(state_path);
        g.adapters = vec![
            make_physical_adapter(r"\\.\DISPLAY1"),
            make_mtt_adapter(r"\\.\DISPLAY86", true),
        ];
    }

    assert!(
        port.resize_virtual_display(&attached, 2560, 1440, 60)
            .is_err(),
        "重命名持久化失败必须显式返回 Err"
    );
    assert!(
        port.take_device_rebindings().is_empty(),
        "持久化失败回滚后不得入队过期重绑通知"
    );
    let synced = backend
        .state
        .lock()
        .expect("mock lock")
        .synced_renames
        .clone();
    assert_eq!(
        synced,
        vec![
            (0, r"\\.\DISPLAY84".to_owned(), r"\\.\DISPLAY86".to_owned()),
            (0, r"\\.\DISPLAY86".to_owned(), r"\\.\DISPLAY84".to_owned()),
        ],
        "持久化失败必须向底层控制器发送反向回滚同步"
    );
}
