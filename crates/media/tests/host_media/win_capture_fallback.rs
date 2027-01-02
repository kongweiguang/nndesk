//! Windows D3D11 设备分级降级策略、DXGI → GDI 透明降级判定、真实后端短标签透传与 GDI 采集器回归测试。
//!
//! 永久锁死 Issue #2 根因（`D3D11CreateDevice` 强制 `VIDEO_SUPPORT` 且仅限 FL 11_x 引发 `0x887A0004`）
//! 及同类 RDP / 虚拟机 / 基础显示驱动场景下的采集降级闭环。
//!
//! @author kongweiguang

use std::{thread, time::Duration};

use nndesk_application::{
    AppError, ShutdownDeadline,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
        ScreenCapturer, VideoEncoder,
    },
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    CaptureBackendKind, HostMediaConfig, HostMediaRunner, is_dxgi_capture_unsupported_error,
    should_fallback_windows_dxgi_to_gdi,
};

struct LabeledMockCapturer(&'static str);

impl ScreenCapturer for LabeledMockCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        thread::sleep(Duration::from_millis(5));
        Ok(CaptureOutcome::Unchanged)
    }

    fn backend_label(&self) -> Option<&'static str> {
        Some(self.0)
    }
}

struct DummyEncoder;

impl VideoEncoder for DummyEncoder {
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::H264
    }

    fn is_hardware(&self) -> bool {
        false
    }

    fn reconfigure(&mut self, _cfg: &EncoderConfig) -> Result<(), AppError> {
        Ok(())
    }

    fn request_keyframe(&mut self) {}

    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.clear();
        out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
        Ok(EncodedPacketMeta {
            is_keyframe: true,
            encode_time_us: 100,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 验证全平台 `CaptureBackendKind::short_label` 映射唯一且包含 Windows GDI 降级标签。
#[test]
fn capture_backend_kind_short_labels_include_win_gdi() {
    assert_eq!(
        CaptureBackendKind::DxgiDesktopDuplication.short_label(),
        "DXGI"
    );
    assert_eq!(CaptureBackendKind::WinGdi.short_label(), "GDI");
    assert_eq!(CaptureBackendKind::MacScreenCaptureKit.short_label(), "SCK");
    assert_eq!(
        CaptureBackendKind::LinuxWaylandPipeWire.short_label(),
        "PipeWire"
    );
    assert_eq!(CaptureBackendKind::LinuxX11Shm.short_label(), "X11");
    assert_eq!(CaptureBackendKind::Stub.short_label(), "Stub");
}

/// 验证 DXGI → GDI 透明降级判定：对 `0x887A0004` / `D3D11CreateDevice` 放行降级，
/// 对锁屏/安全桌面权限拒绝（`0x80070005`）与不存在的显示器 ID 严禁误降级。
#[test]
fn windows_dxgi_to_gdi_fallback_policy_protects_access_denied_and_not_found() {
    let unsupported = AppError::Media(
        "D3D11CreateDevice 失败：The specified device interface or feature level is not supported on this system. (0x887A0004)".to_owned(),
    );
    assert!(should_fallback_windows_dxgi_to_gdi(&unsupported));
    assert!(is_dxgi_capture_unsupported_error(&unsupported));

    let dup_unsupported = AppError::Media("DuplicateOutput 失败：0x887A0004".to_owned());
    assert!(should_fallback_windows_dxgi_to_gdi(&dup_unsupported));
    assert!(is_dxgi_capture_unsupported_error(&dup_unsupported));

    let access_denied =
        AppError::Media("DuplicateOutput 失败：Access is denied. (0x80070005)".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&access_denied));
    assert!(!is_dxgi_capture_unsupported_error(&access_denied));

    let not_found = AppError::NotFound("未找到 DXGI 显示器 #9".to_owned());
    assert!(!should_fallback_windows_dxgi_to_gdi(&not_found));

    // 合法 GdiOnly 规范目标必须可与 NotFound 严格区分，并允许透明走 GDI 且短路跳过冗余 DXGI 重试
    let gdi_only = nndesk_media::dxgi_gdi_only_target_error(1, r"\\.\DISPLAY1");
    assert!(nndesk_media::is_dxgi_gdi_only_target_error(&gdi_only));
    assert!(is_dxgi_capture_unsupported_error(&gdi_only));
    assert!(should_fallback_windows_dxgi_to_gdi(&gdi_only));
    assert!(!nndesk_media::is_dxgi_gdi_only_target_error(&not_found));
    assert!(!nndesk_media::is_dxgi_gdi_only_target_error(&access_denied));
}

/// Issue #65 回归：验证规范拓扑采集计划对 `GdiOnly` 目标直连 GDI、对 `Dxgi` 目标优先 DXGI，
/// 且对不存在的显式 `display_id` 严格返回 `AppError::NotFound` 而绝不回落主屏。
#[test]
fn resolve_windows_capture_plan_routes_gdi_only_and_preserves_not_found() {
    use nndesk_domain::WindowsDisplayCaptureSource;
    use nndesk_media::resolve_windows_capture_plan_for_target;

    let canonical = vec![
        (
            0u16,
            r"\\.\DISPLAY2".to_owned(),
            true,
            WindowsDisplayCaptureSource::Dxgi,
        ),
        (
            1u16,
            r"\\.\DISPLAY1".to_owned(),
            false,
            WindowsDisplayCaptureSource::GdiOnly,
        ),
    ];
    assert_eq!(
        resolve_windows_capture_plan_for_target(&canonical, Some(0)).expect("dxgi target"),
        Some((
            0,
            r"\\.\DISPLAY2".to_owned(),
            WindowsDisplayCaptureSource::Dxgi
        ))
    );
    assert_eq!(
        resolve_windows_capture_plan_for_target(&canonical, Some(1)).expect("gdi-only target"),
        Some((
            1,
            r"\\.\DISPLAY1".to_owned(),
            WindowsDisplayCaptureSource::GdiOnly
        ))
    );
    assert_eq!(
        resolve_windows_capture_plan_for_target(&canonical, None).expect("default primary"),
        Some((
            0,
            r"\\.\DISPLAY2".to_owned(),
            WindowsDisplayCaptureSource::Dxgi
        ))
    );
    assert!(
        matches!(
            resolve_windows_capture_plan_for_target(&canonical, Some(9)),
            Err(AppError::NotFound(_))
        ),
        "不存在的显式 display_id 必须严格返回 AppError::NotFound"
    );
    assert_eq!(
        resolve_windows_capture_plan_for_target(&[], Some(0)).expect("empty topology"),
        None
    );
}

/// 验证 `HostMediaRunner::spawn_with_capturer_builder` 同步透传采集器真实后端短标签（如 `"GDI"`），
/// 杜绝组合根在发生降级后仍虚假上报 `"DXGI"`。
#[test]
fn host_media_runner_propagates_honest_capture_backend_label() {
    let mut runner = HostMediaRunner::spawn_with_capturer_builder(
        || Ok(Box::new(LabeledMockCapturer("GDI"))),
        Box::new(DummyEncoder),
        HostMediaConfig::default(),
        None,
    )
    .expect("应成功拉起带真实后端标签的媒体运行器");
    assert_eq!(runner.capture_backend_label(), Some("GDI"));
    runner
        .shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .expect("优雅停止成功");
}

/// Windows 回归测试：锁定 `D3D11CreateDevice` 三级标志降级梯队（含无 `VIDEO_SUPPORT` 与无特殊标志兜底）
/// 及 `11_1..9_1` 全特性级别覆盖，防止再次退化为强制 `VIDEO_SUPPORT` + 仅 `11_x`。
#[cfg(windows)]
#[test]
fn d3d11_capture_device_tiers_include_no_video_and_legacy_feature_levels() {
    use nndesk_media::{d3d11_capture_device_creation_tiers, d3d11_capture_feature_level_values};

    let tiers = d3d11_capture_device_creation_tiers();
    assert!(tiers.len() >= 3, "必须提供至少三级 D3D11 设备创建降级梯队");
    assert!(tiers[0].requires_video_support && tiers[0].requires_bgra_support);
    assert!(
        !tiers[1].requires_video_support && tiers[1].requires_bgra_support,
        "第二梯队必须剥离 VIDEO_SUPPORT 以兼容虚拟机与基础显示驱动"
    );
    assert_eq!(tiers[2].flags_bits, 0, "最终梯队必须支持零标志兜底");

    let levels = d3d11_capture_feature_level_values();
    assert!(levels.contains(&0xb100), "应包含 D3D_FEATURE_LEVEL_11_1");
    assert!(levels.contains(&0xb000), "应包含 D3D_FEATURE_LEVEL_11_0");
    assert!(levels.contains(&0xa100), "应包含 D3D_FEATURE_LEVEL_10_1");
    assert!(levels.contains(&0xa000), "应包含 D3D_FEATURE_LEVEL_10_0");
    assert!(levels.contains(&0x9300), "应包含 D3D_FEATURE_LEVEL_9_3");
    assert!(levels.contains(&0x9100), "应包含 D3D_FEATURE_LEVEL_9_1");
}

/// Windows 回归测试：启动重试预算耗尽后，持续 `DXGI_ERROR_UNSUPPORTED (0x887A0004)` 必须交还上层降级 GDI，
/// 而锁屏 `0x80070005`、`ACCESS_LOST` 与息屏无输出（`None`）继续进入延迟恢复态。
#[cfg(windows)]
#[test]
fn dxgi_startup_recovery_policy_releases_persistent_unsupported_for_gdi_fallback() {
    use nndesk_media::{
        HRESULT_DXGI_ERROR_ACCESS_LOST, HRESULT_DXGI_ERROR_UNSUPPORTED, HRESULT_E_ACCESSDENIED,
        should_defer_dxgi_startup_recovery_for_hresult,
    };

    assert!(!should_defer_dxgi_startup_recovery_for_hresult(
        true,
        Some(HRESULT_DXGI_ERROR_UNSUPPORTED)
    ));
    assert!(should_defer_dxgi_startup_recovery_for_hresult(
        true,
        Some(HRESULT_E_ACCESSDENIED)
    ));
    assert!(should_defer_dxgi_startup_recovery_for_hresult(
        true,
        Some(HRESULT_DXGI_ERROR_ACCESS_LOST)
    ));
    assert!(should_defer_dxgi_startup_recovery_for_hresult(true, None));
    assert!(!should_defer_dxgi_startup_recovery_for_hresult(
        false,
        Some(HRESULT_E_ACCESSDENIED)
    ));
}

/// Windows 实机回归测试：验证 GDI 降级采集器可枚举显示器、诚实上报 `"GDI"` 标签并安全抓取或回报桌面过渡态。
#[cfg(windows)]
#[test]
fn win_gdi_capturer_smoke_enumerates_and_captures_safely() {
    use nndesk_media::{FrameBufferPool, WinGdiScreenCapturer, enumerate_gdi_displays};

    let gdi_displays = enumerate_gdi_displays();
    if gdi_displays.is_empty() {
        // 无头 CI 沙箱无桌面度量时跳过抓帧，仅保证枚举不崩溃。
        return;
    }
    let pool = FrameBufferPool::new(4, 16 * 1024 * 1024);
    let mut capturer =
        WinGdiScreenCapturer::new(None, pool).expect("应成功构造 Windows GDI 采集器");
    assert_eq!(capturer.backend_label(), Some("GDI"));
    let outcome = capturer
        .capture_next(16)
        .expect("GDI 首帧抓取或安全桌面降级均不得返回硬错");
    match outcome {
        CaptureOutcome::Frame(frame) => {
            assert!(frame.width >= 2 && frame.height >= 2);
            assert_eq!(
                frame.data.len(),
                (frame.stride as usize) * (frame.height as usize)
            );
            assert!(
                frame.data.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
                "单遍 BGRA 复制后全部像素 Alpha 通道应为 0xFF"
            );
        }
        CaptureOutcome::Unchanged | CaptureOutcome::AccessLost => {}
    }
}

/// Issue #65 B3 回归：验证显式 `Some(0)` 在真实显示器集合为空时严禁回落 `GetSystemMetrics` 合成主屏，
/// 且 `new_for_device` / `select_gdi_display_for_device` 拒绝空设备名、缺失设备名与被他屏占据的重编号槽位。
#[cfg(windows)]
#[test]
fn win_gdi_explicit_id_rejects_synthetic_primary_and_new_for_device_enforces_identity() {
    use nndesk_media::{
        FrameBufferPool, WinGdiScreenCapturer,
        capture::win_gdi::{select_gdi_display_for_device, select_gdi_display_for_request},
    };

    let synthetic = DisplayInfo {
        id: 0,
        name: "显示屏 1".to_owned(),
        width: 1920,
        height: 1080,
        is_primary: true,
        ..DisplayInfo::default()
    };

    // 1. 显式 Some(0) 在真实列表为空时必须拒绝合成主屏
    let mut synthetic_called = false;
    let explicit_res = select_gdi_display_for_request(Vec::new(), Some(0), || {
        synthetic_called = true;
        Some(synthetic.clone())
    });
    assert!(matches!(explicit_res, Err(AppError::NotFound(_))));
    assert!(
        !synthetic_called,
        "显式 Some(0) 严禁触发 synthetic_primary_gdi_fallback"
    );

    // 2. 默认 None 在真实列表为空时仍保留合成主屏兜底
    let mut synthetic_called = false;
    let default_res = select_gdi_display_for_request(Vec::new(), None, || {
        synthetic_called = true;
        Some(synthetic.clone())
    });
    assert_eq!(default_res.expect("default none uses synthetic").id, 0);
    assert!(synthetic_called);

    // 3. select_gdi_display_for_device 拒绝空/空白、缺失以及槽位被另一块物理屏占据的重编号
    let display_1 = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY1".to_owned(),
        width: 1920,
        height: 1080,
        is_primary: true,
        ..DisplayInfo::default()
    };
    let display_2 = DisplayInfo {
        id: 1,
        name: r"\\.\DISPLAY2".to_owned(),
        width: 1280,
        height: 720,
        is_primary: false,
        ..DisplayInfo::default()
    };
    assert!(matches!(
        select_gdi_display_for_device(vec![display_1.clone()], 0, ""),
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        select_gdi_display_for_device(vec![display_1.clone()], 0, "   "),
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        select_gdi_display_for_device(vec![display_1.clone()], 0, r"\\.\DISPLAY2"),
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        select_gdi_display_for_device(vec![display_1.clone()], 1, r"\\.\DISPLAY9"),
        Err(AppError::NotFound(_))
    ));

    // 同一设备名仅发生 ID 重编号时仍精确锁定同一物理设备而非槽位上的其他屏
    let moved_display_2 = DisplayInfo {
        id: 0,
        ..display_2.clone()
    };
    let matched = select_gdi_display_for_device(
        vec![moved_display_2, DisplayInfo { id: 1, ..display_1 }],
        1,
        r"\\.\display2",
    )
    .expect("renumbered same device should still match by DeviceName");
    assert_eq!(matched.id, 0);
    assert_eq!(matched.name, r"\\.\DISPLAY2");

    // 4. WinGdiScreenCapturer::new_for_device 实测入口拒绝空/空白/不存在设备名
    let pool = FrameBufferPool::new(2, 4 * 1024 * 1024);
    assert!(matches!(
        WinGdiScreenCapturer::new_for_device(0, "", pool.clone()),
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        WinGdiScreenCapturer::new_for_device(0, "   ", pool.clone()),
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        WinGdiScreenCapturer::new_for_device(0, r"\\.\NNDESK_MISSING_MONITOR_99", pool.clone()),
        Err(AppError::NotFound(_))
    ));

    // 5. 已创建的 WinGdiScreenCapturer 调用 select_display 必须走真实拓扑而拒绝不存在或合成主屏 ID
    if let Ok(mut capturer) = WinGdiScreenCapturer::new(None, pool) {
        assert!(matches!(
            capturer.select_display(u16::MAX),
            Err(AppError::NotFound(_))
        ));
        assert!(matches!(
            capturer.select_display_for_device(0, ""),
            Err(AppError::NotFound(_))
        ));
    }
}

/// B3.1 回归：`resolve_selected_gdi_geometry` 仅按大小写不敏感、去空白后的 `DeviceName` 匹配，
/// 原显示器 B 失联且新屏 C 复用其数字 ID 时绝不误用 C 的几何；合法重编号时同步返回新 ID。
#[cfg(windows)]
#[test]
fn resolve_selected_gdi_geometry_matches_strictly_by_device_name() {
    use nndesk_media::capture::win_gdi::resolve_selected_gdi_geometry;

    let monitor_c_reusing_id = DisplayInfo {
        id: 1,
        name: r"\\.\DISPLAY3".to_owned(),
        x: 3840,
        y: 0,
        width: 2560,
        height: 1440,
        ..DisplayInfo::default()
    };

    // 1. B 消失且 queried=None，即使 C 复用了 B 的数字 ID(1) 也必须返回 None
    assert_eq!(
        resolve_selected_gdi_geometry(
            r"\\.\DISPLAY2",
            None,
            std::slice::from_ref(&monitor_c_reusing_id),
        ),
        None
    );

    // 2. B 仍在线但发生合法重编号与几何变化（允许大小写与首尾空白差异）
    let monitor_b_renumbered = DisplayInfo {
        id: 0,
        name: r"  \\.\DISPLAY2  ".to_owned(),
        x: 1920,
        y: 120,
        width: 1280,
        height: 720,
        ..DisplayInfo::default()
    };
    assert_eq!(
        resolve_selected_gdi_geometry(
            r"  \\.\display2 ",
            None,
            &[monitor_c_reusing_id, monitor_b_renumbered.clone()],
        ),
        Some((Some(0), 1920, 120, 1280, 720))
    );

    // 3. queried=Some(...) 时优先采用 queried 几何，同时带上按设备名匹配的合法重编号 ID
    assert_eq!(
        resolve_selected_gdi_geometry(
            r"\\.\display2",
            Some((100, 200, 1600, 900)),
            &[monitor_b_renumbered],
        ),
        Some((Some(0), 100, 200, 1600, 900))
    );

    // 4. queried=Some(...) 但真实拓扑暂未包含同设备名时保留 queried 几何且 ID 为 None
    assert_eq!(
        resolve_selected_gdi_geometry(r"\\.\DISPLAY2", Some((0, 0, 800, 600)), &[]),
        Some((None, 0, 0, 800, 600))
    );

    // 5. 空/空白设备名必须直接返回 None
    assert_eq!(
        resolve_selected_gdi_geometry("   ", Some((0, 0, 1920, 1080)), &[]),
        None
    );
    assert_eq!(resolve_selected_gdi_geometry("", None, &[]), None);
}

/// B7 回归：合成主屏在真实拓扑为空时必须持续通过 `synthetic_primary` 刷新几何；
/// 非合成主屏面对同样空拓扑或他屏复用数字 ID 时必须继续返回 `None`。
#[cfg(windows)]
#[test]
fn resolve_gdi_refresh_geometry_preserves_synthetic_primary_only() {
    use nndesk_media::capture::win_gdi::resolve_gdi_refresh_geometry;

    let first_synthetic = DisplayInfo {
        id: 0,
        name: "显示屏 1".to_owned(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        is_primary: true,
        ..DisplayInfo::default()
    };
    let resized_synthetic = DisplayInfo {
        width: 2560,
        height: 1440,
        ..first_synthetic.clone()
    };

    // 1. 合成主屏在空真实拓扑下连续刷新均可成功，并采用最新的 GetSystemMetrics 尺寸
    assert_eq!(
        resolve_gdi_refresh_geometry("显示屏 1", true, None, &[], || Some(first_synthetic)),
        Some((Some(0), 0, 0, 1920, 1080))
    );
    assert_eq!(
        resolve_gdi_refresh_geometry("显示屏 1", true, None, &[], || Some(resized_synthetic)),
        Some((Some(0), 0, 0, 2560, 1440))
    );

    // 2. 非合成主屏面对同样空输入绝不得调用 synthetic_primary 兜底
    let mut synthetic_called = false;
    assert_eq!(
        resolve_gdi_refresh_geometry("显示屏 1", false, None, &[], || {
            synthetic_called = true;
            Some(DisplayInfo::default())
        }),
        None
    );
    assert!(
        !synthetic_called,
        "非合成主屏刷新严禁回落 synthetic_primary"
    );

    // 3. 非合成主屏遇到显示器 C 复用数字 ID(0) 时严禁采纳 C 的坐标与尺寸
    let monitor_c_reusing_id_zero = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY3".to_owned(),
        x: 3840,
        y: 0,
        width: 2560,
        height: 1440,
        ..DisplayInfo::default()
    };
    assert_eq!(
        resolve_gdi_refresh_geometry(
            "显示屏 1",
            false,
            None,
            std::slice::from_ref(&monitor_c_reusing_id_zero),
            || panic!("非合成主屏严禁触发合成兜底"),
        ),
        None
    );
}

/// B3.2 回归：`select_dxgi_binding_index_for_device` 仅按去空白且 ASCII 大小写不敏感设备名匹配，
/// 拒绝空设备名与原设备 A 失联后新屏 C 继承数字 ID `0`，允许合法重编号 `0 -> 2`。
#[cfg(windows)]
#[test]
fn select_dxgi_binding_index_for_device_enforces_strict_identity() {
    use nndesk_media::capture::win_dxgi::select_dxgi_binding_index_for_device;

    let monitor_c_inheriting_id_zero = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY3".to_owned(),
        is_primary: true,
        ..DisplayInfo::default()
    };
    let monitor_a_renumbered = DisplayInfo {
        id: 2,
        name: r"\\.\DISPLAY1".to_owned(),
        is_primary: false,
        ..DisplayInfo::default()
    };

    // 1. A 失联而 C 继承了 ID 0：必须返回 None，严禁误选 C
    assert_eq!(
        select_dxgi_binding_index_for_device(
            std::slice::from_ref(&monitor_c_inheriting_id_zero),
            |d| d.name.as_str(),
            |d| d.id,
            0,
            r"\\.\DISPLAY1",
        ),
        None
    );

    // 2. A 合法重编号至 ID 2：按大小写不敏感与去空白匹配精确选中 A（索引 1）
    assert_eq!(
        select_dxgi_binding_index_for_device(
            &[monitor_c_inheriting_id_zero.clone(), monitor_a_renumbered],
            |d| d.name.as_str(),
            |d| d.id,
            0,
            r"  \\.\display1  ",
        ),
        Some(1)
    );

    // 3. 空或空白设备名一律返回 None，绝不退化为按数字 ID 或主屏匹配
    assert_eq!(
        select_dxgi_binding_index_for_device(
            std::slice::from_ref(&monitor_c_inheriting_id_zero),
            |d| d.name.as_str(),
            |d| d.id,
            0,
            "",
        ),
        None
    );
    assert_eq!(
        select_dxgi_binding_index_for_device(
            &[monitor_c_inheriting_id_zero],
            |d| d.name.as_str(),
            |d| d.id,
            0,
            "   ",
        ),
        None
    );
}

/// B3.2 回归：`validate_reopened_dxgi_output_desc` 必须拒收重开身份不符（A vs C）、脱离桌面及空白名称，
/// 仅放行大小写/空白归一化后与期望设备名一致且仍附着桌面的输出。
#[cfg(windows)]
#[test]
fn validate_reopened_dxgi_output_desc_enforces_name_and_desktop_attachment() {
    use nndesk_media::capture::win_dxgi::validate_reopened_dxgi_output_desc;

    // 1. 绑定 A 却重开为 C：必须返回 InvalidState
    assert!(matches!(
        validate_reopened_dxgi_output_desc(r"\\.\DISPLAY1", r"\\.\DISPLAY3", true),
        Err(AppError::InvalidState(_))
    ));

    // 2. 输出已脱离桌面：即便名称一致也必须返回 NotFound
    assert!(matches!(
        validate_reopened_dxgi_output_desc(r"\\.\DISPLAY1", r"\\.\DISPLAY1", false),
        Err(AppError::NotFound(_))
    ));

    // 3. 期望或实际设备名为空/空白：必须返回 InvalidState
    assert!(matches!(
        validate_reopened_dxgi_output_desc("", r"\\.\DISPLAY1", true),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        validate_reopened_dxgi_output_desc("   ", r"\\.\DISPLAY1", true),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        validate_reopened_dxgi_output_desc(r"\\.\DISPLAY1", "", true),
        Err(AppError::InvalidState(_))
    ));
    assert!(matches!(
        validate_reopened_dxgi_output_desc(r"\\.\DISPLAY1", "   ", true),
        Err(AppError::InvalidState(_))
    ));

    // 4. 附着桌面且大小写/首尾空白归一化后一致：放行
    assert!(validate_reopened_dxgi_output_desc(r"  \\.\DISPLAY1  ", r"\\.\display1", true).is_ok());
}

/// B3.2 回归：`resolve_reopened_dxgi_binding_with_retry` 在瞬态拓扑错配后重新枚举收敛，
/// 持续错配最多尝试 `MAX_DXGI_REOPEN_ATTEMPTS` 次并干净失败，非可重试错误首轮即停止。
#[cfg(windows)]
#[test]
fn resolve_reopened_dxgi_binding_with_retry_recovers_then_bounds_mismatches() {
    use nndesk_media::capture::win_dxgi::{
        MAX_DXGI_REOPEN_ATTEMPTS, resolve_reopened_dxgi_binding_with_retry,
        validate_reopened_dxgi_output_desc,
    };

    // 1. 第 1 次重开为 C（可重试），第 2 次重开为 A -> 收敛成功
    let mut recovered_attempts = 0usize;
    let recovered = resolve_reopened_dxgi_binding_with_retry(MAX_DXGI_REOPEN_ATTEMPTS, |idx| {
        recovered_attempts += 1;
        let opened = if idx == 0 {
            r"\\.\DISPLAY3"
        } else {
            r"\\.\DISPLAY1"
        };
        validate_reopened_dxgi_output_desc(r"\\.\DISPLAY1", opened, true)
            .map(|()| opened)
            .map_err(|err| (err, true))
    })
    .expect("transient mismatch should recover on retry");
    assert_eq!(recovered, r"\\.\DISPLAY1");
    assert_eq!(recovered_attempts, 2);

    // 2. 持续重开为 C -> 严格耗尽 MAX_DXGI_REOPEN_ATTEMPTS 后失败
    let mut exhausted_attempts = 0usize;
    let exhausted = resolve_reopened_dxgi_binding_with_retry(MAX_DXGI_REOPEN_ATTEMPTS, |_| {
        exhausted_attempts += 1;
        validate_reopened_dxgi_output_desc(r"\\.\DISPLAY1", r"\\.\DISPLAY3", true)
            .map_err(|err| (err, true))
    });
    assert!(matches!(exhausted, Err(AppError::InvalidState(_))));
    assert_eq!(exhausted_attempts, MAX_DXGI_REOPEN_ATTEMPTS);

    // 3. 非可重试错误 -> 第 1 次尝试即返回，绝不多余重试
    let mut non_retryable_attempts = 0usize;
    let non_retryable = resolve_reopened_dxgi_binding_with_retry(MAX_DXGI_REOPEN_ATTEMPTS, |_| {
        non_retryable_attempts += 1;
        Err::<(), (AppError, bool)>((AppError::NotFound("binding missing".to_owned()), false))
    });
    assert!(matches!(non_retryable, Err(AppError::NotFound(_))));
    assert_eq!(non_retryable_attempts, 1);
}

/// B8 回归：VRAM 普通运行期故障（`pending_target = None`）在 A(`\\.\DISPLAY1`, 0) 重编号为
/// GdiOnly ID 1 且 C(`\\.\DISPLAY3`) 继承 ID 0 时，必须保留 `\\.\DISPLAY1` 而不调用
/// `fallback_canonical_name(0)`，并通过 `build_vram_exact_gdi_with` + `select_gdi_display_for_device`
/// 精确绑定 A(ID 1) 而绝不误绑 C(ID 0)。
#[cfg(windows)]
#[test]
fn vram_runtime_gdi_recovery_preserves_device_identity_on_renumber() {
    use nndesk_media::{
        capture::win_gdi::select_gdi_display_for_device,
        pipeline::win_vram_host::{build_vram_exact_gdi_with, resolve_vram_runtime_gdi_target},
    };

    let monitor_c_at_zero = DisplayInfo {
        id: 0,
        name: r"\\.\DISPLAY3".to_owned(),
        is_primary: true,
        ..DisplayInfo::default()
    };
    let monitor_a_at_one = DisplayInfo {
        id: 1,
        name: r"\\.\DISPLAY1".to_owned(),
        is_primary: false,
        ..DisplayInfo::default()
    };
    let displays = vec![monitor_c_at_zero, monitor_a_at_one];

    // 1. 普通运行期恢复携带 A 的 active_display_device_name -> 绝不调用 canonical fallback
    let mut canonical_called = false;
    let (target_id, target_name) =
        resolve_vram_runtime_gdi_target(None, 0, Some(r"  \\.\DISPLAY1  "), |_| {
            canonical_called = true;
            Some(r"\\.\DISPLAY3".to_owned())
        });
    assert!(
        !canonical_called,
        "已有当前设备名时不得回落按旧 ID 查规范拓扑"
    );
    assert_eq!(target_id, 0);
    assert_eq!(target_name.as_deref(), Some(r"\\.\DISPLAY1"));

    let mut by_id_called = false;
    let matched = build_vram_exact_gdi_with(
        target_id,
        target_name.as_deref(),
        false,
        false,
        |id, name| select_gdi_display_for_device(displays.clone(), id, name),
        |_| {
            by_id_called = true;
            panic!("有设备名时严禁退化为 build_by_id");
        },
    )
    .expect("renumbered A must be recovered by DeviceName");
    assert!(!by_id_called);
    assert_eq!(matched.id, 1);
    assert_eq!(matched.name, r"\\.\DISPLAY1");

    // 2. 当前设备名缺失或空白时才允许回退 canonical fallback
    let mut canonical_called = false;
    let (fallback_id, fallback_name) =
        resolve_vram_runtime_gdi_target(None, 0, Some("   "), |id| {
            canonical_called = true;
            assert_eq!(id, 0);
            Some(r"\\.\DISPLAY3".to_owned())
        });
    assert!(canonical_called);
    assert_eq!(fallback_id, 0);
    assert_eq!(fallback_name.as_deref(), Some(r"\\.\DISPLAY3"));

    // 3. A 彻底消失时 build_vram_exact_gdi_with 返回 Err 且绝不调用 build_by_id 误绑 C
    let mut by_id_called = false;
    let missing = build_vram_exact_gdi_with(
        0,
        Some(r"\\.\DISPLAY1"),
        false,
        false,
        |id, name| select_gdi_display_for_device(displays[..1].to_vec(), id, name),
        |_| {
            by_id_called = true;
            Ok(displays[0].clone())
        },
    );
    assert!(matches!(missing, Err(AppError::NotFound(_))));
    assert!(!by_id_called);

    // 4. 显式切屏/GdiOnly 目标缺少有效设备名 -> 严禁调用 build_by_id
    let mut by_id_called = false;
    let missing_name = build_vram_exact_gdi_with(
        1,
        Some("   "),
        true,
        false,
        |_, _| Ok(displays[1].clone()),
        |_| {
            by_id_called = true;
            Ok(displays[0].clone())
        },
    );
    assert!(matches!(missing_name, Err(AppError::NotFound(_))));
    assert!(!by_id_called);

    // 5. 无设备名的普通运行期恢复 -> 允许走 build_by_id
    let mut by_id_called = false;
    let unnamed = build_vram_exact_gdi_with(
        0,
        None,
        false,
        false,
        |_, _| panic!("无设备名不应调用 build_for_device"),
        |id| {
            by_id_called = true;
            assert_eq!(id, 0);
            Ok(displays[0].clone())
        },
    )
    .expect("unnamed runtime recovery may fall back to build_by_id");
    assert!(by_id_called);
    assert_eq!(unnamed.id, 0);
}
