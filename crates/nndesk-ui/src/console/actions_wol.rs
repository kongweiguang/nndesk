//! 局域网唤醒（WoL）后台动作：异步发送魔术包、打开配置弹层以及保存/清除配置。
//!
//! 所有依赖网络与账号/服务端 I/O 的桥接调用都必须投递到 `cx.background_executor()`，
//! 严禁在 GPUI 渲染线程同步阻塞；成功才关闭弹层并提示，失败保留草稿与内联错误。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{Context, Focusable as _, Window};
use nndesk_proto::{DeviceId, WakeOnLanConfig};

use crate::console::{
    MainConsoleView, NoticeKind, modals::ConsoleModal, wol_modal::parse_wol_form,
};

impl MainConsoleView {
    /// 打开指定设备的 WoL 配置弹层并按当前设备配置预填草稿（缺失字段使用标准广播与端口 9）。
    ///
    /// 设计约束：提交在途时拒绝重新打开，避免同一时间出现两个配置上下文或丢失去向匹配。
    pub(crate) fn open_wol_config_modal(
        &mut self,
        device_id: DeviceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.wol_busy {
            return;
        }
        let existing = self
            .devices
            .iter()
            .find(|device| device.id == device_id)
            .and_then(|device| device.wol.clone());
        let (mac, broadcast, port) = match existing {
            Some(config) => (
                config.mac_address.to_string(),
                if config.broadcast_addr.trim().is_empty() {
                    "255.255.255.255".to_string()
                } else {
                    config.broadcast_addr
                },
                config.port.to_string(),
            ),
            None => (
                String::new(),
                "255.255.255.255".to_string(),
                "9".to_string(),
            ),
        };
        self.wol_mac_input.update(cx, |state, cx| {
            state.set_value(mac, window, cx);
        });
        self.wol_broadcast_input.update(cx, |state, cx| {
            state.set_value(broadcast, window, cx);
        });
        self.wol_port_input.update(cx, |state, cx| {
            state.set_value(port, window, cx);
        });
        self.wol_error = None;
        let context = self.account_snapshot.device_action_context();
        self.active_modal = Some(ConsoleModal::ConfigureWol { device_id, context });
        let input_focus = self.wol_mac_input.read(cx).focus_handle(cx);
        self.begin_modal_focus(&input_focus, window, cx);
        cx.notify();
    }

    /// 在后台执行器发送 WoL 魔术包；在真实回执返回前仅展示等待态，绝不提前伪造成功提示。
    pub(crate) fn wake_device_async(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.wake_busy == Some(device_id) {
            return;
        }
        self.wake_busy = Some(device_id);
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.wake_device(device_id) })
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.wake_busy == Some(device_id) {
                    view.wake_busy = None;
                }
                match result {
                    Ok(()) => {
                        view.refresh_snapshots(cx);
                        view.show_notice(
                            NoticeKind::Success,
                            crate::i18n::t("console.wol.sent_notice"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.show_notice(
                            NoticeKind::Error,
                            crate::i18n::tf("console.wol.wake_failed", &[("err", &err)]),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 校验当前 WoL 表单草稿后在后台保存配置；本地校验失败与远端失败均保留全部输入。
    pub(crate) fn submit_wol_config(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.wol_busy {
            return;
        }
        let mac = self.wol_mac_input.read(cx).value().to_string();
        let broadcast = self.wol_broadcast_input.read(cx).value().to_string();
        let port = self.wol_port_input.read(cx).value().to_string();
        let config = match parse_wol_form(&mac, &broadcast, &port) {
            Ok(config) => config,
            Err(err) => {
                self.wol_error = Some(err);
                cx.notify();
                return;
            }
        };
        self.start_wol_update(device_id, Some(config), true, cx);
    }

    /// 在后台清除指定设备的 WoL 配置；失败同样保留弹层草稿并可原地重试。
    pub(crate) fn clear_wol_config(&mut self, device_id: DeviceId, cx: &mut Context<Self>) {
        if self.wol_busy {
            return;
        }
        self.start_wol_update(device_id, None, false, cx);
    }

    /// 复用同一后台事务提交 WoL 保存或清除，仅当弹层仍指向该设备时关闭并写回内联错误。
    fn start_wol_update(
        &mut self,
        device_id: DeviceId,
        wol: Option<WakeOnLanConfig>,
        saving: bool,
        cx: &mut Context<Self>,
    ) {
        let context = match self.active_modal.as_ref() {
            Some(ConsoleModal::ConfigureWol {
                device_id: id,
                context,
            }) if *id == device_id => context.clone(),
            _ => return,
        };
        self.wol_busy = true;
        self.wol_error = None;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        let submit_context = context.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { bridge.configure_device_wol(device_id, wol, submit_context) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.wol_busy = false;
                let same_modal = matches!(
                    view.active_modal.as_ref(),
                    Some(ConsoleModal::ConfigureWol { device_id: id, context: current })
                        if *id == device_id && current == &context
                );
                match result {
                    Ok(updated) => {
                        if same_modal {
                            view.close_modal(cx);
                        }
                        view.refresh_snapshots(cx);
                        let text = if saving {
                            crate::i18n::tf("console.wol.saved_notice", &[("name", &updated.name)])
                        } else {
                            crate::i18n::tf(
                                "console.wol.cleared_notice",
                                &[("name", &updated.name)],
                            )
                        };
                        view.show_notice(NoticeKind::Success, text, cx);
                    }
                    Err(err) => {
                        if same_modal {
                            view.wol_error = Some(err);
                            cx.notify();
                        } else {
                            view.show_notice(NoticeKind::Error, err, cx);
                        }
                    }
                }
            });
        })
        .detach();
    }
}
