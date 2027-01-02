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
    SystemControlBackend, VK_LCONTROL_CODE, VK_LMENU_CODE, VK_P_CODE, VirtualAudioFamily,
    WindowsAudioEndpointManager, audio_endpoint_state_path, classify_virtual_audio_family,
    classify_virtual_microphone_rank, deduplicate_audio_device_briefs,
    enumerate_paired_virtual_mic_devices, resolve_paired_virtual_mic_devices,
    select_best_virtual_microphone,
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

/// 根因回归：验证多虚拟声卡（VB-Cable + UU远程 + Steam + VoiceMeeter）同家族成对绑定与单边残缺拒绝，
/// 彻底杜绝注入渲染端与系统默认录音端错配导致的哑麦 Bug。
#[test]
fn paired_virtual_mic_strictly_binds_same_family_and_rejects_unpaired_endpoints() {
    // 1. 家族分类准确且 VoiceMeeter 不会被误判为 VB-Cable，物理设备一律返回 None
    assert_eq!(
        classify_virtual_audio_family("CABLE Input (VB-Audio Virtual Cable)"),
        Some(VirtualAudioFamily::VbCable)
    );
    assert_eq!(
        classify_virtual_audio_family("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"),
        Some(VirtualAudioFamily::Voicemeeter)
    );
    assert_eq!(
        classify_virtual_audio_family("Steam Streaming Microphone"),
        Some(VirtualAudioFamily::SteamStreaming)
    );
    assert_eq!(
        classify_virtual_audio_family("麦克风 (UU远程虚拟音频设备)"),
        Some(VirtualAudioFamily::UuRemote)
    );
    assert_eq!(
        classify_virtual_audio_family("ToDesk Virtual Audio"),
        Some(VirtualAudioFamily::ToDesk)
    );
    assert_eq!(
        classify_virtual_audio_family("NNDesk Virtual Audio Device"),
        Some(VirtualAudioFamily::Nndesk)
    );
    assert_eq!(
        classify_virtual_audio_family("Speakers (Realtek(R) Audio)"),
        None
    );

    let renders = vec![
        AudioDeviceBrief {
            id: "{phys-spk}".to_owned(),
            name: "扬声器 (Realtek(R) Audio)".to_owned(),
            is_default: true,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "{uu-render}".to_owned(),
            name: "扬声器 (UU远程虚拟音频设备)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{vb-render}".to_owned(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{steam-spk}".to_owned(),
            name: "Speakers (Steam Streaming Speakers)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{steam-mic-render}".to_owned(),
            name: "Steam Streaming Microphone".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let captures = vec![
        AudioDeviceBrief {
            id: "{phys-mic}".to_owned(),
            name: "Microphone Array (Realtek(R) Audio)".to_owned(),
            is_default: true,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "{uu-capture}".to_owned(),
            name: "麦克风 (UU远程虚拟音频设备)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{vb-capture}".to_owned(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{steam-mic-capture}".to_owned(),
            name: "Microphone (Steam Streaming Microphone)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];

    // 2. 未指定 preferred：按优先级自动选中成对 VB-Cable
    let auto_route = resolve_paired_virtual_mic_devices(&renders, &captures, None)
        .expect("VB-Cable 应成对匹配成功");
    assert_eq!(auto_route.family, VirtualAudioFamily::VbCable);
    assert_eq!(
        auto_route.render_device_name,
        "CABLE Input (VB-Audio Virtual Cable)"
    );
    assert_eq!(auto_route.capture_device_id, "{vb-capture}");

    // 3. 指定 preferred 命中 UU远程：渲染端与录音端必须同时落在 UuRemote，绝不拿 VB-Cable 渲染 + UU 录音！
    let uu_route = resolve_paired_virtual_mic_devices(&renders, &captures, Some("{uu-capture}"))
        .expect("preferred 指向 UU 远程时必须成对命中 UuRemote");
    assert_eq!(uu_route.family, VirtualAudioFamily::UuRemote);
    assert_eq!(uu_route.render_device_id, "{uu-render}");
    assert_eq!(uu_route.capture_device_id, "{uu-capture}");

    // 4. 指定 preferred 命中 Steam：优先配对 Steam Streaming Microphone 渲染端而非 Speakers
    let steam_route = resolve_paired_virtual_mic_devices(&renders, &captures, Some("Steam"))
        .expect("preferred 指向 Steam 时必须成对命中 SteamStreaming");
    assert_eq!(steam_route.family, VirtualAudioFamily::SteamStreaming);
    assert_eq!(steam_route.render_device_id, "{steam-mic-render}");
    assert_eq!(steam_route.capture_device_id, "{steam-mic-capture}");

    // 5. 单边残缺（仅有虚拟扬声器但无对应录音端，或跨家族残缺）绝不误报可用虚拟麦克风
    let only_speaker = vec![renders[0].clone(), renders[3].clone()];
    let only_phys_mic = vec![captures[0].clone()];
    assert!(resolve_paired_virtual_mic_devices(&only_speaker, &only_phys_mic, None).is_none());

    let mismatched_render = vec![renders[2].clone()]; // VB-Cable render only
    let mismatched_capture = vec![captures[1].clone()]; // UU Remote capture only
    assert!(
        resolve_paired_virtual_mic_devices(&mismatched_render, &mismatched_capture, None).is_none(),
        "跨声卡家族的残缺单边端点绝不能拼成伪配对导致哑麦"
    );

    // 6. preferred 同时命中「首个单边残缺虚拟录音端」与「后续成对虚拟声卡」时，必须跳过单边并命中后者（不丢失偏好）
    let renders_with_paired_todesk = vec![
        AudioDeviceBrief {
            id: "{vb-r}".to_owned(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{todesk-r}".to_owned(),
            name: "ToDesk Virtual Audio".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let captures_with_unpaired_first = vec![
        AudioDeviceBrief {
            id: "{empty-name}".to_owned(),
            name: "   ".to_owned(),
            is_default: false,
            is_virtual: false,
        },
        // 首个命中 "virtual audio" 的录音端是单边残缺（无 GenericVirtual 渲染端）
        AudioDeviceBrief {
            id: "{orphan-generic-cap}".to_owned(),
            name: "Virtual Audio Cable (Line 1)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        // 第二个命中 "virtual audio" 的是成对 ToDesk（排在 VB-Cable 之后，若漏掉偏好会误选 VB-Cable）
        AudioDeviceBrief {
            id: "{todesk-c}".to_owned(),
            name: "ToDesk Virtual Audio".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{vb-c}".to_owned(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let fallback_pref = resolve_paired_virtual_mic_devices(
        &renders_with_paired_todesk,
        &captures_with_unpaired_first,
        Some("Virtual Audio"),
    )
    .expect("首个命中单边虚拟设备后应继续匹配第二个命中的成对偏好声卡");
    assert_eq!(fallback_pref.family, VirtualAudioFamily::ToDesk);
    assert_eq!(fallback_pref.render_device_id, "{todesk-r}");
    assert_eq!(fallback_pref.capture_device_id, "{todesk-c}");

    // 7. 对齐 nndesk-media::audio::devices::pick_best_render_for_family：通用虚拟声卡家族同时存在虚拟扬声器与虚拟麦克风渲染端时，
    //    即使虚拟扬声器排在前面，也必须优先选择符合虚拟麦克风注入特征的渲染端，消除跨 crate 选端漂移。
    let generic_renders = vec![
        AudioDeviceBrief {
            id: "{generic-spk}".to_owned(),
            name: "Virtual Speaker (Acme)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{generic-mic-render}".to_owned(),
            name: "Virtual Microphone (Acme)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let generic_captures = vec![AudioDeviceBrief {
        id: "{generic-mic-cap}".to_owned(),
        name: "Virtual Microphone (Acme)".to_owned(),
        is_default: false,
        is_virtual: true,
    }];
    let generic_pair =
        resolve_paired_virtual_mic_devices(&generic_renders, &generic_captures, None)
            .expect("通用虚拟声卡应成对匹配");
    assert_eq!(generic_pair.family, VirtualAudioFamily::GenericVirtual);
    assert_eq!(generic_pair.render_device_id, "{generic-mic-render}");
    assert_eq!(generic_pair.capture_device_id, "{generic-mic-cap}");
}

/// 根因回归：验证虚拟麦克风分级与家族分类共享单一真值源、全量成对枚举有序去重，
/// 以及 `select_best_virtual_microphone` 剥离 `wasapi:` 前缀且严禁命中物理麦克风。
#[test]
fn virtual_mic_rank_single_source_full_enumeration_and_wasapi_prefix_matching() {
    // 1. VoiceMeeter Aux Output / BlackHole / Virtual Audio Device 均必须被识别为虚拟麦，避免误当物理麦覆写 WAL 备份
    assert_eq!(
        classify_virtual_microphone_rank("VoiceMeeter Aux Output (VB-Audio VoiceMeeter AUX VAIO)"),
        Some(VirtualAudioFamily::Voicemeeter.priority_rank())
    );
    assert_eq!(
        classify_virtual_microphone_rank("BlackHole 2ch"),
        Some(VirtualAudioFamily::GenericVirtual.priority_rank())
    );
    assert_eq!(
        classify_virtual_microphone_rank("Microphone (Virtual Audio Device)"),
        Some(VirtualAudioFamily::GenericVirtual.priority_rank())
    );
    assert_eq!(
        classify_virtual_microphone_rank("麦克风 (ToDesk Virtual Audio)"),
        Some(VirtualAudioFamily::ToDesk.priority_rank())
    );

    // 2. 全量成对枚举同时返回 VB-Cable、Steam、UU 与 ToDesk，自动剔除单边设备与物理设备
    let renders = vec![
        AudioDeviceBrief {
            id: "{phys-r}".to_owned(),
            name: "扬声器 (Realtek(R) Audio)".to_owned(),
            is_default: true,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "{todesk-r}".to_owned(),
            name: "扬声器 (ToDesk Virtual Audio)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{uu-r}".to_owned(),
            name: "扬声器 (UU远程虚拟音频设备)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{vb-r}".to_owned(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{orphan-steam-spk}".to_owned(),
            name: "Speakers (Steam Streaming Speakers)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let captures = vec![
        AudioDeviceBrief {
            id: "{phys-c}".to_owned(),
            name: "麦克风 (Realtek(R) Audio)".to_owned(),
            is_default: true,
            is_virtual: false,
        },
        AudioDeviceBrief {
            id: "{todesk-c}".to_owned(),
            name: "麦克风 (ToDesk Virtual Audio)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{uu-c}".to_owned(),
            name: "麦克风阵列 (UU远程虚拟音频设备)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "{vb-c}".to_owned(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let all_pairs = enumerate_paired_virtual_mic_devices(&renders, &captures);
    assert_eq!(all_pairs.len(), 3);
    assert_eq!(all_pairs[0].family, VirtualAudioFamily::VbCable);
    assert_eq!(all_pairs[1].family, VirtualAudioFamily::UuRemote);
    assert_eq!(all_pairs[2].family, VirtualAudioFamily::ToDesk);

    // 3. `select_best_virtual_microphone` 剥离 `wasapi:` 前缀精准命中目标虚拟麦，且拒绝物理麦
    let capture_infos = vec![
        CaptureEndpointInfo {
            id: "{0.0.1.00000000}.{phys-guid}".to_owned(),
            friendly_name: "Microphone (Realtek(R) Audio)".to_owned(),
            is_virtual_mic: false,
            virtual_rank: None,
        },
        CaptureEndpointInfo {
            id: "{0.0.1.00000000}.{vb-guid}".to_owned(),
            friendly_name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_virtual_mic: true,
            virtual_rank: Some(1),
        },
        CaptureEndpointInfo {
            id: "{0.0.1.00000000}.{uu-guid}".to_owned(),
            friendly_name: "麦克风阵列 (UU远程虚拟音频设备)".to_owned(),
            is_virtual_mic: true,
            virtual_rank: Some(4),
        },
    ];
    let prefixed_uu =
        select_best_virtual_microphone(&capture_infos, Some("wasapi:{0.0.1.00000000}.{uu-guid}"))
            .expect("wasapi: 前缀应准确匹配 UU 虚拟麦");
    assert_eq!(prefixed_uu.id, "{0.0.1.00000000}.{uu-guid}");

    // 传入物理麦 ID 绝不能选中物理麦，应安全回退最高优先级虚拟麦
    let phys_rejected =
        select_best_virtual_microphone(&capture_infos, Some("{0.0.1.00000000}.{phys-guid}"))
            .expect("应回退到虚拟麦");
    assert!(phys_rejected.is_virtual_mic);
    assert_eq!(phys_rejected.id, "{0.0.1.00000000}.{vb-guid}");

    // 4. `resolve_paired_virtual_mic_devices` 双向剥离 `wasapi:` 前缀匹配且把 `"auto"` 归一化为自动优选
    let cpal_prefixed_renders = vec![
        AudioDeviceBrief {
            id: "wasapi:{0.0.0.00000000}.{vb-r}".to_owned(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "wasapi:{0.0.0.00000000}.{td-r}".to_owned(),
            name: "Auto Gain Virtual Audio".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    let cpal_prefixed_captures = vec![
        AudioDeviceBrief {
            id: "wasapi:{0.0.1.00000000}.{vb-c}".to_owned(),
            name: "CABLE Output (VB-Audio Virtual Cable)".to_owned(),
            is_default: false,
            is_virtual: true,
        },
        AudioDeviceBrief {
            id: "wasapi:{0.0.1.00000000}.{td-c}".to_owned(),
            name: "Auto Gain Virtual Audio".to_owned(),
            is_default: false,
            is_virtual: true,
        },
    ];
    // 裸 COM GUID 作为偏好必须能命中 cpal 带 `wasapi:` 前缀的设备
    let bare_hits_prefixed = resolve_paired_virtual_mic_devices(
        &cpal_prefixed_renders,
        &cpal_prefixed_captures,
        Some("{0.0.1.00000000}.{td-c}"),
    )
    .expect("裸 COM GUID 应匹配 wasapi: 前缀设备");
    assert_eq!(
        bare_hits_prefixed.capture_device_id,
        "wasapi:{0.0.1.00000000}.{td-c}"
    );
    // 传入 `"auto"` 必须视为自动优选（按家族优先级选 VB-Cable），绝不能误匹配含 "Auto" 字样的 GenericVirtual 设备
    let auto_selects_highest_priority = resolve_paired_virtual_mic_devices(
        &cpal_prefixed_renders,
        &cpal_prefixed_captures,
        Some("auto"),
    )
    .expect("auto 应自动按家族优先级选 VB-Cable");
    assert_eq!(
        auto_selects_highest_priority.family,
        VirtualAudioFamily::VbCable
    );
}
