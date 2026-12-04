//! 虚拟麦克风默认端点写前原子落盘（`audio_endpoint_state.json`）崩溃恢复与防窥物理 `Ctrl+Alt+P` 紧急先锁屏后撤幕测试。
//!
//! @author kongweiguang

use std::{
    error::Error,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use nndesk_application::ports::audio::AudioEndpointPort;
use nndesk_domain::{AudioDeviceBrief, PrivacyScreenMode};
use nndesk_infrastructure::{
    AudioEndpointBackend, CaptureEndpointInfo, DefaultCaptureSnapshot, InfraError,
    LLKHF_INJECTED_FLAG, PhysicalEmergencyHotkeyTracker, SystemControlAdapter,
    SystemControlBackend, VK_LCONTROL_CODE, VK_LMENU_CODE, VK_P_CODE, WindowsAudioEndpointManager,
    audio_endpoint_state_path, classify_virtual_microphone_rank, deduplicate_audio_device_briefs,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 观测型系统控制后端：精确记录调用顺序，验证紧急退出时 `lock_screen` 严格早于关闭防窥幕。
#[derive(Default)]
struct OrderRecordingControlBackend {
    ops: Mutex<Vec<String>>,
}

impl SystemControlBackend for OrderRecordingControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        self.ops.lock().unwrap().push("lock_screen".to_owned());
        Ok(())
    }
    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        self.ops
            .lock()
            .unwrap()
            .push(format!("input_locked:{locked}"));
        Ok(())
    }
    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.ops.lock().unwrap().push(format!("privacy:{enabled}"));
        Ok(())
    }
    fn set_privacy_mode(&self, mode: PrivacyScreenMode) -> Result<(), InfraError> {
        self.ops
            .lock()
            .unwrap()
            .push(format!("privacy_mode:{mode:?}"));
        Ok(())
    }
}

/// 验证物理热键状态机免疫远端 `SendInput`（`LLKHF_INJECTED`），仅响应真实物理 `Ctrl+Alt+P`，
/// 且紧急退出严格按「先 `LockWorkStation` -> 解锁键鼠 -> 撤除防窥保护幕」顺序执行。
#[test]
fn physical_ctrl_alt_p_ignores_injected_input_and_locks_before_removing_curtain() -> TestResult {
    let mut tracker = PhysicalEmergencyHotkeyTracker::new();

    // 1. 模拟远端通过 SendInput 注入 Ctrl+Alt+P：带有 LLKHF_INJECTED_FLAG，必须完全忽略！
    assert!(!tracker.on_key_event(VK_LCONTROL_CODE, true, LLKHF_INJECTED_FLAG));
    assert!(!tracker.on_key_event(VK_LMENU_CODE, true, LLKHF_INJECTED_FLAG));
    assert!(!tracker.on_key_event(VK_P_CODE, true, LLKHF_INJECTED_FLAG));

    // 2. 模拟被控端现场物理键盘按下 Ctrl+Alt+P（flags == 0）：立即触发一次且长按不重复触发
    assert!(!tracker.on_key_event(VK_LCONTROL_CODE, true, 0));
    assert!(!tracker.on_key_event(VK_LMENU_CODE, true, 0));
    assert!(tracker.on_key_event(VK_P_CODE, true, 0));
    assert!(!tracker.on_key_event(VK_P_CODE, true, 0));
    assert!(!tracker.on_key_event(VK_P_CODE, false, 0));
    assert!(tracker.on_key_event(VK_P_CODE, true, 0));

    // 3. 验证紧急退出执行顺序：先锁屏，再解锁输入，最后撤下防窥黑幕
    let backend = Arc::new(OrderRecordingControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());
    adapter.set_privacy_mode(PrivacyScreenMode::MonitorPowerOff)?;
    adapter.set_remote_input_locked(true)?;

    adapter.emergency_exit_privacy_and_lock()?;
    assert_eq!(adapter.privacy_screen_mode(), PrivacyScreenMode::Off);
    assert!(!adapter.is_remote_input_locked());

    let recorded = backend.ops.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            "privacy_mode:MonitorPowerOff",
            "input_locked:true",
            "lock_screen",
            "input_locked:false",
            "privacy_mode:Off",
        ]
    );
    Ok(())
}

/// 模拟 Windows 录音端点与 `IPolicyConfig` 的内存后端，同时校验调用切换瞬间磁盘备份文件必须已先落盘。
struct MockAudioPolicyBackend {
    endpoints: Vec<CaptureEndpointInfo>,
    defaults: Mutex<DefaultCaptureSnapshot>,
    expected_wal_file: PathBuf,
    fail_on_switch: bool,
}

impl AudioEndpointBackend for MockAudioPolicyBackend {
    fn list_active_capture_endpoints(&self) -> Result<Vec<CaptureEndpointInfo>, InfraError> {
        Ok(self.endpoints.clone())
    }

    fn get_default_capture_snapshot(&self) -> Result<DefaultCaptureSnapshot, InfraError> {
        Ok(self.defaults.lock().unwrap().clone())
    }

    fn set_default_capture_endpoint(
        &self,
        endpoint_id: &str,
        set_console: bool,
        set_communications: bool,
        set_multimedia: bool,
    ) -> Result<(), InfraError> {
        // 铁律核验：切往虚拟麦的瞬间，`audio_endpoint_state.json` 必须已经在磁盘上完成原子写入！
        if endpoint_id.contains("virtual") {
            assert!(
                self.expected_wal_file.exists(),
                "违反铁律：调用 IPolicyConfig 切默认麦之前必须先将原物理麦原子落盘到 audio_endpoint_state.json！"
            );
            if self.fail_on_switch {
                return Err(InfraError::SystemControl {
                    action: "set_default_audio_endpoint",
                    reason: "模拟 IPolicyConfig 失败".to_owned(),
                });
            }
        }
        let mut g = self.defaults.lock().unwrap();
        if set_console {
            g.console_id = Some(endpoint_id.to_owned());
        }
        if set_communications {
            g.communications_id = Some(endpoint_id.to_owned());
        }
        if set_multimedia {
            g.multimedia_id = Some(endpoint_id.to_owned());
        }
        Ok(())
    }
}

/// 验证虚拟麦克风识别、写前落盘（WAL）、强杀崩溃重启恢复以及连续崩溃绝不把虚拟麦覆写进物理麦备份。
#[test]
fn virtual_mic_wal_crash_recovery_never_leaves_physical_mic_muted() -> TestResult {
    assert_eq!(
        classify_virtual_microphone_rank("CABLE Output (VB-Audio Virtual Cable)"),
        Some(1)
    );
    assert_eq!(
        classify_virtual_microphone_rank("Steam Streaming Microphone"),
        Some(2)
    );
    assert_eq!(
        classify_virtual_microphone_rank("麦克风 (UU远程虚拟音频设备)"),
        Some(4)
    );
    assert_eq!(
        classify_virtual_microphone_rank("Microphone Array (Realtek(R) Audio)"),
        None
    );

    // 验证多路同名音频端点保序去重且优先保留活跃默认端点 GUID
    let deduped = deduplicate_audio_device_briefs(vec![
        AudioDeviceBrief {
            id: "{nvidia-pin-idle}".to_owned(),
            name: "PHL 279P1 (NVIDIA High Definition Audio)".to_owned(),
            is_default: false,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "{nvidia-pin-active}".to_owned(),
            name: "PHL 279P1 (NVIDIA High Definition Audio)".to_owned(),
            is_default: true,
            is_virtual: false,
        },
    ]);
    assert_eq!(deduped.len(), 1);
    assert_eq!(deduped[0].id, "{nvidia-pin-active}");
    assert!(deduped[0].is_default);

    let dir = tempfile::tempdir()?;
    let state_file = audio_endpoint_state_path(dir.path());
    let endpoints = vec![
        CaptureEndpointInfo {
            id: "{phys-mic-realtek}".to_owned(),
            friendly_name: "Microphone (Realtek Audio)".to_owned(),
            is_virtual_mic: false,
            virtual_rank: None,
        },
        CaptureEndpointInfo {
            id: "{virtual-vb-cable}".to_owned(),
            friendly_name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_virtual_mic: true,
            virtual_rank: Some(1),
        },
    ];

    let shared_backend = Arc::new(MockAudioPolicyBackend {
        endpoints: endpoints.clone(),
        defaults: Mutex::new(DefaultCaptureSnapshot {
            console_id: Some("{phys-mic-realtek}".to_owned()),
            communications_id: Some("{phys-mic-realtek}".to_owned()),
            multimedia_id: Some("{phys-mic-realtek}".to_owned()),
        }),
        expected_wal_file: state_file.clone(),
        fail_on_switch: false,
    });

    // 1. 进程 A 切换至虚拟麦克风后模拟崩溃（std::mem::forget 跳过 Drop）
    let mgr_a =
        WindowsAudioEndpointManager::with_backend(shared_backend.clone(), state_file.clone());
    let activated = mgr_a
        .activate_virtual_mic_as_default(None)?
        .expect("应成功激活 VB-Cable");
    assert_eq!(activated.id, "{virtual-vb-cable}");
    assert!(state_file.exists());
    assert_eq!(
        shared_backend
            .get_default_capture_snapshot()?
            .console_id
            .as_deref(),
        Some("{virtual-vb-cable}")
    );
    std::mem::forget(mgr_a);

    // 2. 极端场景：进程 B 在尚未执行冷启动恢复前又调用了一次切换，绝不能把 {virtual-vb-cable} 覆盖为原始物理麦！
    let mgr_b =
        WindowsAudioEndpointManager::with_backend(shared_backend.clone(), state_file.clone());
    let _ = mgr_b.activate_virtual_mic_as_default(None)?;
    std::mem::forget(mgr_b);

    // 3. 进程 C 冷启动自检 `recover_stale_endpoint_on_startup()`：必须精准恢复 `{phys-mic-realtek}` 并清理备份文件！
    let mgr_c =
        WindowsAudioEndpointManager::with_backend(shared_backend.clone(), state_file.clone());
    assert!(mgr_c.recover_stale_endpoint_on_startup()?);
    assert!(!state_file.exists());
    let restored = shared_backend.get_default_capture_snapshot()?;
    assert_eq!(restored.console_id.as_deref(), Some("{phys-mic-realtek}"));
    assert_eq!(
        restored.communications_id.as_deref(),
        Some("{phys-mic-realtek}")
    );

    // 再次冷启动自检严格幂等返回 Ok(false)
    assert!(!mgr_c.recover_stale_endpoint_on_startup()?);

    // 4. 未安装任何虚拟声卡时，`activate_virtual_mic_as_default` 返回 `Ok(None)` 供上层走外放对讲兜底
    let only_phys_backend = Arc::new(MockAudioPolicyBackend {
        endpoints: vec![endpoints[0].clone()],
        defaults: Mutex::new(DefaultCaptureSnapshot::default()),
        expected_wal_file: state_file,
        fail_on_switch: false,
    });
    let mgr_no_vdd =
        WindowsAudioEndpointManager::with_backend(only_phys_backend, dir.path().join("none.json"));
    assert!(mgr_no_vdd.activate_virtual_mic_as_default(None)?.is_none());
    Ok(())
}
