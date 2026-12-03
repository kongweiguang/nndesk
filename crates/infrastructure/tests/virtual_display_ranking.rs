//! 虚拟显示器驱动优先级排序、空壳无模式适配器跳过、Win32 `DISP_CHANGE_*` 中文诊断与设备名令牌解析测试。
//!
//! @author kongweiguang

use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayTopologyEntry, DisplayTopologySnapshot, VirtualDisplayDriverKind,
    device_name_from_token, format_disp_change_error, is_device_currently_attached,
    plan_primary_detach_promotion, rank_usable_virtual_adapters,
};

/// 构造测试用虚拟或物理显示适配器元数据。
fn make_adapter(
    device_name: &str,
    device_string: &str,
    device_id: &str,
    active: bool,
    mirroring_driver: bool,
    detected: Option<VirtualDisplayDriverKind>,
) -> DisplayAdapterInfo {
    DisplayAdapterInfo {
        device_name: device_name.to_owned(),
        device_string: device_string.to_owned(),
        device_id: device_id.to_owned(),
        active,
        primary: false,
        mirroring_driver,
        detected_virtual_driver: detected,
    }
}

/// 验证虚拟显示器驱动按 `NndeskIdd > IddSampleOrMttVdd > ParsecVdd > GameViewerVdd > OrayVdd > ThirdPartyVirtualDisplay`
/// 严格排序，并自动跳过零可用模式的未插屏空壳适配器（如 `USB Mobile Monitor Virtual Display`）。
#[test]
fn virtual_display_ranking_prioritizes_drivers_and_skips_modeless_usb_dummy() {
    let adapters = vec![
        make_adapter(
            "\\\\.\\DISPLAY1",
            "NVIDIA GeForce RTX 5080",
            "PCI\\VEN_10DE",
            true,
            false,
            None,
        ),
        // 典型未插屏空壳虚拟适配器：即使排在前面，只要零模式且未挂载桌面就必须跳过！
        make_adapter(
            "\\\\.\\DISPLAY15",
            "USB Mobile Monitor Virtual Display",
            "USB\\VID_1234",
            false,
            false,
            Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay),
        ),
        make_adapter(
            "\\\\.\\DISPLAY6",
            "GameViewer Virtual Display Adapter",
            "ROOT\\GAMEVIEWER",
            false,
            false,
            Some(VirtualDisplayDriverKind::GameViewerVdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY5",
            "Parsec Virtual Display Adapter",
            "ROOT\\PARSEC",
            false,
            false,
            Some(VirtualDisplayDriverKind::ParsecVdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY4",
            "SudoMaker Virtual Display Driver",
            "ROOT\\MTTVDD",
            false,
            false,
            Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY3",
            "NNDesk Virtual Display",
            "ROOT\\NNDESK_IDD",
            false,
            false,
            Some(VirtualDisplayDriverKind::NndeskIdd),
        ),
        make_adapter(
            "\\\\.\\DISPLAY7",
            "Mirrored Virtual Display",
            "ROOT\\MIRROR",
            true,
            true,
            Some(VirtualDisplayDriverKind::ThirdPartyVirtualDisplay),
        ),
    ];

    // 模拟 DISPLAY15 上报 0 模式且未挂载，其余真实虚拟驱动均有可用模式。
    let ranked = rank_usable_virtual_adapters(&adapters, |adapter| {
        adapter.device_name != "\\\\.\\DISPLAY15"
    });
    let ordered_names: Vec<&str> = ranked
        .iter()
        .map(|(_, adapter)| adapter.device_name.as_str())
        .collect();
    assert_eq!(
        ordered_names,
        vec![
            "\\\\.\\DISPLAY3", // NndeskIdd
            "\\\\.\\DISPLAY4", // IddSampleOrMttVdd
            "\\\\.\\DISPLAY5", // ParsecVdd
            "\\\\.\\DISPLAY6", // GameViewerVdd
        ]
    );

    // 若系统中仅有未插屏、零模式的 `USB Mobile Monitor Virtual Display`，结果必须为空，绝不误选。
    let only_dummy = vec![adapters[0].clone(), adapters[1].clone()];
    let usable_dummy = rank_usable_virtual_adapters(&only_dummy, |adapter| adapter.active);
    assert!(usable_dummy.is_empty());
}

/// 验证 `DISP_CHANGE_*` Win32 错误码全部翻译为可读中文诊断文案（不再出现裸 `Win32 错误码 1`）。
#[test]
fn disp_change_error_codes_translate_to_clear_chinese_diagnostics() {
    assert!(format_disp_change_error(0).contains("DISP_CHANGE_SUCCESSFUL"));
    let restart_msg = format_disp_change_error(1);
    assert!(restart_msg.contains("重启") || restart_msg.contains("虚拟监视器"));
    assert!(restart_msg.contains("DISP_CHANGE_RESTART"));

    let bad_mode = format_disp_change_error(-2);
    assert!(bad_mode.contains("不支持该分辨率或刷新率"));
    assert!(bad_mode.contains("DISP_CHANGE_BADMODE"));

    assert!(format_disp_change_error(-1).contains("DISP_CHANGE_FAILED"));
    assert!(format_disp_change_error(-3).contains("DISP_CHANGE_NOTUPDATED"));
    assert!(format_disp_change_error(-4).contains("DISP_CHANGE_BADFLAGS"));
    assert!(format_disp_change_error(-5).contains("DISP_CHANGE_BADPARAM"));
    assert!(format_disp_change_error(-6).contains("DISP_CHANGE_BADDUALVIEW"));
    assert!(format_disp_change_error(-99).contains("-99"));
}

/// 验证 `device_name_from_token` 准确提取 Win32 设备名并拒绝空令牌。
#[test]
fn device_name_from_token_extracts_exact_win32_device_name() {
    assert_eq!(
        device_name_from_token("\\\\.\\DISPLAY2"),
        Some("\\\\.\\DISPLAY2")
    );
    assert_eq!(
        device_name_from_token("  device=\\\\.\\DISPLAY4  "),
        Some("\\\\.\\DISPLAY4")
    );
    assert_eq!(device_name_from_token("   "), None);
    assert_eq!(device_name_from_token("device=   "), None);
}

/// 验证 `right_most_active_edge_excluding` 在非主屏扩展切换分辨率时排除自身（避免断层空隙）、
/// 保留最右侧其他活跃屏的 `top_y`，并在无其他活跃屏时回退 `(0, 0)`。
#[test]
fn right_most_active_edge_excluding_skips_self_preserves_top_y_and_defaults_to_origin() {
    let snapshot = DisplayTopologySnapshot {
        entries: vec![
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "Primary Physical".to_owned(),
                device_id: "PCI\\1".to_owned(),
                active: true,
                primary: true,
                position_x: 0,
                position_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                device_string: "Secondary Physical".to_owned(),
                device_id: "PCI\\2".to_owned(),
                active: true,
                primary: false,
                position_x: 1920,
                position_y: 180,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY3".to_owned(),
                device_string: "SudoMaker Virtual Display".to_owned(),
                device_id: "ROOT\\VDD".to_owned(),
                active: true,
                primary: false,
                position_x: 4480,
                position_y: 180,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
        ],
    };

    // 重激活已挂载的 DISPLAY3 时必须排除自身（区分大小写不敏感），紧贴 DISPLAY2 右边缘且保持 top_y=180。
    assert_eq!(
        snapshot.right_most_active_edge_excluding("\\\\.\\display3"),
        (4480, 180)
    );

    // 排除仅有的活跃屏或空快照时默认回退 (0, 0)。
    let only_self = DisplayTopologySnapshot {
        entries: vec![snapshot.entries[2].clone()],
    };
    assert_eq!(
        only_self.right_most_active_edge_excluding("\\\\.\\DISPLAY3"),
        (0, 0)
    );
    assert_eq!(
        DisplayTopologySnapshot::default().right_most_active_edge_excluding("\\\\.\\DISPLAY1"),
        (0, 0)
    );
}

/// 验证实时附着检测跳过未插线物理 GPU 空端口，且分离主虚拟屏时自动规划晋升物理主屏并平移其余活跃屏。
#[test]
fn detach_filter_skips_unplugged_ports_and_primary_detach_promotes_physical() {
    let live_adapters = vec![
        make_adapter("\\\\.\\DISPLAY1", "RTX 5080", "PCI\\1", true, false, None),
        make_adapter(
            "\\\\.\\DISPLAY2",
            "RTX 5080 HDMI",
            "PCI\\1",
            false,
            false,
            None,
        ),
        make_adapter(
            "\\\\.\\DISPLAY5",
            "SudoMaker Virtual Display",
            "ROOT\\VDD",
            true,
            false,
            Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
        ),
    ];
    assert!(is_device_currently_attached(
        "\\\\.\\display5",
        &live_adapters
    ));
    assert!(!is_device_currently_attached(
        "\\\\.\\DISPLAY2",
        &live_adapters
    ));
    assert!(!is_device_currently_attached("", &live_adapters));

    let virtual_primary_snapshot = DisplayTopologySnapshot {
        entries: vec![
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY5".to_owned(),
                device_string: "SudoMaker Virtual Display".to_owned(),
                device_id: "ROOT\\VDD".to_owned(),
                active: true,
                primary: true,
                position_x: 0,
                position_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: Some(VirtualDisplayDriverKind::IddSampleOrMttVdd),
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY1".to_owned(),
                device_string: "RTX 5080".to_owned(),
                device_id: "PCI\\1".to_owned(),
                active: true,
                primary: false,
                position_x: 1920,
                position_y: 120,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
            DisplayTopologyEntry {
                device_name: "\\\\.\\DISPLAY2".to_owned(),
                device_string: "RTX 5080 Side".to_owned(),
                device_id: "PCI\\2".to_owned(),
                active: true,
                primary: false,
                position_x: 4480,
                position_y: 120,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                bits_per_pel: 32,
                detected_virtual_driver: None,
            },
        ],
    };

    // 分离非主屏不需要晋升其他主屏。
    assert_eq!(
        plan_primary_detach_promotion(&virtual_primary_snapshot, "\\\\.\\DISPLAY2"),
        None
    );

    // 分离当前主虚拟屏 DISPLAY5：晋升物理屏 DISPLAY1 到 (0, 0)，并将 DISPLAY2 刚性平移到 (2560, 0)。
    let plan = plan_primary_detach_promotion(&virtual_primary_snapshot, "\\\\.\\display5");
    assert_eq!(
        plan,
        Some((
            "\\\\.\\DISPLAY1".to_owned(),
            vec![("\\\\.\\DISPLAY2".to_owned(), 2560, 0)],
        ))
    );
}
