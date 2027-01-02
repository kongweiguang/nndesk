//! 设备操作弹窗的账号会话隔离回归。
//!
//! @author kongweiguang

use super::*;

/// 账号会话变化时，删除、改名和 WoL 旧弹窗必须立即失效并给出重新打开提示。
#[gpui_kit::test]
fn device_action_modals_invalidate_when_account_session_changes(cx: &mut gpui_kit::TestAppContext) {
    cx.update(gpui_kit::init);
    let device = make_device("会话隔离设备", "nnd1remote0c6");
    let bridge = make_bridge_with_device(device, AppSettings::default());
    let handle = cx.add_window({
        let bridge = bridge.clone();
        move |window, cx| MainConsoleView::new(bridge, window, cx)
    });
    const SESSION_NOTICE: &str = "账号会话已变更，请重新打开设备操作";

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("device-more-menu-trigger", cx);
        window.render_frame(cx);
        window.click("dev-menu-remove", cx);
        window.render_frame(cx);
        assert!(window.try_find("modal-del-confirm").is_some());
    })
    .unwrap();
    bridge
        .login_account("https://nndesk.example.com", "alice", "pass-123")
        .expect("login A");
    cx.update_window(handle.into(), |root, window, cx| {
        let view = root.downcast::<MainConsoleView>().expect("console view");
        view.update(cx, |view, cx| view.refresh_snapshots(cx));
        window.render_frame(cx);
        assert!(window.try_find("modal-del-confirm").is_none());
        assert!(
            window
                .find("console-notice")
                .label()
                .is_some_and(|text| text.contains(SESSION_NOTICE)),
            "删除弹窗失效必须提示重新打开"
        );
    })
    .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("device-more-menu-trigger", cx);
        window.render_frame(cx);
        window.click("dev-menu-rename", cx);
        window.render_frame(cx);
        assert!(window.try_find("rename_device_input").is_some());
    })
    .unwrap();
    bridge.logout_account().expect("logout A");
    cx.update_window(handle.into(), |root, window, cx| {
        let view = root.downcast::<MainConsoleView>().expect("console view");
        view.update(cx, |view, cx| view.refresh_snapshots(cx));
        window.render_frame(cx);
        assert!(window.try_find("rename_device_input").is_none());
        assert!(
            window
                .find("console-notice")
                .label()
                .is_some_and(|text| text.contains(SESSION_NOTICE)),
            "改名弹窗失效必须提示重新打开"
        );
    })
    .unwrap();

    cx.update_window(handle.into(), |_, window, cx| {
        open_wol_modal(window, cx);
    })
    .unwrap();
    bridge
        .login_account("https://nndesk.example.com", "bob", "pass-456")
        .expect("login B");
    cx.update_window(handle.into(), |root, window, cx| {
        let view = root.downcast::<MainConsoleView>().expect("console view");
        view.update(cx, |view, cx| view.refresh_snapshots(cx));
        window.render_frame(cx);
        assert!(window.try_find("modal-wol-save").is_none());
        assert!(
            window
                .find("console-notice")
                .label()
                .is_some_and(|text| text.contains(SESSION_NOTICE)),
            "WoL 弹窗失效必须提示重新打开"
        );
    })
    .unwrap();
}
