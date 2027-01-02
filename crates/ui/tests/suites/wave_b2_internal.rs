//! Wave B2 内置 `#[gpui_kit::test]` 回归套件：覆盖需要访问 `pub(crate)` 字段的
//! Danger 确认弹层忙态、设置错误重试横幅以及文件传输/终端 `Esc` + IME 组字守卫。
//!
//! @author kongweiguang

use std::{cell::RefCell, rc::Rc, sync::Arc};

use chrono::Utc;
use gpui_kit::{
    AppContext as _, Entity, EntityInputHandler as _, Keystroke, TestAppContext,
    test::TestWindowExt,
};
use nndesk_core::{
    RemotePowerAction,
    ports::{storage::AppSettings, transport::DiscoveredLanPeer},
};
use nndesk_proto::{Device, DeviceId, DeviceOs, EndpointIdentity, QuickLaunchPreset, TransferId};

use super::{ConsoleNav, MainConsoleView, modals::ConsoleModal, settings_view::SettingsTab};
use crate::{
    bridge::{
        DeviceActionContext, LocalNodeStatus, SessionLaunchRequest, TransferProgressItem,
        UiAppBridge, UiAppBridgeTools,
    },
    file_transfer::FileTransferView,
    terminal::{InMemoryTerminalBridge, TerminalView},
};

struct MinimalTestBridge {
    local: EndpointIdentity,
    device: Device,
}

impl MinimalTestBridge {
    fn new() -> Self {
        let local = EndpointIdentity::parse("nnd1waveb2int1").expect("valid local");
        let remote = EndpointIdentity::parse("nnd1waveb2int2").expect("valid remote");
        let device =
            Device::new("测试主机", remote, DeviceOs::Windows, Utc::now()).expect("device");
        Self { local, device }
    }
}

impl UiAppBridgeTools for MinimalTestBridge {}

impl UiAppBridge for MinimalTestBridge {
    fn local_node_status(&self) -> LocalNodeStatus {
        LocalNodeStatus::ready_direct(self.local.clone())
    }
    fn local_share_ticket(&self) -> String {
        format!("nnd1:{}", self.local.as_str())
    }
    fn local_temporary_pin(&self) -> String {
        "123456".to_owned()
    }
    fn refresh_temporary_pin(&self) -> Result<String, String> {
        Ok("123456".to_owned())
    }
    fn copy_to_clipboard(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
    fn devices(&self) -> Vec<Device> {
        vec![self.device.clone()]
    }
    fn discovered_lan_peers(&self) -> Vec<DiscoveredLanPeer> {
        Vec::new()
    }
    fn transfers(&self) -> Vec<TransferProgressItem> {
        Vec::new()
    }
    fn settings(&self) -> AppSettings {
        AppSettings::default()
    }
    fn save_settings(
        &self,
        settings: AppSettings,
        _expected_revision: u64,
    ) -> Result<AppSettings, String> {
        Ok(settings)
    }
    fn open_session(&self, _request: SessionLaunchRequest) -> Result<(), String> {
        Ok(())
    }
    fn wake_device(&self, _device_id: DeviceId) -> Result<(), String> {
        Ok(())
    }
    fn rename_device(
        &self,
        _device_id: DeviceId,
        _new_name: String,
        _context: DeviceActionContext,
    ) -> Result<Device, String> {
        Ok(self.device.clone())
    }
    fn toggle_favorite(&self, _device_id: DeviceId) -> Result<Device, String> {
        Ok(self.device.clone())
    }
    fn remove_device(
        &self,
        _device_id: DeviceId,
        _context: DeviceActionContext,
    ) -> Result<(), String> {
        Ok(())
    }
    fn upsert_preset(
        &self,
        _device_id: DeviceId,
        _preset: QuickLaunchPreset,
    ) -> Result<Device, String> {
        Ok(self.device.clone())
    }
    fn send_power_action(
        &self,
        _device_id: DeviceId,
        _action: RemotePowerAction,
    ) -> Result<(), String> {
        Ok(())
    }
    fn open_terminal(&self, _device_id: DeviceId) -> Result<(), String> {
        Ok(())
    }
    fn open_port_forward(&self, _device_id: DeviceId) -> Result<(), String> {
        Ok(())
    }
    fn start_file_upload(
        &self,
        _device_id: DeviceId,
        _local_paths: Vec<String>,
    ) -> Result<Vec<TransferProgressItem>, String> {
        Ok(Vec::new())
    }
    fn cancel_transfer(&self, _transfer_id: TransferId) -> Result<(), String> {
        Ok(())
    }
    fn retry_transfer(&self, _transfer_id: TransferId) -> Result<TransferProgressItem, String> {
        Err("unsupported".to_owned())
    }
}

#[gpui_kit::test]
fn danger_confirm_busy_and_settings_retry_banner_render(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let bridge = Arc::new(MinimalTestBridge::new());
    let device_id = bridge.device.id;
    let slot: Rc<RefCell<Option<Entity<MainConsoleView>>>> = Rc::new(RefCell::new(None));
    let slot_in = slot.clone();
    let handle = cx.add_window(move |window, cx| {
        let console = cx.new(|cx| MainConsoleView::new(bridge, window, cx));
        *slot_in.borrow_mut() = Some(console.clone());
        gpui_kit::base::Root::new(console, window, cx)
    });
    let console = slot.borrow().clone().expect("console entity");

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        console.update(cx, |view, cx| {
            view.settings_tab = SettingsTab::General;
            view.active_nav = ConsoleNav::Settings;
            view.settings_save_error = Some("disk full".to_owned());
            view.open_confirm_modal(
                ConsoleModal::ConfirmDeleteDevice {
                    device_id,
                    device_name: "测试主机".to_owned(),
                    context: view.account_snapshot.device_action_context(),
                },
                window,
                cx,
            );
            view.delete_busy = true;
            cx.notify();
        });
        window.render_frame(cx);
        assert!(
            window.try_find("modal-del-confirm").is_some(),
            "Danger confirm button must remain rendered while busy"
        );
        assert_eq!(
            window.find("modal-del-confirm").disabled(),
            Some(true),
            "Danger confirm button must be disabled while busy"
        );
        assert!(
            window.try_find("settings-banner-retry-sync").is_some(),
            "Danger settings banner must expose Retry recovery button"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn file_transfer_and_terminal_escape_guard_during_ime_composition(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let bridge = Arc::new(MinimalTestBridge::new());
    let device_id = bridge.device.id;

    let ft_slot: Rc<RefCell<Option<Entity<FileTransferView>>>> = Rc::new(RefCell::new(None));
    let ft_slot_in = ft_slot.clone();
    let ft_handle = cx.add_window(move |window, cx| {
        let view = cx.new(|cx| {
            FileTransferView::new(
                device_id,
                "测试主机".to_owned(),
                bridge,
                Default::default(),
                window,
                cx,
            )
        });
        *ft_slot_in.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let ft = ft_slot.borrow().clone().expect("ft entity");

    cx.update_window(ft_handle.into(), |_, window, cx| {
        window.render_frame(cx);
        ft.update(cx, |view, cx| {
            view.local_pane.editing_path = true;
            view.local_path_input.update(cx, |state, cx| {
                state.replace_and_mark_text_in_range(None, "pin", None, window, cx);
            });
            cx.notify();
        });
        window.render_frame(cx);
        window.dispatch_keystroke(Keystroke::parse("escape").expect("esc"), cx);
        window.render_frame(cx);
        ft.read_with(cx, |view, _| {
            assert!(
                view.local_pane.editing_path,
                "Escape during IME composition must not cancel file transfer path edit"
            );
        });
    })
    .unwrap();

    let term_bridge = Arc::new(InMemoryTerminalBridge::default());
    let term_slot: Rc<RefCell<Option<Entity<TerminalView>>>> = Rc::new(RefCell::new(None));
    let term_slot_in = term_slot.clone();
    let term_handle = cx.add_window(move |window, cx| {
        let view = cx.new(|cx| TerminalView::new("测试主机".to_owned(), term_bridge, window, cx));
        *term_slot_in.borrow_mut() = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    let term = term_slot.borrow().clone().expect("term entity");

    cx.update_window(term_handle.into(), |_, window, cx| {
        window.render_frame(cx);
        term.update(cx, |view, cx| {
            view.renaming_session_id = Some("sess-1".to_owned());
            view.rename_input.update(cx, |state, cx| {
                state.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
            });
            cx.notify();
        });
        window.render_frame(cx);
        window.dispatch_keystroke(Keystroke::parse("escape").expect("esc"), cx);
        window.render_frame(cx);
        term.read_with(cx, |view, _| {
            assert_eq!(
                view.renaming_session_id.as_deref(),
                Some("sess-1"),
                "Escape during IME composition must not clear terminal rename state"
            );
        });
    })
    .unwrap();
}
