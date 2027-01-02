//! 桌面内嵌被控端对统一 `nndesk-host-runtime::session_pumps::subordinate::SubordinateDisplayMap`
//! 的薄适配层，仅提供 `HostRuntimeDeps` 到 `SubordinateHostOps` 的桥接与 `aux` 泵重导出。
//!
//! 设计原因：原先本文件（2,680 行）与无头 `session_pumps_subordinate` 几乎逐行重复；
//! 收敛到统一核心后，所有多屏锁序、租约交接、代次围栏与编码器恢复只保留唯一真值实现。
//!
//! @author kongweiguang

#[path = "host_pumps_aux.rs"]
mod aux;

pub(super) use aux::{
    AbrLoopArgs, ClipboardTxArgs, DatagramRxArgs, spawn_abr_loop_task, spawn_audio_tx_task,
    spawn_clipboard_tx_task, spawn_cursor_publisher, spawn_datagram_rx_task,
    spawn_primary_video_bridge,
};

use std::{
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex},
};

use nndesk_application::{AppError, CodecCapabilities, ports::media::EncoderConfig};
use nndesk_domain::VideoCodecKind;
use nndesk_host_runtime::session_pumps::subordinate::{
    BoxedSubordinateFuture, PreparedSubordinateEncoder, StartedSubordinateMedia,
    SubordinateDisplayMap as CoreSubordinateDisplayMap, SubordinateHostOps,
};
pub(crate) use nndesk_host_runtime::session_pumps::subordinate::{
    NoopInputInjector, SubscribeDisplayRequest, SyncSubordinatesRequest,
};
use nndesk_media::{EncoderSelectionRequest, FrameBufferPool, HostMediaConfig, HostMediaRunner};
use nndesk_transport::IrohPeerTransport;
use tokio_util::sync::CancellationToken;

use crate::host_service::{
    HostRuntimeDeps, deps_with_effective_hardware_encoder, prepare_host_media_encoder,
    resolve_runtime_hardware_encoder_preference, spawn_prepared_host_media_runner,
    start_host_media_runner_with_meta,
};

/// 桌面内嵌被控端 `HostRuntimeDeps` 适配器，保持运行时硬件编码护盾快照准入语义不变。
struct DesktopSubordinateOps(HostRuntimeDeps);

impl SubordinateHostOps for DesktopSubordinateOps {
    fn host_capabilities(&self) -> CodecCapabilities {
        self.0.orchestrator.host_capabilities()
    }

    fn resolve_effective_prefer_hw(&self, requested_prefer_hw: bool) -> bool {
        resolve_runtime_hardware_encoder_preference(
            requested_prefer_hw,
            self.0.encoder_override.is_some(),
        )
    }

    fn prepare_encoder(
        &self,
        effective_prefer_hw: bool,
        request: EncoderSelectionRequest,
    ) -> BoxedSubordinateFuture<'_, Result<PreparedSubordinateEncoder, AppError>> {
        let effective_deps = deps_with_effective_hardware_encoder(&self.0, effective_prefer_hw);
        Box::pin(async move {
            let prepared = prepare_host_media_encoder(&effective_deps, request, false).await?;
            Ok(PreparedSubordinateEncoder::new(prepared))
        })
    }

    fn spawn_prepared(
        &self,
        effective_prefer_hw: bool,
        prepared: PreparedSubordinateEncoder,
        media_config: HostMediaConfig,
        pool: FrameBufferPool,
    ) -> BoxedSubordinateFuture<'_, Result<StartedSubordinateMedia, AppError>> {
        let effective_deps = deps_with_effective_hardware_encoder(&self.0, effective_prefer_hw);
        Box::pin(async move {
            let prepared = prepared.downcast()?;
            let started = spawn_prepared_host_media_runner(
                &effective_deps,
                prepared,
                media_config,
                pool,
                false,
            )
            .await?;
            Ok(StartedSubordinateMedia {
                runner: started.runner,
                effective: started.effective,
                encoder_config: started.encoder_config,
            })
        })
    }

    fn start_with_meta(
        &self,
        effective_prefer_hw: bool,
        codec: VideoCodecKind,
        enc_cfg: EncoderConfig,
        peer_caps: CodecCapabilities,
        media_config: HostMediaConfig,
        pool: FrameBufferPool,
    ) -> BoxedSubordinateFuture<'_, Result<StartedSubordinateMedia, AppError>> {
        let effective_deps = deps_with_effective_hardware_encoder(&self.0, effective_prefer_hw);
        Box::pin(async move {
            let started = start_host_media_runner_with_meta(
                &effective_deps,
                codec,
                enc_cfg,
                &peer_caps,
                media_config,
                pool,
                false,
            )
            .await?;
            Ok(StartedSubordinateMedia {
                runner: started.runner,
                effective: started.effective,
                encoder_config: started.encoder_config,
            })
        })
    }
}

/// 桌面内嵌被控端从属副屏映射表薄包装；其余方法经 `Deref` 直达统一 `nndesk-host-runtime` 实现。
#[derive(Clone)]
pub(crate) struct SubordinateDisplayMap(pub(crate) CoreSubordinateDisplayMap);

impl Deref for SubordinateDisplayMap {
    type Target = CoreSubordinateDisplayMap;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SubordinateDisplayMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl SubordinateDisplayMap {
    /// 创建绑定主屏运行器槽位与连接总预算配置的统一副屏映射表。
    pub(crate) fn new(
        primary: Arc<Mutex<Option<HostMediaRunner>>>,
        total: Arc<Mutex<EncoderConfig>>,
    ) -> Self {
        Self(CoreSubordinateDisplayMap::new(primary, total))
    }

    /// 通过桌面 `HostRuntimeDeps` 适配器向统一核心发起副屏订阅。
    pub(crate) async fn subscribe_display(
        &self,
        deps: &HostRuntimeDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SubscribeDisplayRequest<'_>,
    ) -> Result<(), AppError> {
        let ops: Arc<dyn SubordinateHostOps> = Arc::new(DesktopSubordinateOps(deps.clone()));
        self.0
            .subscribe_display_with_ops(ops, peer, session_cancel, req)
            .await
    }

    /// 通过桌面 `HostRuntimeDeps` 适配器向统一核心发起全量副屏同步。
    pub(crate) async fn sync_all_runners(
        &self,
        deps: &HostRuntimeDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
        req: SyncSubordinatesRequest<'_>,
    ) {
        let ops: Arc<dyn SubordinateHostOps> = Arc::new(DesktopSubordinateOps(deps.clone()));
        self.0
            .sync_all_runners_with_ops(ops, peer, session_cancel, req)
            .await
    }
}
