//! 从属副屏宿主依赖抽象（`SubordinateHostOps`）与 `SessionPumpDeps` 默认实现。
//!
//! 设计原因：桌面内嵌被控端（`HostRuntimeDeps`）与无头系统服务（`SessionPumpDeps`）共享同一套
//! `SubordinateDisplayMap` 状态机、租约交接与恢复监听，仅在媒体编码器构造与运行时硬编准入
//! 采样上存在宿主差异；通过对象安全的 trait + 不透明 `PreparedSubordinateEncoder` 令牌隔离
//! 差异，避免给 `SubordinateDisplayMap` 引入泛型传播或使用 `#[async_trait]`。
//!
//! @author kongweiguang

use std::{any::Any, future::Future, pin::Pin, sync::Arc};

use nndesk_application::{AppError, CodecCapabilities, ports::media::EncoderConfig};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool, HostMediaConfig,
    HostMediaRunner,
};

use super::{
    SessionPumpDeps, prepare_host_media_encoder, spawn_prepared_host_media_runner,
    start_host_media_runner_with_meta,
};

/// 对象安全异步返回值别名，避免引入 `#[async_trait]` 宏。
pub type BoxedSubordinateFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Stage 1 预构造编码器的不透明托管令牌，仅由创建它的 `SubordinateHostOps` 实现拆箱使用。
pub struct PreparedSubordinateEncoder(Box<dyn Any + Send>);

impl PreparedSubordinateEncoder {
    /// 封装宿主特定的 Stage 1 预构造编码器句柄。
    pub fn new<T: Send + 'static>(inner: T) -> Self {
        Self(Box::new(inner))
    }

    /// 尝试还原宿主特定的 Stage 1 编码器句柄；跨实现混用时返回结构化内部错误而非 panic。
    pub fn downcast<T: Send + 'static>(self) -> Result<T, AppError> {
        self.0
            .downcast::<T>()
            .map(|boxed| *boxed)
            .map_err(|_| AppError::Internal("副屏预构造编码器句柄与宿主实现不匹配".to_owned()))
    }
}

/// 副屏媒体运行器启动后供状态机消费的最小元数据集合。
pub struct StartedSubordinateMedia {
    pub runner: HostMediaRunner,
    pub effective: EffectiveVideoFormat,
    pub encoder_config: EncoderConfig,
}

/// 桌面内嵌宿主与无头服务宿主共享 `SubordinateDisplayMap` 的最小能力边界。
pub trait SubordinateHostOps: Send + Sync + 'static {
    /// 读取本机编码能力（macOS 零拷贝采集协商使用）。
    fn host_capabilities(&self) -> CodecCapabilities;

    /// 将请求硬编偏好解析为当前时刻真实允许的硬编偏好；默认直通请求值。
    fn resolve_effective_prefer_hw(&self, requested_prefer_hw: bool) -> bool {
        requested_prefer_hw
    }

    /// Stage 1：在暂停旧 DXGI 采集租约前预构造候选编码器。
    fn prepare_encoder(
        &self,
        effective_prefer_hw: bool,
        request: EncoderSelectionRequest,
    ) -> BoxedSubordinateFuture<'_, Result<PreparedSubordinateEncoder, AppError>>;

    /// Stage 3：使用 Stage 1 预构造的编码器打开采集句柄并拉起 `HostMediaRunner`。
    fn spawn_prepared(
        &self,
        effective_prefer_hw: bool,
        prepared: PreparedSubordinateEncoder,
        media_config: HostMediaConfig,
        pool: FrameBufferPool,
    ) -> BoxedSubordinateFuture<'_, Result<StartedSubordinateMedia, AppError>>;

    /// 冷启动订阅路径：一次性选择编码器并拉起副屏 `HostMediaRunner`。
    fn start_with_meta(
        &self,
        effective_prefer_hw: bool,
        codec: VideoCodecKind,
        enc_cfg: EncoderConfig,
        peer_caps: CodecCapabilities,
        media_config: HostMediaConfig,
        pool: FrameBufferPool,
    ) -> BoxedSubordinateFuture<'_, Result<StartedSubordinateMedia, AppError>>;
}

fn deps_with_effective_hw(deps: &SessionPumpDeps, effective_hw: bool) -> SessionPumpDeps {
    let mut effective_deps = deps.clone();
    effective_deps.prefer_hardware_encoder = effective_hw;
    effective_deps.prefer_vram_zero_copy = effective_deps.prefer_vram_zero_copy && effective_hw;
    effective_deps
}

impl SubordinateHostOps for SessionPumpDeps {
    fn host_capabilities(&self) -> CodecCapabilities {
        self.orchestrator.host_capabilities()
    }

    fn prepare_encoder(
        &self,
        effective_prefer_hw: bool,
        request: EncoderSelectionRequest,
    ) -> BoxedSubordinateFuture<'_, Result<PreparedSubordinateEncoder, AppError>> {
        let effective_deps = deps_with_effective_hw(self, effective_prefer_hw);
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
        let effective_deps = deps_with_effective_hw(self, effective_prefer_hw);
        Box::pin(async move {
            let prepared = prepared.downcast()?;
            let started =
                spawn_prepared_host_media_runner(&effective_deps, prepared, media_config, pool)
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
        let effective_deps = deps_with_effective_hw(self, effective_prefer_hw);
        Box::pin(async move {
            let started = start_host_media_runner_with_meta(
                &effective_deps,
                codec,
                enc_cfg,
                media_config,
                pool,
                &peer_caps,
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

/// 将 `SessionPumpDeps` 包装为对象安全的副屏宿主依赖句柄。
pub(super) fn ops_from_session_deps(deps: &SessionPumpDeps) -> Arc<dyn SubordinateHostOps> {
    Arc::new(deps.clone())
}
