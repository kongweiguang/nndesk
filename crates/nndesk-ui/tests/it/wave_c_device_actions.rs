//! Wave C 主控制台设备动作与账号态回归测试：
//! - 本机重命名异步服务端优先：失败保留弹层草稿与内联错误，成功更新设置草稿并关闭；
//! - 账号页「重新绑定本机」严格按结构化 `local_host_unbound` 显隐；
//! - 退出登录成功立即刷新设备与「更多」快照，不等待下一轮定时刷新；
//! - WoL 配置弹层本地校验、远端失败保留草稿、清除与保存闭环；
//! - 异步 `wake_device` 在后台执行并诚实回显后端错误。
//!
//! @author kongweiguang

use crate::support::InMemoryUiBridge;
use std::sync::Arc;

use chrono::Utc;
use gpui_kit::{AppContext as _, test::TestWindowExt};
use nndesk_application::ports::storage::AppSettings;
use nndesk_domain::{
    Device, DeviceInfoItem, DeviceInfoKind, DeviceOs, EndpointIdentity, MacAddress, WakeOnLanConfig,
};
use nndesk_ui::{MainConsoleView, UiAppBridge};

#[path = "../suites/device_action_session_regressions.rs"]
mod device_action_session_regressions;

/// 构造单台离线远端设备夹具。
fn make_device(name: &str, endpoint: &str) -> Device {
    let peer = EndpointIdentity::parse(endpoint).expect("valid remote endpoint");
    Device::new(name, peer, DeviceOs::Windows, Utc::now()).expect("valid device")
}

/// 构造带指定设置与单台设备的桥接夹具。
fn make_bridge_with_device(device: Device, settings: AppSettings) -> Arc<InMemoryUiBridge> {
    let local = EndpointIdentity::parse("nnd1localwavec0").expect("valid local endpoint");
    Arc::new(InMemoryUiBridge::new(
        local,
        vec![device],
        Vec::new(),
        settings,
    ))
}

/// 用真实键盘行为替换输入框内容：点击聚焦、全选、删除再键入新值。
fn replace_input(
    window: &mut gpui_kit::Window,
    id: &'static str,
    value: &str,
    cx: &mut gpui_kit::App,
) {
    window.click(id, cx);
    // macOS 下 ctrl-a 仅移至行首而非全选，需使用 cmd-a 才能稳定替换输入框默认值。
    let select_all = if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    };
    window.press(select_all, cx);
    window.press("backspace", cx);
    window.input(value, cx);
}

/// 在设备详情页打开「电源与运维 → 配置局域网唤醒…」弹层。
fn open_wol_modal(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    window.render_frame(cx);
    window.click("hero-act-more", cx);
    window.render_frame(cx);
    window.click("hero-more-wol-config", cx);
    window.render_frame(cx);
    assert!(
        window.try_find("modal-wol-save").is_some(),
        "应进入 WoL 配置弹层"
    );
}

/// 本机重命名失败保留弹层、草稿与内联错误，重试成功后更新设置草稿并关闭弹层。
#[gpui_kit::test]
fn local_rename_is_async_and_keeps_draft_on_server_failure(cx: &mut gpui_kit::TestAppContext) {
    cx.update(gpui_kit::init);
    let settings = AppSettings {
        device_name: "初始本机名".to_string(),
        ..AppSettings::default()
    };
    let local = EndpointIdentity::parse("nnd1localwavec1").expect("valid local endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local,
        Vec::new(),
        Vec::new(),
        settings,
    ));
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-settings", cx);
        window.render_frame(cx);
        window.click("settings-rename-local-device", cx);
        window.render_frame(cx);
        assert!(window.try_find("modal-rename-local-save").is_some());
        window.input("新本机名", cx);
    })
    .unwrap();

    bridge.inject_settings_save_error(Some("服务端保存本机名称失败".to_string()));
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("modal-rename-local-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("modal-rename-local-save").is_some(),
            "服务端失败时必须保留本机重命名弹层"
        );
        let error = window.find("modal-rename-local-error");
        assert!(error.visible());
        assert_eq!(error.label(), Some("服务端保存本机名称失败"));
        assert_eq!(
            window.find("rename_device_input").value(),
            Some("新本机名"),
            "失败时必须保留用户输入草稿"
        );
    })
    .unwrap();
    assert_eq!(bridge.settings().device_name, "初始本机名");

    cx.update_window(handle.into(), |_, window, cx| {
        window.click("modal-rename-local-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("modal-rename-local-save").is_none(),
            "仅服务端确认成功后才关闭本机重命名弹层"
        );
        assert_eq!(
            window.find("console-notice").label(),
            Some("本机名称已修改为「新本机名」")
        );
        // 重新打开同一入口，确认 settings_draft 已被成功回执同步为新名称。
        window.click("settings-rename-local-device", cx);
        window.render_frame(cx);
        assert_eq!(window.find("rename_device_input").value(), Some("新本机名"));
    })
    .unwrap();
    assert_eq!(bridge.settings().device_name, "新本机名");
    assert_eq!(bridge.settings().revision, 1);
}

/// 账号页重新绑定入口只读取结构化 `local_host_unbound`，不受 `sync_summary` 文案影响。
#[gpui_kit::test]
fn account_rebind_button_follows_structured_local_host_unbound_flag(
    cx: &mut gpui_kit::TestAppContext,
) {
    cx.update(gpui_kit::init);
    let local = EndpointIdentity::parse("nnd1localwavec2").expect("valid local endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local,
        Vec::new(),
        Vec::new(),
        AppSettings::default(),
    ));
    bridge
        .login_account("https://nndesk.example.com", "alice", "secret123")
        .expect("login ok");
    // 摘要故意包含历史关键字，但结构化字段为 false，不得误显示重新绑定按钮。
    bridge.set_account_sync_summary("已同步 1 台设备 · 本机已解绑，请重新绑定");
    bridge.set_account_local_host_unbound(false);
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-account", cx);
        window.render_frame(cx);
        assert!(window.try_find("account-logout").is_some());
        assert!(
            window.try_find("account-rebind-local-host").is_none(),
            "sync_summary 文本绝不能触发重新绑定按钮"
        );
    })
    .unwrap();

    // 反向验证：摘要不含关键字，但结构化字段为 true，必须展示重新绑定按钮。
    bridge.set_account_sync_summary("已同步 1 台设备");
    bridge.set_account_local_host_unbound(true);
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-account", cx);
        window.render_frame(cx);
        window.click("titlebar-account", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("account-rebind-local-host").is_some(),
            "结构化 local_host_unbound=true 时必须展示重新绑定按钮"
        );
    })
    .unwrap();
}

/// 退出登录成功立即调用快照刷新，设备与「更多」分组无需等待下一轮定时器即可清空。
#[gpui_kit::test]
fn logout_success_refreshes_snapshots_and_clears_account_devices(
    cx: &mut gpui_kit::TestAppContext,
) {
    cx.update(gpui_kit::init);
    let device = make_device("账号远端主机", "nnd1remote0c3");
    let device_id = device.id;
    let local = EndpointIdentity::parse("nnd1localwavec3").expect("valid local endpoint");
    let bridge = Arc::new(InMemoryUiBridge::new(
        local.clone(),
        vec![device],
        Vec::new(),
        AppSettings::default(),
    ));
    bridge.set_logout_clears_devices(true);
    bridge.set_more_devices(vec![DeviceInfoItem {
        endpoint_id: local,
        name: "我的工作机".to_string(),
        kind: DeviceInfoKind::LocalHost,
        platform: "windows".to_string(),
        online: Some(true),
        last_seen_at: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        is_local: true,
        service_mode_summary: None,
    }]);
    bridge
        .login_account("https://nndesk.example.com", "alice", "secret123")
        .expect("login ok");
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });

    let device_row = format!("sidebar-device-{device_id}");
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(device_row.clone()).is_some());
        assert!(window.try_find("sidebar-group-more").is_some());
        window.click("titlebar-account", cx);
        window.render_frame(cx);
        window.click("account-logout", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("account-logout").is_none());
        assert!(
            window.try_find(device_row).is_none(),
            "退出登录成功回调必须立即刷新 snapshots 清空账号设备"
        );
        assert!(
            window.try_find("sidebar-group-more").is_none(),
            "退出登录成功回调必须立即清空「更多」只读设备分组"
        );
    })
    .unwrap();
    assert!(bridge.devices().is_empty());
}

/// WoL 配置弹层校验 MAC/端口、失败保留草稿、成功保存并可再次进入清除配置。
#[gpui_kit::test]
fn wol_modal_validates_draft_preserves_on_error_and_saves_or_clears(
    cx: &mut gpui_kit::TestAppContext,
) {
    cx.update(gpui_kit::init);
    let device = make_device("离线工作站", "nnd1remote0c4");
    let bridge = make_bridge_with_device(device, AppSettings::default());
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        open_wol_modal(window, cx);
        // 默认广播与端口已预填，MAC 为空。
        assert_eq!(
            window.find("wol-broadcast-input").value(),
            Some("255.255.255.255")
        );
        assert_eq!(window.find("wol-port-input").value(), Some("9"));
        window.click("modal-wol-save", cx);
        window.render_frame(cx);
        assert!(
            window
                .find("modal-wol-error")
                .label()
                .is_some_and(|text| text.contains("MAC")),
            "空 MAC 必须在本地校验阶段被拦截"
        );
        assert_eq!(bridge.configure_wol_calls(), 0);

        window.click("wol-mac-input", cx);
        window.input("AA:BB:CC:DD:EE:FF", cx);
        replace_input(window, "wol-port-input", "0", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("wol-port-input").value(),
            Some("0"),
            "必须先将端口完整替换为零"
        );
        window.click("modal-wol-save", cx);
        window.render_frame(cx);
        assert!(
            window
                .find("modal-wol-error")
                .label()
                .is_some_and(|text| text.contains("端口")),
            "端口 0 必须在本地校验阶段被拦截"
        );
        assert_eq!(bridge.configure_wol_calls(), 0);
        assert_eq!(
            window.find("wol-mac-input").value(),
            Some("AA:BB:CC:DD:EE:FF"),
            "本地校验失败必须保留用户草稿"
        );
        assert_eq!(window.find("wol-port-input").value(), Some("0"));

        replace_input(window, "wol-port-input", "9", cx);
    })
    .unwrap();

    bridge.inject_configure_wol_error(Some("服务端拒绝保存 WoL".to_string()));
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("modal-wol-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("modal-wol-save").is_some(),
            "服务端失败必须保留 WoL 配置弹层"
        );
        assert_eq!(
            window.find("modal-wol-error").label(),
            Some("服务端拒绝保存 WoL")
        );
        assert_eq!(
            window.find("wol-mac-input").value(),
            Some("AA:BB:CC:DD:EE:FF")
        );
        assert_eq!(
            window.find("wol-broadcast-input").value(),
            Some("255.255.255.255")
        );
        assert_eq!(window.find("wol-port-input").value(), Some("9"));
    })
    .unwrap();
    assert_eq!(bridge.configure_wol_calls(), 1);

    // 重试保存成功：关闭弹层并把校验后的配置写入设备。
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("modal-wol-save", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("modal-wol-save").is_none());
        assert!(
            window
                .find("console-notice")
                .label()
                .is_some_and(|text| text.contains("已保存"))
        );
        // 重新打开弹层，确认表单从最新设备快照回填；随后点击「清除 WoL」。
        open_wol_modal(window, cx);
        assert_eq!(
            window.find("wol-mac-input").value(),
            Some("AA:BB:CC:DD:EE:FF")
        );
        assert_eq!(
            window.find("wol-broadcast-input").value(),
            Some("255.255.255.255")
        );
        assert_eq!(window.find("wol-port-input").value(), Some("9"));
        window.click("modal-wol-clear", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("modal-wol-save").is_none());
        assert!(
            window
                .find("console-notice")
                .label()
                .is_some_and(|text| text.contains("已清除"))
        );
        // Escape 可在非提交状态下关闭弹层。
        open_wol_modal(window, cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("modal-wol-save").is_none(),
            "非提交状态下 Escape 应关闭 WoL 配置弹层"
        );
    })
    .unwrap();
    assert_eq!(bridge.configure_wol_calls(), 3);
    let stored = &bridge.devices()[0];
    assert!(stored.wol.is_none(), "清除 WoL 后设备配置必须为空");
}

/// 异步 WoL 发送仅在后台回执后提示：后端失败如实回显错误，成功才提示已发送。
#[gpui_kit::test]
fn async_wake_device_surfaces_backend_error_instead_of_fake_success(
    cx: &mut gpui_kit::TestAppContext,
) {
    cx.update(gpui_kit::init);
    let mut device = make_device("待唤醒主机", "nnd1remote0c5");
    let mac = MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("valid mac");
    device
        .set_wol(Some(WakeOnLanConfig::new(mac)), Utc::now())
        .expect("valid wol config");
    let bridge = make_bridge_with_device(device, AppSettings::default());
    bridge.inject_wake_device_error(Some("网卡魔术包发送失败".to_string()));
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("device-cmd-wol").is_some());
        window.click("device-cmd-wol", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(bridge.wake_device_calls(), 1);
        let notice_snapshot = window.find("console-notice");
        let notice = notice_snapshot.label();
        assert!(
            notice.is_some_and(|text| text.contains("网卡魔术包发送失败")),
            "后端失败必须回显真实错误而非伪成功：{notice:?}"
        );
        assert!(
            notice.is_some_and(|text| text.contains("局域网唤醒失败")),
            "错误提示需明确指向唤醒失败：{notice:?}"
        );
    })
    .unwrap();

    // 清除注入错误后重试，成功回执才显示成功提示。
    bridge.inject_wake_device_error(None);
    cx.update_window(handle.into(), |_, window, cx| {
        window.click("device-cmd-wol", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(bridge.wake_device_calls(), 2);
        assert_eq!(
            window.find("console-notice").label(),
            Some("已发送局域网唤醒魔术包")
        );
    })
    .unwrap();
}

/// 删除确认文案必须区分账号设备可重新绑定与本地设备级联删除语义。
#[test]
fn delete_confirmation_copy_states_durable_unbinding_semantics() {
    let modals = include_str!("../../src/console/modals/render.rs");
    assert!(modals.contains("console.modal.delete_cloud_body"));
    assert!(modals.contains("console.modal.delete_local_body"));
    assert_eq!(
        nndesk_ui::i18n::t("console.modal.delete_cloud_body"),
        "删除后将从当前账号的所有设备列表移除，如需恢复请在目标电脑上重新绑定。"
    );
    assert_eq!(
        nndesk_ui::i18n::t("console.modal.delete_local_body"),
        "删除后将从本机移除，并同时删除关联的预设与快速应用，此操作不可恢复。"
    );
    assert!(!modals.contains("需通过协助票据或局域网重新发现连接"));
    let account = include_str!("../../src/console/account_view.rs");
    assert!(!account.contains("sync_summary.contains(\"本机已解绑\")"));
    assert!(account.contains("account.local_host_unbound"));
    assert!(account.contains("view.refresh_snapshots(cx);"));
    let actions = include_str!("../../src/console/actions_settings.rs");
    assert!(actions.contains("bridge.rename_local_device(next_name)"));
    assert!(actions.contains("background_executor()"));
    for source in [
        include_str!("../../src/console/device_detail.rs"),
        include_str!("../../src/console/device_hero_preview.rs"),
    ] {
        assert!(
            !source.contains("view.bridge.wake_device("),
            "wake_device 不得在 GUI 线程同步调用"
        );
    }
}
