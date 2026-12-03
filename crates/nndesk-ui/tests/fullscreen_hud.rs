//! 独占全屏顶部悬浮栏状态机测试：验证 2500ms 初始展开、悬停/固定/菜单保活与代次防旧回调。
//!
//! @author kongweiguang

use nndesk_ui::{FULLSCREEN_INITIAL_REVEAL_DURATION, FullscreenHudState};

#[test]
fn entering_fullscreen_reveals_then_hides_on_matching_generation_timeout() {
    assert_eq!(FULLSCREEN_INITIAL_REVEAL_DURATION.as_millis(), 2500);

    let mut hud = FullscreenHudState::default();
    assert!(!hud.is_active());
    assert!(!hud.is_revealed());

    let gen1 = hud.set_active(true);
    assert_eq!(gen1, 1);
    assert!(hud.is_active());
    assert!(hud.is_revealed());

    // 匹配代次触发 2500ms 超时后自动淡出收起
    assert!(hud.on_initial_reveal_timeout(gen1));
    assert!(hud.is_active());
    assert!(!hud.is_revealed());

    // 重复回调保持幂等
    assert!(!hud.on_initial_reveal_timeout(gen1));
}

#[test]
fn stale_generation_timeout_never_hides_newer_fullscreen_session() {
    let mut hud = FullscreenHudState::default();
    let gen1 = hud.set_active(true);
    let gen2 = hud.set_active(false);
    let gen3 = hud.set_active(true);

    assert!(gen1 < gen2 && gen2 < gen3);
    assert!(hud.is_revealed());

    // 迟到的旧代次回调必须被彻底丢弃，不能把新一轮全屏的顶部浮条提前收起
    assert!(!hud.on_initial_reveal_timeout(gen1));
    assert!(!hud.on_initial_reveal_timeout(gen2));
    assert!(hud.is_revealed());

    // 仅当前代次到期才允许收起
    assert!(hud.on_initial_reveal_timeout(gen3));
    assert!(!hud.is_revealed());
}

#[test]
fn hover_pin_and_open_menu_each_keep_fullscreen_hud_revealed() {
    let mut hud = FullscreenHudState::default();
    let generation = hud.set_active(true);
    assert!(hud.on_initial_reveal_timeout(generation));
    assert!(!hud.is_revealed());

    // 鼠标悬停触发常驻，离开后自动收起
    assert!(hud.set_hovered(true));
    assert!(hud.is_revealed());
    assert!(hud.set_hovered(false));
    assert!(!hud.is_revealed());

    // 固定后即使移出鼠标也常驻
    assert!(hud.toggle_pinned());
    assert!(hud.is_revealed());
    assert!(!hud.toggle_pinned());
    assert!(!hud.is_revealed());

    // 控制中心展开期间常驻，关闭后立即收起
    hud.set_menu_open(true);
    assert!(hud.is_revealed());
    hud.set_menu_open(false);
    assert!(!hud.is_revealed());
}

#[test]
fn sync_with_window_fullscreen_reconciles_external_os_transitions() {
    let mut hud = FullscreenHudState::default();

    // 窗口未变时幂等返回 None
    assert_eq!(hud.sync_with_window_fullscreen(false), None);

    // 外部系统快捷键触发进入全屏：自动切换并进入初始展开，返回新代次
    let gen_enter = hud
        .sync_with_window_fullscreen(true)
        .expect("进入全屏应返回新代次");
    assert!(hud.is_active());
    assert!(hud.is_revealed());
    assert_eq!(hud.sync_with_window_fullscreen(true), None);

    // 外部 OS 退出全屏：立即退出全屏 HUD 并递增代次，使旧代次定时器失效
    let gen_exit = hud
        .sync_with_window_fullscreen(false)
        .expect("退出全屏应返回新代次");
    assert!(gen_exit > gen_enter);
    assert!(!hud.is_active());
    assert!(!hud.is_revealed());
    assert!(!hud.on_initial_reveal_timeout(gen_enter));
}

#[test]
fn hide_trigger_strip_hides_collapsed_bar_while_preserving_hover_reveal() {
    let mut hud = FullscreenHudState::default();
    assert!(!hud.is_trigger_strip_hidden());
    assert!(!hud.should_render_trigger_strip());

    let gen1 = hud.set_active(true);
    // 初始展开期不绘制折叠触发条
    assert!(!hud.should_render_trigger_strip());
    assert!(hud.on_initial_reveal_timeout(gen1));
    // 默认收起后显示 4px 顶部细触发条
    assert!(hud.should_render_trigger_strip());

    // 开启「全屏状态隐藏悬浮条」后不再绘制可见细触发条
    assert!(hud.toggle_hide_trigger_strip());
    assert!(hud.is_trigger_strip_hidden());
    assert!(!hud.should_render_trigger_strip());

    // 悬停顶边依然能正常唤出完整悬浮栏
    assert!(hud.set_hovered(true));
    assert!(hud.is_revealed());
    assert!(!hud.should_render_trigger_strip());
    assert!(hud.set_hovered(false));
    assert!(!hud.is_revealed());
    assert!(!hud.should_render_trigger_strip());

    // 退出并重新进入全屏后用户隐藏偏好不丢失
    let _ = hud.set_active(false);
    let gen2 = hud.set_active(true);
    assert!(hud.is_trigger_strip_hidden());
    assert!(hud.on_initial_reveal_timeout(gen2));
    assert!(!hud.should_render_trigger_strip());

    hud.set_hide_trigger_strip(false);
    assert!(hud.should_render_trigger_strip());
}
