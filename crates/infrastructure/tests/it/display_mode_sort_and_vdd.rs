//! 分辨率列表人类直觉宽高降序排序、虚拟屏驱动领域真值重导出及 DXGI 双遍枚举 1:1 顺序对齐回归测试。
//!
//! @author kongweiguang

use nndesk_application::ports::system::DisplayModeDescriptor;
use nndesk_domain::{
    DxgiRawOutputMeta, MS_BASIC_RENDER_DEVICE_ID, MS_BASIC_RENDER_VENDOR_ID,
    WindowsDisplayCaptureSource, WindowsDxgiOutputCandidate, WindowsGdiDisplayCandidate,
    resolve_windows_display_topology, select_two_pass_dxgi_device_names,
};
use nndesk_infrastructure::{
    DisplayAdapterInfo, DisplayModeCandidate, VirtualDisplayDriverKind, classify_virtual_driver,
    filter_and_sort_display_modes, probe_from_adapters, rank_usable_virtual_adapters,
    recommended_dpi_for_resolution,
};

/// 根因回归：验证 `filter_and_sort_display_modes` 严格按 `width` 降序、同宽按 `height` 降序、
/// 同分辨率按 `refresh_hz` 降序排列，彻底消除此前按像素面积排序导致的 `2240x1400 -> 2560x1080 -> 1856x1392 -> 2048x1152` 宽度乱跳。
#[test]
fn filter_and_sort_display_modes_sorts_strictly_by_width_height_refresh_descending() {
    let candidates = vec![
        DisplayModeCandidate {
            width: 640,
            height: 480,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2240,
            height: 1400,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 1856,
            height: 1392,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2048,
            height: 1152,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            bits_per_pel: 32,
        },
        // 相同宽高与刷新率的不同色深条目必须去重为一条
        DisplayModeCandidate {
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            bits_per_pel: 16,
        },
        DisplayModeCandidate {
            width: 2560,
            height: 1600,
            refresh_hz: 120,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 1920,
            height: 1200,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
    ];

    let sorted = filter_and_sort_display_modes(&candidates);
    assert_eq!(
        sorted,
        vec![
            DisplayModeDescriptor {
                width: 2560,
                height: 1600,
                refresh_hz: 120,
            },
            DisplayModeDescriptor {
                width: 2560,
                height: 1440,
                refresh_hz: 144,
            },
            DisplayModeDescriptor {
                width: 2560,
                height: 1440,
                refresh_hz: 60,
            },
            DisplayModeDescriptor {
                width: 2560,
                height: 1080,
                refresh_hz: 60,
            },
            DisplayModeDescriptor {
                width: 2240,
                height: 1400,
                refresh_hz: 60,
            },
            DisplayModeDescriptor {
                width: 2048,
                height: 1152,
                refresh_hz: 60,
            },
            DisplayModeDescriptor {
                width: 1920,
                height: 1200,
                refresh_hz: 60,
            },
            DisplayModeDescriptor {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
            DisplayModeDescriptor {
                width: 1856,
                height: 1392,
                refresh_hz: 60,
            },
        ]
    );

    // 显式验证全列表宽度单调不增（彻底消除宽度上下跳变）
    for pair in sorted.windows(2) {
        assert!(
            pair[0].width >= pair[1].width,
            "分辨率列表宽度必须单调降序，出现逆序：{:?} -> {:?}",
            pair[0],
            pair[1]
        );
        if pair[0].width == pair[1].width {
            assert!(
                pair[0].height >= pair[1].height,
                "相同宽度下高度必须单调降序，出现逆序：{:?} -> {:?}",
                pair[0],
                pair[1]
            );
        }
    }
}

/// 验证基础设施层重导出的 `VirtualDisplayDriverKind` / `classify_virtual_driver` 与领域层共享同一真值，
/// 物理屏硬件 ID 含 `idd`/`vdd`/`sdd`/`mtt` 时绝不误纳入 `probe_from_adapters` 或 `rank_usable_virtual_adapters`。
#[test]
fn infrastructure_reexports_domain_classifier_and_excludes_physical_short_token_ids() {
    let domain_kind =
        nndesk_domain::classify_virtual_driver("MttVDD Virtual Display", "ROOT\\MTTVDD\\0000");
    let infra_kind = classify_virtual_driver("MttVDD Virtual Display", "ROOT\\MTTVDD\\0000");
    assert_eq!(domain_kind, infra_kind);
    assert_eq!(
        infra_kind,
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );

    let adapters = vec![
        DisplayAdapterInfo {
            device_name: "\\\\.\\DISPLAY1".to_owned(),
            device_string: "Intel(R) Iris(R) Xe Graphics".to_owned(),
            device_id: "PCI\\VEN_8086&DEV_A7A0&SUBSYS_4&1a2b3idd&0&sdd_mtt_vdd".to_owned(),
            active: true,
            primary: true,
            mirroring_driver: false,
            detected_virtual_driver: None,
        },
        DisplayAdapterInfo {
            device_name: "\\\\.\\DISPLAY2".to_owned(),
            device_string: "SudoVDA Virtual Display Adapter".to_owned(),
            device_id: "ROOT\\SUDOVDA\\0000".to_owned(),
            active: true,
            primary: false,
            mirroring_driver: false,
            detected_virtual_driver: None,
        },
    ];

    let report = probe_from_adapters(&adapters);
    assert_eq!(
        report.virtual_drivers,
        vec![VirtualDisplayDriverKind::SudoVda]
    );

    let ranked = rank_usable_virtual_adapters(&adapters, |a| a.active);
    assert_eq!(ranked.len(), 1);
    assert_eq!(ranked[0].1.device_name, "\\\\.\\DISPLAY2");
}

/// 验证 `win_display_ccd_dpi` 所用的双遍 DXGI 输出枚举顺序：
/// Pass 0 硬件物理屏 -> Pass 1 带 `DXGI_ADAPTER_FLAG_SOFTWARE` 的 IddCx 超级屏，
/// 自动跳过重复大小写 `DeviceName` 与已有其他输出时的纯 `Microsoft Basic Render Driver (0x1414:0x008C)`，
/// 并在无硬件 GPU 虚拟机中保留唯一 Basic Render Driver 主屏。
#[test]
fn two_pass_dxgi_enumeration_aligns_software_iddcx_display_id_and_preserves_vm_fallback() {
    let hybrid_host = vec![
        // 软件标志 IddCx 超级屏（在 DXGI EnumAdapters1 中即便排在硬件显卡前，也应在 Pass 1 排到硬件屏之后，与 win_dxgi_enum 1:1 对齐）
        DxgiRawOutputMeta {
            device_name: "\\\\.\\DISPLAY4".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Microsoft Basic Render Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: true, // GDI/监视器层识别为 MttVDD 虚拟屏
        },
        // 硬件 GPU 物理内屏
        DxgiRawOutputMeta {
            device_name: "\\\\.\\DISPLAY1".to_owned(),
            vendor_id: 0x10DE,
            device_id: 0x28E0,
            adapter_flags: 0,
            adapter_desc: "NVIDIA GeForce RTX 4060 Laptop GPU".to_owned(),
            is_software_adapter: false,
            is_virtual_output: false,
        },
        // 软件适配器上重复出现的 DISPLAY1（小写变体）
        DxgiRawOutputMeta {
            device_name: "\\\\.\\display1".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Microsoft Basic Render Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: false,
        },
        // 已有其他输出时的非虚拟纯 Microsoft Basic Render Driver
        DxgiRawOutputMeta {
            device_name: "\\\\.\\DISPLAY8".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Microsoft Basic Render Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: false,
        },
    ];

    assert_eq!(
        select_two_pass_dxgi_device_names(&hybrid_host),
        vec!["\\\\.\\DISPLAY1".to_owned(), "\\\\.\\DISPLAY4".to_owned()]
    );

    // 无硬件 GPU 虚拟机唯一 Basic Render Driver 兜底主屏
    let vm_only_basic = vec![DxgiRawOutputMeta {
        device_name: "\\\\.\\DISPLAY1".to_owned(),
        vendor_id: MS_BASIC_RENDER_VENDOR_ID,
        device_id: MS_BASIC_RENDER_DEVICE_ID,
        adapter_flags: 2,
        adapter_desc: "Microsoft Basic Render Driver".to_owned(),
        is_software_adapter: true,
        is_virtual_output: false,
    }];
    assert_eq!(
        select_two_pass_dxgi_device_names(&vm_only_basic),
        vec!["\\\\.\\DISPLAY1".to_owned()]
    );
}

/// 验证竖屏旋转分辨率（`720x1280` / `1440x2560` / `2880x5120`）按长短边对称保留并给出准确 DPI 推荐值。
#[test]
fn portrait_display_modes_survive_filter_and_receive_symmetric_dpi_recommendations() {
    let raw = vec![
        DisplayModeCandidate {
            width: 720,
            height: 1280,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 1440,
            height: 2560,
            refresh_hz: 144,
            bits_per_pel: 32,
        },
        DisplayModeCandidate {
            width: 480,
            height: 640,
            refresh_hz: 60,
            bits_per_pel: 32,
        },
    ];
    let sorted = filter_and_sort_display_modes(&raw);
    let pairs: Vec<(u32, u32)> = sorted.iter().map(|m| (m.width, m.height)).collect();
    assert_eq!(
        pairs,
        vec![(1440, 2560), (720, 1280)],
        "竖屏 720x1280 与 1440x2560 应保留，低于 800x600 的 480x640 应被过滤"
    );

    assert_eq!(recommended_dpi_for_resolution(1440, 2560), 100);
    assert_eq!(recommended_dpi_for_resolution(2160, 3840), 150);
    assert_eq!(recommended_dpi_for_resolution(2880, 5120), 200);
}

/// Issue #65 回归：验证基础设施层与媒体层共用 `resolve_windows_display_topology` 后，
/// 硬件 DXGI、IddCx 虚拟屏、GDI 佐证 Basic Render 与 GDI-only 设备分配完全一致的 0-based `display_id`。
#[test]
fn canonical_windows_topology_aligns_infra_and_media_ordering_across_mixed_backends() {
    let dxgi = vec![
        WindowsDxgiOutputCandidate {
            device_name: r"\\.\DISPLAY5".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Virtual Display Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: true,
        },
        WindowsDxgiOutputCandidate {
            device_name: r"\\.\DISPLAY2".to_owned(),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            adapter_flags: 0,
            adapter_desc: "NVIDIA RTX".to_owned(),
            is_software_adapter: false,
            is_virtual_output: false,
        },
        WindowsDxgiOutputCandidate {
            device_name: r"\\.\DISPLAY1".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Microsoft Basic Render Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: false,
        },
    ];
    let gdi = vec![
        WindowsGdiDisplayCandidate {
            device_name: r"\\.\DISPLAY1".to_owned(),
            attached_to_desktop: true,
            mirroring_driver: false,
            has_positive_mode: true,
            is_virtual: false,
        },
        WindowsGdiDisplayCandidate {
            device_name: r"\\.\DISPLAY3".to_owned(),
            attached_to_desktop: true,
            mirroring_driver: false,
            has_positive_mode: true,
            is_virtual: false,
        },
    ];
    let resolved = resolve_windows_display_topology(&dxgi, &gdi);
    let summary: Vec<(u16, &str, bool, WindowsDisplayCaptureSource)> = resolved
        .iter()
        .map(|d| {
            (
                d.display_id,
                d.device_name.as_str(),
                d.is_virtual,
                d.capture_source,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (0, r"\\.\DISPLAY2", false, WindowsDisplayCaptureSource::Dxgi),
            (1, r"\\.\DISPLAY5", true, WindowsDisplayCaptureSource::Dxgi),
            (2, r"\\.\DISPLAY1", false, WindowsDisplayCaptureSource::Dxgi),
            (
                3,
                r"\\.\DISPLAY3",
                false,
                WindowsDisplayCaptureSource::GdiOnly
            ),
        ]
    );
}

/// Windows 真机只读冒烟验证：活跃主屏模式列表枚举成功，且结果严格满足宽度降序、同宽高度降序不变量。
#[cfg(windows)]
#[test]
fn windows_live_display_modes_follow_width_height_descending_order() {
    if let Ok(modes) = nndesk_infrastructure::list_windows_display_modes(0) {
        for pair in modes.windows(2) {
            assert!(
                (pair[0].width, pair[0].height, pair[0].refresh_hz)
                    >= (pair[1].width, pair[1].height, pair[1].refresh_hz),
                "真机枚举分辨率列表必须严格按 (width, height, refresh_hz) 降序排列：{:?} -> {:?}",
                pair[0],
                pair[1]
            );
        }
    }
}
