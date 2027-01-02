//! 桌面内嵌被控端 WebRTC 升级槽薄适配：100% 复用 `nndesk_host_runtime::host_ext_handlers::WebRtcSessionSlot`，
//! 彻底消除双份 `WebRtcSessionSlot` 与无界通道风险（B02）。
//!
//! @author kongweiguang

#[path = "host_ext_ops.rs"]
mod ext_ops;

pub(crate) use ext_ops::{
    spawn_icons, spawn_list_apps_catalog_v2_op, spawn_list_standalone_apps_op,
    spawn_mobile_viewport_fit_op,
};

use std::sync::{Arc, Mutex};

use nndesk_application::tools::VirtualClipboardShelf;
pub use nndesk_host_runtime::host_ext_handlers::WebRtcSessionSlot;
use nndesk_host_runtime::host_ext_handlers::{GenericWebRtcOfferDeps, WebRtcBulkSpawner};
use nndesk_infrastructure::HostFileAccessGuard;
use nndesk_media::HostMediaRunner;
use nndesk_protocol::WebRtcSignalKind;
use nndesk_transport::{DisplayIdrNeededCallback, IrohPeerTransport};
use tokio_util::sync::CancellationToken;

use crate::{
    host_bulk::{BulkStreamTaskCtx, handle_bulk_stream},
    host_pumps::subordinate::SubordinateDisplayMap,
    host_service::HostRuntimeDeps,
};

/// 桌面内嵌被控端 `WebRtcSignal` 派发入口，将桌面 `BulkStreamTaskCtx` 适配到统一 `WebRtcSessionSlot`。
pub(crate) fn handle_desktop_webrtc_signal(
    slot: &WebRtcSessionSlot,
    kind: WebRtcSignalKind,
    payload: String,
    deps: WebRtcOfferDeps,
) {
    let primary_idr = Arc::clone(&deps.primary_runner);
    let sub_idr = deps.subordinate_runners.clone();
    let on_idr: DisplayIdrNeededCallback = Arc::new(move |display_id| {
        let hit_sub = sub_idr.request_idr_for(display_id);
        if !hit_sub
            && let Some(runner) = primary_idr
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
        {
            runner.request_idr();
        }
    });
    let primary_fallback = Arc::clone(&deps.primary_runner);
    let sub_fallback = deps.subordinate_runners.clone();
    let on_fallback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Some(runner) = primary_fallback
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            runner.request_idr();
        }
        sub_fallback.request_idr_all();
    });
    let host_deps = deps.host_deps;
    let session_id = deps.session_id;
    let drop_resolver = deps.drop_target_resolver;
    let file_guard = deps.file_guard;
    let local_clip_shelf = deps.local_clip_shelf;
    let granted_mode = deps.granted_mode;
    let spawn_bulk: WebRtcBulkSpawner = Arc::new(move |kind, adapter, cancel| {
        let orch_webrtc = Arc::clone(&host_deps.orchestrator);
        let bulk_ctx = BulkStreamTaskCtx {
            file_transfer: Arc::clone(&host_deps.file_transfer),
            download_dir: (host_deps.download_dir_resolver)(),
            drop_target_resolver: drop_resolver.clone(),
            allow_file_transfer: host_deps
                .allow_file_transfer
                .load(std::sync::atomic::Ordering::Relaxed),
            file_guard: Some(Arc::clone(&file_guard)),
            local_clip_shelf: Some(Arc::clone(&local_clip_shelf)),
            terminal_port: host_deps.terminal_port.clone(),
            granted_mode,
            peer_supports_resolved_path: Some(Arc::new(move || {
                orch_webrtc
                    .peer_capabilities_ext(session_id)
                    .is_some_and(|c| c.supports(nndesk_protocol::FEAT_TRANSFER_RESOLVED_PATH))
            })),
            cancel,
        };
        tokio::spawn(async move {
            handle_bulk_stream(kind, adapter, bulk_ctx).await;
        });
    });
    slot.handle_signal_generic(
        kind,
        payload,
        GenericWebRtcOfferDeps {
            peer: deps.peer,
            session_id,
            on_idr,
            on_fallback_to_relay: on_fallback,
            spawn_bulk,
            cancel: deps.cancel,
        },
    );
}

/// 接受浏览器 WebRTC `Offer` 时所需的桌面被控端会话依赖包。
pub(crate) struct WebRtcOfferDeps {
    pub peer: Arc<IrohPeerTransport>,
    pub session_id: nndesk_domain::SessionId,
    pub host_deps: HostRuntimeDeps,
    pub drop_target_resolver: Option<crate::host_bulk::DropTargetDirResolver>,
    pub file_guard: Arc<HostFileAccessGuard>,
    pub local_clip_shelf: Arc<VirtualClipboardShelf>,
    pub primary_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub subordinate_runners: SubordinateDisplayMap,
    pub granted_mode: nndesk_domain::AccessMode,
    pub cancel: CancellationToken,
}
