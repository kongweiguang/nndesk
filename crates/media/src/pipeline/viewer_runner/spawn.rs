//! `ViewerMediaRunner` 的传统 `VideoDecoder` 与零拷贝 `SurfaceVideoDecoder` 启动构造器。
//!
//! 设计原因与约束：拆离自 `viewer_runner/mod.rs` 以保持单文件不超过 500 行；
//! 所有传统入口均通过 `CpuSurfaceDecoderAdapter` 汇入唯一的 `spawn_internal`，消除双份线程启动代码。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex, atomic::AtomicBool},
    thread,
};

use crossbeam_channel::bounded;
use nndesk_application::{AppError, ports::media::VideoDecoder};
use nndesk_domain::VideoCodecKind;

use super::{
    DecoderRebuilder, SharedViewerCounters, SurfaceDecoderRebuilder, ViewerLoopContext,
    ViewerMediaRunner, run_viewer_loop,
};
use crate::{
    codec::{
        CpuSurfaceDecoderAdapter, DecoderFactory, SurfaceVideoDecoder, annex_b::ParameterSetCache,
    },
    frame_pool::{AtomicLatestFrameSlot, DecodedSurface, FrameBufferPool},
    pipeline::{
        HighResTimerGuard, elevate_current_thread_priority,
        viewer_codec_switch::{
            CodecSwitchTracker, SharedCodecSwitchState, ViewerCommand, ViewerDecodeRuntime,
        },
        viewer_recovery::ViewerIdrRecoveryState,
    },
};

/// 将传统 `DecoderRebuilder` 封装为 `SurfaceDecoderRebuilder`（输出始终为 `DecodedSurface::CpuBgra`）。
fn wrap_cpu_rebuilder(mut rebuilder: DecoderRebuilder) -> SurfaceDecoderRebuilder {
    Box::new(move |codec: VideoCodecKind, prefer_hw: bool| {
        rebuilder(codec, prefer_hw).map(|decoder| {
            Box::new(CpuSurfaceDecoderAdapter(decoder)) as Box<dyn SurfaceVideoDecoder>
        })
    })
}

impl ViewerMediaRunner {
    /// 启动高优先级解码 OS 线程；连续解码失败 ≥3 次时默认通过 `DecoderFactory::create` 原地热重建解码器。
    pub fn spawn(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_with_rebuilder(
            decoder,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// 启动带自定义原地重建工厂的高优先级解码线程。
    pub fn spawn_with_rebuilder(
        decoder: Box<dyn VideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        let initial_prefer_hardware = decoder.is_hardware();
        Self::spawn_internal(
            Some(Box::new(CpuSurfaceDecoderAdapter(decoder))),
            initial_prefer_hardware,
            input_queue_depth,
            recycle_pool,
            wrap_cpu_rebuilder(rebuilder),
            false,
        )
    }

    /// 启动原生零拷贝 `SurfaceVideoDecoder` 解码线程，默认绑定 `latest_surface_slot` 零回读直出。
    pub fn spawn_surface(
        decoder: Box<dyn SurfaceVideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_surface_with_rebuilder(
            decoder,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| {
                DecoderFactory::create_surface(codec, prefer_hw).map(|(_, d)| d)
            }),
        )
    }

    /// 启动带自定义表面解码器重建工厂的零拷贝解码线程。
    pub fn spawn_surface_with_rebuilder(
        decoder: Box<dyn SurfaceVideoDecoder>,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: SurfaceDecoderRebuilder,
    ) -> Result<Self, AppError> {
        let initial_prefer_hardware = decoder.is_hardware();
        Self::spawn_internal(
            Some(decoder),
            initial_prefer_hardware,
            input_queue_depth,
            recycle_pool,
            rebuilder,
            true,
        )
    }

    /// 启动无初始解码器的懒启动解码线程：首个合法视频包到达后再按实际编码标准创建解码器。
    pub fn spawn_lazy(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_lazy_with_rebuilder(
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| DecoderFactory::create(codec, prefer_hw).map(|(_, d)| d)),
        )
    }

    /// 启动带自定义重建工厂的无初始解码器懒启动解码线程。
    pub fn spawn_lazy_with_rebuilder(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: DecoderRebuilder,
    ) -> Result<Self, AppError> {
        Self::spawn_internal(
            None,
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            wrap_cpu_rebuilder(rebuilder),
            false,
        )
    }

    /// 启动零拷贝表面懒启动解码线程：首个合法视频包到达后经 `DecoderFactory::create_surface` 创建解码器。
    pub fn spawn_lazy_surface(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
    ) -> Result<Self, AppError> {
        Self::spawn_lazy_surface_with_rebuilder(
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            Box::new(|codec, prefer_hw| {
                DecoderFactory::create_surface(codec, prefer_hw).map(|(_, d)| d)
            }),
        )
    }

    /// 启动带自定义重建工厂的零拷贝表面懒启动解码线程。
    pub fn spawn_lazy_surface_with_rebuilder(
        prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: SurfaceDecoderRebuilder,
    ) -> Result<Self, AppError> {
        Self::spawn_internal(
            None,
            prefer_hardware,
            input_queue_depth,
            recycle_pool,
            rebuilder,
            true,
        )
    }

    /// 统一启动解码线程：允许解码器延迟到首个匹配视频包到达时再创建。
    fn spawn_internal(
        decoder: Option<Box<dyn SurfaceVideoDecoder>>,
        initial_prefer_hardware: bool,
        input_queue_depth: usize,
        recycle_pool: Option<FrameBufferPool>,
        rebuilder: SurfaceDecoderRebuilder,
        surface_mode: bool,
    ) -> Result<Self, AppError> {
        let (input_tx, input_rx) = bounded::<ViewerCommand>(input_queue_depth.max(2));
        let latest_slot = Arc::new(AtomicLatestFrameSlot::new());
        let latest_surface_slot = Arc::new(AtomicLatestFrameSlot::<DecodedSurface>::new());
        let surface_slot_enabled = Arc::new(AtomicBool::new(surface_mode));
        let needs_idr = Arc::new(AtomicBool::new(false));
        let input_drop_flag = Arc::new(AtomicBool::new(false));
        let on_idr_needed = Arc::new(Mutex::new(None));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(SharedViewerCounters::new(initial_prefer_hardware));
        counters.record_installed_codec(decoder.as_ref().map(|decoder| decoder.kind()));
        let codec_switch_state = Arc::new(SharedCodecSwitchState::new());

        let ctx = ViewerLoopContext {
            input_rx,
            input_drop_flag: Arc::clone(&input_drop_flag),
            stop_flag: Arc::clone(&stop_flag),
            runtime: ViewerDecodeRuntime {
                decoder,
                initial_prefer_hardware,
                rebuilder,
                latest_slot: Arc::clone(&latest_slot),
                latest_surface_slot: Arc::clone(&latest_surface_slot),
                surface_slot_enabled: Arc::clone(&surface_slot_enabled),
                needs_idr: Arc::clone(&needs_idr),
                on_idr_needed: Arc::clone(&on_idr_needed),
                recycle_pool,
                counters: Arc::clone(&counters),
                codec_switch_state: Arc::clone(&codec_switch_state),
                param_cache: ParameterSetCache::new(),
                idr_guard: ViewerIdrRecoveryState::default(),
                switch_tracker: CodecSwitchTracker::default(),
                consecutive_errors: 0,
                consecutive_none_packets: 0,
                consecutive_none_idrs: 0,
                consecutive_hw_rebuilds: 0,
                last_presented_frame_seq: None,
                lossless_still_active: false,
                last_lossless_still_dims: None,
            },
        };
        let join_handle = thread::Builder::new()
            .name("nndesk-viewer-media".to_owned())
            .spawn(move || {
                #[cfg(windows)]
                let _com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let _timer_guard = HighResTimerGuard::acquire();
                elevate_current_thread_priority();
                run_viewer_loop(ctx);
            })
            .map_err(|err| AppError::Media(format!("启动主控端解码线程失败：{err}")))?;

        Ok(Self {
            input_tx,
            latest_slot,
            latest_surface_slot,
            surface_slot_enabled,
            needs_idr,
            input_drop_flag,
            on_idr_needed,
            stop_flag,
            counters,
            codec_switch_state,
            join_handle: Some(join_handle),
        })
    }
}
