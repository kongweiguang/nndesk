//! 端口映射居中弹框规则卡片渲染与异步新增/启停/移除提交逻辑。
//!
//! 拆离自 `port_forward_drawer.rs` 以保持单文件 `<500` 行高内聚，支持自定义规则名称与一键复制本地入口地址。
//!
//! @author kongweiguang

use std::sync::Arc;

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString,
    assets::IconName,
    component::{
        Disableable as _, Icon, Sizable as _,
        button::{Button, ButtonVariants as _},
        switch::Switch,
    },
    div,
    prelude::*,
    px,
};
use nndesk_proto::DeviceId;
use uuid::Uuid;

use crate::{
    bridge::PortForwardRuleView,
    console::{MainConsoleView, NoticeKind},
    theme::{
        ThemeTokens,
        ui_surface::{panel_card, soft_tag, status_dot},
    },
};

pub use crate::console::port_forward_rules::{
    LocalPortConflictAdvice, evaluate_local_port_conflict, evaluate_port_conflict_with,
    evaluate_session_port_conflict, resolve_port_forward_add_feedback,
    resolve_port_forward_toggle_feedback,
};

/// 复用 `MainConsoleView::pf_conflict_cache` 避免渲染热路径每帧执行 `TcpListener::bind`。
pub(super) fn resolve_cached_port_conflict(
    view: &MainConsoleView,
    local_raw: &str,
) -> Option<LocalPortConflictAdvice> {
    let rules_sig: u64 =
        view.port_forward_rules
            .iter()
            .fold(view.port_forward_rules.len() as u64, |acc, item| {
                acc.wrapping_mul(31)
                    .wrapping_add(u64::from(item.rule.bind_port))
                    .wrapping_mul(3)
                    .wrapping_add(u64::from(item.rule.enabled))
            });
    let mut cache = view.pf_conflict_cache.borrow_mut();
    if let Some((cached_raw, cached_sig, advice)) = cache.as_ref()
        && cached_raw == local_raw
        && *cached_sig == rules_sig
    {
        advice.clone()
    } else {
        let next = evaluate_local_port_conflict(local_raw, view.bridge.as_ref());
        *cache = Some((local_raw.to_owned(), rules_sig, next.clone()));
        next
    }
}

/// 渲染单条端口映射规则卡片：展示状态点、`rule.name`、内网跳板标记、等宽地址、`复制地址` 按钮、`Switch` 启停与删除按钮。
pub(super) fn render_rule_card(
    item: &PortForwardRuleView,
    target_device_id: Option<DeviceId>,
    busy: bool,
    theme: ThemeTokens,
    cx: &mut Context<MainConsoleView>,
) -> AnyElement {
    let rule = &item.rule;
    let rule_id = rule.id;
    let active = rule.enabled && item.active_local_addr.is_some();
    let local_display = item
        .active_local_addr
        .clone()
        .unwrap_or_else(|| format!("{}:{}", rule.bind_host, rule.bind_port));
    let local_for_copy = local_display.clone();
    let remote_display = format!("{}:{}", rule.target_host, rule.target_port);
    let is_jump =
        rule.target_host != "127.0.0.1" && !rule.target_host.eq_ignore_ascii_case("localhost");
    let status_text = if active {
        crate::i18n::t("console.port_forward.status_running")
    } else {
        crate::i18n::t("console.port_forward.status_stopped")
    };
    let display_name = if rule.name.trim().is_empty() {
        format!("TCP :{} → {}", rule.bind_port, remote_display)
    } else {
        rule.name.clone()
    };

    panel_card(theme)
        .id(SharedString::from(format!("pf-rule-card-{rule_id}")))
        .p(px(12.0))
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(status_dot(theme, active))
                        .child(
                            div()
                                .text_size(theme.text_sm)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .truncate()
                                .child(display_name),
                        )
                        .when(is_jump, |left| {
                            left.child(soft_tag(
                                theme,
                                crate::i18n::t("console.port_forward.lan_jump_tag"),
                            ))
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.text_xs)
                                .text_color(if active {
                                    theme.success_text
                                } else {
                                    theme.muted
                                })
                                .child(status_text),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Button::new(SharedString::from(format!("pf-rule-copy-{rule_id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .label(crate::i18n::t("console.port_forward.copy_addr"))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.copy_text(
                                        &local_for_copy,
                                        crate::i18n::tf(
                                            "console.port_forward.copied_addr",
                                            &[("addr", &local_for_copy)],
                                        ),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Switch::new(SharedString::from(format!("pf-rule-switch-{rule_id}")))
                                .checked(rule.enabled)
                                .disabled(busy)
                                .on_click(cx.listener(move |view, checked: &bool, _, cx| {
                                    let Some(device_id) = target_device_id else {
                                        view.show_notice(
                                            NoticeKind::Error,
                                            crate::i18n::t(
                                                "console.port_forward.select_device_operate",
                                            ),
                                            cx,
                                        );
                                        return;
                                    };
                                    view.toggle_port_forward_rule_async(
                                        device_id, rule_id, *checked, cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("pf-rule-delete-{rule_id}")))
                                .ghost()
                                .xsmall()
                                .disabled(busy)
                                .icon(IconName::Trash)
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.remove_port_forward_rule_async(
                                        target_device_id,
                                        rule_id,
                                        cx,
                                    );
                                })),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .font_family(ThemeTokens::mono_font_family())
                .text_size(theme.text_xs)
                .text_color(theme.muted)
                .child(local_display)
                .child(
                    Icon::new(IconName::ArrowRight)
                        .size(px(12.0))
                        .text_color(theme.subtle),
                )
                .child(div().truncate().child(remote_display)),
        )
        .into_any_element()
}

/// 校验并异步提交新增命名端口映射表单，避免远端按需建链阻塞 GPUI 主线程。
pub(crate) fn submit_add_port_forward(
    view: &mut MainConsoleView,
    target_device_id: Option<DeviceId>,
    window: &mut gpui_kit::Window,
    cx: &mut Context<MainConsoleView>,
) {
    if view.port_forward_busy {
        return;
    }
    let Some(device_id) = target_device_id else {
        view.port_forward_error =
            Some(crate::i18n::t("console.port_forward.select_device_add").to_owned());
        cx.notify();
        return;
    };
    let name_raw = view.pf_rule_name_input.read(cx).value().trim().to_owned();
    let local_raw = view.pf_local_port_input.read(cx).value().trim().to_owned();
    let host_raw = view.pf_remote_host_input.read(cx).value().trim().to_owned();
    let remote_raw = view.pf_remote_port_input.read(cx).value().trim().to_owned();

    let Ok(local_port) = local_raw.parse::<u16>() else {
        view.port_forward_error =
            Some(crate::i18n::t("console.port_forward.err_local_port_invalid").to_owned());
        cx.notify();
        return;
    };
    if local_port == 0 {
        view.port_forward_error =
            Some(crate::i18n::t("console.port_forward.err_local_port_zero").to_owned());
        cx.notify();
        return;
    }
    let remote_host = if host_raw.is_empty() {
        "127.0.0.1".to_owned()
    } else {
        host_raw
    };
    let Ok(remote_port) = remote_raw.parse::<u16>() else {
        view.port_forward_error =
            Some(crate::i18n::t("console.port_forward.err_remote_port_invalid").to_owned());
        cx.notify();
        return;
    };
    if remote_port == 0 {
        view.port_forward_error =
            Some(crate::i18n::t("console.port_forward.err_remote_port_zero").to_owned());
        cx.notify();
        return;
    }
    let optional_name = (!name_raw.is_empty()).then_some(name_raw);

    view.port_forward_busy = true;
    view.port_forward_error = None;
    cx.notify();

    let bridge = Arc::clone(&view.bridge);
    cx.spawn_in(window, async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                let created = bridge.add_port_forward_rule_named(
                    device_id,
                    optional_name,
                    local_port,
                    remote_host,
                    remote_port,
                )?;
                let rules = bridge.port_forward_rules_for(device_id);
                Ok::<_, String>((created, rules))
            })
            .await;
        let _ = this.update_in(cx, |view, window, cx| {
            view.port_forward_busy = false;
            match result {
                Ok((created, rules)) => {
                    view.port_forward_rules = rules;
                    view.port_forward_error = None;
                    view.pf_rule_name_input.update(cx, |state, cx| {
                        state.set_value(String::new(), window, cx);
                    });
                    view.pf_local_port_input.update(cx, |state, cx| {
                        state.set_value(String::new(), window, cx);
                    });
                    view.pf_remote_port_input.update(cx, |state, cx| {
                        state.set_value(String::new(), window, cx);
                    });
                    let (kind, msg) = resolve_port_forward_add_feedback(&created);
                    view.show_notice(kind, msg, cx);
                }
                Err(err) => {
                    view.port_forward_error = Some(err);
                    cx.notify();
                }
            }
        });
    })
    .detach();
}

impl MainConsoleView {
    /// 在后台线程启停指定端口映射规则，按桥接返回的真实监听态弹出诚实提示。
    pub(crate) fn toggle_port_forward_rule_async(
        &mut self,
        device_id: DeviceId,
        rule_id: Uuid,
        next_enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let updated =
                        bridge.toggle_port_forward_rule(device_id, rule_id, next_enabled)?;
                    let rules = bridge.port_forward_rules_for(device_id);
                    Ok::<_, String>((updated, rules))
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok((updated, rules)) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        let (kind, msg) =
                            resolve_port_forward_toggle_feedback(&updated, next_enabled);
                        view.show_notice(kind, msg, cx);
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// 在后台线程移除指定端口映射规则。
    pub(crate) fn remove_port_forward_rule_async(
        &mut self,
        device_id: Option<DeviceId>,
        rule_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        if self.port_forward_busy {
            return;
        }
        self.port_forward_busy = true;
        cx.notify();
        let bridge = Arc::clone(&self.bridge);
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    bridge.remove_port_forward_rule(rule_id)?;
                    Ok::<_, String>(match device_id {
                        Some(id) => bridge.port_forward_rules_for(id),
                        None => bridge.port_forward_rules(),
                    })
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.port_forward_busy = false;
                match res {
                    Ok(rules) => {
                        view.port_forward_rules = rules;
                        view.port_forward_error = None;
                        view.show_notice(
                            NoticeKind::Info,
                            crate::i18n::t("console.port_forward.removed_notice"),
                            cx,
                        );
                    }
                    Err(err) => {
                        view.port_forward_error = Some(err.clone());
                        view.show_notice(NoticeKind::Error, err, cx);
                    }
                }
            });
        })
        .detach();
    }
}
