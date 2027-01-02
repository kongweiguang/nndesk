//! Wave 3 主控制台只读「更多」设备分组与只读详情页、异步服务端优先重命名/删除/重新绑定桥接契约回归测试。
//!
//! 覆盖：侧栏主导航标签、全部 `DeviceInfoKind` / 平台 / 在线状态文案、只读导航目标与
//! `ConsoleNav::DeviceInfo` 条目失效后的安全回退、只读视图零操作按钮源码契约，
//! 以及 `InMemoryUiBridge` 的「更多」列表、重新绑定与错误注入原子性。
//!
//! @author kongweiguang

use crate::support::InMemoryUiBridge;
use std::sync::Arc;

use chrono::Utc;
use gpui_kit::{AppContext as _, MouseButton, point, px};
use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::{Device, DeviceInfoItem, DeviceInfoKind, DeviceOs, EndpointIdentity};
use nndesk_ui::{
    ConsoleNav, MainConsoleView, UiAppBridge,
    console::{
        actions::{console_nav_target_exists, resolve_console_fallback_nav},
        device_info_view::{
            DEVICE_INFO_EMPTY_TITLE, DEVICE_INFO_READ_ONLY_NOTICE, DIRECT_ADDRS_COLLAPSED_LIMIT,
            DeviceInfoUiState, DirectAddrFamily, classify_direct_addr_family, display_device_name,
            format_device_info_summary, format_last_seen, kind_label, normalize_platform,
            normalized_direct_addrs, platform_label, role_label, status_label,
        },
        sidebar::{SIDEBAR_PRIMARY_NAV_LABELS, more_device_nav_target},
    },
};

/// 构造指定标识、类别与平台的只读设备信息条目测试夹具。
fn sample_info_item(
    endpoint: &str,
    kind: DeviceInfoKind,
    platform: &str,
    is_local: bool,
) -> DeviceInfoItem {
    DeviceInfoItem {
        endpoint_id: EndpointIdentity::parse(endpoint).expect("valid endpoint identity"),
        name: "测试设备".to_string(),
        kind,
        platform: platform.to_string(),
        online: Some(true),
        last_seen_at: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        is_local,
        service_mode_summary: None,
    }
}

/// 构造包含单台可操作远端设备的桥接夹具。
fn make_bridge_with_device() -> (InMemoryUiBridge, Device) {
    let local = EndpointIdentity::parse("nnd1localwave03").expect("valid local endpoint");
    let peer = EndpointIdentity::parse("nnd1remote003").expect("valid remote endpoint");
    let device =
        Device::new("办公主机", peer, DeviceOs::Windows, Utc::now()).expect("valid device");
    let bridge = InMemoryUiBridge::new(
        local,
        vec![device.clone()],
        Vec::new(),
        AppSettings::default(),
    );
    (bridge, device)
}

#[test]
fn sidebar_primary_nav_unchanged_and_more_items_only_navigate_to_readonly_info() {
    assert_eq!(SIDEBAR_PRIMARY_NAV_LABELS, ["快速连接"]);

    let item = sample_info_item(
        "nnd1localwave03",
        DeviceInfoKind::LocalHost,
        "windows",
        true,
    );
    let nav = more_device_nav_target(&item);
    assert_eq!(nav, ConsoleNav::DeviceInfo(item.endpoint_id.clone()));
    assert!(
        !matches!(nav, ConsoleNav::Device(_)),
        "只读设备条目绝不能映射为可操作远端设备页"
    );
}

#[test]
fn device_info_labels_cover_all_kinds_platforms_and_statuses() {
    let expected_kinds = [
        (DeviceInfoKind::LocalHost, "本机主机"),
        (DeviceInfoKind::LocalController, "本机主控端"),
        (DeviceInfoKind::MobileController, "手机主控端"),
        (DeviceInfoKind::BrowserController, "浏览器主控端"),
        (DeviceInfoKind::DesktopController, "桌面主控端"),
        (DeviceInfoKind::UnknownController, "主控端"),
    ];
    for (kind, label) in expected_kinds {
        assert_eq!(kind_label(kind), label);
    }

    let expected_roles = [
        (DeviceInfoKind::LocalHost, true, "本机"),
        (DeviceInfoKind::LocalController, true, "本机"),
        (DeviceInfoKind::MobileController, false, "手机主控端"),
        (DeviceInfoKind::BrowserController, false, "浏览器主控端"),
        (DeviceInfoKind::DesktopController, false, "桌面主控端"),
        (DeviceInfoKind::UnknownController, false, "主控端"),
    ];
    for (kind, is_local, label) in expected_roles {
        let item = sample_info_item("nnd1role000001", kind, "windows", is_local);
        assert_eq!(role_label(&item), label);
    }
    // 本机归属优先于客户端形态，避免本机移动端被误展示成普通控制端。
    let local_mobile = sample_info_item(
        "nnd1role000002",
        DeviceInfoKind::MobileController,
        "ios",
        true,
    );
    assert_eq!(role_label(&local_mobile), "本机");

    let expected_platforms = [
        ("windows", "windows", "Windows"),
        ("macos", "macos", "macOS"),
        ("linux", "linux", "Linux"),
        ("android", "android", "Android"),
        ("ios", "ios", "iOS"),
        ("unknown", "unknown", "未知"),
        ("plan9", "unknown", "未知"),
        ("  Windows  ", "windows", "Windows"),
    ];
    for (raw, canonical, label) in expected_platforms {
        assert_eq!(normalize_platform(raw), canonical);
        assert_eq!(platform_label(raw), label);
    }

    assert_eq!(status_label(Some(true)), "在线");
    assert_eq!(status_label(Some(false)), "离线");
    assert_eq!(status_label(None), "状态未知");
    assert_eq!(
        DEVICE_INFO_READ_ONLY_NOTICE,
        "此设备仅展示状态信息，不支持远程控制或设备操作"
    );
    assert_eq!(DEVICE_INFO_EMPTY_TITLE, "未找到该设备信息");
}

#[test]
fn device_info_nav_falls_back_when_item_disappears_after_account_logout() {
    let (bridge, device) = make_bridge_with_device();
    let info_item = sample_info_item(
        "nnd1localwave03",
        DeviceInfoKind::LocalHost,
        "windows",
        true,
    );
    let info_nav = ConsoleNav::DeviceInfo(info_item.endpoint_id.clone());
    let more = vec![info_item];
    let devices = bridge.devices();

    assert!(console_nav_target_exists(&info_nav, &devices, &more));
    assert_eq!(
        resolve_console_fallback_nav(&info_nav, &devices, &more),
        info_nav
    );

    // 账号退出/切换后「更多」列表被清空：只读页不得滞留，自动回退到仍存在的首台设备。
    assert!(!console_nav_target_exists(&info_nav, &devices, &[]));
    assert_eq!(
        resolve_console_fallback_nav(&info_nav, &devices, &[]),
        ConsoleNav::Device(device.id)
    );

    // 无任何设备时回退「快速连接」。
    assert_eq!(
        resolve_console_fallback_nav(&info_nav, &[], &[]),
        ConsoleNav::QuickAssist
    );
    assert_eq!(
        resolve_console_fallback_nav(&ConsoleNav::Device(device.id), &[], &[]),
        ConsoleNav::QuickAssist
    );
}

/// 解析源码中所有 `Button::new(...)` 调用的参数前缀，支持字面量与 `format!("...")`。
///
/// 通过解析实际参数而非写死按钮数量，既允许合理增加只读复制/展开按钮，
/// 又防止任何非只读动作按钮借道混入视图层。
fn extract_button_new_id_prefixes(source: &str) -> Vec<String> {
    let needle = "Button::new(";
    let mut results = Vec::new();
    let mut rest = source;
    while let Some(pos) = rest.find(needle) {
        let after = rest[pos + needle.len()..].trim_start();
        let literal_rest = if let Some(inner) = after.strip_prefix("format!(") {
            inner.trim_start()
        } else {
            after
        };
        let Some(quoted) = literal_rest.strip_prefix('"') else {
            let preview: String = after.chars().take(48).collect();
            panic!("Button::new( 参数必须是字符串字面量或 format!(\"...\")，实际看到：{preview}");
        };
        let end = quoted
            .find('"')
            .unwrap_or_else(|| panic!("Button::new( 字符串字面量未闭合：{quoted}"));
        results.push(quoted[..end].to_string());
        rest = &quoted[end + 1..];
    }
    results
}

#[test]
fn device_info_view_source_contract_is_strictly_read_only() {
    let view_source = include_str!("../../src/console/device_info_view.rs");
    let addrs_source = include_str!("../../src/console/device_info_addrs.rs");
    let header_source = include_str!("../../src/console/device_info_header.rs");
    let combined = format!("{view_source}\n{addrs_source}\n{header_source}");
    assert!(view_source.contains("DEVICE_INFO_READ_ONLY_NOTICE"));
    assert!(view_source.contains("device-info-copy-endpoint"));
    assert!(view_source.contains("console.device_info.copy"));
    assert_eq!(nndesk_ui::i18n::t("console.device_info.copy"), "复制");

    let button_ids = extract_button_new_id_prefixes(&combined);
    assert!(
        button_ids.len() >= 5,
        "只读设备信息页应至少包含摘要/EndpointId/中继/直连地址复制与展开按钮，实际数量：{}",
        button_ids.len()
    );
    for id in &button_ids {
        assert!(
            id.starts_with("device-info-copy-") || id.starts_with("device-info-toggle-"),
            "只读设备信息页仅允许复制或展开/收起按钮，发现非法按钮 ID：{id}"
        );
    }

    assert!(
        !combined.contains(".truncate("),
        "只读设备信息页禁止使用 .truncate( 截断标识或网络地址"
    );
    assert!(
        !combined.contains(".justify_end("),
        "只读设备信息页禁止使用 .justify_end( 破坏统一左对齐脊线"
    );

    for forbidden in [
        "open_session",
        "rename_device",
        "remove_device",
        "toggle_favorite",
        "wake_device",
        "open_terminal",
        "open_port_forward",
        "start_file_upload",
        "send_power_action",
        "launch_quick_app",
        "ConsoleNav::Device(",
        "Button::new(\"device-connect",
    ] {
        assert!(
            !combined.contains(forbidden),
            "只读设备信息页不得包含可操作/修改路径：{forbidden}"
        );
    }
}

#[test]
fn device_info_model_display_name_and_direct_addr_helpers() {
    let ep = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let mut item = sample_info_item(ep, DeviceInfoKind::LocalHost, "windows", true);
    item.name = "  主力工作站  ".to_string();
    assert_eq!(display_device_name(&item), "主力工作站");

    item.name = "   \t  ".to_string();
    assert_eq!(display_device_name(&item), item.endpoint_id.short_label());

    item.name = String::new();
    assert_eq!(display_device_name(&item), item.endpoint_id.short_label());

    let raw_addrs = vec![
        "  [2001:db8::1]:51820  ".to_string(),
        String::new(),
        "   ".to_string(),
        " 192.168.1.10:51820 ".to_string(),
        "[2001:db8::1]:51820".to_string(),
        "10.0.0.5:41641".to_string(),
        "  192.168.1.10:51820".to_string(),
    ];
    assert_eq!(
        normalized_direct_addrs(&raw_addrs),
        vec![
            "[2001:db8::1]:51820",
            "192.168.1.10:51820",
            "10.0.0.5:41641",
        ]
    );

    assert_eq!(
        classify_direct_addr_family("192.168.1.10:51820"),
        DirectAddrFamily::Ipv4
    );
    assert_eq!(
        classify_direct_addr_family("[2001:db8::1]:51820"),
        DirectAddrFamily::Ipv6
    );
    assert_eq!(
        classify_direct_addr_family("2001:db8::1"),
        DirectAddrFamily::Ipv6
    );
    assert_eq!(
        classify_direct_addr_family("10.0.0.1"),
        DirectAddrFamily::Ipv4
    );
    assert_eq!(
        classify_direct_addr_family("192.168.1.1:notaport"),
        DirectAddrFamily::Ipv4
    );
    assert_eq!(
        classify_direct_addr_family("not-an-addr"),
        DirectAddrFamily::Other
    );
    assert_eq!(classify_direct_addr_family("   "), DirectAddrFamily::Other);
}

#[test]
fn device_info_model_summary_includes_non_empty_and_omits_optional_empty_fields() {
    let ep = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let ts = Utc::now();
    let full_item = DeviceInfoItem {
        endpoint_id: EndpointIdentity::parse(ep).expect("valid endpoint"),
        name: "  研发笔记本  ".to_string(),
        kind: DeviceInfoKind::LocalHost,
        platform: "macos".to_string(),
        online: Some(true),
        last_seen_at: Some(ts),
        relay_url: Some("  https://relay.example.com  ".to_string()),
        direct_addrs: vec![
            " 192.168.1.10:51820 ".to_string(),
            "".to_string(),
            "[2001:db8::1]:51820".to_string(),
            "192.168.1.10:51820".to_string(),
        ],
        is_local: true,
        service_mode_summary: Some("  独立桌面进程  ".to_string()),
    };

    let summary = format_device_info_summary(&full_item);
    assert!(summary.contains("研发笔记本"));
    assert!(summary.contains("macOS"));
    assert!(summary.contains(kind_label(DeviceInfoKind::LocalHost)));
    assert!(summary.contains(status_label(Some(true))));
    assert!(summary.contains(&format_last_seen(ts)));
    assert!(summary.contains("独立桌面进程"));
    assert!(summary.contains(&format!("EndpointId: {ep}")));
    assert!(summary.contains("https://relay.example.com"));
    assert!(summary.contains("192.168.1.10:51820, [2001:db8::1]:51820"));
    assert_eq!(summary.matches("192.168.1.10:51820").count(), 1);

    let minimal_item = DeviceInfoItem {
        endpoint_id: EndpointIdentity::parse(ep).expect("valid endpoint"),
        name: "  ".to_string(),
        kind: DeviceInfoKind::BrowserController,
        platform: "unknown".to_string(),
        online: None,
        last_seen_at: None,
        relay_url: Some("   ".to_string()),
        direct_addrs: vec!["   ".to_string(), String::new()],
        is_local: false,
        service_mode_summary: Some("".to_string()),
    };
    let min_summary = format_device_info_summary(&minimal_item);
    let t = nndesk_ui::i18n::t;
    assert!(min_summary.contains(&minimal_item.endpoint_id.short_label()));
    assert!(min_summary.contains(&format!("EndpointId: {ep}")));
    assert!(!min_summary.contains(t("console.device_info.field_last_seen")));
    assert!(!min_summary.contains(t("console.device_info.field_mode")));
    assert!(!min_summary.contains(t("console.device_info.field_relay")));
    assert!(!min_summary.contains(t("console.device_info.field_direct_addrs")));
}

#[test]
fn device_info_ui_state_copy_generation_expand_and_reset() {
    let ep_a = EndpointIdentity::parse("nnd1state00001").expect("valid ep_a");
    let ep_b = EndpointIdentity::parse("nnd1state00002").expect("valid ep_b");
    let mut state = DeviceInfoUiState::default();

    let gen1 = state.mark_copied("endpoint");
    assert!(state.is_copied("endpoint"));
    assert!(!state.is_copied("relay"));

    // 较新复制操作推进代次后，旧定时器回调必须返回 false 且不得误清当前反馈态。
    let gen2 = state.mark_copied("relay");
    assert!(gen2 > gen1);
    assert!(!state.is_copied("endpoint"));
    assert!(state.is_copied("relay"));
    assert!(!state.clear_copied_if(gen1));
    assert!(state.is_copied("relay"));

    assert!(state.clear_copied_if(gen2));
    assert!(!state.is_copied("relay"));
    assert!(!state.clear_copied_if(gen2));

    assert!(!state.is_direct_addrs_expanded(&ep_a));
    state.toggle_direct_addrs_expanded(&ep_a);
    assert!(state.is_direct_addrs_expanded(&ep_a));
    assert!(!state.is_direct_addrs_expanded(&ep_b));

    state.toggle_direct_addrs_expanded(&ep_b);
    assert!(!state.is_direct_addrs_expanded(&ep_a));
    assert!(state.is_direct_addrs_expanded(&ep_b));

    state.toggle_direct_addrs_expanded(&ep_b);
    assert!(!state.is_direct_addrs_expanded(&ep_b));

    state.mark_copied("summary");
    state.toggle_direct_addrs_expanded(&ep_a);
    state.reset();
    assert!(!state.is_copied("summary"));
    assert!(!state.is_direct_addrs_expanded(&ep_a));
}

#[test]
fn wave3_modal_and_rebind_ui_sources_use_nonblocking_server_first_paths() {
    let modals = format!(
        "{}\n{}",
        include_str!("../../src/console/modals/mod.rs"),
        include_str!("../../src/console/modals/render.rs")
    );
    assert!(modals.contains("background_executor()"));
    assert!(modals.contains("console.modal.saving"));
    assert!(modals.contains("console.modal.deleting"));
    assert_eq!(nndesk_ui::i18n::t("console.modal.saving"), "保存中…");
    assert_eq!(nndesk_ui::i18n::t("console.modal.deleting"), "删除中…");
    assert!(modals.contains("if self.rename_busy || self.delete_busy"));
    assert!(
        !modals.contains("match self.bridge.rename_device("),
        "重命名不得在 GUI 线程同步等待服务端"
    );
    assert!(
        !modals.contains("match view.bridge.remove_device("),
        "删除不得在 GUI 线程同步等待服务端"
    );

    let account = include_str!("../../src/console/account_view.rs");
    assert!(account.contains("account-rebind-local-host"));
    assert!(account.contains("console.account.rebind_local_host"));
    assert!(account.contains("console.account.rebinding"));
    assert_eq!(
        nndesk_ui::i18n::t("console.account.rebind_local_host"),
        "重新绑定本机"
    );
    assert_eq!(nndesk_ui::i18n::t("console.account.rebinding"), "绑定中…");
    assert!(account.contains("bridge.rebind_local_host()"));

    let recent = include_str!("../../src/console/quick_assist_recent.rs");
    assert!(recent.contains("favorite_pending"));
    assert!(recent.contains("toggle_recent_target_favorite"));
    assert!(recent.contains("background_executor()"));
}

#[test]
fn in_memory_bridge_more_devices_rebind_and_error_injection_contract() {
    let (bridge, device) = make_bridge_with_device();
    assert!(bridge.more_devices().is_empty());

    let local_item = sample_info_item(
        "nnd1localwave03",
        DeviceInfoKind::LocalHost,
        "windows",
        true,
    );
    bridge.set_more_devices(vec![local_item.clone()]);
    assert_eq!(bridge.more_devices(), vec![local_item]);

    // 未登录时明确失败且不伪造成功。
    let err = bridge
        .rebind_local_host()
        .expect_err("must require sign-in");
    assert!(err.contains("登录"));
    assert_eq!(bridge.rebind_local_host_calls(), 1);

    bridge
        .login_account("http://127.0.0.1:8787", "alice", "secret123")
        .expect("login ok");
    bridge.set_account_sync_summary("已同步 1 台设备 · 本机已解绑，请重新绑定");
    assert!(
        bridge
            .account_snapshot()
            .sync_summary
            .contains("本机已解绑")
    );

    // 注入失败：如实返回错误且保留解绑提示。
    bridge.inject_rebind_local_host_error(Some("服务器暂时不可达".to_string()));
    let err = bridge.rebind_local_host().expect_err("injected failure");
    assert_eq!(err, "服务器暂时不可达");
    assert!(
        bridge
            .account_snapshot()
            .sync_summary
            .contains("本机已解绑")
    );

    // 真实成功：清除解绑提示。
    bridge.rebind_local_host().expect("rebind ok");
    assert_eq!(bridge.rebind_local_host_calls(), 3);
    assert!(
        !bridge
            .account_snapshot()
            .sync_summary
            .contains("本机已解绑")
    );
    assert_eq!(bridge.devices().len(), 1);
    assert_eq!(bridge.devices()[0].id, device.id);
}

#[test]
fn in_memory_bridge_rename_and_remove_failures_keep_existing_device_data() {
    let (bridge, device) = make_bridge_with_device();

    bridge.inject_rename_device_error(Some("服务端拒绝重命名".to_string()));
    let err = bridge
        .rename_device(
            device.id,
            "新名称".to_string(),
            bridge.account_snapshot().device_action_context(),
        )
        .expect_err("injected rename failure");
    assert_eq!(err, "服务端拒绝重命名");
    assert_eq!(bridge.devices()[0].name, "办公主机");

    let renamed = bridge
        .rename_device(
            device.id,
            "  新名称  ".to_string(),
            bridge.account_snapshot().device_action_context(),
        )
        .expect("rename ok");
    assert_eq!(renamed.name, "新名称");
    assert_eq!(bridge.devices()[0].name, "新名称");

    bridge.inject_remove_device_error(Some("服务端删除失败".to_string()));
    let err = bridge
        .remove_device(device.id, bridge.account_snapshot().device_action_context())
        .expect_err("injected delete failure");
    assert_eq!(err, "服务端删除失败");
    assert_eq!(bridge.devices().len(), 1);

    bridge
        .remove_device(device.id, bridge.account_snapshot().device_action_context())
        .expect("remove ok");
    assert!(bridge.devices().is_empty());
}

/// 在真实 GPUI 窗口中验证侧栏「更多」默认收起、展开后进入只读详情页且不出现任何远控/修改入口。
#[gpui_kit::test]
fn sidebar_more_group_defaults_collapsed_and_opens_readonly_device_info(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let local = EndpointIdentity::parse("nnd1localwave03").expect("valid local endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local.clone(),
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge.set_more_devices(vec![DeviceInfoItem {
        endpoint_id: local.clone(),
        name: "我的工作机".to_string(),
        kind: DeviceInfoKind::LocalHost,
        platform: "windows".to_string(),
        online: Some(true),
        last_seen_at: None,
        relay_url: Some("https://relay.example.com".to_string()),
        direct_addrs: vec!["192.168.1.10:51820".to_string()],
        is_local: true,
        service_mode_summary: Some("独立桌面进程".to_string()),
    }]);
    let handle = cx.add_window(|window, cx| MainConsoleView::new(bridge.clone(), window, cx));
    let row_id = format!("sidebar-more-device-{}", local.as_str());
    let row_a = row_id.clone();
    let row_b = row_id.clone();

    cx.update_window(handle.into(), move |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("sidebar-group-more").is_some());
        assert!(
            window.try_find(row_id.clone()).is_none(),
            "更多分组默认必须收起"
        );
        window.click("sidebar-group-more", cx);
        assert!(
            window.try_find(row_a.clone()).is_some(),
            "点击分组标题后应展开只读设备条目"
        );
        window.click(row_b.clone(), cx);
        assert!(window.try_find("console-pane-device-info").is_some());
        assert!(window.try_find("device-info-copy-endpoint").is_some());
        assert!(
            window.try_find("console-pane-device-detail").is_none(),
            "只读设备页不得进入可操作设备详情页"
        );
        for forbidden_id in [
            "device-cmd-connect",
            "device-cmd-viewonly",
            "device-cmd-wol",
            "device-more-menu-trigger",
            "modal-rename-save",
            "modal-del-confirm",
        ] {
            assert!(
                window.try_find(forbidden_id).is_none(),
                "只读详情页不得出现操作入口：{forbidden_id}"
            );
        }
    })
    .unwrap();
}

/// 构造带有长 64 位十六进制 EndpointId、中继 URL 与多条 IPv4/IPv6 直连地址的只读设备夹具。
fn make_rich_device_info_item() -> (DeviceInfoItem, Vec<String>) {
    let ep = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let raw_addrs = vec![
        "  [2001:db8:85a3::8a2e:370:7334]:51820  ".to_string(),
        "192.168.1.10:51820".to_string(),
        "10.24.0.8:41641".to_string(),
        "[fe80::1ff:fe23:4567:890a]:51820".to_string(),
        "172.16.12.34:51820".to_string(),
        "   ".to_string(),
        "192.168.1.10:51820".to_string(),
        "203.0.113.42:51820".to_string(),
    ];
    let expected_addrs = normalized_direct_addrs(&raw_addrs);
    assert_eq!(expected_addrs.len(), 6);
    let item = DeviceInfoItem {
        endpoint_id: EndpointIdentity::parse(ep).expect("valid 64-char hex endpoint"),
        name: "核心研发主机".to_string(),
        kind: DeviceInfoKind::LocalHost,
        platform: "windows".to_string(),
        online: Some(true),
        last_seen_at: Some(Utc::now()),
        relay_url: Some("https://relay.nndesk.example.com:8443".to_string()),
        direct_addrs: raw_addrs,
        is_local: true,
        service_mode_summary: Some("独立桌面进程".to_string()),
    };
    (item, expected_addrs)
}

/// 在真实 GPUI 窗口中验证所有值槽位共享同一垂直对齐脊线（误差 <= 0.5px）。
#[gpui_kit::test]
fn device_info_value_slots_share_vertical_alignment_spine(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (item, _) = make_rich_device_info_item();
    let local = item.endpoint_id.clone();
    let bridge = Arc::new(InMemoryUiBridge::new(
        local.clone(),
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge.set_more_devices(vec![item]);
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });
    let row_id = format!("sidebar-more-device-{}", local.as_str());

    cx.update_window(handle.into(), move |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-group-more", cx);
        window.click(row_id, cx);
        window.render_frame(cx);

        let platform_left = window.find("device-info-val-platform").bounds().left();
        let type_left = window.find("device-info-val-type").bounds().left();
        let endpoint_left = window.find("device-info-val-endpoint").bounds().left();
        let relay_left = window.find("device-info-val-relay").bounds().left();
        let addrs_left = window.find("device-info-val-direct-addrs").bounds().left();

        for (label, left) in [
            ("type", type_left),
            ("endpoint", endpoint_left),
            ("relay", relay_left),
            ("direct-addrs", addrs_left),
        ] {
            let delta = (f32::from(left) - f32::from(platform_left)).abs();
            assert!(
                delta <= 0.5,
                "{label} 左边界 {left:?} 与 platform 左边界 {platform_left:?} 偏差 {delta:.2}px，超过 0.5px 脊线阈值"
            );
        }
    })
    .unwrap();
}

/// 在真实 GPUI 窗口中验证多直连地址折叠/展开切换以及全部只读复制按钮的剪贴板闭环。
#[gpui_kit::test]
fn device_info_direct_addrs_toggle_and_copy_buttons_round_trip(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (item, expected_addrs) = make_rich_device_info_item();
    let expected_summary = format_device_info_summary(&item);
    let local = item.endpoint_id.clone();
    let relay_url = item.relay_url.clone().expect("relay_url present");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local.clone(),
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge.set_more_devices(vec![item.clone()]);
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });
    let row_id = format!("sidebar-more-device-{}", local.as_str());
    let bridge_assert = bridge.clone();

    cx.update_window(handle.into(), move |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-group-more", cx);
        window.click(row_id, cx);
        window.render_frame(cx);

        for i in 0..DIRECT_ADDRS_COLLAPSED_LIMIT {
            assert!(
                window
                    .try_find(format!("device-info-direct-row-{i}"))
                    .is_some(),
                "默认折叠态应展示前 4 条直连地址中的第 {i} 条"
            );
        }
        for i in DIRECT_ADDRS_COLLAPSED_LIMIT..expected_addrs.len() {
            assert!(
                window
                    .try_find(format!("device-info-direct-row-{i}"))
                    .is_none(),
                "默认折叠态不得展示第 {i} 条直连地址"
            );
        }
        assert!(window.try_find("device-info-toggle-direct-addrs").is_some());

        // 展开全部直连地址。
        window.click("device-info-toggle-direct-addrs", cx);
        window.render_frame(cx);
        for i in 0..expected_addrs.len() {
            assert!(
                window
                    .try_find(format!("device-info-direct-row-{i}"))
                    .is_some(),
                "展开后应展示全部 6 条直连地址中的第 {i} 条"
            );
        }

        // 再次点击应折叠回前 4 条。
        window.click("device-info-toggle-direct-addrs", cx);
        window.render_frame(cx);
        for i in DIRECT_ADDRS_COLLAPSED_LIMIT..expected_addrs.len() {
            assert!(
                window
                    .try_find(format!("device-info-direct-row-{i}"))
                    .is_none(),
                "再次收起后第 {i} 条直连地址应重新隐藏"
            );
        }

        // 重新展开并逐一校验所有复制按钮的真实剪贴板输出。
        window.click("device-info-toggle-direct-addrs", cx);
        window.render_frame(cx);

        window.click("device-info-copy-endpoint", cx);
        assert_eq!(
            bridge_assert.last_copied().as_deref(),
            Some(local.as_str()),
            "复制 EndpointId 必须写入完整 64 位标识"
        );

        window.click("device-info-copy-relay", cx);
        assert_eq!(
            bridge_assert.last_copied().as_deref(),
            Some(relay_url.as_str()),
            "复制中继地址必须写入完整 URL"
        );

        window.click("device-info-copy-direct-5", cx);
        assert_eq!(
            bridge_assert.last_copied().as_deref(),
            Some(expected_addrs[5].as_str()),
            "展开后末尾第 6 条直连地址必须可独立复制"
        );

        window.click("device-info-copy-direct-all", cx);
        let joined = expected_addrs.join("\n");
        assert_eq!(
            bridge_assert.last_copied().as_deref(),
            Some(joined.as_str()),
            "全部复制按钮必须写入换行分隔且去重保序的直连地址列表"
        );

        window.click("device-info-copy-summary", cx);
        let copied_summary = bridge_assert.last_copied().expect("summary copied");
        assert_eq!(copied_summary, expected_summary);
        assert!(copied_summary.contains(&item.name));
        assert!(copied_summary.contains(local.as_str()));
        assert!(copied_summary.contains(&relay_url));
        for addr in &expected_addrs {
            assert!(
                copied_summary.contains(addr),
                "摘要复制文本遗漏直连地址：{addr}"
            );
        }
    })
    .unwrap();
}

/// 在挂载 `base::Root`（含 `TextSelectionLayer`）的真实 GPUI 窗口中验证鼠标拖拽划选与零溢出换行。
#[gpui_kit::test]
fn device_info_supports_real_mouse_drag_text_selection_without_overflow(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::{TestEventExt as _, TestWindowExt};

    cx.update(gpui_kit::init);
    let (item, _) = make_rich_device_info_item();
    let local = item.endpoint_id.clone();
    let full_endpoint = local.as_str().to_string();
    let bridge = Arc::new(InMemoryUiBridge::new(
        local.clone(),
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge.set_more_devices(vec![item]);
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| {
            let console = cx.new(|cx| MainConsoleView::new(bridge, window, cx));
            gpui_kit::base::Root::new(console, window, cx)
        }
    });
    let row_id = format!("sidebar-more-device-{}", local.as_str());

    cx.update_window(handle.into(), move |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-group-more", cx);
        window.click(row_id, cx);
        window.render_frame(cx);

        let pane_bounds = window.find("console-pane-device-info").bounds();
        let endpoint_bounds = window.find("device-info-val-endpoint").bounds();
        let copy_endpoint_bounds = window.find("device-info-copy-endpoint").bounds();
        let direct_list_bounds = window.find("device-info-val-direct-addrs").bounds();
        let direct_row_bounds = window.find("device-info-direct-row-0").bounds();

        assert!(
            endpoint_bounds.right() <= pane_bounds.right() + px(0.5),
            "EndpointId 值槽右缘 {:?} 超出内容区右缘 {:?}",
            endpoint_bounds.right(),
            pane_bounds.right()
        );
        assert!(
            direct_row_bounds.right() <= pane_bounds.right() + px(0.5),
            "直连地址行右缘 {:?} 超出内容区右缘 {:?}",
            direct_row_bounds.right(),
            pane_bounds.right()
        );
        let right_delta = (f32::from(direct_list_bounds.right())
            - f32::from(copy_endpoint_bounds.right()))
        .abs();
        assert!(
            right_delta <= 2.0,
            "直连地址列表右缘 {:?} 应与 EndpointId 复制按钮右缘 {:?} 对齐（偏差 {right_delta:.2}px），避免外置「复制全部」挤压地址宽度",
            direct_list_bounds.right(),
            copy_endpoint_bounds.right()
        );

        let y = endpoint_bounds.top() + px(8.0);
        let start = point(endpoint_bounds.left() + px(4.0), y);
        let mid = point(endpoint_bounds.left() + endpoint_bounds.size.width * 0.5, y);
        let end = point(endpoint_bounds.right() - px(4.0), y);

        window.pointer_down(start, MouseButton::Left, cx);
        window.pointer_move(mid, Some(MouseButton::Left), cx);
        window.pointer_move(end, Some(MouseButton::Left), cx);
        window.pointer_up(end, MouseButton::Left, cx);
        window.render_frame(cx);

        let selected = gpui_kit::base::TextSelection::selected_text(window, cx);
        assert!(
            !selected.is_empty(),
            "鼠标拖过 EndpointId 后 TextSelection::selected_text 不得为空"
        );
        assert!(
            full_endpoint.contains(&selected),
            "划选文本 {:?} 必须是完整 EndpointId {:?} 的子串",
            selected,
            full_endpoint
        );
    })
    .unwrap();
}

/// 在真实 GPUI 窗口中验证剪贴板写入失败时诚实报错且不伪造「已复制」状态，重试成功后恢复闭环。
#[gpui_kit::test]
fn device_info_failed_clipboard_copy_does_not_fake_copied_state(cx: &mut gpui_kit::TestAppContext) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (item, _) = make_rich_device_info_item();
    let local = item.endpoint_id.clone();
    let bridge = Arc::new(InMemoryUiBridge::new(
        local.clone(),
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge.set_more_devices(vec![item]);
    bridge.inject_copy_to_clipboard_error(Some("剪贴板被占用".to_string()));
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });
    let row_id = format!("sidebar-more-device-{}", local.as_str());
    let bridge_assert = bridge.clone();

    cx.update_window(handle.into(), move |_, window, cx| {
        window.render_frame(cx);
        window.click("sidebar-group-more", cx);
        window.click(row_id, cx);
        window.render_frame(cx);

        window.click("device-info-copy-endpoint", cx);
        window.render_frame(cx);
        assert!(
            bridge_assert.last_copied().is_none(),
            "剪贴板写入失败时不得写入伪造剪贴板内容"
        );
        assert_eq!(
            window.find("device-info-copy-endpoint").label(),
            Some("复制"),
            "剪贴板写入失败时按钮文案不得切换为「已复制」"
        );

        // 错误消费后重试应真实成功并写入完整 EndpointId。
        window.click("device-info-copy-endpoint", cx);
        window.render_frame(cx);
        assert_eq!(
            bridge_assert.last_copied().as_deref(),
            Some(local.as_str()),
            "重试成功后应写入完整 EndpointId"
        );
        assert_eq!(
            window.find("device-info-copy-endpoint").label(),
            Some("已复制")
        );
    })
    .unwrap();
}

/// 在真实 GPUI 窗口中验证重命名后台提交：失败保留弹层、输入与内联错误，成功后才关闭并更新设备名。
#[gpui_kit::test]
fn rename_device_modal_keeps_input_on_server_failure_and_closes_after_success(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (inner, device) = make_bridge_with_device();
    let inner = Arc::new(inner);
    inner.inject_rename_device_error(Some("服务端拒绝重命名".to_string()));
    let handle = cx.add_window({
        let inner = inner.clone();
        move |window, cx| MainConsoleView::new(inner, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("device-more-menu-trigger", cx);
        window.click("dev-menu-rename", cx);
        assert!(window.try_find("rename_device_input").is_some());
        window.input("新的设备名", cx);
        window.click("modal-rename-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, _cx| {
        window.render_frame(_cx);
        assert!(
            window.try_find("rename_device_input").is_some(),
            "服务端失败时必须保留重命名弹层"
        );
        let error = window.find("modal-rename-error");
        assert!(error.visible());
        assert_eq!(error.label(), Some("服务端拒绝重命名"));
        assert_eq!(
            window.find("rename_device_input").value(),
            Some("新的设备名")
        );
    })
    .unwrap();
    assert_eq!(inner.devices()[0].name, "办公主机");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("modal-rename-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("rename_device_input").is_none(),
            "仅服务端确认成功后才关闭重命名弹层"
        );
    })
    .unwrap();
    assert_eq!(inner.devices()[0].name, "新的设备名");
    assert_eq!(inner.devices()[0].id, device.id);
}

/// 在真实 GPUI 窗口中验证删除设备后台提交：失败保留弹层与设备，成功后关闭弹层并移除设备。
#[gpui_kit::test]
fn delete_device_modal_keeps_device_on_server_failure_and_removes_after_success(
    cx: &mut gpui_kit::TestAppContext,
) {
    use gpui_kit::test::TestWindowExt;

    cx.update(gpui_kit::init);
    let (inner, device) = make_bridge_with_device();
    let inner = Arc::new(inner);
    inner.inject_remove_device_error(Some("服务端删除失败".to_string()));
    let handle = cx.add_window({
        let inner = inner.clone();
        move |window, cx| MainConsoleView::new(inner, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("device-more-menu-trigger", cx);
        window.click("dev-menu-remove", cx);
        assert!(window.try_find("modal-del-confirm").is_some());
        window.click("modal-del-confirm", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("modal-del-confirm").is_some(),
            "服务端删除失败时不得提前关闭确认弹层"
        );
    })
    .unwrap();
    assert_eq!(inner.devices().len(), 1);
    assert_eq!(inner.devices()[0].id, device.id);

    cx.update_window(handle.into(), |_, window, cx| {
        window.click("modal-del-confirm", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("modal-del-confirm").is_none(),
            "服务端确认删除后才关闭弹层"
        );
    })
    .unwrap();
    assert!(inner.devices().is_empty());
}
