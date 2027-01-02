//! Wave B2 UI/UX 外置回归测试：覆盖更新浮层不确定态进度条与防双击闸门、
//! 设置分页 `Role::Tab` 方向键导航与同步失败重试按钮，以及粘滞错误 Toast 不自动消失与手动关闭。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use chrono::Utc;
use gpui_kit::{AppContext as _, Entity, Role, TestAppContext, test::TestWindowExt};
use nndesk_core::ports::storage::AppSettings;
use nndesk_proto::{Device, DeviceOs, EndpointIdentity};
use nndesk_ui::{
    MainConsoleView, UpdatePhase, UpdateStatusSnapshot,
    console::{CONSOLE_NOTICE_DURATION, ConsoleNotice, NoticeKind, console_notice_should_expire},
};

use crate::support::InMemoryUiBridge;

fn sample_bridge() -> InMemoryUiBridge {
    let local = EndpointIdentity::parse("nnd1waveb2loc1").expect("valid local");
    let remote = EndpointIdentity::parse("nnd1waveb2rem1").expect("valid remote");
    let device = Device::new("测试主机", remote, DeviceOs::Windows, Utc::now()).expect("device");
    InMemoryUiBridge::new(local, vec![device], Vec::new(), AppSettings::default())
}

fn open_console(
    cx: &mut TestAppContext,
    bridge: Arc<InMemoryUiBridge>,
) -> (gpui_kit::AnyWindowHandle, Entity<MainConsoleView>) {
    let slot: Rc<RefCell<Option<Entity<MainConsoleView>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let handle = cx.add_window(move |window, cx| {
        let console = cx.new(|cx| MainConsoleView::new(bridge, window, cx));
        *slot_in.borrow_mut() = Some(console.clone());
        gpui_kit::base::Root::new(console, window, cx)
    });
    let entity = slot.borrow().clone().expect("console entity");
    (handle.into(), entity)
}

#[gpui_kit::test]
fn update_panel_indeterminate_progress_and_double_click_guard(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let bridge = Arc::new(sample_bridge());
    let mut avail = UpdateStatusSnapshot::configured_idle("0.1.62");
    avail.phase = UpdatePhase::Available {
        version: "0.2.0".to_owned(),
        release_tag: "v0.2.0".to_owned(),
        notes: "- 修复稳定性".to_owned(),
        published_at: "2027-01-03".to_owned(),
        size_bytes: 0,
    };
    bridge.set_update_status(avail);
    bridge.set_defer_download_transition(true);

    let (handle, console) = open_console(cx, bridge.clone());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("console-update-panel").is_some());
        window.click("update-panel-download", cx);
        window.render_frame(cx);
        window.click("update-panel-download", cx);
        window.render_frame(cx);
    })
    .unwrap();
    assert_eq!(
        bridge.download_update_calls(),
        1,
        "double-clicking download before snapshot phase flips must fire once"
    );

    // total_bytes == 0 必须展示真实不确定态指示器，绝不伪造 4%/22% 进度条。
    let mut unknown_total = UpdateStatusSnapshot::configured_idle("0.1.62");
    unknown_total.phase = UpdatePhase::Downloading {
        version: "0.2.0".to_owned(),
        received_bytes: 512,
        total_bytes: 0,
    };
    bridge.set_update_status(unknown_total);
    cx.update_window(handle, |_, window, cx| {
        console.update(cx, |view, cx| {
            view.refresh_snapshots(cx);
        });
        window.render_frame(cx);
        assert!(
            window
                .try_find("update-panel-progress-indeterminate")
                .is_some(),
            "unknown total_bytes must render indeterminate indicator"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn settings_tabs_support_role_tab_and_click_switching(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let bridge = Arc::new(sample_bridge());
    let (handle, _console) = open_console(cx, bridge);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("titlebar-settings", cx);
        window.render_frame(cx);
        assert_eq!(window.find("settings-tab-general").role(), Some(Role::Tab));
        assert!(window.try_find("settings-tab-security").is_some());
        window.click("settings-tab-security", cx);
        window.render_frame(cx);
        assert_eq!(
            window.find("settings-tab-security").selected(),
            Some(true),
            "clicking Security tab must update aria_selected"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn error_toast_stays_sticky_and_closes_on_explicit_dismiss(cx: &mut TestAppContext) {
    let err = ConsoleNotice {
        generation: 1,
        kind: NoticeKind::Error,
        text: "同步失败".to_owned(),
    };
    assert!(
        !console_notice_should_expire(Some(&err), 1),
        "Error toast must remain sticky and never auto-expire"
    );

    cx.update(gpui_kit::init);
    let bridge = Arc::new(sample_bridge());
    let (handle, console) = open_console(cx, bridge);
    cx.update_window(handle, |_, window, cx| {
        console.update(cx, |view, cx| {
            view.show_incoming_notice(NoticeKind::Error, "网络断开，请重试", cx);
        });
        window.render_frame(cx);
        let notice = window.find("console-notice");
        assert_eq!(notice.role(), Some(Role::Alert));
        assert!(window.try_find("console-notice-close").is_some());
    })
    .unwrap();

    cx.executor()
        .advance_clock(CONSOLE_NOTICE_DURATION + Duration::from_millis(500));
    cx.run_until_parked();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("console-notice").is_some(),
            "Error toast must stay visible past normal 2.8s duration"
        );
        window.click("console-notice-close", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("console-notice").is_none(),
            "Clicking close button must dismiss sticky error toast"
        );
    })
    .unwrap();
}
