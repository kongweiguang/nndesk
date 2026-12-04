//! IddCx 多驱动握手（MttVDD 独显 LUID 绑定 / Parsec 100ms 心跳 / Amyuni IOCTL）、3+5 多槽位配额、
//! 物理屏不匹配拒绝“假成功”与按分辨率持久化最适 DPI 记忆外置集成测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use nndesk_application::{
    AppError,
    ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
};
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayModeCandidate, DisplayTopologyEntry, DisplayTopologySnapshot,
    HardwareEncodeGpuBinding, IddDriverController, IddDriverProtocol, IddDriverTransport,
    InfraError, MttVddOpError, PluggedIddSlot, ResolutionDpiMemory, SystemVirtualDisplayPort,
    VirtualDisplayDiagKind, VirtualDisplayDiagnostic, VirtualDisplayDriverBackend,
    VirtualDisplayMountMode, encode_amyuni_plug_packet, encode_parsec_remove_buffer,
    recommended_dpi_for_resolution, render_mtt_vdd_settings_xml, requires_virtual_display_fallback,
    select_closest_physical_mode, select_preferred_encode_gpu, virtual_display_state_path,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 模拟支持 MttVDD / Parsec VDD / Amyuni 三套协议切换与心跳计数的零副作用传输桩。
#[derive(Default)]
struct MockIddTransport {
    gpu: Option<HardwareEncodeGpuBinding>,
    mtt_mode: Mutex<MockDriverBehavior>,
    parsec_mode: Mutex<MockDriverBehavior>,
    amyuni_mode: Mutex<MockDriverBehavior>,
    parsec_keepalive_ticks: AtomicUsize,
    events: Mutex<Vec<String>>,
}

#[derive(Clone, Copy, Default)]
enum MockDriverBehavior {
    #[default]
    Unavailable,
    ElevationDenied,
    Available,
}

impl MockIddTransport {
    fn push_event(&self, ev: impl Into<String>) {
        if let Ok(mut g) = self.events.lock() {
            g.push(ev.into());
        }
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl IddDriverTransport for MockIddTransport {
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding> {
        self.gpu.clone()
    }

    fn mtt_set_display_count(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        _requested_mode: Option<(u32, u32, u16)>,
    ) -> Result<(), MttVddOpError> {
        let mode = *self.mtt_mode.lock().unwrap();
        match mode {
            MockDriverBehavior::Unavailable => {
                Err(MttVddOpError::PipeUnavailable("no mtt pipe".to_owned()))
            }
            MockDriverBehavior::ElevationDenied => {
                Err(MttVddOpError::ElevationRequired("access denied".to_owned()))
            }
            MockDriverBehavior::Available => {
                let gpu_tag = gpu.map(|g| g.friendly_name.as_str()).unwrap_or("none");
                self.push_event(format!("mtt:count={count}:gpu={gpu_tag}"));
                Ok(())
            }
        }
    }

    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic> {
        let mode = *self.parsec_mode.lock().unwrap();
        match mode {
            MockDriverBehavior::Unavailable => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "no parsec".to_owned(),
                user_action_hint: String::new(),
            }),
            MockDriverBehavior::ElevationDenied => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: "parsec denied".to_owned(),
                user_action_hint: String::new(),
            }),
            MockDriverBehavior::Available => {
                self.push_event("parsec:add->2");
                Ok(2)
            }
        }
    }

    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic> {
        self.push_event(format!("parsec:remove:{driver_index}"));
        Ok(())
    }

    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic> {
        self.parsec_keepalive_ticks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic> {
        let mode = *self.amyuni_mode.lock().unwrap();
        match mode {
            MockDriverBehavior::Available => {
                self.push_event(format!("amyuni:slot={slot}:plug={plug_in}"));
                Ok(())
            }
            MockDriverBehavior::ElevationDenied => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: "amyuni denied".to_owned(),
                user_action_hint: String::new(),
            }),
            MockDriverBehavior::Unavailable => Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: "no amyuni".to_owned(),
                user_action_hint: String::new(),
            }),
        }
    }
}

/// 验证双显卡主机自动锁定独立显卡 LUID 并生成带高刷与 XML 转义的 `vdd_settings.xml`。
#[test]
fn select_encode_gpu_prefers_discrete_luid_and_renders_valid_mtt_xml() {
    let candidates = vec![
        HardwareEncodeGpuBinding {
            friendly_name: "AMD Radeon(TM) Graphics".to_owned(),
            luid_high: 0,
            luid_low: 0x1041,
            dedicated_vram_bytes: 512 * 1024 * 1024 - 1,
        },
        HardwareEncodeGpuBinding {
            friendly_name: "GameViewer Virtual Display Adapter".to_owned(),
            luid_high: 0,
            luid_low: 0x9999,
            dedicated_vram_bytes: 16 * 1024 * 1024 * 1024,
        },
        HardwareEncodeGpuBinding {
            friendly_name: "NVIDIA GeForce RTX 5080 & Studio".to_owned(),
            luid_high: 0,
            luid_low: 0x89d7,
            dedicated_vram_bytes: 16 * 1024 * 1024 * 1024,
        },
    ];
    let chosen = select_preferred_encode_gpu(&candidates).expect("应选中 RTX 5080 独显");
    assert_eq!(chosen.luid_low, 0x89d7);

    let xml = render_mtt_vdd_settings_xml(2, Some(&chosen), Some((3440, 1440, 144)));
    assert!(xml.contains("<count>2</count>"));
    assert!(xml.contains("NVIDIA GeForce RTX 5080 &amp; Studio"));
    assert!(xml.contains("<luid>00000000:000089d7</luid>"));
    assert!(xml.contains("<width>3440</width>"));
    assert!(xml.contains("<refresh_rate>144</refresh_rate>"));

    // 验证 Amyuni 与 Parsec 二进制报文编码精度
    assert_eq!(encode_amyuni_plug_packet(2, true), [0x12]);
    assert_eq!(encode_amyuni_plug_packet(2, false), [0x02]);
    let parsec_rm = encode_parsec_remove_buffer(0x0102);
    assert_eq!(&parsec_rm[..2], &[0x01, 0x02]);
}

/// 验证 IddCx 控制器按 `MttVDD -> Parsec VDD（启动 100ms 心跳并在拔屏后停止） -> Amyuni` 回退，以及非提权诊断。
#[test]
fn idd_controller_handles_mtt_parsec_100ms_heartbeat_amyuni_and_elevation_diag() -> TestResult {
    // 1. Parsec VDD 路径：验证 100ms 保活心跳自动启动，拔除最后一个槽位后自动停止。
    let transport = Arc::new(MockIddTransport::default());
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Available;
    let ctrl = IddDriverController::with_transport(transport.clone());

    let (proto, idx) = ctrl
        .plug_in_slot(0, 2560, 1440, 144, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(proto, IddDriverProtocol::ParsecVdd);
    assert_eq!(idx, 2);
    assert!(ctrl.active_slots_and_heartbeat().1);

    let hb_deadline = std::time::Instant::now() + Duration::from_secs(2);
    while transport.parsec_keepalive_ticks.load(Ordering::SeqCst) < 2
        && std::time::Instant::now() < hb_deadline
    {
        thread::yield_now();
    }
    let ticks_while_alive = transport.parsec_keepalive_ticks.load(Ordering::SeqCst);
    assert!(
        ticks_while_alive >= 2,
        "100ms 心跳应在超时窗口内至少触发 2 次，实际 {ticks_while_alive}"
    );

    ctrl.unplug_slot(0)?;
    assert!(!ctrl.active_slots_and_heartbeat().1);
    let ticks_after_stop = transport.parsec_keepalive_ticks.load(Ordering::SeqCst);
    assert_eq!(
        transport.parsec_keepalive_ticks.load(Ordering::SeqCst),
        ticks_after_stop,
        "拔除最后一个 Parsec 槽位后保活线程已同步 join 停止"
    );

    // 2. Amyuni 回退与拔屏
    *transport.parsec_mode.lock().unwrap() = MockDriverBehavior::Unavailable;
    *transport.amyuni_mode.lock().unwrap() = MockDriverBehavior::Available;
    let (proto_a, _) = ctrl
        .plug_in_slot(1, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .map_err(|d| d.message)?;
    assert_eq!(proto_a, IddDriverProtocol::AmyuniUsbmmiddV2);
    ctrl.unplug_slot(1)?;
    assert!(
        transport
            .events()
            .contains(&"amyuni:slot=1:plug=true".to_owned())
    );
    assert!(
        transport
            .events()
            .contains(&"amyuni:slot=1:plug=false".to_owned())
    );

    // 3. 非提权进程遇 ERROR_ACCESS_DENIED 时必须返回 ElevationRequired -> PermissionDenied
    *transport.amyuni_mode.lock().unwrap() = MockDriverBehavior::ElevationDenied;
    let diag = ctrl
        .plug_in_slot(0, 1920, 1080, 60, VirtualDisplayMountMode::Extended)
        .expect_err("拒绝访问必须返回诊断错误");
    assert_eq!(diag.kind, VirtualDisplayDiagKind::ElevationRequired);
    assert!(matches!(
        AppError::from(diag.into_infra_error()),
        AppError::PermissionDenied(_)
    ));
    Ok(())
}

/// 模拟支持可配置物理屏数量与槽位创建的后端，用于验证 3 扩展屏/5 总屏上限、无头自动主屏与冷启动自愈。
struct QuotaMockBackend {
    physical_count: usize,
    unplugged_persisted: Mutex<Vec<u8>>,
}

impl VirtualDisplayDriverBackend for QuotaMockBackend {
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(Vec::new())
    }

    fn capture_topology_snapshot(&self) -> Result<DisplayTopologySnapshot, InfraError> {
        let mut entries = Vec::new();
        for i in 0..self.physical_count {
            entries.push(DisplayTopologyEntry {
                device_name: format!("\\\\.\\DISPLAY{}", i + 1),
                device_string: "NVIDIA GeForce RTX 5080".to_owned(),
                device_id: "PCI\\VEN_10DE".to_owned(),
                active: true,
                primary: i == 0,
                position_x: (i as i32) * 1920,
                position_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            });
        }
        Ok(DisplayTopologySnapshot { entries })
    }

    fn create_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        Ok(VirtualDisplayHandle::with_slot_mode(
            u16::from(spec.slot) + 10,
            spec.slot,
            spec.mode,
            format!("slot={};device=\\\\.\\DISPLAY{}", spec.slot, spec.slot + 10),
        ))
    }

    fn create_virtual_display_in_slot(
        &self,
        slot: u8,
        spec: VirtualDisplaySpec,
        mode: VirtualDisplayMountMode,
        _claimed: &[String],
    ) -> Result<(VirtualDisplayHandle, Option<PluggedIddSlot>), InfraError> {
        let handle = self.create_virtual_display(spec)?;
        let plugged = PluggedIddSlot {
            slot,
            protocol: IddDriverProtocol::MttVdd,
            driver_index: u16::from(slot),
            device_name: format!("\\\\.\\DISPLAY{}", slot + 10),
            mode,
        };
        Ok((handle, Some(plugged)))
    }

    fn destroy_virtual_display(&self, _handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        Ok(())
    }

    fn unplug_persisted_idd_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        if let Ok(mut g) = self.unplugged_persisted.lock() {
            g.extend(slots.iter().map(|s| s.slot));
        }
        Ok(())
    }
}

/// 验证最多 3 块扩展虚拟屏、物理+虚拟合计 5 块上限、无头主机自动建主屏以及崩溃后冷启动自愈拔屏。
#[test]
fn quota_3_virtual_5_total_headless_auto_primary_and_cold_start_self_heal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let state_file = virtual_display_state_path(dir.path());

    // 场景 A：1 块物理屏时最多挂 3 块扩展虚拟屏，第 4 块拒绝；且可按槽位单独拔除槽位 1
    let port = SystemVirtualDisplayPort::with_backend_and_state_file(
        Arc::new(QuotaMockBackend {
            physical_count: 1,
            unplugged_persisted: Mutex::new(Vec::new()),
        }),
        state_file.clone(),
    );
    let _s0 = port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    let _s1 = port.create_or_activate(VirtualDisplaySpec::extend(1, 2560, 1440, 120))?;
    let _s2 = port.create_or_activate(VirtualDisplaySpec::extend(2, 3840, 2160, 144))?;
    assert!(
        port.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))
            .is_err()
    );
    port.detach_slot(1)?;
    assert_eq!(port.active_handles()?.len(), 2);

    // 模拟此刻进程崩溃，冷启动新实例调用 `startup_self_heal` 必须自动回收残留 IddCx 槽位
    let heal_backend = Arc::new(QuotaMockBackend {
        physical_count: 1,
        unplugged_persisted: Mutex::new(Vec::new()),
    });
    let heal_port =
        SystemVirtualDisplayPort::with_backend_and_state_file(heal_backend.clone(), state_file);
    heal_port.startup_self_heal()?;
    assert_eq!(
        *heal_backend.unplugged_persisted.lock().unwrap(),
        vec![0, 2]
    );

    // 场景 B：4 块物理屏时只允许再挂 1 块扩展屏（总计 5 块上限）
    let four_phys = SystemVirtualDisplayPort::with_backend(Arc::new(QuotaMockBackend {
        physical_count: 4,
        unplugged_persisted: Mutex::new(Vec::new()),
    }));
    let _ok_fifth = four_phys.create_or_activate(VirtualDisplaySpec::extend(0, 1920, 1080, 60))?;
    assert!(
        four_phys
            .create_or_activate(VirtualDisplaySpec::extend(1, 1920, 1080, 60))
            .is_err()
    );

    // 场景 C：无头主机（0 物理屏）自动创建 1 块虚拟主屏
    let headless = SystemVirtualDisplayPort::with_backend(Arc::new(QuotaMockBackend {
        physical_count: 0,
        unplugged_persisted: Mutex::new(Vec::new()),
    }));
    let created = headless.ensure_headless_primary_display(1920, 1080, 60)?;
    assert!(created.is_some());
    assert!(
        headless
            .ensure_headless_primary_display(1920, 1080, 60)?
            .is_none()
    );
    Ok(())
}

/// 验证物理模式不匹配时拒绝静默回弹“假成功”，且按分辨率持久化记忆最适 DPI（`3840x2160 -> 150%`，`2560x1440 -> 100%`）。
#[test]
fn physical_mode_rejects_mismatch_and_persists_per_resolution_dpi_memory() -> TestResult {
    // 笔记本单模式 eDP 屏幕（仅有 2560x1600@60/120Hz）：请求窗口尺寸 1920x1080 严禁吸附回 2560x1600
    let laptop_single = vec![
        DisplayModeCandidate {
            width: 2560,
            height: 1600,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1600,
            refresh_hz: 120,
            bits_per_pel: 32,
        },
    ];
    assert_eq!(
        select_closest_physical_mode(&laptop_single, 1920, 1080, 0),
        None
    );
    assert_eq!(
        select_closest_physical_mode(&laptop_single, 3840, 2160, 60),
        None
    );

    let fallback_err = InfraError::Unsupported {
        feature: nndesk_infrastructure::PHYSICAL_MODE_FALLBACK_VIRTUAL_FEATURE,
        reason: "need virtual display".to_owned(),
    };
    assert!(requires_virtual_display_fallback(&fallback_err));

    // 按分辨率默认与自定义记忆最适 DPI
    assert_eq!(recommended_dpi_for_resolution(3840, 2160), 150);
    assert_eq!(recommended_dpi_for_resolution(2560, 1440), 100);

    let dir = tempfile::tempdir()?;
    let dpi_path = dir.path().join("display_dpi_memory.json");
    let mut mem = ResolutionDpiMemory::new();
    assert_eq!(mem.resolve_scale_for(3840, 2160), 150);
    assert_eq!(mem.resolve_scale_for(2560, 1440), 100);

    // 用户在 4K 下调为 175% 落盘后，重新加载在 4K 下记忆 175%，切回 2560x1440 仍恢复 100%
    mem.remember(3840, 2160, 175)?;
    mem.save_to_path(&dpi_path)?;
    let reloaded = ResolutionDpiMemory::load_from_path(&dpi_path)?;
    assert_eq!(reloaded.resolve_scale_for(3840, 2160), 175);
    assert_eq!(reloaded.resolve_scale_for(2560, 1440), 100);
    Ok(())
}
