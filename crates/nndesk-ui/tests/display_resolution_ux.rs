//! 控制中心极简分辨率菜单、物理屏原始基线记忆、4 态互斥勾选与可操作 UIPI 提权回执专项回归测试。
//!
//! 覆盖维度：
//! 1. 物理屏 vs 虚拟屏候选分辨率严格过滤（物理屏零假 4K/带鱼屏预设，虚拟屏融合标准预设且无 20 项截断）；
//! 2. 候选分辨率按 `(width, height)` 严格降序排列（根治像素面积排序导致的宽度上下跳变）与纯净 `"{w} × {h}"` 去噪格式；
//! 3. 「跟随被控端 (W × H)」原始物理基线锁定（切至 1080p 或切入超级屏后基线不变，`RestoreDisplays` 后随新拓扑刷新）；
//! 4. 4 种分辨率模式（跟随当前显示屏 / 跟随被控端 / 自适应当前窗口 / 其他分辨率）勾选态严格互斥；
//! 5. `SessionCommandBridge::request_input_elevation` 默认契约与 `InputElevationRequired` 被动静默 vs 主动中文反馈闭环。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use nndesk_application::{
    DisplayDescriptor, DisplayModeDescriptor, IdrReason, ReliableInputEvent, RemotePowerAction,
    SystemControlKind, ports::media::VirtualDisplaySpec,
};
use nndesk_domain::StreamProfile;
use nndesk_ui::{
    BannerTone, SessionCommandBridge, SystemControlAck, SystemControlAckTracker,
    session::{
        DisplayResolutionMode, INPUT_ELEVATION_REQUEST_TIMEOUT, InputElevationRequestTracker,
        OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX, UIPI_ELEVATION_ACTION_LABEL, UIPI_WARNING_BANNER_COPY,
        VIRTUAL_DISPLAY_PRESET_MODES, VirtualDisplayFooterActions, begin_resolution_transition,
        build_clean_resolution_candidates, build_display_switcher_labels,
        capabilities::SYSTEM_CONTROL_ACK_TIMEOUT, commit_resolution_transition,
        derive_effective_display_resolution_mode, format_clean_resolution_label,
        is_passive_uipi_block_probe, resolve_baseline_resolution,
        resolve_resolution_menu_selection, resolve_virtual_display_footer_actions,
        rollback_resolution_transition, rollback_resolution_transition_if_expired,
        sync_baseline_display_resolutions,
    },
};

/// 仅实现必填方法的最小会话命令桥接桩，用于验证 `request_input_elevation` 的向后兼容默认实现。
struct MinimalSessionBridgeStub;

macro_rules! stub_ok_methods {
    ($(fn $name:ident(&self $(, $arg:ident : $ty:ty)*) -> $ret:ty = $val:expr;)*) => {
        $(fn $name(&self $(, $arg : $ty)*) -> $ret { $val })*
    };
}

impl SessionCommandBridge for MinimalSessionBridgeStub {
    stub_ok_methods! {
        fn send_reliable_input(&self, _e: ReliableInputEvent) -> Result<(), String> = Ok(());
        fn send_mouse_move(&self, _d: u16, _x: u16, _y: u16) -> Result<(), String> = Ok(());
        fn send_mouse_relative(&self, _dx: i16, _dy: i16) -> Result<(), String> = Ok(());
        fn release_all_modifiers(&self) -> Result<(), String> = Ok(());
        fn switch_display(&self, _id: u16) -> Result<(), String> = Ok(());
        fn request_virtual_display(&self, _s: VirtualDisplaySpec) -> Result<(), String> = Ok(());
        fn restore_physical_displays(&self) -> Result<(), String> = Ok(());
        fn update_profile(&self, _p: StreamProfile) -> Result<(), String> = Ok(());
        fn request_idr(&self, _r: IdrReason) -> Result<(), String> = Ok(());
        fn set_privacy_screen(&self, _e: bool) -> Result<(), String> = Ok(());
        fn set_lock_remote_input(&self, _l: bool) -> Result<(), String> = Ok(());
        fn set_host_muted(&self, _m: bool) -> Result<(), String> = Ok(());
        fn set_mic_passthrough(&self, _e: bool) -> Result<(), String> = Ok(());
        fn set_always_on_top(&self, _e: bool) -> Result<(), String> = Ok(());
        fn send_power_action(&self, _a: RemotePowerAction) -> Result<(), String> = Ok(());
        fn capture_screenshot(&self) -> Result<String, String> = Ok(String::new());
        fn export_diagnostics(&self) -> Result<String, String> = Ok(String::new());
        fn upload_dropped_files(&self, _p: Vec<String>) -> Result<(), String> = Ok(());
        fn open_file_transfer(&self) -> Result<(), String> = Ok(());
        fn open_port_forward(&self) -> Result<(), String> = Ok(());
        fn reconnect(&self) -> Result<(), String> = Ok(());
        fn disconnect(&self, _r: &str) -> Result<(), String> = Ok(());
    }
}

/// 构造测试用显示器描述符。
fn make_display(
    id: u16,
    name: &str,
    width: u32,
    height: u32,
    is_primary: bool,
    is_virtual: bool,
) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: name.to_owned(),
        width,
        height,
        is_primary,
        is_virtual,
        ..DisplayDescriptor::default()
    }
}

/// 构造测试用显示模式描述符。
const fn mode(width: u32, height: u32, refresh_hz: u16) -> DisplayModeDescriptor {
    DisplayModeDescriptor {
        width,
        height,
        refresh_hz,
    }
}

/// 验证物理显示屏仅保留被控端真实上报的模式（绝不混入 4K / 带鱼屏假预设），
/// 同分辨率去重保留最高刷新率，并严格按 `width` 降序、同宽按 `height` 降序排列。
#[test]
fn physical_display_candidates_exclude_fake_presets_and_sort_by_width_then_height_desc() {
    let reported = vec![
        mode(1856, 1392, 60),
        mode(2240, 1400, 60),
        mode(2240, 1400, 90),
        mode(2048, 1152, 60),
        mode(1920, 1080, 120),
        mode(1920, 1200, 60),
    ];
    // 即使调用方传入了 fallback_resolutions，只要物理屏已返回非空真实模式，就绝不混入任何未上报分辨率
    let fallbacks = [(3840, 2160, 60), (2240, 1400, 60)];
    let clean = build_clean_resolution_candidates(&reported, false, &fallbacks);

    let dims: Vec<(u32, u32)> = clean.iter().map(|m| (m.width, m.height)).collect();
    assert_eq!(
        dims,
        vec![
            (2240, 1400),
            (2048, 1152),
            (1920, 1200),
            (1920, 1080),
            (1856, 1392),
        ],
        "物理屏必须严格按先宽降序、同宽按高降序排列，且不得混入 3840×2160 或 3440×1440 等假预设"
    );
    // 2240×1400 去重后必须保留更高刷新率 90Hz
    assert_eq!(clean[0].refresh_hz, 90);
    assert!(!clean.iter().any(|m| m.width == 3840 || m.width == 3440));

    // 当物理屏真实枚举尚未异步到达（reported 为空）时，仅以传入的当前分辨率与原始基线保底
    let pending_clean =
        build_clean_resolution_candidates(&[], false, &[(1920, 1080, 60), (2240, 1400, 60)]);
    let pending_dims: Vec<(u32, u32)> = pending_clean.iter().map(|m| (m.width, m.height)).collect();
    assert_eq!(pending_dims, vec![(2240, 1400), (1920, 1080)]);
}

/// 验证超级屏 / 虚拟屏将真实上报列表与标准 16:9 / 16:10 / 21:9 预设合并，且无 `.take(20)` 硬截断。
#[test]
fn virtual_display_candidates_merge_presets_without_twenty_item_truncation() {
    // 构造 15 个额外的虚拟屏自定义档位，与 13 个内置标准预设合并后总数 > 20，验证零截断
    let mut reported = Vec::new();
    for step in 0..15u32 {
        reported.push(DisplayModeDescriptor {
            width: 1000 + step * 100,
            height: 700 + step * 50,
            refresh_hz: 144,
        });
    }
    let clean = build_clean_resolution_candidates(&reported, true, &[(2880, 1800, 120)]);

    assert!(
        clean.len() > 20,
        "虚拟屏候选分辨率不得被 .take(20) 截断，实际数量：{}",
        clean.len()
    );
    for (pw, ph, _) in VIRTUAL_DISPLAY_PRESET_MODES {
        assert!(
            clean.iter().any(|m| m.width == pw && m.height == ph),
            "虚拟屏应包含标准预设 {pw}×{ph}"
        );
    }
    assert!(clean.iter().any(|m| (m.width, m.height) == (2880, 1800)));

    // 校验全列表严格单调递减：先按 width 降序，同 width 按 height 降序
    for pair in clean.windows(2) {
        let ordering_ok = pair[0].width > pair[1].width
            || (pair[0].width == pair[1].width && pair[0].height > pair[1].height);
        assert!(
            ordering_ok,
            "分辨率排序违反宽优先降序：{:?} -> {:?}",
            pair[0], pair[1]
        );
    }
}

/// 验证单行分辨率标签格式纯净为 `"{w} × {h}"`，不含任何冗余比例或刷新率后缀，且飞出面板宽度紧凑。
#[test]
fn clean_resolution_labels_strip_all_noise_suffixes() {
    assert!((180.0..=210.0).contains(&OTHER_RESOLUTIONS_FLYOUT_WIDTH_PX));
    for (w, h, _) in VIRTUAL_DISPLAY_PRESET_MODES {
        let label = format_clean_resolution_label(w, h);
        assert_eq!(label, format!("{w} × {h}"));
        for forbidden in ["4K", "2K", "FHD", "HD", "带鱼屏", "16:10", "@", "Hz"] {
            assert!(
                !label.contains(forbidden),
                "分辨率标签严禁残留噪音后缀 {forbidden}：{label}"
            );
        }
    }
}

/// 验证「跟随被控端 (W × H)」原始物理基线记忆：
/// 切换物理屏分辨率或进入独占超级屏后依然稳定锁定最初物理分辨率，收到 `RestoreDisplays` 后按新拓扑刷新。
#[test]
fn baseline_display_resolution_locks_original_physical_size_across_switches_and_super_screen() {
    let mut baselines = HashMap::new();
    let sync = sync_baseline_display_resolutions;
    let resolve = resolve_baseline_resolution;

    // 1. 首次收到物理主屏 2240 × 1400：记录原始物理基线
    let initial = vec![make_display(0, "显示屏 1", 2240, 1400, true, false)];
    assert!(sync(&mut baselines, &initial, false));
    assert_eq!(resolve(&baselines, &initial, 0, (2240, 1400)), (2240, 1400));

    // 2. 用户将该物理屏切到 1920 × 1080 后新快照到达：基线必须保持 2240 × 1400 不变！
    let switched = vec![make_display(0, "显示屏 1", 1920, 1080, true, false)];
    assert!(sync(&mut baselines, &switched, false));
    assert_eq!(
        resolve(&baselines, &switched, 0, (1920, 1080)),
        (2240, 1400),
        "切换至 1920×1080 后，「跟随被控端」必须继续展示原始物理基线 2240×1400"
    );

    // 3. 切入 3840 × 2160 独占虚拟屏（物理屏暂时隐藏）：虚拟屏不污染基线表，展示仍回退 2240 × 1400
    let super_screen = vec![make_display(3, "独占虚拟屏", 3840, 2160, true, true)];
    assert!(!sync(&mut baselines, &super_screen, false));
    assert!(!baselines.contains_key(&3));
    assert_eq!(
        resolve(&baselines, &super_screen, 3, (3840, 2160)),
        (2240, 1400)
    );

    // 4. 收到 RestoreDisplays 回执后（force_refresh_physical = true），最新物理拓扑到达时刷新基线
    let restored = vec![make_display(0, "显示屏 1 (Q27G2)", 2560, 1440, true, false)];
    assert!(sync(&mut baselines, &restored, true));
    assert_eq!(
        resolve(&baselines, &restored, 0, (2560, 1440)),
        (2560, 1440)
    );
}

/// 验证 4 种分辨率模式的菜单勾选态在任何情况下严格四选一互斥，消除同分辨率双勾歧义。
#[test]
fn four_resolution_modes_maintain_strict_mutual_exclusivity() {
    let modes = [
        DisplayResolutionMode::FollowRemote,
        DisplayResolutionMode::FollowLocal,
        DisplayResolutionMode::AdaptiveWindow,
        DisplayResolutionMode::Custom {
            width: 1920,
            height: 1080,
        },
    ];

    for mode in modes {
        let state = resolve_resolution_menu_selection(mode);
        let checked_count = usize::from(state.follow_local_checked)
            + usize::from(state.follow_remote_checked)
            + usize::from(state.adaptive_window_checked)
            + usize::from(state.custom_selected.is_some());
        assert_eq!(
            checked_count, 1,
            "模式 {mode:?} 下必须有且仅有 1 项处于勾选态，实际：{state:?}"
        );
    }

    let custom = resolve_resolution_menu_selection(DisplayResolutionMode::Custom {
        width: 1920,
        height: 1080,
    });
    assert_eq!(custom.custom_selected, Some((1920, 1080)));
    assert!(!custom.follow_remote_checked);
    assert!(!custom.follow_local_checked);
    assert!(!custom.adaptive_window_checked);
}

/// 真实生产环境 `win_sendinput_worker` 经 `AppError::PermissionDenied` 格式化后的被动 UIPI 阻断全文。
const PROD_PASSIVE_UIPI_DETAIL: &str =
    "权限受限：SendInput 被系统 UIPI 拦截（可能处于 UAC 安全桌面、系统截屏覆盖层或管理员提权窗口）";

/// 构造 `InputElevationRequired` 系统控制回执测试夹具。
fn uipi_ack(accepted: bool, detail: Option<&str>) -> SystemControlAck {
    SystemControlAck {
        action: SystemControlKind::InputElevationRequired,
        accepted,
        detail: detail.map(str::to_owned),
    }
}

/// 验证 `request_input_elevation` 桥接默认实现、UIPI 顶缘横幅文案契约及主动/被动提权回执反馈闭环。
#[test]
fn uipi_elevation_bridge_default_and_active_vs_passive_ack_feedback_work() {
    let stub = MinimalSessionBridgeStub;
    let default_err = stub
        .request_input_elevation()
        .expect_err("default implementation must return honest error");
    assert_eq!(default_err, "当前平台暂不支持请求远程服务提权");

    assert_eq!(
        UIPI_WARNING_BANNER_COPY,
        "远端当前为高权限窗口（如任务管理器），需启用被控端系统服务方可操控"
    );
    assert_eq!(UIPI_ELEVATION_ACTION_LABEL, "启用高权限控制");

    let mut tracker = SystemControlAckTracker::default();

    // 1. 真实生产被动 UIPI 阻断全文（含“管理员提权窗口”）与恢复通知必须被识别为被动探测并维持静默空串
    let prod_passive_ack = uipi_ack(false, Some(PROD_PASSIVE_UIPI_DETAIL));
    assert!(is_passive_uipi_block_probe(&prod_passive_ack));
    assert!(tracker.apply_ack(&prod_passive_ack).message.is_empty());
    assert!(tracker.apply_ack(&uipi_ack(true, None)).message.is_empty());

    // 2. 用户主动点击「启用高权限控制」后的结构化 EnableHostService 成功与取消回执给出清晰中文反馈
    let active_ok = tracker.apply_input_elevation_ack(
        &SystemControlAck {
            action: SystemControlKind::EnableHostService,
            accepted: true,
            detail: Some("被控端已运行于系统服务高权限模式".to_owned()),
        },
        true,
    );
    assert_eq!(active_ok.tone, BannerTone::Success);
    assert_eq!(active_ok.message, "被控端已运行于系统服务高权限模式");

    let active_cancel = tracker.apply_input_elevation_ack(
        &SystemControlAck {
            action: SystemControlKind::EnableHostService,
            accepted: false,
            detail: None,
        },
        true,
    );
    assert_eq!(active_cancel.tone, BannerTone::Error);
    assert!(active_cancel.message.contains("后台系统服务"));
}

/// 回归测试：虚拟超级屏新 `display_id` 自动推导为 `FollowLocal` / `Custom`（绝不错勾物理基线 `FollowRemote`），
/// 且 `DisplayMode` 被拒绝或 8 秒超时（含连续两次请求后失败）精确回滚至切换前已确认模式。
#[test]
fn super_screen_mode_derivation_and_ack_reject_or_timeout_rollback_work() {
    let derive = derive_effective_display_resolution_mode;
    // 1. 超级屏新 display_id 无显式记录时：匹配本机主控屏推导为 FollowLocal，不匹配推导为 Custom，绝不错勾 FollowRemote
    assert_eq!(
        derive(None, false, true, (3840, 2160), (2240, 1400), (3840, 2160)),
        DisplayResolutionMode::FollowLocal
    );
    assert_eq!(
        derive(None, false, true, (2560, 1600), (2240, 1400), (3840, 2160)),
        DisplayResolutionMode::Custom {
            width: 2560,
            height: 1600
        }
    );
    // 物理屏无显式记录：处于基线分辨率默认 FollowRemote，偏离基线如实推导为 Custom
    assert_eq!(
        derive(None, false, false, (2240, 1400), (2240, 1400), (3840, 2160)),
        DisplayResolutionMode::FollowRemote
    );
    assert_eq!(
        derive(None, false, false, (1920, 1080), (2240, 1400), (3840, 2160)),
        DisplayResolutionMode::Custom {
            width: 1920,
            height: 1080
        }
    );

    // 2. DisplayMode 被拒绝（accepted: false）或 8s 超时精确回滚（含连点两次失败后仍回到最初已确认态）
    let (mut modes, mut adaptive, mut last_target, mut pending) =
        (HashMap::new(), false, None, None);
    let t0 = Instant::now();
    macro_rules! begin {
        ($id:expr, $m:expr, $t:expr) => {
            begin_resolution_transition(
                &mut modes,
                &mut adaptive,
                &mut last_target,
                &mut pending,
                $id,
                $m,
                $t,
            )
        };
    }
    macro_rules! expire {
        ($t:expr) => {
            rollback_resolution_transition_if_expired(
                &mut modes,
                &mut adaptive,
                &mut last_target,
                &mut pending,
                $t,
                SYSTEM_CONTROL_ACK_TIMEOUT,
            )
        };
    }

    begin!(0, DisplayResolutionMode::FollowLocal, t0);
    begin!(
        0,
        DisplayResolutionMode::Custom {
            width: 3840,
            height: 2160
        },
        t0 + Duration::from_secs(1)
    );
    assert!(rollback_resolution_transition(
        &mut modes,
        &mut adaptive,
        &mut last_target,
        &mut pending
    ));
    assert!(modes.is_empty() && !adaptive && pending.is_none());

    // 8s 超时回滚验证（7s 不回滚，8s 精确回滚）
    begin!(0, DisplayResolutionMode::AdaptiveWindow, t0);
    assert!(adaptive && !expire!(t0 + Duration::from_secs(7)));
    assert!(expire!(t0 + Duration::from_secs(8)));
    assert!(!adaptive && modes.is_empty() && pending.is_none());

    // 成功提交并迁移至新超级屏 display_id = 3
    begin!(0, DisplayResolutionMode::FollowLocal, t0);
    commit_resolution_transition(&mut modes, &mut pending, 3);
    assert_eq!(modes.get(&3), Some(&DisplayResolutionMode::FollowLocal));
    assert!(!modes.contains_key(&0));
}

/// 回归测试：主动点击「启用高权限控制」在途期间忽略鼠标移动被动 `SendInput/UIPI` 阻断包（不消费在途标志、不弹假报错），
/// 并在 30 秒超时边界按代次安全自动复位。
#[test]
fn uipi_active_elevation_ignores_passive_mouse_probes_and_auto_resets_after_30s() {
    let mut tracker = InputElevationRequestTracker::default();
    let t0 = Instant::now();
    let g1 = tracker.begin(t0);
    assert!(tracker.is_pending());

    // 16ms 后鼠标滑过远端任务管理器触发真实生产全文被动 UIPI 阻断包，或短暂移出 1px 触发被动恢复包：均严禁消费在途态、严禁误报成功或失败
    let passive_probe = uipi_ack(false, Some(PROD_PASSIVE_UIPI_DETAIL));
    assert!(is_passive_uipi_block_probe(&passive_probe));
    assert!(tracker.consume_ack(&passive_probe).message.is_empty());
    assert!(
        tracker.is_pending(),
        "被动 UIPI 探测包绝不能清掉主动提权在途标志"
    );
    let passive_recovery = uipi_ack(true, None);
    assert!(tracker.consume_ack(&passive_recovery).message.is_empty());
    assert!(
        tracker.is_pending(),
        "等待 UAC 期间鼠标短暂移出高权限窗口触发的被动 UIPI 恢复绝不能谎报提权成功"
    );

    // 远端用户点击取消 UAC 的结构化 EnableHostService 主动回执：立即消费清除在途态并给出中文错误引导
    let cancel_ack = SystemControlAck {
        action: SystemControlKind::EnableHostService,
        accepted: false,
        detail: Some("远端用户取消了系统服务提权确认".to_owned()),
    };
    assert!(!is_passive_uipi_block_probe(&cancel_ack));
    let cancel_out = tracker.consume_ack(&cancel_ack);
    assert_eq!(cancel_out.tone, BannerTone::Error);
    assert!(cancel_out.message.contains("系统服务"));
    assert!(!tracker.is_pending());

    // 再次点击发起第 2 轮请求：旧代次 g1 定时器不误清，超时前 1s 不提前复位，到达 95s 自动复位按钮
    let g2 = tracker.begin(t0 + Duration::from_secs(5));
    assert!(
        tracker
            .expire_generation(g1, t0 + Duration::from_secs(120))
            .is_none()
    );
    assert!(
        tracker
            .expire_generation(
                g2,
                t0 + Duration::from_secs(5) + INPUT_ELEVATION_REQUEST_TIMEOUT
                    - Duration::from_secs(1),
            )
            .is_none()
    );
    let expired = tracker
        .expire_generation(
            g2,
            t0 + Duration::from_secs(5) + INPUT_ELEVATION_REQUEST_TIMEOUT,
        )
        .expect("must auto-reset at aligned timeout");
    assert!(!tracker.is_pending() && expired.message.contains("超时"));
}

/// 回归测试：多屏「切换显示器」子菜单命名与顶栏页签 1:1 一致（扩展虚拟屏展示为 `虚拟屏 1` 而非 `超级屏`），
/// 且物理屏并存扩展虚拟屏时底部保持 `切换使用超级屏` + `关闭扩展虚拟屏`，仅真正独占超级屏时显示 `退出超级屏`。
#[test]
fn multi_display_switcher_labels_and_super_screen_footer_actions_are_consistent() {
    let mut p1 = make_display(0, r"\\.\DISPLAY1", 3840, 2160, true, false);
    p1.model_name = Some("PHL 279P1".to_owned());
    let mut p2 = make_display(1, r"\\.\DISPLAY2", 3840, 2160, false, false);
    p2.model_name = Some("PHL 279P1".to_owned());
    let ext_v1 = make_display(2, r"\\.\DISPLAY3", 1920, 1080, false, true);

    let mixed = vec![p1.clone(), p2, ext_v1];
    let labels = build_display_switcher_labels(&mixed);
    assert_eq!(
        labels,
        vec![
            (0, "显示屏 1 (PHL 279P1)（3840 × 2160）".to_owned()),
            (1, "显示屏 2 (PHL 279P1)（3840 × 2160）".to_owned()),
            (2, "虚拟屏 1（1920 × 1080）".to_owned()),
        ]
    );
    let footer = |d: &[DisplayDescriptor]| {
        let VirtualDisplayFooterActions {
            in_super_screen,
            show_close_extend_virtual,
        } = resolve_virtual_display_footer_actions(d);
        (in_super_screen, show_close_extend_virtual)
    };
    assert_eq!(footer(&mixed), (false, true));
    assert_eq!(footer(&[p1]), (false, false));

    let only_super = vec![make_display(0, r"\\.\DISPLAY4", 3840, 2160, true, true)];
    assert_eq!(
        build_display_switcher_labels(&only_super),
        vec![(0, "独占虚拟屏（3840 × 2160）".to_owned())]
    );
    assert_eq!(footer(&only_super), (true, false));

    // 回归验证：热拔除物理副屏后 `sync_baseline_display_resolutions` 自动清理过时 display_id，防止切独占虚拟屏回退陈旧基线。
    let mut baselines = HashMap::new();
    let dual_phys = vec![
        make_display(0, r"\\.\DISPLAY1", 2560, 1440, true, false),
        make_display(1, r"\\.\DISPLAY2", 1920, 1080, false, false),
    ];
    assert!(sync_baseline_display_resolutions(
        &mut baselines,
        &dual_phys,
        false
    ));
    assert_eq!(baselines.len(), 2);

    let single_phys = vec![make_display(1, r"\\.\DISPLAY2", 1920, 1080, true, false)];
    assert!(sync_baseline_display_resolutions(
        &mut baselines,
        &single_phys,
        false
    ));
    assert_eq!(
        baselines.get(&0),
        None,
        "已热拔除的物理屏 0 必须从基线表清理"
    );
    assert_eq!(baselines.get(&1), Some(&(1920, 1080)));
}

/// 回归测试：
/// 1. 销毁扩展虚拟屏槽位 0 后再新建，分配器必须返回最小未使用槽位 0 而非撞上既有槽位 1；
/// 2. 当虚拟屏排列在物理屏之前时，顶栏页签与控制中心屏幕列表对同一块物理屏输出 100% 一致的物理序号；
/// 3. 虚拟屏驱动能力探测异常但拓扑中仍有虚拟屏时，依然放行物理屏恢复兜底分支。
#[test]
fn virtual_slot_anti_collision_unified_physical_ordinals_and_restore_fallback_work() {
    use nndesk_ui::session::{
        capture_policy::can_restore_physical_displays, find_next_available_virtual_slot,
        resolve_display_labels,
    };

    // 1. 槽位 0 已销毁、槽位 1 仍在拓扑中（无论名称为「虚拟屏 2」还是裸 Win32 名称）：新建必须复用槽位 0
    let phys = make_display(0, r"\\.\DISPLAY1", 2560, 1440, true, false);
    let virt_named_2 = make_display(101, "虚拟屏 2", 1920, 1080, false, true);
    assert_eq!(
        find_next_available_virtual_slot(&[phys.clone(), virt_named_2], &[], 3),
        Some(0),
        "仅剩「虚拟屏 2」（槽位 1）时，新分配必须返回最小空闲槽位 0 绝不撞槽位 1"
    );

    let virt_win32 = make_display(101, r"\\.\DISPLAY4", 1920, 1080, false, true);
    assert_eq!(
        find_next_available_virtual_slot(&[phys.clone(), virt_win32], &[1], 3),
        Some(0),
        "tracked_slots 标记槽位 1 已占用时，新分配必须返回最小空闲槽位 0"
    );

    // 槽位 0 与 2 已占用 -> 返回 1；全满 -> 返回 None
    let v_a = make_display(100, "虚拟屏 1", 1920, 1080, false, true);
    let v_c = make_display(102, "虚拟屏 3", 1920, 1080, false, true);
    assert_eq!(
        find_next_available_virtual_slot(&[phys.clone(), v_a.clone(), v_c.clone()], &[0, 2], 3),
        Some(1)
    );
    let v_b = make_display(101, "虚拟屏 2", 1920, 1080, false, true);
    assert_eq!(
        find_next_available_virtual_slot(&[phys, v_a, v_b, v_c], &[0, 1, 2], 3),
        None
    );

    // 2. 虚拟屏位于数组索引 0、物理屏位于索引 1 且带自定义非占位名：顶栏与控制中心共享物理序号 1，绝不错位成「显示屏 2」
    let leading_virt = make_display(10, "虚拟屏 1", 1920, 1080, false, true);
    let trailing_phys = make_display(20, "Dell U2723QE", 3840, 2160, true, false);
    let mixed = vec![leading_virt, trailing_phys];
    let resolved = resolve_display_labels(&mixed);
    assert_eq!(resolved[0].title, "虚拟屏 1");
    assert_eq!(resolved[1].title, "显示屏 1 (Dell U2723QE)");
    assert_eq!(resolved[1].physical_ordinal, Some(1));
    let switcher = build_display_switcher_labels(&mixed);
    assert_eq!(switcher[1].1, "显示屏 1 (Dell U2723QE)（3840 × 2160）");

    // 3. 降级兜底恢复物理屏：能力探测异常(false)但仍有虚拟屏(true)时放行恢复
    assert!(can_restore_physical_displays(false, true));
    assert!(can_restore_physical_displays(true, false));
    assert!(!can_restore_physical_displays(false, false));
}

/// 回归测试：虚拟屏槽位对账防止连点撞槽、拒绝/超时泄漏与拔除失败时乐观删除丢失。
#[test]
fn virtual_display_slot_reconciliation_prevents_optimistic_loss_and_handles_inflight_pending() {
    use nndesk_ui::session::{
        PendingAttachVirtualSlot, find_next_available_virtual_slot, reconcile_virtual_display_slots,
    };

    let t0 = Instant::now();
    let phys = make_display(0, r"\\.\DISPLAY1", 2560, 1440, true, false);
    let mut slots: HashMap<u16, u8> = HashMap::new();
    let mut pending_slot = Some(PendingAttachVirtualSlot::new(0, t0));

    // 1. 首块扩展虚拟屏挂载确认：拓扑出现虚拟屏 id=100 后自动绑定至槽位 0 并清空 pending
    let v0 = make_display(100, r"\\.\DISPLAY4", 1920, 1080, false, true);
    reconcile_virtual_display_slots(&[phys.clone(), v0.clone()], &mut slots, &mut pending_slot);
    assert_eq!(slots.get(&100), Some(&0));
    assert_eq!(pending_slot, None);

    // 2. 第二块虚拟屏在途（pending=Some(1)）：将 pending 纳入占用集合后，不会重复分配槽位 1
    pending_slot = Some(PendingAttachVirtualSlot::new(1, t0));
    let occupied_with_pending: Vec<u8> = slots
        .values()
        .copied()
        .chain(pending_slot.map(|p| p.slot))
        .collect();
    assert_eq!(
        find_next_available_virtual_slot(&[phys.clone(), v0.clone()], &occupied_with_pending, 3),
        Some(2),
        "在途 pending 槽位 1 必须计入占用集合，避免连点或竞态撞槽"
    );

    // 3. 第二块挂载被拒绝或 8 秒超时：清空 pending 后槽位 1 立刻恢复可分配，绝不永久泄漏
    pending_slot = None;
    let occupied_after_reject: Vec<u8> = slots
        .values()
        .copied()
        .chain(pending_slot.map(|p| p.slot))
        .collect();
    assert_eq!(
        find_next_available_virtual_slot(&[phys.clone(), v0.clone()], &occupied_after_reject, 3),
        Some(1)
    );

    // 4. 拔除 id=100 若远端拒绝/超时，拓扑仍含 id=100 时本地槽位表原样保留，绝不因乐观删除丢失映射
    reconcile_virtual_display_slots(&[phys.clone(), v0], &mut slots, &mut pending_slot);
    assert_eq!(slots.get(&100), Some(&0));

    // 5. 远端真实拓扑确认移除 id=100 后，槽位 0 自动回收供下次复用
    reconcile_virtual_display_slots(std::slice::from_ref(&phys), &mut slots, &mut pending_slot);
    assert!(slots.is_empty());
    assert_eq!(find_next_available_virtual_slot(&[phys], &[], 3), Some(0));
}

/// 回归测试（Bug #2）：收到 `accepted: true` 回执但远端拓扑未出现新的未映射虚拟屏 ID 时，
/// 即使 `SystemControlAckTracker::has_any_pending()` 已归零，挂起槽位也必须在 3 秒宽限期后自动释放，
/// 彻底杜绝 UI 永久死锁在「正在等待上一块虚拟显示器操作确认，请稍候…」。
#[test]
fn accepted_virtual_display_ack_without_new_topology_id_expires_without_deadlock() {
    use nndesk_ui::session::{
        PendingAttachVirtualSlot, VIRTUAL_DISPLAY_SLOT_RECONCILE_GRACE,
        capabilities::SYSTEM_CONTROL_ACK_TIMEOUT, expire_pending_attach_virtual_slot,
        find_next_available_virtual_slot, on_virtual_display_ack_for_pending_slot,
        reconcile_virtual_display_slots,
    };

    let t0 = Instant::now();
    let phys = make_display(0, r"\\.\DISPLAY1", 2560, 1440, true, false);
    let v0 = make_display(100, r"\\.\DISPLAY4", 1920, 1080, false, true);

    // 已有槽位 0 -> display_id=100，发起第 2 块扩展虚拟屏（槽位 1）
    let mut slots: HashMap<u16, u8> = HashMap::from([(100, 0)]);
    let mut pending = Some(PendingAttachVirtualSlot::new(1, t0));
    let mut tracker = SystemControlAckTracker::default();
    tracker.begin_virtual_display_at(t0);

    // 1. 远端返回 accepted: true（AttachVirtualDisplay / VirtualDisplay），tracker 清空 pending_virtual_display
    let t_ack = t0 + Duration::from_millis(200);
    let outcome = tracker.apply_ack(&SystemControlAck {
        action: SystemControlKind::AttachVirtualDisplay,
        accepted: true,
        detail: None,
    });
    assert!(outcome.virtual_display_accepted);
    assert!(
        !tracker.has_any_pending(),
        "Ack 确认后 control_ack 应无挂起项"
    );
    assert!(
        on_virtual_display_ack_for_pending_slot(
            &mut pending,
            outcome.virtual_display_accepted,
            t_ack
        ),
        "尚未收到新虚拟屏拓扑时应进入有界宽限期并提示调度超时巡检"
    );

    // 2. 驱动复用既有虚拟屏 id=100，后续拓扑快照未出现任何新的未映射虚拟屏 ID
    reconcile_virtual_display_slots(&[phys.clone(), v0.clone()], &mut slots, &mut pending);
    assert!(pending.is_some(), "宽限期内仍保留挂起槽位以等待迟到拓扑");

    // 重复收到 accepted: true 回执绝不顺延宽限截止时间
    let t_dup = t_ack + Duration::from_secs(2);
    assert!(on_virtual_display_ack_for_pending_slot(
        &mut pending,
        true,
        t_dup
    ));
    assert_eq!(pending.unwrap().acked_at, Some(t_ack));

    // 未满 3 秒宽限期时不提前释放
    assert!(!expire_pending_attach_virtual_slot(
        &mut pending,
        t_ack + VIRTUAL_DISPLAY_SLOT_RECONCILE_GRACE - Duration::from_millis(1),
        SYSTEM_CONTROL_ACK_TIMEOUT,
    ));
    assert!(pending.is_some());

    // 3. 到达 3 秒宽限期：即使 control_ack.has_any_pending() == false，挂起槽位仍被自动清理
    assert!(expire_pending_attach_virtual_slot(
        &mut pending,
        t_ack + VIRTUAL_DISPLAY_SLOT_RECONCILE_GRACE,
        SYSTEM_CONTROL_ACK_TIMEOUT,
    ));
    assert_eq!(
        pending, None,
        "超宽限期后必须释放 pending_attach_virtual_slot 解除 UI 死锁"
    );

    // 4. 释放后槽位 1 立即重新可分配，用户可继续点击新建扩展虚拟屏
    let tracked: Vec<u8> = slots.values().copied().collect();
    assert_eq!(
        find_next_available_virtual_slot(&[phys, v0], &tracked, 3),
        Some(1)
    );
}

/// 回归测试：正常挂载在「Ack 先于拓扑」与「拓扑先于 Ack」两种时序下均准确完成 `display_id -> slot` 绑定，
/// 且拒绝回执与丢包 8 秒超时路径均正确释放挂起槽位。
#[test]
fn pending_attach_virtual_slot_preserves_binding_across_ack_and_topology_orders() {
    use nndesk_ui::session::{
        PendingAttachVirtualSlot, VIRTUAL_DISPLAY_SLOT_RECONCILE_GRACE,
        capabilities::SYSTEM_CONTROL_ACK_TIMEOUT, expire_pending_attach_virtual_slot,
        on_virtual_display_ack_for_pending_slot, reconcile_virtual_display_slots,
    };

    let t0 = Instant::now();
    let phys = make_display(0, r"\\.\DISPLAY1", 2560, 1440, true, false);
    let v0 = make_display(100, r"\\.\DISPLAY4", 1920, 1080, false, true);
    let v1 = make_display(101, r"\\.\DISPLAY5", 1920, 1080, false, true);

    // 场景 A：Ack 先到达，500ms 后新拓扑到达 -> 宽限期内准确绑定 id=101 -> slot 1
    let mut slots: HashMap<u16, u8> = HashMap::from([(100, 0)]);
    let mut pending = Some(PendingAttachVirtualSlot::new(1, t0));
    let t_ack = t0 + Duration::from_millis(150);
    assert!(on_virtual_display_ack_for_pending_slot(
        &mut pending,
        true,
        t_ack
    ));
    assert!(!expire_pending_attach_virtual_slot(
        &mut pending,
        t_ack + Duration::from_millis(500),
        SYSTEM_CONTROL_ACK_TIMEOUT,
    ));
    reconcile_virtual_display_slots(
        &[phys.clone(), v0.clone(), v1.clone()],
        &mut slots,
        &mut pending,
    );
    assert_eq!(slots.get(&101), Some(&1));
    assert_eq!(pending, None);

    // 场景 B：拓扑先到达完成绑定，随后 Ack 到达 -> 不需要再调度宽限期定时巡检
    let mut slots_b: HashMap<u16, u8> = HashMap::from([(100, 0)]);
    let mut pending_b = Some(PendingAttachVirtualSlot::new(1, t0));
    reconcile_virtual_display_slots(&[phys, v0, v1], &mut slots_b, &mut pending_b);
    assert_eq!(slots_b.get(&101), Some(&1));
    assert_eq!(pending_b, None);
    assert!(!on_virtual_display_ack_for_pending_slot(
        &mut pending_b,
        true,
        t0 + Duration::from_millis(300),
    ));

    // 场景 C：回执拒绝或 DetachVirtualDisplay -> 立即释放挂起槽位
    let mut pending_c = Some(PendingAttachVirtualSlot::new(2, t0));
    assert!(!on_virtual_display_ack_for_pending_slot(
        &mut pending_c,
        false,
        t0 + Duration::from_millis(100),
    ));
    assert_eq!(pending_c, None);

    // 场景 D：回执永久丢失（从未收到 Ack）-> 按 8 秒 Ack 超时兜底释放，而非提前在 3 秒释放
    let mut pending_d = Some(PendingAttachVirtualSlot::new(2, t0));
    assert!(!expire_pending_attach_virtual_slot(
        &mut pending_d,
        t0 + VIRTUAL_DISPLAY_SLOT_RECONCILE_GRACE,
        SYSTEM_CONTROL_ACK_TIMEOUT,
    ));
    assert!(pending_d.is_some());
    assert!(expire_pending_attach_virtual_slot(
        &mut pending_d,
        t0 + SYSTEM_CONTROL_ACK_TIMEOUT,
        SYSTEM_CONTROL_ACK_TIMEOUT,
    ));
    assert_eq!(pending_d, None);
}
