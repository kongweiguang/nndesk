//! 使用临时目录和模拟驱动验证 MttVDD 的安装及空闲回收，禁止操作本机显示拓扑。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use super::*;
use crate::{
    HardwareEncodeGpuBinding, IddDriverController, IddDriverTransport, MttVddOpError,
    SystemVirtualDisplayPort, VirtualDisplayDiagnostic, VirtualDisplayMountMode,
    VirtualDisplayPort, WindowsDisplayBackend, virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// 模拟随包配置，锁定仅修改有效的屏数节点并完整保留高刷选项、注释和源文件。
#[test]
fn bundled_settings_start_idle_without_losing_driver_options() -> TestResult {
    let bundle = tempfile::tempdir()?;
    let config = tempfile::tempdir()?;
    let xml = "<vdd_settings><!-- <count>9</count> -->\r\n<monitors><count> 1 </count></monitors>\
               <global><g_refresh_rate>240</g_refresh_rate></global></vdd_settings>";
    let original = bundle.path().join("vdd_settings.xml");
    fs::write(&original, xml)?;
    initialize_mtt_settings(config.path(), &bundle.path().join("MttVDD.inf"))?;
    let installed = fs::read_to_string(config.path().join("vdd_settings.xml"))?;
    assert_eq!(installed, xml.replace(" 1 ", " 0 "));
    assert_eq!(fs::read_to_string(original)?, xml);
    Ok(())
}

/// 未提供随包 XML 时同样以零屏启动，修复安装不得覆盖用户定制文件。
#[test]
fn generated_settings_start_idle_and_reinstall_keeps_existing_config() -> TestResult {
    let bundle = tempfile::tempdir()?;
    let config = tempfile::tempdir()?;
    let inf = bundle.path().join("MttVDD.inf");
    let target = config.path().join("vdd_settings.xml");
    initialize_mtt_settings(config.path(), &inf)?;
    assert!(fs::read_to_string(&target)?.contains("<count>0</count>"));
    let custom = "<vdd_settings><monitors><count>3</count></monitors></vdd_settings>";
    fs::write(&target, custom)?;
    initialize_mtt_settings(config.path(), &inf)?;
    assert_eq!(fs::read_to_string(target)?, custom);
    Ok(())
}

/// 旧版已安装配置归零只能改变数字；第二次启动既不重写文件，也不破坏自定义参数。
#[test]
fn migrate_idle_count_preserves_bom_and_custom_modes() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("vdd_settings.xml");
    let xml = "\u{feff}<?xml version='1.0' encoding='utf-8'?>\r\n<vdd_settings>\r\n\
               <monitors><count>\r\n  12  \r\n</count></monitors>\
               <gpu><friendlyname>显卡 &amp; GPU</friendlyname></gpu>\
               <options><CustomEdid>true</CustomEdid></options></vdd_settings>";
    fs::write(&path, xml)?;
    persist_idle_count(&path)?;
    let mut updated = fs::read_to_string(&path)?;
    assert_eq!(updated, xml.replace("12", "0"));
    assert!(!set_idle_count(&mut updated, &path)?);
    persist_idle_count(&path)?;
    assert_eq!(fs::read_to_string(&path)?, updated);
    Ok(())
}

/// 遇到缺失、重复、非数值或损坏的配置节点时，拒绝猜测或用默认模板覆盖用户文件。
#[test]
fn invalid_xml_is_never_published_or_overwritten() -> TestResult {
    let root = tempfile::tempdir()?;
    let source = tempfile::tempdir()?;
    let path = root.path().join("vdd_settings.xml");
    let template = source.path().join("vdd_settings.xml");
    for body in [
        "<monitors/>",
        "<count>1</count>",
        "<monitors><count>1</count><count>2</count></monitors>",
        "<monitors><count>abc</count></monitors>",
        "<monitors><count>1",
    ] {
        let xml = format!("<vdd_settings>{body}</vdd_settings>");
        fs::write(&template, &xml)?;
        assert!(initialize_mtt_settings(root.path(), &source.path().join("MttVDD.inf")).is_err());
        assert!(!path.exists());
        assert!(persist_idle_count(&template).is_err());
        assert_eq!(fs::read_to_string(&template)?, xml);
    }
    Ok(())
}

/// 目录或标记残留本身不能证明托管，核验版本、源 INF 和硬件 ID 后才可归零。
#[test]
fn managed_marker_requires_known_schema_and_mtt_identity() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let path = dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
    assert!(!is_managed_mtt(dir)?);
    fs::write(&path, "{}")?;
    assert!(is_managed_mtt(dir).is_err());
    let mut marker = ManagedVddMarker {
        schema_version: MANAGED_VDD_MARKER_SCHEMA_VERSION,
        source_inf_name: "MttVDD.inf".to_owned(),
        published_oem_inf: Some("oem50.inf".to_owned()),
        hardware_id: Some(r"ROOT\MTTVDD".to_owned()),
        installed_at_unix_ms: 1,
    };
    fs::write(&path, serde_json::to_vec(&marker)?)?;
    assert!(is_managed_mtt(dir)?);
    marker.hardware_id = Some(r"Root\GameViewerIddDriver".to_owned());
    fs::write(&path, serde_json::to_vec(&marker)?)?;
    assert!(!is_managed_mtt(dir)?);
    marker.hardware_id = None;
    fs::write(&path, serde_json::to_vec(&marker)?)?;
    assert!(is_managed_mtt(dir)?);
    marker.schema_version += 1;
    fs::write(&path, serde_json::to_vec(&marker)?)?;
    assert!(!is_managed_mtt(dir)?);
    marker.schema_version = MANAGED_VDD_MARKER_SCHEMA_VERSION;
    marker.source_inf_name = "Other.inf".to_owned();
    fs::write(&path, serde_json::to_vec(&marker)?)?;
    assert!(!is_managed_mtt(dir)?);
    Ok(())
}

/// 构造与 Win32 枚举相同的适配器信息，使用正式分类函数区分物理屏和其他虚拟驱动。
fn adapter(name: &str, description: &str, id: &str, active: bool) -> DisplayAdapterInfo {
    DisplayAdapterInfo {
        device_name: name.to_owned(),
        device_string: description.to_owned(),
        device_id: id.to_owned(),
        active,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: crate::classify_virtual_driver(description, id),
    }
}

/// 多驱动共存时只断开正在扩展桌面的官方 MttVDD；无物理输出时保留无头主屏。
#[test]
fn disconnect_targets_exclude_physical_third_party_and_headless_outputs() {
    let mut adapters = [
        adapter("physical", "NVIDIA GeForce RTX 3060", r"PCI\VEN_10DE", true),
        adapter("mtt", "Virtual Display Driver", r"Root\MttVDD", true),
        adapter("inactive", "Virtual Display Driver", r"ROOT\MTTVDD", false),
        adapter("other", "Virtual Display Driver", r"Root\MttVDD2", true),
        adapter(
            "uu",
            "GameViewer Virtual Display Adapter",
            r"Root\GameViewerIddDriver",
            true,
        ),
        adapter("td", "ToDesk Virtual Display Adapter", r"Root\tdIdd", true),
    ];
    assert_eq!(idle_targets(&adapters).collect::<Vec<_>>(), ["mtt"]);
    adapters[2].active = true;
    assert_eq!(
        idle_targets(&adapters).collect::<Vec<_>>(),
        ["mtt", "inactive"]
    );
    adapters[2].mirroring_driver = true;
    assert_eq!(idle_targets(&adapters).collect::<Vec<_>>(), ["mtt"]);
    adapters[0].active = false;
    assert!(idle_targets(&adapters).next().is_none());
    assert!(idle_targets(&adapters[1..2]).next().is_none());
}

/// 两个独立的文件句柄模拟不同状态目录的宿主。服务接管时不能把桌面端仍持有的屏误判为孤儿。
#[test]
fn service_takeover_waits_for_last_owner_without_blocking() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let marker = dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
    fs::write(&marker, "managed")?;
    let desktop = ManagedMttUsage::default();
    let worker = ManagedMttUsage::default();
    let events = std::cell::RefCell::new(Vec::new());
    let apply = |owner: &ManagedMttUsage, count| {
        owner
            .change_count(dir, count, || {
                events.borrow_mut().push(count);
                Ok(())
            })
            .map_err(MttVddOpError::into_infra_error)
    };
    apply(&desktop, 1)?;
    apply(&desktop, 2)?;
    assert_eq!(fs::read_to_string(&marker)?, "managed");
    apply(&worker, 0)?;
    assert_eq!(*events.borrow(), [1, 2]);
    apply(&desktop, 1)?;
    apply(&worker, 0)?;
    assert_eq!(*events.borrow(), [1, 2, 1]);
    apply(&desktop, 0)?;
    assert_eq!(*events.borrow(), [1, 2, 1, 0]);
    apply(&desktop, 1)?;
    drop(desktop);
    apply(&worker, 0)?;
    assert_eq!(*events.borrow(), [1, 2, 1, 0, 1, 0]);
    Ok(())
}

/// 管道写过正数再失败时，末个复用槽位必须自行归零；其他进程仍占用时保留配置。
#[test]
fn preattached_mtt_is_protected_until_last_fallback_slot_is_released() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let marker = dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
    let path = dir.join("vdd_settings.xml");
    let xml = "<vdd_settings><monitors><count>1</count></monitors></vdd_settings>";
    fs::write(&path, xml)?;
    let desktop = PreAttachedMttUsage::default();
    let worker = ManagedMttUsage::default();
    assert!(
        !worker
            .reset_if_managed(&path, || panic!("未托管的屏不能被回收"))
            .map_err(MttVddOpError::into_infra_error)?
    );
    assert_eq!(fs::read_to_string(&path)?, xml);
    fs::write(
        &marker,
        r#"{"schema_version":1,"source_inf_name":"MttVDD.inf","hardware_id":"Root\\MttVDD","installed_at_unix_ms":1}"#,
    )?;
    let try_reset = || -> Result<bool, InfraError> {
        let mut reset = false;
        assert!(
            worker
                .reset_if_managed(&path, || {
                    reset = true;
                    Ok(())
                })
                .map_err(MttVddOpError::into_infra_error)?
        );
        Ok(reset)
    };
    let mtt = MTT_VDD_DEFAULT_HARDWARE_ID;
    assert!(
        desktop
            .activate(dir, 0, mtt, || Err(InfraError::VirtualDisplay {
                reason: "模拟激活失败".to_owned()
            }))
            .is_err()
    );
    desktop.activate(dir, 2, r"Root\GameViewerIddDriver", || Ok(()))?;
    assert!(try_reset()?);
    fs::write(&path, xml)?;
    desktop.activate(dir, 0, mtt, || {
        assert!(!try_reset()?);
        Ok(())
    })?;
    desktop.activate(dir, 1, mtt, || Ok(()))?;
    desktop.release(0, &path)?;
    assert!(!try_reset()?);
    assert_eq!(fs::read_to_string(&path)?, xml);
    desktop.release(1, &path)?;
    assert_eq!(fs::read_to_string(&path)?, xml.replace('1', "0"));
    assert!(try_reset()?);
    assert_eq!(fs::read_to_string(&path)?, xml.replace('1', "0"));
    fs::write(&path, xml)?;
    desktop.release(2, &path)?;
    assert_eq!(fs::read_to_string(&path)?, xml);
    Ok(())
}

/// 只有唯一、闲置且模式完全匹配的托管输出可省去重载，不能让相似型号或其他驱动抢占。
#[test]
fn idle_mtt_reuse_requires_exact_mode_and_unambiguous_output() -> TestResult {
    let device = adapter("mtt", "Virtual Display Driver", r"Root\MttVDD", false);
    let other = adapter("other", "Virtual Display Driver", r"Root\MttVDD2", false);
    let supports = |name: &str| {
        assert_eq!(name, "mtt");
        Ok(vec![DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
        }])
    };
    let mode = (1920, 1080, 60);
    let mut devices = vec![other, device.clone()];
    assert!(can_reuse_idle_mtt(&devices, mode, supports)?);
    assert!(!can_reuse_idle_mtt(&devices, (1920, 1080, 120), supports)?);
    assert!(!can_reuse_idle_mtt(&devices, (1920, 1200, 60), supports)?);
    devices[1].active = true;
    assert!(!can_reuse_idle_mtt(&devices, mode, supports)?);
    devices[1].active = false;
    devices.push(device);
    assert!(!can_reuse_idle_mtt(&devices, mode, supports)?);
    assert!(!can_reuse_idle_mtt(&devices[..1], mode, supports)?);
    Ok(())
}

/// 插屏失败不能留下占用锁；回收操作本身必须持有独占锁，完成后立即允许下次插屏。
#[test]
fn failed_mount_releases_marker_and_idle_change_is_exclusive() -> TestResult {
    let root = tempfile::tempdir()?;
    let dir = root.path();
    let marker = dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
    fs::write(&marker, "managed")?;
    let other = fs::File::open(&marker)?;
    let usage = ManagedMttUsage::default();
    let failed = usage.change_count(dir, 1, || {
        Err(MttVddOpError::PipeUnavailable("离线".into()))
    });
    assert!(matches!(failed, Err(MttVddOpError::PipeUnavailable(_))));
    let mut reset = false;
    ManagedMttUsage::default()
        .change_count(dir, 0, || {
            assert!(matches!(
                other.try_lock_shared(),
                Err(fs::TryLockError::WouldBlock)
            ));
            reset = true;
            Ok(())
        })
        .map_err(MttVddOpError::into_infra_error)?;
    assert!(reset);
    other.try_lock_shared()?;
    Ok(())
}

#[derive(Default)]
struct RecordingTransport {
    managed: bool,
    fail: bool,
    counts: Mutex<Vec<u8>>,
}

impl IddDriverTransport for RecordingTransport {
    /// 由用例指定托管状态，不从实际系统目录读取标记。
    fn reset_idle_managed_mtt(&self) -> Result<(), InfraError> {
        if self.managed {
            self.mtt_set_display_count(0, None, None)
                .map_err(MttVddOpError::into_infra_error)?;
        }
        Ok(())
    }

    /// 测试不依赖本机显卡。
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding> {
        None
    }

    /// 记录下发次数，并模拟不可写配置以核对错误传播。
    fn mtt_set_display_count(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        mode: Option<(u32, u32, u16)>,
    ) -> Result<(), MttVddOpError> {
        if count == 0 {
            assert_eq!((gpu, mode), (None, None));
        }
        self.counts.lock().unwrap().push(count);
        if self.fail {
            return Err(MttVddOpError::ElevationRequired("拒绝写入".to_owned()));
        }
        Ok(())
    }

    /// 空闲恢复不得新增其他协议的显示器。
    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic> {
        panic!("不应新增 Parsec 屏")
    }

    /// 空闲恢复不得向 Parsec 发送拔屏操作。
    fn parsec_remove_display(&self, _: u16) -> Result<(), VirtualDisplayDiagnostic> {
        panic!("不应拔除 Parsec 屏")
    }

    /// 未持有 Parsec 槽位时严禁启动心跳。
    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic> {
        panic!("不应启动 Parsec 心跳")
    }

    /// 未挂载的 Amyuni 槽位不得受本次恢复影响。
    fn amyuni_set_slot(&self, _: u8, _: bool) -> Result<(), VirtualDisplayDiagnostic> {
        panic!("不应操作 Amyuni 屏")
    }
}

/// 经过生产后端和控制器，只替换底层传输，保证无记录时不发送多余的协议指令。
fn worker(
    root: &Path,
    transport: &Arc<RecordingTransport>,
) -> (SystemVirtualDisplayPort, Arc<IddDriverController>) {
    let controller = Arc::new(IddDriverController::with_transport(transport.clone()));
    let backend = Arc::new(WindowsDisplayBackend::with_idd_controller(
        controller.clone(),
    ));
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(
        backend,
        virtual_display_state_path(root),
    );
    (port, controller)
}

/// 无恢复文件时，仅服务 Worker 可清理托管孤儿屏，归零后仍能插屏，活跃时再次自检不会拔屏。
#[test]
fn only_idle_service_worker_resets_managed_mtt() -> TestResult {
    let root = tempfile::tempdir()?;
    let transport = Arc::new(RecordingTransport {
        managed: true,
        ..Default::default()
    });
    let (port, controller) = worker(root.path(), &transport);
    port.startup_self_heal()?;
    port.restore_all()?;
    assert!(transport.counts.lock().unwrap().is_empty());
    port.service_worker_startup_self_heal()?;
    assert_eq!(*transport.counts.lock().unwrap(), [0]);
    assert!(!virtual_display_state_path(root.path()).exists());
    controller
        .plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    port.service_worker_startup_self_heal()?;
    assert_eq!(*transport.counts.lock().unwrap(), [0, 1]);
    assert_eq!(controller.active_slots_and_heartbeat().0.len(), 1);
    controller.unplug_slot(0)?;
    assert_eq!(*transport.counts.lock().unwrap(), [0, 1, 0]);
    Ok(())
}

/// 预挂屏不一定有 IddCx 槽位，仅凭管理器中的活跃句柄也必须禁止冷启动回收。
#[test]
fn worker_reentry_leaves_live_preattached_handle_untouched() -> TestResult {
    let root = tempfile::tempdir()?;
    let transport = Arc::new(RecordingTransport {
        managed: true,
        ..Default::default()
    });
    let (port, _) = worker(root.path(), &transport);
    let handle = crate::VirtualDisplayHandle::with_slot_mode(
        1,
        0,
        nndesk_domain::VirtualDisplayMode::Extend,
        "slot=0;device=fake".to_owned(),
    );
    port.lock_state()?.active_handles.push(handle.clone());
    port.service_worker_startup_self_heal()?;
    assert_eq!(port.active_handles()?, [handle]);
    assert!(transport.counts.lock().unwrap().is_empty());
    Ok(())
}

/// 无托管授权不操作设备，归零失败时必须把真实错误返回给宿主。
#[test]
fn unmanaged_or_failing_transport_is_not_reported_as_a_cleanup() -> TestResult {
    let root = tempfile::tempdir()?;
    let unmanaged = Arc::new(RecordingTransport::default());
    worker(root.path(), &unmanaged)
        .0
        .service_worker_startup_self_heal()?;
    assert!(unmanaged.counts.lock().unwrap().is_empty());
    let failing = Arc::new(RecordingTransport {
        managed: true,
        fail: true,
        ..Default::default()
    });
    let err = worker(root.path(), &failing)
        .0
        .service_worker_startup_self_heal()
        .unwrap_err();
    assert!(err.to_string().contains("拒绝写入"));
    assert_eq!(*failing.counts.lock().unwrap(), [0]);
    Ok(())
}

/// 遗留槽位走原有批量回收，损坏的恢复文件不能当作空表，更不能在报错前删除。
#[test]
fn tracked_slots_reset_once_and_corrupt_state_fails_closed() -> TestResult {
    let root = tempfile::tempdir()?;
    let transport = Arc::new(RecordingTransport {
        managed: true,
        ..Default::default()
    });
    let path = virtual_display_state_path(root.path());
    let data = serde_json::json!({
        "schema_version": 1,
        "active_idd_slots": [
            {"slot":0, "protocol":"MttVdd", "driver_index":0, "device_name":"", "mode":"Extended"},
            {"slot":1, "protocol":"MttVdd", "driver_index":1, "device_name":"", "mode":"Extended"}
        ]
    });
    fs::write(&path, data.to_string())?;
    let (port, _) = worker(root.path(), &transport);
    port.service_worker_startup_self_heal()?;
    assert_eq!(*transport.counts.lock().unwrap(), [0]);
    assert!(!path.exists());
    fs::write(&path, "{")?;
    // Session 0 先执行普通恢复；损坏状态必须保留给后续交互式 Worker。
    assert!(port.startup_self_heal().is_err());
    assert_eq!(fs::read_to_string(&path)?, "{");
    assert!(port.service_worker_startup_self_heal().is_err());
    assert_eq!(*transport.counts.lock().unwrap(), [0]);
    assert_eq!(fs::read_to_string(path)?, "{");
    Ok(())
}
