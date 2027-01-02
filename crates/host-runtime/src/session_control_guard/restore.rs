//! 无头被控端会话退出时按原子脏标记有界恢复宿主机安全交互态（`session_control_guard` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nndesk_application::{
    SECURITY_RESOURCE_INPUT_LOCK, SECURITY_RESOURCE_PRIVACY_SCREEN,
    clear_security_resource_ownership, ports::system::HostPowerControlPort,
    revoke_security_commands_for_owner, security_resource_has_owner, security_resource_owned_by,
    security_resource_recovery_pending_for_owner,
};
use tracing::warn;

use super::SessionControlState;

const CONTROL_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

/// 按本会话原子脏标记在阻塞线程池中有界恢复宿主机安全交互态。
pub(crate) async fn restore_system_control_bounded(
    control: Arc<dyn HostPowerControlPort>,
    state: Arc<SessionControlState>,
    active_client_exit: bool,
) {
    let revoked = revoke_security_commands_for_owner(&state.input_lock_owner);
    if revoked > 0 {
        warn!(
            owner = %state.input_lock_owner,
            revoked,
            "会话断线已撤销待决隐私屏/物理输入锁命令凭证"
        );
    }
    let owner = state.input_lock_owner.clone();
    let privacy_owned_by_self =
        security_resource_owned_by(&owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    let privacy_owned_by_other =
        security_resource_has_owner(SECURITY_RESOURCE_PRIVACY_SCREEN) && !privacy_owned_by_self;
    if privacy_owned_by_other {
        // 隐私屏为进程级单例，已被新会话接管时旧会话释放不得发送 Off 覆盖新状态。
        state.privacy_screen_active.store(false, Ordering::SeqCst);
        clear_security_resource_ownership(&owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
    }
    let restore_privacy = !privacy_owned_by_other
        && (state.privacy_screen_active.load(Ordering::SeqCst)
            || privacy_owned_by_self
            || security_resource_recovery_pending_for_owner(
                &owner,
                SECURITY_RESOURCE_PRIVACY_SCREEN,
            ));
    let restore_audio_enabled = state
        .restore_host_audio_on_disconnect
        .load(Ordering::SeqCst);
    // 原子领取音频脏标记，失败时放回；成功时不覆盖清理期间新产生的脏标记。
    let host_muted_touched = state.host_muted_touched.swap(false, Ordering::SeqCst);
    let restore_audio = host_muted_touched && restore_audio_enabled;
    let discard_audio = host_muted_touched && !restore_audio_enabled;
    let input_owned_by_self = security_resource_owned_by(&owner, SECURITY_RESOURCE_INPUT_LOCK);
    let input_owned_by_other =
        security_resource_has_owner(SECURITY_RESOURCE_INPUT_LOCK) && !input_owned_by_self;
    let still_owner_in_service = control.input_lock_held_for_owner(&owner);
    let input_recovery_self =
        security_resource_recovery_pending_for_owner(&owner, SECURITY_RESOURCE_INPUT_LOCK)
            || control.input_lock_recovery_pending_for_owner(&owner);
    let unlock_input = if input_owned_by_other && !still_owner_in_service && !input_recovery_self {
        // 物理锁归属也已由新会话接管：旧会话不再发送解锁，避免误触新会话责任。
        state.input_locked_active.store(false, Ordering::SeqCst);
        false
    } else {
        state.input_locked_active.load(Ordering::SeqCst)
            || input_owned_by_self
            || input_recovery_self
            || still_owner_in_service
    };
    let restore_display = state.display_mode_modified.swap(false, Ordering::SeqCst);
    let restore_viewport = state.viewport_fit_touched.swap(false, Ordering::SeqCst);

    if !restore_privacy
        && !restore_audio
        && !discard_audio
        && !unlock_input
        && !restore_display
        && !restore_viewport
    {
        return;
    }

    let task = tokio::task::spawn_blocking(move || {
        if unlock_input {
            match control.set_input_locked_for_owner(false, &owner) {
                Ok(()) => {
                    if !control.input_lock_recovery_pending_for_owner(&owner) {
                        state.input_locked_active.store(false, Ordering::SeqCst);
                        clear_security_resource_ownership(&owner, SECURITY_RESOURCE_INPUT_LOCK);
                    }
                }
                Err(err) => {
                    state.input_locked_active.store(true, Ordering::SeqCst);
                    warn!("会话退出释放物理输入锁失败，保留待重试标记：{err}");
                }
            }
        }
        if restore_privacy {
            match control.release_privacy_for_owner(&owner) {
                Ok(()) => {
                    state.privacy_screen_active.store(false, Ordering::SeqCst);
                    clear_security_resource_ownership(&owner, SECURITY_RESOURCE_PRIVACY_SCREEN);
                }
                Err(err) => {
                    state.privacy_screen_active.store(true, Ordering::SeqCst);
                    warn!("会话退出恢复防窥模式失败，保留待重试标记：{err}");
                }
            }
        }
        if restore_audio {
            match control.restore_host_audio_state() {
                Ok(()) => {
                    // 恢复期间的新静音请求已重新置脏，旧结果不得覆盖它。
                    if !state.host_muted_touched.load(Ordering::SeqCst) {
                        state.host_audio_muted.store(false, Ordering::SeqCst);
                    }
                }
                Err(err) => {
                    state.host_muted_touched.store(true, Ordering::SeqCst);
                    warn!("会话退出恢复宿主机音频静音状态失败，保留待重试标记：{err}");
                }
            }
        }
        if discard_audio {
            match control.discard_saved_audio_state() {
                Ok(()) => {
                    // 仅丢弃恢复基线，不改写设备真实静音态。
                }
                Err(err) => {
                    state.host_muted_touched.store(true, Ordering::SeqCst);
                    warn!("会话退出放弃宿主机音频恢复基线失败，保留待重试标记：{err}");
                }
            }
        }
        if restore_display {
            let _ = control.restore_display_settings();
        }
        if restore_viewport {
            if let Some(ref vf) = state.viewport_fit {
                let _ = vf.on_session_disconnected(active_client_exit, None);
            } else if active_client_exit {
                let _ =
                    control.apply_mobile_viewport_fit(nndesk_protocol::MobileViewportFitParams {
                        force_restore_all: true,
                        ..Default::default()
                    });
            }
        }
    });
    match tokio::time::timeout(CONTROL_CLEANUP_TIMEOUT, task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("会话退出恢复系统安全控制任务异常：{err}"),
        Err(_) => warn!("会话退出恢复系统安全控制超时（3s）"),
    }
}
