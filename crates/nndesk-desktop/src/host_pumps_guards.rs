//! 桌面内嵌被控端独立应用泵与会话守卫构造辅助（拆离自 `host_pumps_media_init.rs`）。
//!
//! @author kongweiguang

use super::*;

/// 为独立应用会话启动专属控制泵；普通桌面会话返回 `None`。
#[allow(clippy::too_many_arguments)]
pub(super) fn maybe_start_standalone_app_pump(
    standalone: bool,
    peer: &Arc<IrohPeerTransport>,
    record: &HostSessionRecord,
    deps: &HostRuntimeDeps,
    viewport_fit: Option<Arc<nndesk_infrastructure::HostViewportFitController>>,
    enc_cfg: EncoderConfig,
    abr_cfg: AbrConfig,
    relay_cap_policy_provider: &Arc<dyn Fn() -> RelayCapPolicy + Send + Sync>,
    local_clip_shelf: &Arc<VirtualClipboardShelf>,
    vclip_mount: &Arc<crate::virtual_clip_bridge::DesktopVirtualClipboardMount>,
    session_cancel: &CancellationToken,
) -> Option<app::AppPump> {
    standalone.then(|| {
        let shelf = local_clip_shelf.clone();
        let mount = vclip_mount.clone();
        app::AppPump::start(app::Start {
            peer: peer.clone(),
            record: record.clone(),
            orchestrator: Arc::clone(&deps.orchestrator),
            system: deps.system_control.clone(),
            viewport: viewport_fit,
            hardware: deps.prefer_hardware_encoder,
            vram: deps.prefer_vram_zero_copy,
            config: enc_cfg,
            abr: abr_cfg,
            relay_cap_policy_provider: Arc::clone(relay_cap_policy_provider),
            cancel: session_cancel.clone(),
            withdraw: Box::new(move || {
                mount.withdraw();
                shelf.clear_and_withdraw();
            }),
        })
    })
}

/// 构造会话级电源/视口守卫与动态文件访问边界守卫。
pub(super) fn build_session_power_and_file_guards(
    deps: &HostRuntimeDeps,
    record: &HostSessionRecord,
    config_root: Option<&std::path::Path>,
    viewport_fit: Option<&Arc<nndesk_infrastructure::HostViewportFitController>>,
    video_free: bool,
) -> (
    HostPowerSessionGuard,
    Arc<nndesk_infrastructure::HostFileAccessGuard>,
) {
    let mut inherit_viewport_fit = false;
    if !video_free
        && record.granted_mode == AccessMode::FullControl
        && let Some(vf) = viewport_fit
    {
        let _ = vf.on_session_reconnected();
        inherit_viewport_fit = vf.active_record_count() > 0;
    }
    let power_guard = HostPowerSessionGuard::new(Arc::clone(&deps.system_control))
        .with_input_lock_owner(format!("host-session:{}", record.session_id.0))
        .with_viewport_fit(viewport_fit.cloned());
    if inherit_viewport_fit {
        power_guard.mark_viewport_fit_touched();
    }
    let file_guard = Arc::new(
        (*crate::host_file_security::build_desktop_file_access_guard(
            config_root,
            &(deps.download_dir_resolver)(),
            record.auth_method,
            deps.allow_file_transfer.load(Ordering::Relaxed),
        ))
        .clone()
        .with_dynamic_assist_toggle(Arc::clone(&deps.allow_file_transfer)),
    );
    (power_guard, file_guard)
}
