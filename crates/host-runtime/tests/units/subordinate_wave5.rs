//! 无头被控端 Wave 5 副屏注册屏障与权威主屏份额回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nndesk_media::{
    CodecBackendKind, EffectiveVideoFormat, EncoderBackendChoice, EncoderFailureKind,
    EncoderSelectionOverride, EncoderSelectionRequest, HostEncoderFailure, HostMediaConfig,
    HostMediaRunner, plan_encoder_candidates,
};
use nndesk_net::{
    EndpointConfig, IrohPeerTransport, IrohTransportEndpoint, PeerTransport, TransportEndpoint,
};
use nndesk_proto::{
    AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, StreamProfile, VideoCodecKind,
};
use nndesk_session_core::{
    AppError, CodecCapabilities, DefaultHostAuthVerifier, FileTransferService,
    HostPlatformCapabilities, HostSessionConfig, HostSessionOrchestrator, RemotePowerAction,
    ShutdownDeadline,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, EncodedPacketMeta, EncoderConfig,
            PixelFormat, ScreenCapturer, VideoEncoder,
        },
        system::HostPowerControlPort,
        transport::VideoSendBackpressureToken,
    },
};
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::{
    NoopInputInjector, PendingSubordinateSync, SubordinateDisplayMap, SubordinateEntry,
    SubordinateRecoveryRuntime, SubordinateRuntimeHook, SubscribeDisplayRequest,
    SyncSubordinatesRequest, stop_entry,
};
use crate::session_pumps::SessionPumpDeps;

/// 不执行任何真实系统副作用的电源端口，仅满足测试依赖装配。
struct NoopPowerControl;

impl HostPowerControlPort for NoopPowerControl {
    /// 返回空能力集，测试不会触发系统控制。
    fn capabilities(&self) -> HostPlatformCapabilities {
        HostPlatformCapabilities::default()
    }

    /// 忽略电源动作，避免测试影响真实主机。
    fn execute_power_action(&self, _action: RemotePowerAction) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略隐私屏切换，避免测试改变真实桌面。
    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略输入锁定，避免测试锁定真实键鼠。
    fn set_input_locked(&self, _locked: bool) -> Result<(), AppError> {
        Ok(())
    }

    /// 忽略静音切换，避免测试改变真实音频设备。
    fn set_host_audio_muted(&self, _muted: bool) -> Result<(), AppError> {
        Ok(())
    }
}

/// 提供固定 BGRA 运动帧的最小采集器，避免 Wave 5 测试依赖真实显示设备。
struct Wave5Capturer {
    calls: Arc<AtomicUsize>,
    dimensions: Arc<Mutex<(u32, u32)>>,
}

impl ScreenCapturer for Wave5Capturer {
    /// 返回一个虚拟显示器，满足真实 runner 的启动拓扑查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// 接受测试切屏命令而不访问真实显示设备。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 计数并返回固定尺寸帧，暂停断言可直接比较采集调用是否停止增长。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let (width, height) = *self.dimensions.lock().unwrap_or_else(|p| p.into_inner());
        let stride = width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![96; (stride * height) as usize],
            cursor: None,
        }))
    }
}

/// 可控阻塞的采集器，用于把有界命令队列填满并注入临时重配失败。
struct BlockingCapturer {
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
    sent_frame: bool,
    /// 旧 runner 回收时由析构置位，供替换回归确认采集线程已经退出。
    dropped: Arc<AtomicBool>,
}

/// 析构时也释放阻塞采集器，避免断言失败后测试进程挂在采集线程上。
struct ReleaseCaptureOnDrop(Arc<AtomicBool>);

impl Drop for ReleaseCaptureOnDrop {
    /// 无论测试成功或 panic 都放行采集线程，保证清理路径可完成。
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Drop for BlockingCapturer {
    /// 在采集器随旧 runner 回收而析构时置位，避免仅凭 release 标志误判线程已经退出。
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

impl ScreenCapturer for BlockingCapturer {
    /// 返回初始显示器，满足 runner 启动查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo::default()])
    }

    /// 接受测试切屏而不访问真实设备。
    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    /// 进入采集后阻塞至测试显式放行；放行后先返回真实 1280×720 帧，避免合成占位帧污染尺寸断言。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        self.entered.store(true, Ordering::SeqCst);
        while !self.release.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(1));
        }
        if self.sent_frame {
            return Ok(CaptureOutcome::Unchanged);
        }
        self.sent_frame = true;
        let width = 1_280;
        let height = 720;
        let stride = width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 1,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![96; (stride * height) as usize],
            cursor: None,
        }))
    }
}

/// 输出完整参数集与 IDR 的测试编码器，并记录候选初始配置及每次真实热重配。
struct Wave5Encoder {
    codec: VideoCodecKind,
    hardware: bool,
    keyframe_pending: bool,
    keyframe_requests: Arc<AtomicUsize>,
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
}

/// 向测试码流追加一个 Annex-B NAL，避免各编码分支重复拼接起始码。
fn push_test_nal(out: &mut Vec<u8>, body: &[u8]) {
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(body);
}

impl VideoEncoder for Wave5Encoder {
    /// 如实返回候选要求的编码标准，通过 selection 的类型一致性检查。
    fn kind(&self) -> VideoCodecKind {
        self.codec
    }

    /// 如实返回候选要求的软硬件属性，不虚报硬件加速。
    fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// 记录真实媒体线程收到的配置，供暂停同步与恢复断言使用。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(cfg.clone());
        Ok(())
    }

    /// 返回最近记录配置，让 selection 使用测试候选的权威色彩与分辨率。
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        self.configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last()
            .cloned()
    }

    /// 将下一帧标记为 IDR，满足 runner 的恢复语义。
    fn request_keyframe(&mut self) {
        self.keyframe_pending = true;
        self.keyframe_requests.fetch_add(1, Ordering::SeqCst);
    }

    /// 输出含完整参数集的 H.264/HEVC 访问单元，满足真实 runner 的首帧验证。
    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        let is_keyframe = self.keyframe_pending;
        self.keyframe_pending = false;
        out.clear();
        match (self.codec, is_keyframe) {
            (VideoCodecKind::H264, true) => {
                push_test_nal(out, &[0x67, 0x42]);
                push_test_nal(out, &[0x68, 0xce]);
                push_test_nal(out, &[0x65, 0x88]);
            }
            (VideoCodecKind::Hevc, true) => {
                push_test_nal(out, &[0x40, 0x01]);
                push_test_nal(out, &[0x42, 0x01]);
                push_test_nal(out, &[0x44, 0x01]);
                push_test_nal(out, &[0x26, 0x01]);
            }
            (VideoCodecKind::H264, false) => push_test_nal(out, &[0x41, 0x9a]),
            (VideoCodecKind::Hevc, false) => push_test_nal(out, &[0x02, 0x01]),
            _ => {
                return Err(AppError::Media(
                    "Wave 5 测试编码器仅支持 H.264 与 HEVC".to_owned(),
                ));
            }
        }
        Ok(EncodedPacketMeta {
            is_keyframe,
            encode_time_us: 1,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}

/// 为恢复测试包装真实测试编码器，集中提供候选析构通知。
struct ControlledEncoder {
    inner: Wave5Encoder,
    drop_notify: Option<Arc<Notify>>,
}

impl VideoEncoder for ControlledEncoder {
    /// 转发真实测试编码标准。
    fn kind(&self) -> VideoCodecKind {
        self.inner.kind()
    }

    /// 转发真实软硬件属性。
    fn is_hardware(&self) -> bool {
        self.inner.is_hardware()
    }

    /// 复用真实配置记录，恢复事件改由独立 watch 通道确定性发送。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.inner.reconfigure(cfg)
    }

    /// 转发协商配置供 selection 校验。
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        self.inner.negotiated_config()
    }

    /// 转发 IDR 请求。
    fn request_keyframe(&mut self) {
        self.inner.request_keyframe();
    }

    /// 转发真实测试编码输出。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        self.inner.encode(frame, out)
    }
}

impl Drop for ControlledEncoder {
    /// 候选销毁时发出确定性通知，供过期任务回归替代固定 sleep。
    fn drop(&mut self) {
        if let Some(notify) = &self.drop_notify {
            notify.notify_one();
        }
    }
}

/// 使用指定的 trait 对象采集器和编码器启动真实 runner，支持阻塞队列故障注入。
fn spawn_boxed_runner(
    capturer: Box<dyn ScreenCapturer>,
    encoder: Wave5Encoder,
    display_id: u16,
) -> HostMediaRunner {
    spawn_dynamic_runner(capturer, Box::new(encoder), display_id)
}

/// 启动任意测试编码器实现，恢复夹具可在此注入受控故障与析构通知。
fn spawn_dynamic_runner(
    capturer: Box<dyn ScreenCapturer>,
    encoder: Box<dyn VideoEncoder>,
    display_id: u16,
) -> HostMediaRunner {
    HostMediaRunner::spawn(
        capturer,
        encoder,
        HostMediaConfig {
            initial_display_id: display_id,
            target_fps: 60,
            capture_timeout_ms: 1,
            encoded_queue_depth: 32,
            ..HostMediaConfig::default()
        },
        None,
    )
    .expect("启动 Wave 5 测试媒体运行器")
}

/// 使用指定采集器和编码器启动真实 runner，供暂停同步测试注入共享观测状态。
fn spawn_test_runner(
    capturer: Wave5Capturer,
    encoder: Wave5Encoder,
    display_id: u16,
) -> HostMediaRunner {
    spawn_boxed_runner(Box::new(capturer), encoder, display_id)
}

/// 启动默认 H.264 软编 runner，保持既有注册屏障测试的简洁构造。
fn spawn_runner(display_id: u16) -> HostMediaRunner {
    spawn_test_runner(
        Wave5Capturer {
            calls: Arc::new(AtomicUsize::new(0)),
            dimensions: Arc::new(Mutex::new((64, 64))),
        },
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        display_id,
    )
}

/// 构造固定连接总量配置，主屏份额断言只关注计划算法结果。
fn test_config(bitrate_kbps: u32) -> EncoderConfig {
    EncoderConfig {
        width: 1_920,
        height: 1_080,
        target_fps: 60,
        bitrate_kbps,
        chroma: ChromaSubsampling::Yuv420,
        color_depth: ColorDepth::Bit8,
        intra_refresh: true,
    }
}

/// 构造默认 H.264 软编且不含后台任务的测试 entry；bridge 句柄仍由测试自己持有。
fn test_entry(
    runner: HostMediaRunner,
    generation: u64,
    cancel: CancellationToken,
) -> SubordinateEntry {
    test_entry_with_config(
        runner,
        generation,
        cancel,
        VideoCodecKind::H264,
        false,
        test_config(300),
    )
}

/// 按指定初始 Codec/HW/配置构造 entry，供暂停同步回归设置真实的旧参数基线。
fn test_entry_with_config(
    runner: HostMediaRunner,
    generation: u64,
    cancel: CancellationToken,
    codec: VideoCodecKind,
    prefer_hw: bool,
    enc_cfg: EncoderConfig,
) -> SubordinateEntry {
    let mut effective = EffectiveVideoFormat::baseline_for(codec, &enc_cfg);
    effective.hw_accelerated = prefer_hw;
    SubordinateEntry {
        runner,
        requested_codec: codec,
        requested_chroma: enc_cfg.chroma,
        requested_color_depth: enc_cfg.color_depth,
        codec,
        effective,
        prefer_hw,
        enc_cfg,
        pending_sync: None,
        generation,
        config_generation: 1,
        active_rebuild_owner: None,
        rebuild_retry_in_flight: false,
        next_rebuild_retry_at: None,
        rebuild_retry_attempts: 0,
        peer_caps: CodecCapabilities::default(),
        displays: Vec::new(),
        cancel,
        tasks: Vec::new(),
    }
}

/// 构造带 300 kbps 连接总量的空副屏映射。
fn test_map() -> SubordinateDisplayMap {
    SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(test_config(300))),
    )
}

/// 保存回环连接两端，防止测试期间 endpoint 或对端 peer 提前滴落导致桥接错误。
struct LoopbackPeers {
    host_endpoint: Arc<IrohTransportEndpoint>,
    viewer_endpoint: Arc<IrohTransportEndpoint>,
    host: Arc<IrohPeerTransport>,
    viewer: Arc<IrohPeerTransport>,
}

impl LoopbackPeers {
    /// 优雅关闭真实 peer 和 endpoint，避免注册屏障测试泄漏后台传输任务。
    async fn close(&self) {
        let _ = self
            .host
            .close("wave5 test", Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .viewer
            .close("wave5 test", Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .host_endpoint
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await;
        let _ = self
            .viewer_endpoint
            .shutdown(Instant::now() + Duration::from_secs(2))
            .await;
    }
}

/// 通过公开 transport API 建立一对真实回环 peer，不增加任何直接依赖。
async fn loopback_peers() -> LoopbackPeers {
    let host_endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("绑定 Wave 5 host endpoint"),
    );
    let viewer_endpoint = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("绑定 Wave 5 viewer endpoint"),
    );
    let target = host_endpoint
        .local_peer_address()
        .expect("读取 Wave 5 host 地址");
    let (host, viewer) = tokio::join!(
        host_endpoint.accept_peer(),
        viewer_endpoint.connect_peer(target, Instant::now() + Duration::from_secs(5))
    );
    LoopbackPeers {
        host_endpoint,
        viewer_endpoint,
        host: Arc::new(host.expect("接受 Wave 5 回环连接")),
        viewer: Arc::new(viewer.expect("发起 Wave 5 回环连接")),
    }
}

/// 在异步测试外执行阻塞式 runner 关闭，并明确暴露停止失败而非吞错。
async fn stop_runner(mut runner: HostMediaRunner) {
    let deadline = ShutdownDeadline::from_timeout(Duration::from_secs(2));
    tokio::task::spawn_blocking(move || {
        runner
            .shutdown(deadline)
            .expect("停止 Wave 5 测试媒体运行器");
    })
    .await
    .expect("Wave 5 停止任务不应 panic");
}

/// 等待 bridge 在限定时间内干净退出，超时或 panic 都直接使回归测试失败。
async fn await_bridge(bridge: JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(2), bridge)
        .await
        .expect("bridge 未在期限内退出")
        .expect("bridge 不应 panic");
}

/// 失败后重读最新能力。先等成功快照落地再取消，避免把已开始发送误当作已经发布。
/// 另用一次真实的失败验证取消能打断退避，不能只检查发送函数是否被调用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capability_publisher_retries_latest_snapshot_and_cancels_backoff() {
    let notify = Arc::new(Notify::new());
    let force = Arc::new(AtomicBool::new(false));
    let published = Arc::new(Mutex::new(None));
    let cancel = CancellationToken::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let latest_hw = Arc::new(AtomicBool::new(false));
    let retry_started = Arc::new(Notify::new());
    let attempts_for_send = Arc::clone(&attempts);
    let hw_for_read = Arc::clone(&latest_hw);
    let retry_for_task = Arc::clone(&retry_started);
    let task = tokio::spawn(crate::session_pumps::run_video_capabilities_publisher(
        Arc::clone(&notify),
        force,
        Arc::clone(&published),
        cancel.clone(),
        move || {
            (
                CodecCapabilities::baseline(),
                hw_for_read.load(Ordering::Acquire),
                "test",
            )
        },
        move |_, hw_encode, _| {
            let attempt = attempts_for_send.fetch_add(1, Ordering::AcqRel) + 1;
            if attempt == 1 {
                assert!(!hw_encode, "首次发送应使用原始能力");
                latest_hw.store(true, Ordering::Release);
            } else {
                retry_for_task.notify_one();
            }
            async move { attempt > 1 && hw_encode }
        },
    ));
    notify.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        retry_started.notified().await;
        while published
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("失败后必须自动重试并记录成功发布的能力");
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("取消必须结束能力发布任务")
        .expect("能力发布任务不应 panic");
    assert_eq!(attempts.load(Ordering::Acquire), 2);
    assert!(
        published
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some_and(|state| state.hw_encode)
    );

    let cancel = CancellationToken::new();
    let cancel_notify = Arc::new(Notify::new());
    let retry_pending = Arc::new(AtomicBool::new(false));
    let cancel_attempts = Arc::new(AtomicUsize::new(0));
    let attempts_for_cancel = Arc::clone(&cancel_attempts);
    let task = tokio::spawn(crate::session_pumps::run_video_capabilities_publisher(
        Arc::clone(&cancel_notify),
        Arc::clone(&retry_pending),
        Arc::new(Mutex::new(None)),
        cancel.clone(),
        || (CodecCapabilities::baseline(), false, "test"),
        move |_, _, _| {
            attempts_for_cancel.fetch_add(1, Ordering::AcqRel);
            async { false }
        },
    ));
    cancel_notify.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !retry_pending.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("失败发布必须开始退避");
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("取消必须打断能力发布退避")
        .expect("取消路径不应 panic");
    assert_eq!(cancel_attempts.load(Ordering::Acquire), 1);
}

/// 五屏总量 300 kbps 必须按权威 plan 得到 75 kbps，而非旧缓存或地板反推的 60 kbps。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn primary_config_uses_authoritative_plan_for_five_displays() {
    let map = test_map();
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        for display_id in 1..=4u16 {
            entries.insert(
                display_id,
                test_entry(
                    spawn_runner(display_id),
                    u64::from(display_id),
                    CancellationToken::new(),
                ),
            );
        }
    }

    let configured = map.primary_config(test_config(300));
    assert_eq!(configured.bitrate_kbps, 75);
    assert_eq!(configured.target_fps, 60);

    let entries: Vec<_> = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .drain()
        .map(|(_, entry)| entry)
        .collect();
    for entry in entries {
        stop_entry(
            entry,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    }
}

/// bridge 在 entry 提交前必须稳定等待；延迟插入匹配 generation 并发送 true 后才允许转发。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entry_bridge_waits_for_delayed_registration() {
    let peers = loopback_peers().await;
    let map = test_map();
    let display_id = 7;
    let generation = 42;
    let cancel = CancellationToken::new();
    let runner = spawn_runner(display_id);
    let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let bridge = map.spawn_entry_bridge(
        display_id,
        generation,
        &runner,
        Arc::clone(&peers.host),
        cancel.clone(),
        reg_rx,
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !bridge.is_finished(),
        "entry 尚未提交时 bridge 不得提前检查 generation 并退出"
    );
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries.insert(display_id, test_entry(runner, generation, cancel.clone()));
    }
    reg_tx
        .send(true)
        .expect("已提交 entry 的 bridge 应仍在等待注册结果");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !bridge.is_finished(),
        "注册成功且 generation 匹配后 bridge 应继续转发"
    );

    cancel.cancel();
    let entry = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&display_id);
    if let Some(entry) = entry {
        stop_entry(
            entry,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    }
    await_bridge(bridge).await;
    peers.close().await;
}

/// 注册拒绝、发送端断连和取消都必须结束等待；任何一种都不得让未注册 bridge 留存。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn entry_bridge_exits_on_rejection_disconnect_and_cancellation() {
    #[derive(Clone, Copy, Debug)]
    enum RegistrationEnd {
        Reject,
        Disconnect,
        Cancel,
    }

    let peers = loopback_peers().await;
    for end in [
        RegistrationEnd::Reject,
        RegistrationEnd::Disconnect,
        RegistrationEnd::Cancel,
    ] {
        let map = test_map();
        let cancel = CancellationToken::new();
        let runner = spawn_runner(7);
        let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let bridge = map.spawn_entry_bridge(
            7,
            42,
            &runner,
            Arc::clone(&peers.host),
            cancel.clone(),
            reg_rx,
        );
        tokio::time::sleep(Duration::from_millis(75)).await;
        assert!(!bridge.is_finished(), "{end:?} 前 bridge 应仍在等待");

        match end {
            RegistrationEnd::Reject => {
                reg_tx.send(false).expect("拒绝时 bridge 应仍在等待");
            }
            RegistrationEnd::Disconnect => drop(reg_tx),
            RegistrationEnd::Cancel => cancel.cancel(),
        }
        await_bridge(bridge).await;
        cancel.cancel();
        stop_runner(runner).await;
    }
    peers.close().await;
}

/// paused bridge 必须消费并丢弃残留编码帧，恢复后才允许新 IDR 进入 WebRTC/Iroh 分流。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_bridge_drains_residual_frames_without_publishing() {
    let peers = loopback_peers().await;
    let map = test_map();
    let display_id = 7;
    let generation = 42;
    let cancel = CancellationToken::new();
    let runner = spawn_runner(display_id);
    runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("运行器应先输出启动帧");
    wait_for_condition(
        "测试前置条件：paused 前必须积累残留编码帧",
        || !runner.encoded_receiver().is_empty(),
    )
    .await;
    runner.set_budget_paused(true);
    assert!(
        !runner.encoded_receiver().is_empty(),
        "测试前置条件：paused 前必须积累残留编码帧"
    );

    let (reg_tx, reg_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let bridge = map.spawn_entry_bridge(
        display_id,
        generation,
        &runner,
        Arc::clone(&peers.host),
        cancel.clone(),
        reg_rx,
    );
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries.insert(display_id, test_entry(runner, generation, cancel.clone()));
    }
    reg_tx.send(true).expect("bridge 应等待注册结果");
    wait_for_condition("paused bridge 未排空残留队列", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| entry.runner.encoded_receiver().is_empty())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        map.wire_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_none(),
        "暂停残留帧不得进入发送分流或推进 wire_seq"
    );

    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries
            .get(&display_id)
            .expect("恢复副屏应保留")
            .runner
            .set_budget_paused(false);
    }
    wait_for_condition("恢复后 bridge 未转发新帧", || {
        map.wire_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&display_id)
    })
    .await;

    cancel.cancel();
    let entry = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&display_id);
    if let Some(entry) = entry {
        stop_entry(
            entry,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    }
    await_bridge(bridge).await;
    peers.close().await;
}

/// 构造测试显示器描述，统一提供同步请求和编排器初始拓扑使用的字段。
fn test_descriptor(id: u16, width: u32, height: u32) -> nndesk_proto::DisplayDescriptor {
    nndesk_proto::DisplayDescriptor {
        id,
        name: format!("display-{id}"),
        model_name: None,
        width,
        height,
        refresh_hz: 60,
        x: 0,
        y: 0,
        is_primary: id == 0,
        is_virtual: true,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// 构造不承担真实会话的编排器，仅满足 SessionPumpDeps 的依赖类型要求。
fn test_orchestrator() -> Arc<HostSessionOrchestrator> {
    let config = HostSessionConfig {
        host_name: "wave6-test".to_owned(),
        host_os: DeviceOs::Windows,
        capabilities: CodecCapabilities::default(),
        displays: vec![test_descriptor(0, 1_920, 1_080)],
        default_profile: StreamProfile::balanced(),
    };
    Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            config,
            Arc::new(DefaultHostAuthVerifier),
            None,
        )
        .expect("构造 Wave 6 测试编排器"),
    )
}

/// 返回会记录真实配置的编码器覆盖，硬件属性与候选严格一致以通过 selection 校验。
fn recording_encoder_override(
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
) -> EncoderSelectionOverride {
    Arc::new(move |candidate| {
        let hardware = candidate.backend == EncoderBackendChoice::Hardware;
        let backend = if hardware {
            CodecBackendKind::MfGenericHardware
        } else {
            CodecBackendKind::OpenH264Software
        };
        configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.config.clone());
        let encoder: Box<dyn VideoEncoder> = Box::new(Wave5Encoder {
            codec: candidate.codec,
            hardware,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        });
        Ok((backend, encoder))
    })
}

/// 控制重建失败、HEVC 阻塞和候选次数，支持确定性验证自动重试与过期任务作废。
#[derive(Clone)]
struct RebuildControl {
    fail_all: Arc<AtomicBool>,
    fail_after_block: Arc<AtomicBool>,
    block_hevc: Arc<AtomicBool>,
    hevc_entered: Arc<AtomicBool>,
    hevc_release: Arc<(Mutex<bool>, Condvar)>,
    block_h264: Arc<AtomicBool>,
    h264_entered: Arc<AtomicBool>,
    h264_release: Arc<(Mutex<bool>, Condvar)>,
    hevc_dropped: Arc<Notify>,
    h264_dropped: Arc<Notify>,
    /// 仅记录真正进入构造的候选配置，不混入初始 runner 的异步重配。
    candidate_configs: Arc<Mutex<Vec<EncoderConfig>>>,
    attempts: Arc<AtomicUsize>,
}

impl RebuildControl {
    /// 所有故障开关默认关闭，测试只启用当前场景需要的注入点。
    fn new() -> Self {
        Self {
            fail_all: Arc::new(AtomicBool::new(false)),
            fail_after_block: Arc::new(AtomicBool::new(false)),
            block_hevc: Arc::new(AtomicBool::new(false)),
            hevc_entered: Arc::new(AtomicBool::new(false)),
            hevc_release: Arc::new((Mutex::new(false), Condvar::new())),
            block_h264: Arc::new(AtomicBool::new(false)),
            h264_entered: Arc::new(AtomicBool::new(false)),
            h264_release: Arc::new((Mutex::new(false), Condvar::new())),
            hevc_dropped: Arc::new(Notify::new()),
            h264_dropped: Arc::new(Notify::new()),
            candidate_configs: Arc::new(Mutex::new(Vec::new())),
            attempts: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 放行被阻塞的 HEVC 候选；重复调用幂等，panic 清理路径也可安全复用。
    fn release_hevc(&self) {
        let (lock, changed) = &*self.hevc_release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        changed.notify_all();
    }

    /// 放行被阻塞的 H264 候选；重复调用幂等。
    fn release_h264(&self) {
        let (lock, changed) = &*self.h264_release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        changed.notify_all();
    }

    /// 为下一次 H264 恢复重新武装阻塞点，确保测试等待真实候选进入。
    fn arm_h264(&self) {
        let (lock, _) = &*self.h264_release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = false;
        self.h264_entered.store(false, Ordering::SeqCst);
        self.block_h264.store(true, Ordering::SeqCst);
    }
}

/// 析构兜底放行 HEVC，避免断言失败后滞留 spawn_blocking 任务并挂住测试进程。
struct ReleaseHevcOnDrop(RebuildControl);

impl Drop for ReleaseHevcOnDrop {
    /// 无论测试结果如何都唤醒两个编解码注入点。
    fn drop(&mut self) {
        self.0.release_hevc();
        self.0.release_h264();
    }
}

/// 在真实 selection 前注入失败或阻塞，成功路径仍复用记录型真实测试编码器。
fn controlled_encoder_override(
    control: &RebuildControl,
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
) -> EncoderSelectionOverride {
    let control = control.clone();
    Arc::new(move |candidate| {
        control.attempts.fetch_add(1, Ordering::SeqCst);
        if control.fail_all.load(Ordering::SeqCst) {
            return Err(AppError::Media("注入的重建资源故障".to_owned()));
        }
        if candidate.codec == VideoCodecKind::Hevc && control.block_hevc.load(Ordering::SeqCst) {
            control.hevc_entered.store(true, Ordering::SeqCst);
            let (lock, changed) = &*control.hevc_release;
            let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*released {
                released = changed.wait(released).unwrap_or_else(|p| p.into_inner());
            }
        }
        if candidate.codec == VideoCodecKind::H264 && control.block_h264.load(Ordering::SeqCst) {
            control.h264_entered.store(true, Ordering::SeqCst);
            let (lock, changed) = &*control.h264_release;
            let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*released {
                released = changed.wait(released).unwrap_or_else(|p| p.into_inner());
            }
        }
        if control.fail_after_block.load(Ordering::SeqCst) {
            return Err(AppError::Media("阻塞后注入的重建资源故障".to_owned()));
        }
        let hardware = candidate.backend == EncoderBackendChoice::Hardware;
        let backend = if hardware {
            CodecBackendKind::MfGenericHardware
        } else {
            CodecBackendKind::OpenH264Software
        };
        configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.config.clone());
        control
            .candidate_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(candidate.config.clone());
        let drop_notify = match candidate.codec {
            VideoCodecKind::Hevc => Some(Arc::clone(&control.hevc_dropped)),
            VideoCodecKind::H264 => Some(Arc::clone(&control.h264_dropped)),
            VideoCodecKind::Av1 => None,
        };
        let encoder = ControlledEncoder {
            inner: Wave5Encoder {
                codec: candidate.codec,
                hardware,
                keyframe_pending: false,
                keyframe_requests: Arc::new(AtomicUsize::new(0)),
                configurations: Arc::clone(&configurations),
            },
            drop_notify,
        };
        Ok((backend, Box::new(encoder)))
    })
}

/// 装配不访问真实设备的无头依赖，仅保留真实 runner、选择器和同步调用链。
fn host_deps(
    capture_calls: Arc<AtomicUsize>,
    dimensions: Arc<Mutex<(u32, u32)>>,
    encoder_override: EncoderSelectionOverride,
) -> SessionPumpDeps {
    SessionPumpDeps {
        config_root: None,
        is_system_service: false,
        has_elevated_input_privilege: false,
        viewport_fit: None,
        orchestrator: test_orchestrator(),
        file_transfer: Arc::new(FileTransferService::new()),
        clipboard: None,
        system_control: Arc::new(NoopPowerControl),
        audio_endpoint: None,
        preferred_virtual_mic: Arc::new(std::sync::RwLock::new(None)),
        terminal_backend: crate::RemoteTerminalBackend::default(),
        default_profile: StreamProfile::balanced(),
        displays: vec![DisplayInfo::default()],
        displays_override: None,
        download_dir: std::env::temp_dir(),
        allow_file_transfer: false,
        prefer_hardware_encoder: false,
        prefer_vram_zero_copy: false,
        enable_audio_capture: false,
        capturer_factory: Arc::new(move |_, _| {
            Ok(Box::new(Wave5Capturer {
                calls: Arc::clone(&capture_calls),
                dimensions: Arc::clone(&dimensions),
            }))
        }),
        injector_factory: Arc::new(|_| Ok(Box::new(NoopInputInjector))),
        encoder_override: Some(encoder_override),
        relay_cap_policy_provider: Arc::new(|| nndesk_net::RelayCapPolicy::PublicDefault),
    }
}

/// 轮询任意异步状态直到条件成立，超时附带场景说明，避免测试只依赖固定 sleep。
async fn wait_for_condition(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(Instant::now() < deadline, "{description}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 读取目标屏幕的下一待写 `wire_seq`；尚未转发时返回 0，供替换前后比较真实桥接进度。
fn current_wire_seq(map: &SubordinateDisplayMap, display_id: u16) -> u64 {
    map.wire_seqs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .copied()
        .unwrap_or(0)
}

/// 将原生产测试字段收口为测试侧状态，具体句柄由需要断言的用例直接持有。
#[derive(Default)]
struct TestSubordinateHook {
    recovery_claim_calls: Arc<AtomicUsize>,
    media_config_log: Arc<Mutex<Vec<HostMediaConfig>>>,
    recovery_backoff_started: Arc<Notify>,
    recovery_backoff_release: Arc<Notify>,
    recovery_backoff_manual: Arc<AtomicBool>,
}

impl TestSubordinateHook {
    /// 返回已记录的真实媒体配置，供四入口背压绑定回归检查。
    fn media_config_log(&self) -> Vec<HostMediaConfig> {
        self.media_config_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 返回恢复裁决次数，供版本递进回归排除 Busy 忙循环。
    fn recovery_claim_calls(&self) -> usize {
        self.recovery_claim_calls.load(Ordering::SeqCst)
    }
}

impl SubordinateRuntimeHook for TestSubordinateHook {
    /// 在测试侧记录配置，不在生产模块保留测试专用日志字段。
    fn on_media_config(&self, config: &HostMediaConfig) {
        self.media_config_log
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(config.clone());
    }

    /// 在测试侧累计裁决次数，保持原有版本消费断言不变。
    fn on_recovery_claim(&self) {
        self.recovery_claim_calls.fetch_add(1, Ordering::SeqCst);
    }

    /// 手动模式返回拥有 `Notify` 的 `'static` 等待；关闭时返回 `None` 以恢复真实退避。
    fn manual_backoff_wait(
        &self,
        _backoff: Duration,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>> {
        if !self.recovery_backoff_manual.load(Ordering::SeqCst) {
            return None;
        }
        self.recovery_backoff_started.notify_one();
        let release = Arc::clone(&self.recovery_backoff_release);
        Some(Box::pin(async move {
            release.notified().await;
        }))
    }
}

/// 直接通过 `runtime_hook` 挂载测试实现，并返回具体句柄供断言读取，不增加生产 setter。
fn install_test_hook(map: &SubordinateDisplayMap) -> Arc<TestSubordinateHook> {
    let hook = Arc::new(TestSubordinateHook::default());
    let runtime_hook: Arc<dyn SubordinateRuntimeHook> = hook.clone();
    *map.runtime_hook.lock().unwrap_or_else(|p| p.into_inner()) = Some(runtime_hook);
    hook
}

/// 等待测试手动模式下的真实 watcher 进入退避 select，避免用固定 sleep 猜测状态。
async fn wait_for_manual_backoff(hook: &TestSubordinateHook) {
    tokio::time::timeout(
        Duration::from_secs(2),
        hook.recovery_backoff_started.notified(),
    )
    .await
    .expect("watcher 未进入手动退避等待");
}

/// 在 runner、bridge 和发送任务全部停止后，确定性验证四份配置的目标屏幕状态传播与跨屏隔离。
/// 调用方必须先清理生产方，避免真实 `report_lag()` 与这里的 token 写入形成竞态。
fn assert_media_configs_bind_backpressure(
    configs: &[HostMediaConfig],
    display_id: u16,
    target_token: &VideoSendBackpressureToken,
    other_token: &VideoSendBackpressureToken,
) {
    assert_eq!(configs.len(), 4);
    assert!(
        configs.iter().all(|config| {
            config.initial_display_id == display_id && config.backpressure_hook.is_some()
        }),
        "四类入口都必须为目标屏幕构造非空背压 hook"
    );

    target_token.clear();
    other_token.clear();
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "初始清零后四份目标屏幕配置都必须处于非背压态"
    );

    other_token.update_lag(Duration::from_millis(30), Duration::from_millis(25));
    assert!(other_token.is_backpressured());
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "其他屏幕置为背压不得影响目标屏幕配置"
    );

    target_token.update_lag(Duration::from_millis(30), Duration::from_millis(25));
    assert!(target_token.is_backpressured());
    assert!(
        configs.iter().all(|config| config.is_backpressured()),
        "目标屏幕 false -> true 时四份配置必须同步变化"
    );

    other_token.update_lag(Duration::ZERO, Duration::from_millis(25));
    assert!(!other_token.is_backpressured());
    assert!(
        configs.iter().all(|config| config.is_backpressured()),
        "其他屏幕解除背压不得影响仍处于背压态的目标屏幕配置"
    );

    target_token.update_lag(Duration::ZERO, Duration::from_millis(25));
    assert!(!target_token.is_backpressured());
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "目标屏幕 true -> false 时四份配置必须同步恢复"
    );

    other_token.update_lag(Duration::from_millis(30), Duration::from_millis(25));
    assert!(
        configs.iter().all(|config| !config.is_backpressured()),
        "目标屏幕恢复后，其他屏幕再次背压仍不得串屏"
    );
}

/// 轮询真实编码线程的配置记录，避免用固定 sleep 猜测异步 reconfigure 是否已经落地。
async fn wait_for_config(
    configurations: &Arc<Mutex<Vec<EncoderConfig>>>,
    predicate: impl Fn(&EncoderConfig) -> bool,
) -> EncoderConfig {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let found = configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .find(|cfg| predicate(cfg))
            .cloned();
        if let Some(config) = found {
            return config;
        }
        assert!(Instant::now() < deadline, "等待编码器配置落地超时");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 在一段观察窗口内比较采集计数，证明 paused 副屏没有继续产生采集负载。
async fn assert_capture_paused(capture_calls: &AtomicUsize) {
    let before = capture_calls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        capture_calls.load(Ordering::SeqCst),
        before,
        "paused 副屏在同步期间不得继续采集"
    );
}

/// 未确认目标不得视为切屏成功，达到上限仍未确认时必须停止而不是发布目标白名单。
#[test]
fn display_switch_policy_waits_for_confirmation_and_caps_retries() {
    use super::super::media::{
        DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
    };

    assert_eq!(display_switch_action(0, 4, 0), DisplaySwitchAction::Send);
    assert_eq!(
        display_switch_action(0, 4, MAX_DISPLAY_SWITCH_RETRIES - 1),
        DisplaySwitchAction::Send
    );
    assert_eq!(
        display_switch_action(0, 4, MAX_DISPLAY_SWITCH_RETRIES),
        DisplaySwitchAction::Exhausted
    );
    assert_eq!(
        display_switch_action(4, 4, MAX_DISPLAY_SWITCH_RETRIES),
        DisplaySwitchAction::Confirmed
    );
}

/// 已确认 runner 的实际主屏优先于编排器目标；只有 runner 缺失时才允许惰性 fallback。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn effective_primary_prefers_confirmed_runner_over_desired_topology() {
    use super::super::media::effective_primary_display_id;

    let runner = spawn_runner(0);
    let runner_slot = Arc::new(Mutex::new(Some(runner)));
    let mut fallback_called = false;
    let effective = effective_primary_display_id(&runner_slot, || {
        fallback_called = true;
        Some(4)
    });
    assert_eq!(effective, 0);
    assert!(!fallback_called, "存在 runner 时不得读取编排器目标");

    let runner = runner_slot.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(runner) = runner {
        stop_runner(runner).await;
    }
    let effective = effective_primary_display_id(&runner_slot, || Some(4));
    assert_eq!(effective, 4, "无 runner 时才允许使用编排器回退值");
}

/// 300 kbps / 5 屏时活跃副屏为 75 kbps，但暂停待命副屏必须固定为 64 kbps。
#[test]
fn paused_secondary_standby_bitrate_is_64_at_300_over_5() {
    let plan = nndesk_proto::domain::stream::plan_display_budgets(300, 5, 60);
    assert_eq!(super::secondary_sync_bitrate(true, &plan), 75);
    assert_eq!(super::secondary_sync_bitrate(false, &plan), 64);
}

/// 新实例必须重新武装；同实例耗尽、改目标或短暂缺失都不得重置，只有更新实例才能获得新预算。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runner_instance_change_rearms_display_switch_budget() {
    use super::super::media::{
        DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
        settle_display_switch, sync_runner_switch_state,
    };

    let old_runner = spawn_runner(0);
    let new_runner = spawn_runner(0);
    let replacement_runner = spawn_runner(0);
    let old_instance = old_runner.instance_id();
    let new_instance = new_runner.instance_id();
    let replacement_instance = replacement_runner.instance_id();
    assert!(new_instance > old_instance);
    assert!(replacement_instance > new_instance);
    let mut last_instance = None;
    let mut pending = None;
    let mut retries = 0;

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((old_instance, 0)),
        Some(4),
    );
    assert_eq!(pending, Some(4));
    pending = None;
    retries = 3;
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((old_instance, 4)),
        Some(4),
    );
    assert_eq!(
        display_switch_action(4, 4, retries),
        DisplaySwitchAction::Confirmed
    );

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((new_instance, 0)),
        Some(4),
    );
    assert_eq!(last_instance, Some(new_instance));
    assert_eq!(pending, Some(4));
    assert_eq!(retries, 0, "新 runner 必须获得独立的 8 次预算");
    assert_eq!(
        display_switch_action(0, 4, retries),
        DisplaySwitchAction::Send
    );

    retries = MAX_DISPLAY_SWITCH_RETRIES;
    pending = Some(4);
    let action = display_switch_action(0, 4, retries);
    assert_eq!(action, DisplaySwitchAction::Exhausted);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(pending, None);
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "耗尽决策本身不得清零重试计数"
    );

    pending = Some(0);
    let action = display_switch_action(0, 0, retries);
    assert_eq!(action, DisplaySwitchAction::Confirmed);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "已耗尽实例即使目标等于实际屏也不得借确认清零"
    );

    pending = Some(5);
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((new_instance, 0)),
        Some(5),
    );
    assert_eq!(pending, Some(5));
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "同实例改变目标屏不得重新武装"
    );
    let action = display_switch_action(0, 5, retries);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(pending, None);
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        None,
        Some(5),
    );
    assert_eq!(last_instance, Some(new_instance));
    assert_eq!(pending, None);
    assert_eq!(
        retries, MAX_DISPLAY_SWITCH_RETRIES,
        "runner 短暂缺失不得抹掉同一实例的耗尽锁存"
    );
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((new_instance, 0)),
        Some(5),
    );
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((replacement_instance, 0)),
        Some(4),
    );
    assert_eq!(last_instance, Some(replacement_instance));
    assert_eq!(pending, Some(4));
    assert_eq!(retries, 0, "只有新 instance 才能重新武装预算");
    assert_eq!(
        display_switch_action(0, 4, retries),
        DisplaySwitchAction::Send
    );
    stop_runner(old_runner).await;
    stop_runner(new_runner).await;
    stop_runner(replacement_runner).await;
}

/// 有界命令队列临时写满时，格式请求必须完整保留，并在恢复重配前补应用且不清旧状态。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_sync_survives_full_command_queue_and_applies_before_resume() {
    let peers = loopback_peers().await;
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((1_280, 720)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = host_deps(
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        recording_encoder_override(Arc::clone(&configurations)),
    );
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let _release_guard = ReleaseCaptureOnDrop(Arc::clone(&release));
    let mut old_cfg = test_config(100);
    old_cfg.width = 640;
    old_cfg.height = 360;
    let runner = spawn_boxed_runner(
        Box::new(BlockingCapturer {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            sent_frame: false,
            dropped: Arc::new(AtomicBool::new(false)),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::Hevc,
            hardware: true,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        },
        1,
    );
    wait_for_condition("阻塞采集器尚未进入捕获", || {
        entered.load(Ordering::SeqCst)
    })
    .await;
    for _ in 0..32 {
        runner
            .reconfigure(old_cfg.clone())
            .expect("填满 32 命令队列前的重配应成功");
    }
    assert!(
        runner.reconfigure(old_cfg.clone()).is_err(),
        "测试前置条件：33 条命令必须因队列满而失败"
    );

    let total = Arc::new(Mutex::new(old_cfg.clone()));
    let map = SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::clone(&total),
    );
    let cancel = CancellationToken::new();
    map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
        1,
        test_entry_with_config(
            runner,
            1,
            cancel.child_token(),
            VideoCodecKind::Hevc,
            true,
            old_cfg.clone(),
        ),
    );
    map.bind_peer(&peers.host);
    map.rebalance();

    let mut new_cfg = old_cfg.clone();
    new_cfg.width = 1_280;
    new_cfg.height = 720;
    new_cfg.chroma = ChromaSubsampling::Yuv444;
    new_cfg.color_depth = ColorDepth::Bit10;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = new_cfg.clone();
    let peer_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        max_width: 1_920,
        max_height: 1_080,
        max_fps: 60,
        ..CodecCapabilities::default()
    };
    let displays = vec![test_descriptor(1, 1_280, 720)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &new_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("失败副屏应保留");
        let pending = entry.pending_sync.as_ref().expect("失败目标必须保留");
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv420);
        assert_eq!(entry.effective.chroma, ChromaSubsampling::Yuv420);
        assert_eq!(pending.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(pending.enc_cfg.color_depth, ColorDepth::Bit10);
        assert_eq!(pending.enc_cfg.bitrate_kbps, 64);
        assert!(entry.runner.is_budget_paused());
    }

    release.store(true, Ordering::SeqCst);
    let mut resume_cfg = new_cfg.clone();
    resume_cfg.bitrate_kbps = 500;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = resume_cfg;
    wait_for_condition("pending 格式未在恢复前补应用", || {
        map.rebalance();
        let applied = configurations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|cfg| {
                cfg.bitrate_kbps == 250
                    && cfg.chroma == ChromaSubsampling::Yuv444
                    && cfg.color_depth == ColorDepth::Bit10
                    && (cfg.width, cfg.height) == (1_280, 720)
            });
        let cleared = map
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| entry.pending_sync.is_none());
        applied && cleared
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("恢复副屏应保留");
        assert!(!entry.runner.is_budget_paused());
        assert!(entry.pending_sync.is_none());
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.effective.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 低预算暂停期间完整同步色彩、分辨率、Codec 和 HW 偏好，恢复时必须使用最新配置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_subordinates_sync_full_format_and_resume_with_latest_config() {
    let peers = loopback_peers().await;
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((1_280, 720)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = host_deps(
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        recording_encoder_override(Arc::clone(&configurations)),
    );
    let total = Arc::new(Mutex::new(test_config(100)));
    let map = SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::clone(&total),
    );
    let cancel = CancellationToken::new();
    let initial_runner = spawn_test_runner(
        Wave5Capturer {
            calls: Arc::clone(&capture_calls),
            dimensions: Arc::clone(&dimensions),
        },
        Wave5Encoder {
            codec: VideoCodecKind::Hevc,
            hardware: true,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        },
        1,
    );
    map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
        1,
        test_entry_with_config(
            initial_runner,
            1,
            cancel.child_token(),
            VideoCodecKind::Hevc,
            true,
            test_config(100),
        ),
    );
    map.bind_peer(&peers.host);
    map.rebalance();
    assert!(
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| entry.runner.is_budget_paused())
    );

    // 阶段一：同 Codec/HW 的暂停原地重配必须落地 YUV444、10-bit 和新分辨率。
    let mut hevc_cfg = test_config(100);
    hevc_cfg.width = 1_280;
    hevc_cfg.height = 720;
    hevc_cfg.chroma = ChromaSubsampling::Yuv444;
    hevc_cfg.color_depth = ColorDepth::Bit10;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = hevc_cfg.clone();
    let peer_caps = CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        max_width: 1_920,
        max_height: 1_080,
        max_fps: 60,
        ..CodecCapabilities::default()
    };
    let displays = vec![test_descriptor(1, 1_280, 720)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &hevc_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("暂停副屏应保留");
        assert!(entry.runner.is_budget_paused());
        assert_eq!(entry.requested_codec, VideoCodecKind::Hevc);
        assert!(entry.prefer_hw);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (1_280, 720));
    }
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == nndesk_proto::domain::stream::MIN_ENCODER_BITRATE_KBPS
            && cfg.chroma == ChromaSubsampling::Yuv444
            && cfg.color_depth == ColorDepth::Bit10
            && (cfg.width, cfg.height) == (1_280, 720)
    })
    .await;
    assert_capture_paused(&capture_calls).await;

    let mut hevc_resume = hevc_cfg.clone();
    hevc_resume.bitrate_kbps = 500;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = hevc_resume;
    map.rebalance();
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == 250
            && cfg.chroma == ChromaSubsampling::Yuv444
            && cfg.color_depth == ColorDepth::Bit10
            && (cfg.width, cfg.height) == (1_280, 720)
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("恢复副屏应保留");
        assert!(!entry.runner.is_budget_paused());
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
    }

    // 阶段二：低预算下切换 Codec 和 HW 偏好， replacement 提交前必须已经 paused。
    *dimensions.lock().unwrap_or_else(|p| p.into_inner()) = (640, 360);
    let mut h264_cfg = test_config(100);
    h264_cfg.width = 640;
    h264_cfg.height = 360;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = h264_cfg.clone();
    map.rebalance();
    let displays = vec![test_descriptor(1, 640, 360)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &h264_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: false,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("重建副屏应保留");
        assert!(entry.runner.is_budget_paused());
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert!(!entry.prefer_hw);
        assert_eq!(entry.codec, VideoCodecKind::H264);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv420);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (640, 360));
    }
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == nndesk_proto::domain::stream::MIN_ENCODER_BITRATE_KBPS
            && cfg.chroma == ChromaSubsampling::Yuv420
            && (cfg.width, cfg.height) == (640, 360)
    })
    .await;
    assert_capture_paused(&capture_calls).await;

    let mut h264_resume = h264_cfg.clone();
    h264_resume.bitrate_kbps = 500;
    *total.lock().unwrap_or_else(|p| p.into_inner()) = h264_resume;
    map.rebalance();
    wait_for_config(&configurations, |cfg| {
        cfg.bitrate_kbps == 250
            && cfg.chroma == ChromaSubsampling::Yuv420
            && (cfg.width, cfg.height) == (640, 360)
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("二次恢复副屏应保留");
        assert!(!entry.runner.is_budget_paused());
        assert_eq!(entry.codec, VideoCodecKind::H264);
        assert!(!entry.prefer_hw);
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (640, 360));
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 构造 Wave 8 小尺寸、高预算映射，避免大帧拖慢异步重建回归。
fn wave8_map() -> SubordinateDisplayMap {
    let map = SubordinateDisplayMap::new(
        Arc::new(Mutex::new(None::<HostMediaRunner>)),
        Arc::new(Mutex::new(test_config(500))),
    );
    map.next_generation.store(2, Ordering::SeqCst);
    map
}

/// 构造与夹具一致的 64×64 请求，默认码率 500 kbps、YUV420/8-bit。
fn wave8_config() -> EncoderConfig {
    let mut cfg = test_config(500);
    cfg.width = 64;
    cfg.height = 64;
    cfg
}

/// 构造允许 H.264/HEVC 和 YUV444 的测试能力集。
fn wave8_peer_caps() -> CodecCapabilities {
    CodecCapabilities {
        supported_codecs: vec![VideoCodecKind::H264, VideoCodecKind::Hevc],
        supports_yuv444: true,
        max_width: 1_920,
        max_height: 1_080,
        max_fps: 60,
        ..CodecCapabilities::default()
    }
}

/// Wave 8 共享观测夹具，插入的初始副屏为 H.264/software、250 kbps、64×64。
struct Wave8Fixture {
    capture_calls: Arc<AtomicUsize>,
    dimensions: Arc<Mutex<(u32, u32)>>,
    configurations: Arc<Mutex<Vec<EncoderConfig>>>,
    keyframe_requests: Arc<AtomicUsize>,
}

impl Wave8Fixture {
    /// 插入 H264/software 初始副屏。
    fn insert_h264(map: &SubordinateDisplayMap, cancel: &CancellationToken) -> Self {
        Self::insert_with_hardware(map, cancel, false)
    }

    /// 插入 H264/hardware 初始副屏，确保恢复链仍存在 H264/software 下一候选。
    fn insert_h264_hardware(map: &SubordinateDisplayMap, cancel: &CancellationToken) -> Self {
        Self::insert_with_hardware(map, cancel, true)
    }

    /// 插入真实初始 runner，并返回采集、配置与 IDR 请求观测句柄。
    fn insert_with_hardware(
        map: &SubordinateDisplayMap,
        cancel: &CancellationToken,
        hardware: bool,
    ) -> Self {
        let capture_calls = Arc::new(AtomicUsize::new(0));
        let dimensions = Arc::new(Mutex::new((64, 64)));
        let configurations = Arc::new(Mutex::new(Vec::new()));
        let keyframe_requests = Arc::new(AtomicUsize::new(0));
        let mut initial_cfg = wave8_config();
        initial_cfg.bitrate_kbps = 250;
        let runner = spawn_dynamic_runner(
            Box::new(Wave5Capturer {
                calls: Arc::clone(&capture_calls),
                dimensions: Arc::clone(&dimensions),
            }),
            Box::new(ControlledEncoder {
                inner: Wave5Encoder {
                    codec: VideoCodecKind::H264,
                    hardware,
                    keyframe_pending: false,
                    keyframe_requests: Arc::clone(&keyframe_requests),
                    configurations: Arc::clone(&configurations),
                },
                drop_notify: None,
            }),
            1,
        );
        map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
            1,
            test_entry_with_config(
                runner,
                1,
                cancel.child_token(),
                VideoCodecKind::H264,
                hardware,
                initial_cfg,
            ),
        );
        Self {
            capture_calls,
            dimensions,
            configurations,
            keyframe_requests,
        }
    }
}

/// 启动屏幕 1 的真实恢复 watcher，保留既有回归的调用方式。
fn start_controlled_recovery_watcher(
    map: &SubordinateDisplayMap,
    deps: &SessionPumpDeps,
    peer: &Arc<IrohPeerTransport>,
    cancel: &CancellationToken,
) -> (u64, watch::Sender<Option<HostEncoderFailure>>) {
    start_controlled_recovery_watcher_on_display(map, 1, deps, peer, cancel)
}

/// 在指定屏幕启动真实恢复 watcher 和独立受控 watch 通道，避免测试夹具把屏幕 ID 写死为 1。
fn start_controlled_recovery_watcher_on_display(
    map: &SubordinateDisplayMap,
    display_id: u16,
    deps: &SessionPumpDeps,
    peer: &Arc<IrohPeerTransport>,
    cancel: &CancellationToken,
) -> (u64, watch::Sender<Option<HostEncoderFailure>>) {
    let (sender, receiver) = watch::channel(None);
    let (generation, entry_cancel) = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&display_id).expect("恢复副屏应已注册");
        (entry.generation, entry.cancel.clone())
    };
    map.spawn_subordinate_recovery_watcher(
        display_id,
        generation,
        entry_cancel,
        SubordinateRecoveryRuntime {
            ops: Arc::new(deps.clone()),
            peer: Arc::clone(peer),
            session_cancel: cancel.clone(),
        },
        receiver,
    );
    (generation, sender)
}

/// 构造可区分 watch 版本的真实恢复故障值，绕开生产节流器但不绕过 watcher。
fn recovery_failure(sequence: u32) -> HostEncoderFailure {
    HostEncoderFailure {
        codec: VideoCodecKind::H264,
        consecutive_failures: sequence,
        kind: EncoderFailureKind::EncodeFailed,
    }
}

/// 首次 HEVC/HW 失败后，仅周期 rebalance 必须在资源恢复时自动重建并激活，不再依赖显式 sync。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_rebalance_retries_rebuild_after_resource_recovers() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let initial_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&1)
        .expect("初始副屏")
        .generation;
    let cfg = wave8_config();
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(1, 64, 64)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("失败副屏应保留");
        assert_eq!(
            entry.pending_sync.as_ref().map(|pending| pending.codec),
            Some(VideoCodecKind::Hevc)
        );
        assert_eq!(entry.config_generation, 2);
        assert!(entry.next_rebuild_retry_at.is_some());
        assert!(entry.runner.is_budget_paused());
    }

    let attempts_before_recovery = control.attempts.load(Ordering::SeqCst);
    control.fail_all.store(false, Ordering::SeqCst);
    wait_for_condition("周期 rebalance 未自动恢复 HEVC 副屏", || {
        map.rebalance();
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.requested_codec == VideoCodecKind::Hevc
                    && entry.pending_sync.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("自动恢复副屏应保留");
        assert!(entry.generation > initial_generation);
        assert_eq!(entry.config_generation, 2, "后台重试不得递增用户配置代次");
        assert!(entry.prefer_hw);
        assert_eq!(entry.rebuild_retry_attempts, 0);
        assert!(entry.next_rebuild_retry_at.is_none());
    }
    assert!(control.attempts.load(Ordering::SeqCst) > attempts_before_recovery);

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 后台 HEVC 重建迟到返回时，更新的 H.264 config_generation 必须使其无法回写已撤销目标。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn latest_config_generation_rejects_stale_hevc_rebuild() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(1, 64, 64)];
    let mut hevc_cfg = wave8_config();
    hevc_cfg.chroma = ChromaSubsampling::Yuv444;
    hevc_cfg.color_depth = ColorDepth::Bit10;
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &hevc_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let pending = entries
            .get(&1)
            .and_then(|entry| entry.pending_sync.as_ref())
            .expect("首次 HEVC 失败必须形成 pending");
        assert_eq!(pending.codec, VideoCodecKind::Hevc);
        assert_eq!(pending.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(pending.enc_cfg.color_depth, ColorDepth::Bit10);
    }

    control.fail_all.store(false, Ordering::SeqCst);
    control.block_hevc.store(true, Ordering::SeqCst);
    let _release_guard = ReleaseHevcOnDrop(control.clone());
    wait_for_condition("后台 HEVC 重建尚未进入阻塞点", || {
        map.rebalance();
        control.hevc_entered.load(Ordering::SeqCst)
    })
    .await;
    let stale_runner_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&1)
        .expect("旧副屏")
        .generation;

    let h264_cfg = wave8_config();
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &h264_cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: false,
        },
    )
    .await;
    let latest = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新 H.264 副屏应保留");
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
        assert_eq!(
            entry.generation, stale_runner_generation,
            "本场景只变化配置代次，runner 代次保持正交"
        );
        assert_eq!(entry.config_generation, 3);
        (entry.generation, entry.config_generation)
    };

    control.release_hevc();
    tokio::time::timeout(Duration::from_secs(2), control.hevc_dropped.notified())
        .await
        .expect("过期 HEVC 候选未在超时前销毁");
    wait_for_condition("过期 HEVC 候选的所有权尚未清理", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.active_rebuild_owner.is_none() && !entry.rebuild_retry_in_flight
            })
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新副屏不得被旧任务替换");
        assert_eq!((entry.generation, entry.config_generation), latest);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.codec, VideoCodecKind::H264);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv420);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit8);
        assert_eq!(entry.effective.chroma, ChromaSubsampling::Yuv420);
        assert_eq!(entry.effective.color_depth, ColorDepth::Bit8);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 需要 Codec/HW 重建的 pending 副屏在多轮 rebalance 中必须单调 paused，且不得额外请求 IDR。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_rebuild_stays_paused_without_idr_across_rebalances() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("待重建副屏应保留");
        entry.pending_sync = Some(PendingSubordinateSync::new(
            VideoCodecKind::Hevc,
            true,
            wave8_config(),
            wave8_peer_caps(),
            vec![test_descriptor(1, 64, 64)],
        ));
        entry.runner.set_budget_paused(true);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let requests_before = fixture.keyframe_requests.load(Ordering::SeqCst);
    for _ in 0..4 {
        map.rebalance();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            entries
                .get(&1)
                .expect("副屏应保留")
                .runner
                .is_budget_paused()
        );
        assert_eq!(
            fixture.keyframe_requests.load(Ordering::SeqCst),
            requests_before
        );
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// 快速 false→true→false 后，bridge 游标必须丢弃旧序号和非 IDR，只放行新代次 IDR。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_gate_fast_toggle_drops_old_seq_and_non_idr() {
    let runner = spawn_runner(7);
    runner
        .encoded_receiver()
        .recv_timeout(Duration::from_secs(2))
        .expect("运行器应先输出 seq=1 旧帧");
    let gate = runner.budget_gate();
    let mut cursor = nndesk_media::pipeline::host_runner::HostBudgetGateCursor::new(&gate);
    runner.set_budget_paused(true);
    runner.set_budget_paused(false);
    let min_active_seq = gate.min_active_seq.load(Ordering::Acquire);
    assert!(min_active_seq > 1);
    assert!(
        !cursor.should_forward(&gate, 1, true),
        "暂停前 seq=1 即使是 IDR 也必须丢弃"
    );
    assert!(
        !cursor.should_forward(&gate, min_active_seq, false),
        "恢复水位后的非 IDR 不得放行"
    );
    assert!(
        cursor.should_forward(&gate, min_active_seq, true),
        "新代次 IDR 必须放行"
    );
    assert!(cursor.should_forward(&gate, min_active_seq + 1, false));
    stop_runner(runner).await;
}

/// 同一实例短暂 Confirmed 后被真实帧纠偏，必须使用剩余预算补发且不能突破 8 次上限。
#[test]
fn same_instance_correction_uses_remaining_switch_budget() {
    use super::super::media::{
        DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
        settle_display_switch, sync_runner_switch_state,
    };

    let mut last_instance = Some(9);
    let mut pending = None;
    let mut retries = 3;
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((9, 4)),
        Some(4),
    );
    let action = display_switch_action(4, 4, retries);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(retries, 3, "短暂确认不得补满实例预算");

    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((9, 0)),
        Some(4),
    );
    assert_eq!(pending, Some(4));
    assert_eq!(retries, 3);
    for expected in 4..=MAX_DISPLAY_SWITCH_RETRIES {
        let action = display_switch_action(0, 4, retries);
        assert_eq!(action, DisplaySwitchAction::Send);
        retries = retries.saturating_add(1);
        settle_display_switch(action, &mut pending, &mut retries);
        sync_runner_switch_state(
            &mut last_instance,
            &mut pending,
            &mut retries,
            Some((9, 0)),
            Some(4),
        );
        assert_eq!(retries, expected);
    }
    let action = display_switch_action(0, 4, retries);
    assert_eq!(action, DisplaySwitchAction::Exhausted);
    settle_display_switch(action, &mut pending, &mut retries);
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);
    assert_eq!(pending, None);
    sync_runner_switch_state(
        &mut last_instance,
        &mut pending,
        &mut retries,
        Some((9, 0)),
        Some(4),
    );
    assert_eq!(pending, None, "耗尽实例不得因实际帧纠偏重新武装");
    assert_eq!(retries, MAX_DISPLAY_SWITCH_RETRIES);
}

/// 显式重建拥有提交权时，旧编码恢复事件不得抢建、覆盖或清理新任务。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_event_never_supersedes_active_explicit_rebuild() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.block_hevc.store(true, Ordering::SeqCst);
    control.arm_h264();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    let task_map = map.clone();
    let task_deps = deps.clone();
    let task_peer = Arc::clone(&peers.host);
    let task_cancel = cancel.clone();
    let explicit_task = tokio::spawn(async move {
        let cfg = wave8_config();
        let peer_caps = wave8_peer_caps();
        let displays = vec![test_descriptor(1, 64, 64)];
        task_map
            .sync_all_runners(
                &task_deps,
                &task_peer,
                &task_cancel,
                SyncSubordinatesRequest {
                    codec: VideoCodecKind::Hevc,
                    base_cfg: &cfg,
                    peer_caps: &peer_caps,
                    displays: &displays,
                    prefer_hw: true,
                },
            )
            .await;
    });
    wait_for_condition("显式 HEVC 候选尚未进入构造点", || {
        control.hevc_entered.load(Ordering::SeqCst)
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("显式重建副屏");
        assert_eq!(entry.config_generation, 2);
        assert!(entry.active_rebuild_owner.is_some());
        assert!(entry.rebuild_retry_in_flight);
    }

    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送第一个受控恢复版本");
    wait_for_condition("第一个 Busy 版本尚未被裁决一次", || {
        hook.recovery_claim_calls() == 1
    })
    .await;
    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("发送第二个受控恢复版本");
    wait_for_condition("第二个 Busy 版本尚未被裁决一次", || {
        hook.recovery_claim_calls() == 2
    })
    .await;
    assert!(
        !control.h264_entered.load(Ordering::SeqCst),
        "Busy 版本不得抢占显式 HEVC 重建"
    );

    control.release_hevc();
    tokio::time::timeout(Duration::from_secs(3), explicit_task)
        .await
        .expect("显式 HEVC 同步任务未完成")
        .expect("显式 HEVC 同步任务 panic");
    wait_for_condition(
        "显式 HEVC 候选尚未完成提交与预算恢复",
        || {
            map.inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| {
                    entry.generation > initial_generation
                        && entry.active_rebuild_owner.is_none()
                        && !entry.rebuild_retry_in_flight
                        && !entry.runner.is_budget_paused()
                })
        },
    )
    .await;
    assert!(
        !control.h264_entered.load(Ordering::SeqCst),
        "旧 H264 恢复候选不得在 HEVC 提交后启动"
    );
    assert_eq!(control.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        hook.recovery_claim_calls(),
        2,
        "两个 watch 版本各只能裁决一次，不得 Busy 重放或忙循环"
    );
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("显式 HEVC 副屏");
        assert!(entry.generation > initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_codec, VideoCodecKind::Hevc);
        assert_eq!(entry.effective.codec, VideoCodecKind::Hevc);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 配置代次使恢复候选过期后，同一 watcher 必须继续处理后续故障并允许新候选提交。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_recovery_candidate_is_destroyed_and_watcher_accepts_next_event() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.arm_h264();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);

    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送第一个过期恢复版本");
    wait_for_condition("首次 H264 恢复候选尚未进入构造点", || {
        control.h264_entered.load(Ordering::SeqCst)
    })
    .await;
    wait_for_condition("第一个恢复版本尚未被裁决", || {
        hook.recovery_claim_calls() == 1
    })
    .await;

    let mut latest_cfg = wave8_config();
    latest_cfg.chroma = ChromaSubsampling::Yuv444;
    latest_cfg.color_depth = ColorDepth::Bit10;
    let latest_caps = wave8_peer_caps();
    let latest_displays = vec![test_descriptor(1, 64, 64)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &latest_cfg,
            peer_caps: &latest_caps,
            displays: &latest_displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新同步副屏");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit10);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
        assert!(entry.active_rebuild_owner.is_some());
    }

    control.release_h264();
    tokio::time::timeout(Duration::from_secs(2), control.h264_dropped.notified())
        .await
        .expect("过期 H264 恢复候选未实际销毁");
    wait_for_condition("过期 H264 候选的所有权尚未清理", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| entry.active_rebuild_owner.is_none())
    })
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("过期候选不得覆盖最新副屏");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit10);
        assert_eq!(entry.enc_cfg.chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.enc_cfg.color_depth, ColorDepth::Bit10);
        assert!(entry.pending_sync.is_none());
    }
    assert_eq!(hook.recovery_claim_calls(), 1, "过期版本不得重放");
    assert_eq!(control.attempts.load(Ordering::SeqCst), 1);

    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("发送第二个独立恢复版本");
    wait_for_condition("第二次恢复候选尚未完成提交", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert_eq!(control.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(hook.recovery_claim_calls(), 2, "第二个版本必须恰好唤醒一次");
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("第二次恢复应提交新 runner");
        assert!(entry.generation > initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.requested_chroma, ChromaSubsampling::Yuv444);
        assert_eq!(entry.requested_color_depth, ColorDepth::Bit10);
        assert_eq!(entry.effective.codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 同配置恢复构造耗尽后，watcher 必须退避存活并在资源恢复后自动重试成功。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_exhaustion_same_config_retries_after_resource_recovers() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送首轮恢复故障");
    wait_for_condition("首轮恢复构造尚未耗尽并释放 owner", || {
        control.attempts.load(Ordering::SeqCst) >= 3
            && map
                .inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| entry.active_rebuild_owner.is_none())
    })
    .await;
    let failed_attempts = control.attempts.load(Ordering::SeqCst);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("耗尽后仍监听的故障副屏");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 1);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(entry.rebuild_retry_in_flight);
        assert!(entry.runner.is_budget_paused());
    }

    control.fail_all.store(false, Ordering::SeqCst);
    wait_for_condition("同配置退避重试尚未自动恢复", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert!(control.attempts.load(Ordering::SeqCst) > failed_attempts);
    assert_eq!(hook.recovery_claim_calls(), 2);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("自动重试成功的副屏");
        assert_eq!(entry.config_generation, 1);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.effective.codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 构造期间配置已经变化时，耗尽只释放旧 owner，watcher 仍可接收下一个独立版本。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_exhaustion_config_change_preserves_latest_and_watcher_survives() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.arm_h264();
    control.fail_after_block.store(true, Ordering::SeqCst);
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("发送将在构造期间过期的故障");
    wait_for_condition("首个恢复候选尚未进入阻塞点", || {
        control.h264_entered.load(Ordering::SeqCst)
    })
    .await;

    let latest_cfg = wave8_config();
    let latest_caps = wave8_peer_caps();
    let latest_displays = vec![test_descriptor(1, 128, 128)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &latest_cfg,
            peer_caps: &latest_caps,
            displays: &latest_displays,
            prefer_hw: true,
        },
    )
    .await;
    control.release_h264();
    wait_for_condition(
        "配置变更后的旧任务尚未清理并恢复最新预算",
        || {
            control.attempts.load(Ordering::SeqCst) >= 3
                && map
                    .inner
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&1)
                    .is_some_and(|entry| {
                        entry.active_rebuild_owner.is_none()
                            && !entry.rebuild_retry_in_flight
                            && !entry.runner.is_budget_paused()
                    })
        },
    )
    .await;
    let failed_attempts = control.attempts.load(Ordering::SeqCst);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("旧耗尽任务不得覆盖最新配置");
        assert_eq!(entry.generation, initial_generation);
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
    }
    assert_eq!(hook.recovery_claim_calls(), 1);

    control.fail_after_block.store(false, Ordering::SeqCst);
    control.block_h264.store(false, Ordering::SeqCst);
    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("发送配置变更后的新恢复版本");
    wait_for_condition("配置变更后的 watcher 未能提交新候选", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert!(control.attempts.load(Ordering::SeqCst) > failed_attempts);
    assert_eq!(hook.recovery_claim_calls(), 2);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("新版本恢复成功的副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 退避期间并发 rebalance 不得抢占状态，退避结束后 watcher 只能提交一次有效候选。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backoff_rebalance_preserves_pause_and_watcher_commits_once() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let _release_control = ReleaseHevcOnDrop(control.clone());
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((128, 128)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = host_deps(
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        controlled_encoder_override(&control, Arc::clone(&configurations)),
    );
    let entered = Arc::new(AtomicBool::new(false));
    let release_capture = Arc::new(AtomicBool::new(false));
    let old_capture_dropped = Arc::new(AtomicBool::new(false));
    let _release_capture_guard = ReleaseCaptureOnDrop(Arc::clone(&release_capture));
    let mut old_cfg = wave8_config();
    old_cfg.width = 1_280;
    old_cfg.height = 720;
    old_cfg.bitrate_kbps = 250;
    let runner = spawn_boxed_runner(
        Box::new(BlockingCapturer {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release_capture),
            sent_frame: false,
            dropped: Arc::clone(&old_capture_dropped),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: true,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::clone(&configurations),
        },
        1,
    );
    wait_for_condition("阻塞采集器尚未进入捕获", || {
        entered.load(Ordering::SeqCst)
    })
    .await;
    for _ in 0..32 {
        runner
            .reconfigure(old_cfg.clone())
            .expect("填满命令队列前的重配应成功");
    }
    assert!(
        runner.reconfigure(old_cfg.clone()).is_err(),
        "测试前置必须是 33 条命令触发队列满"
    );

    let map = wave8_map();
    let hook = install_test_hook(&map);
    hook.recovery_backoff_manual.store(true, Ordering::SeqCst);
    let session_cancel = CancellationToken::new();
    let old_entry_cancel = session_cancel.child_token();
    map.inner.lock().unwrap_or_else(|p| p.into_inner()).insert(
        1,
        test_entry_with_config(
            runner,
            1,
            old_entry_cancel.clone(),
            VideoCodecKind::H264,
            true,
            old_cfg.clone(),
        ),
    );
    let mut pending_cfg = wave8_config();
    pending_cfg.width = 128;
    pending_cfg.height = 128;
    pending_cfg.bitrate_kbps = 250;
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(1, 128, 128)];
    let initial_generation = {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("队列满的故障副屏");
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                VideoCodecKind::H264,
                true,
                pending_cfg,
                peer_caps.clone(),
                displays.clone(),
            )
            .with_requires_rebuild(false),
        );
        entry.runner.set_budget_paused(true);
        entry.generation
    };
    map.bind_rebuild_runtime(
        &(Arc::new(deps.clone()) as Arc<dyn crate::session_pumps::subordinate::SubordinateHostOps>),
        &peers.host,
        &session_cancel,
    );
    let (watched_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &session_cancel);
    assert_eq!(watched_generation, initial_generation);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发队列满副屏的恢复与退避");
    wait_for_condition("队列满副屏尚未进入耗尽退避", || {
        control.attempts.load(Ordering::SeqCst) >= 3
            && map
                .inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| {
                    entry.active_rebuild_owner.is_none()
                        && entry.rebuild_retry_in_flight
                        && entry
                            .pending_sync
                            .as_ref()
                            .is_some_and(|pending| pending.requires_rebuild)
                })
    })
    .await;
    wait_for_manual_backoff(&hook).await;

    for _ in 0..3 {
        map.rebalance();
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("退避期间不得抢占的旧 runner");
        assert_eq!(entry.generation, initial_generation);
        assert!(entry.active_rebuild_owner.is_none());
        assert!(entry.rebuild_retry_in_flight);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.requires_rebuild)
        );
        assert!(entry.runner.is_budget_paused());
        assert!(
            entry.runner.reconfigure(old_cfg.clone()).is_err(),
            "阻塞采集期间命令队列必须仍满，rebalance 不得清掉 pending"
        );
    }
    assert_eq!(control.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(hook.recovery_claim_calls(), 1);
    assert_eq!(hook.media_config_log().len(), 1);

    control.fail_all.store(false, Ordering::SeqCst);
    hook.recovery_backoff_release.notify_one();
    // 与 watcher 重接管同时触发后台调度，最终构造计数必须证明没有双提交。
    map.rebalance();
    wait_for_condition("退避后的 watcher 尚未完成唯一替换", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.pending_sync.is_none()
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;

    wait_for_condition("旧条目令牌尚未被替换路径停止", || {
        old_entry_cancel.is_cancelled()
    })
    .await;
    assert!(old_entry_cancel.is_cancelled(), "旧条目令牌必须已停止");
    assert!(
        !session_cancel.is_cancelled(),
        "停止旧条目不得取消整个测试会话"
    );
    assert_eq!(control.attempts.load(Ordering::SeqCst), 4);
    assert_eq!(hook.recovery_claim_calls(), 2);
    assert_eq!(hook.media_config_log().len(), 2);
    let (new_entry_cancel, new_generation) = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("唯一有效候选替换后的副屏");
        assert_eq!(entry.config_generation, 1);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert_eq!(entry.enc_cfg.bitrate_kbps, 250);
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert_eq!(entry.tasks.len(), 1, "新条目必须保留真实 bridge 任务");
        assert!(
            entry.tasks.iter().all(|task| !task.is_finished()),
            "替换后新 bridge 不得提前退出"
        );
        (entry.cancel.clone(), entry.generation)
    };
    assert!(
        !new_entry_cancel.is_cancelled(),
        "新 runner、bridge 与 watcher 的条目令牌必须仍存活"
    );
    {
        let recorded = configurations.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(recorded.len(), 1, "后台调度与 watcher 不得重复构造候选");
        assert_eq!(recorded[0].width, 128);
        assert_eq!(recorded[0].bitrate_kbps, 250);
    }

    let wire_seq_before_release = current_wire_seq(&map, 1);
    release_capture.store(true, Ordering::SeqCst);
    wait_for_condition("旧采集器尚未随旧 runner 回收而析构", || {
        old_capture_dropped.load(Ordering::SeqCst)
    })
    .await;
    assert!(
        old_capture_dropped.load(Ordering::SeqCst),
        "放行后旧采集器必须随旧 runner 回收而析构"
    );

    assert!(
        !session_cancel.is_cancelled(),
        "旧 runner 回收后测试会话仍必须存活"
    );
    assert!(
        !new_entry_cancel.is_cancelled(),
        "旧 runner 回收后新条目令牌仍必须存活"
    );
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("旧 runner 回收后的新副屏");
        assert_eq!(entry.generation, new_generation);
        assert_eq!(entry.tasks.len(), 1, "新条目必须仍保留真实 bridge");
        assert!(
            entry.tasks.iter().all(|task| !task.is_finished()),
            "旧 runner 回收后新 bridge 不得退出"
        );
    }

    let wire_seq_after_old_recovery = current_wire_seq(&map, 1);
    wait_for_condition(
        "旧 runner 回收后新 bridge 尚未转发目标屏幕视频帧",
        || current_wire_seq(&map, 1) > wire_seq_after_old_recovery,
    )
    .await;
    let forwarded_wire_seq = current_wire_seq(&map, 1);
    assert!(
        forwarded_wire_seq > wire_seq_after_old_recovery
            && forwarded_wire_seq > wire_seq_before_release,
        "新 bridge 必须在旧 runner 回收后真实推进目标屏幕 wire_seq"
    );

    let attempts_before_rebalance = control.attempts.load(Ordering::SeqCst);
    let candidate_configs_before_rebalance = control
        .candidate_configs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .len();
    let media_configs_before_rebalance = hook.media_config_log().len();
    map.rebalance();
    let wire_seq_after_rebalance = current_wire_seq(&map, 1);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("rebalance 后的新副屏");
        assert_eq!(
            entry.generation, new_generation,
            "健康新 runner 的 generation 不得因 rebalance 改变"
        );
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
    }
    wait_for_condition(
        "rebalance 后新 bridge 停止转发目标屏幕视频帧",
        || current_wire_seq(&map, 1) > wire_seq_after_rebalance,
    )
    .await;
    assert_eq!(
        control.attempts.load(Ordering::SeqCst),
        attempts_before_rebalance,
        "rebalance 不得产生重复候选构造尝试"
    );
    assert_eq!(
        control
            .candidate_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        candidate_configs_before_rebalance,
        "rebalance 不得增加候选配置构造计数"
    );
    assert_eq!(
        hook.media_config_log().len(),
        media_configs_before_rebalance,
        "rebalance 不得再次构造媒体配置"
    );
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最终 rebalance 后的新副屏");
        assert_eq!(entry.generation, new_generation);
        assert!(!entry.cancel.is_cancelled());
        assert!(
            entry.tasks.iter().all(|task| !task.is_finished()),
            "最终 rebalance 后新 bridge 仍必须存活"
        );
    }
    assert!(!session_cancel.is_cancelled());
    assert!(!new_entry_cancel.is_cancelled());

    // 新 bridge 转发及单次提交均已验证，最后才取消整个会话并清理。
    session_cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 退避期间完成配置升级后，旧定时器不得构造旧代次候选，最新配置必须获胜。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backoff_config_update_rejects_stale_timer_and_preserves_latest() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    control.fail_all.store(true, Ordering::SeqCst);
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    hook.recovery_backoff_manual.store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发首轮恢复并进入退避");
    wait_for_condition("首轮恢复尚未耗尽", || {
        control.attempts.load(Ordering::SeqCst) >= 3
            && map
                .inner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&1)
                .is_some_and(|entry| {
                    entry.active_rebuild_owner.is_none() && entry.rebuild_retry_in_flight
                })
    })
    .await;
    wait_for_manual_backoff(&hook).await;
    let failed_attempts = control.attempts.load(Ordering::SeqCst);
    let failed_config_logs = hook.media_config_log().len();
    let claims_before_timer = hook.recovery_claim_calls();
    *fixture.dimensions.lock().unwrap_or_else(|p| p.into_inner()) = (128, 128);

    let latest_cfg = wave8_config();
    let latest_caps = wave8_peer_caps();
    let latest_displays = vec![test_descriptor(1, 128, 128)];
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::H264,
            base_cfg: &latest_cfg,
            peer_caps: &latest_caps,
            displays: &latest_displays,
            prefer_hw: true,
        },
    )
    .await;
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("退避期间升级的最新副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.active_rebuild_owner.is_none());
    }

    let recorded_before_timer = control
        .candidate_configs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .len();
    control.fail_all.store(false, Ordering::SeqCst);
    hook.recovery_backoff_release.notify_one();
    wait_for_condition("旧退避定时器尚未执行过期 claim", || {
        hook.recovery_claim_calls() > claims_before_timer
    })
    .await;
    recovery_tx
        .send(Some(recovery_failure(2)))
        .expect("在最新配置下发送新恢复版本");
    wait_for_condition("最新配置恢复尚未完成", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.config_generation == 2
                    && entry.enc_cfg.width == 128
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;

    assert_eq!(
        control.attempts.load(Ordering::SeqCst),
        failed_attempts + 1,
        "旧定时器不得构造候选，只允许最新配置构造一次"
    );
    assert_eq!(hook.recovery_claim_calls(), claims_before_timer + 2);
    assert_eq!(hook.media_config_log().len(), failed_config_logs + 1);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("最新配置获胜的副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
    }
    {
        let recorded = control
            .candidate_configs
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert!(
            recorded.len() > recorded_before_timer,
            "最新配置恢复必须产生新的候选配置"
        );
        assert!(
            recorded[recorded_before_timer..]
                .iter()
                .all(|config| config.width == 128),
            "旧定时器释放后不得留下旧代次 64×64 候选配置"
        );
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 首次订阅、显式重建、后台重建和故障恢复四入口都必须保留每屏背压绑定。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_media_config_entries_bind_backpressure() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let display_id = 2;
    let other_display_id = 1;
    let capture_calls = Arc::new(AtomicUsize::new(0));
    let dimensions = Arc::new(Mutex::new((64, 64)));
    let configurations = Arc::new(Mutex::new(Vec::new()));
    let deps = host_deps(
        Arc::clone(&capture_calls),
        Arc::clone(&dimensions),
        controlled_encoder_override(&control, Arc::clone(&configurations)),
    );
    let cfg = wave8_config();
    let peer_caps = wave8_peer_caps();
    let displays = vec![test_descriptor(display_id, 64, 64)];
    map.subscribe_display(
        &deps,
        &peers.host,
        &cancel,
        SubscribeDisplayRequest {
            display_id,
            codec: VideoCodecKind::H264,
            base_cfg: &cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: false,
        },
    )
    .await
    .expect("首次订阅应成功");
    let initial_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .expect("首次订阅副屏")
        .generation;
    assert_eq!(hook.media_config_log().len(), 1);

    control.fail_all.store(true, Ordering::SeqCst);
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &cfg,
            peer_caps: &peer_caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;
    assert_eq!(hook.media_config_log().len(), 2);

    control.fail_all.store(false, Ordering::SeqCst);
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&display_id).expect("等待后台重建的副屏");
        entry.next_rebuild_retry_at = Some(Instant::now());
    }
    map.rebalance();
    wait_for_condition("后台重建尚未完成", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.pending_sync.is_none()
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
            })
    })
    .await;
    assert_eq!(hook.media_config_log().len(), 3);
    let background_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&display_id)
        .expect("后台重建副屏")
        .generation;

    let (recovery_generation, recovery_tx) =
        start_controlled_recovery_watcher_on_display(&map, display_id, &deps, &peers.host, &cancel);
    assert_eq!(recovery_generation, background_generation);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发第四类故障恢复入口");
    wait_for_condition("故障恢复尚未完成", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .is_some_and(|entry| {
                entry.generation > recovery_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;

    // 先保存四份真实配置并停止所有生产方，再修改 token，排除后台 report_lag() 竞态。
    let configs = hook.media_config_log();
    let target_token = peers.host.video_send_backpressure_token(display_id);
    let other_token = peers.host.video_send_backpressure_token(other_display_id);
    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;

    assert_media_configs_bind_backpressure(&configs, display_id, &target_token, &other_token);
}

/// OpenH264 已是末位候选时，恢复必须回退完整链并成功替换 runner。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openh264_last_candidate_recovery_restarts_full_chain() {
    let peers = loopback_peers().await;
    let control = RebuildControl::new();
    let _release = ReleaseHevcOnDrop(control.clone());
    let map = wave8_map();
    let hook = install_test_hook(&map);
    let cancel = CancellationToken::new();
    let fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let deps = host_deps(
        Arc::clone(&fixture.capture_calls),
        Arc::clone(&fixture.dimensions),
        controlled_encoder_override(&control, Arc::clone(&fixture.configurations)),
    );
    let (effective, cfg, caps) = {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("OpenH264 末位副屏");
        (
            entry.effective,
            entry.enc_cfg.clone(),
            entry.peer_caps.clone(),
        )
    };
    let request = EncoderSelectionRequest::for_recovery(
        effective,
        cfg,
        false,
        caps.supported_codecs.clone(),
        nndesk_session_core::resolve_h264_profile_hint(&caps),
    );
    let candidates = plan_encoder_candidates(&request);
    assert!(!candidates.is_empty(), "测试前置必须存在 OpenH264 基础候选");
    let current_index = candidates.iter().position(|candidate| {
        candidate.codec == effective.codec
            && candidate.config.chroma == effective.chroma
            && candidate.config.color_depth == effective.color_depth
            && (candidate.backend == EncoderBackendChoice::Hardware) == effective.hw_accelerated
    });
    assert_eq!(
        current_index,
        Some(candidates.len() - 1),
        "测试前置必须是当前 OpenH264 位于基础链末位，恢复裁剪后为空"
    );

    let (initial_generation, recovery_tx) =
        start_controlled_recovery_watcher(&map, &deps, &peers.host, &cancel);
    recovery_tx
        .send(Some(recovery_failure(1)))
        .expect("触发 OpenH264 末位恢复");
    wait_for_condition("OpenH264 完整链恢复尚未提交", || {
        map.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&1)
            .is_some_and(|entry| {
                entry.generation > initial_generation
                    && entry.active_rebuild_owner.is_none()
                    && !entry.rebuild_retry_in_flight
                    && !entry.runner.is_budget_paused()
            })
    })
    .await;
    assert_eq!(control.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(hook.recovery_claim_calls(), 1);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("OpenH264 恢复成功的副屏");
        assert_eq!(entry.config_generation, 1);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!(entry.effective.codec, VideoCodecKind::H264);
        assert!(!entry.effective.hw_accelerated);
        assert!(!entry.prefer_hw);
        assert!(entry.pending_sync.is_none());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 退避重试的配置代次过期时，claim 必须在锁内拒绝且不修改最新状态。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_retry_claim_rejects_stale_config_generation() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let generation = {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("退避重试副屏");
        let generation = entry.generation;
        entry.config_generation = 2;
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                entry.requested_codec,
                entry.prefer_hw,
                wave8_config(),
                wave8_peer_caps(),
                vec![test_descriptor(1, 64, 64)],
            )
            .with_requires_rebuild(false),
        );
        generation
    };

    let outcome = map.claim_recovery(1, generation, Some(1));
    assert!(matches!(outcome, super::RecoveryClaim::StaleConfig));
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("过期重试不得修改最新副屏");
        assert_eq!(entry.config_generation, 2);
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| !pending.requires_rebuild)
        );
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// claim 接管 inplace pending 后，原地重试和 rebalance 都不得提前解除故障暂停。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claim_recovery_pending_inplace_retry_cannot_release_in_flight() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264(&map, &cancel);
    let generation = {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("inplace pending 副屏");
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                entry.requested_codec,
                entry.prefer_hw,
                wave8_config(),
                wave8_peer_caps(),
                vec![test_descriptor(1, 64, 64)],
            )
            .with_requires_rebuild(false),
        );
        entry.runner.set_budget_paused(true);
        entry.generation
    };
    let task_id = match map.claim_recovery(1, generation, None) {
        super::RecoveryClaim::Acquired(_, task_id) => task_id,
        _ => panic!("inplace pending 应可被恢复 claim 接管"),
    };

    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let before = entries.get(&1).expect("待重试副屏").enc_cfg.clone();
        super::retry_pending_inplace(
            &mut entries,
            &std::collections::HashSet::from([1]),
            &nndesk_proto::domain::stream::plan_display_budgets(500, 2, 60),
        );
        let entry = entries.get(&1).expect("原地重试不得清除重建状态");
        assert_eq!(entry.enc_cfg, before);
        assert_eq!(entry.active_rebuild_owner, Some(task_id));
        assert!(entry.rebuild_retry_in_flight);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.requires_rebuild)
        );
        assert!(entry.runner.is_budget_paused());
    }

    map.rebalance();
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("rebalance 不得提前恢复故障 runner");
        assert_eq!(entry.active_rebuild_owner, Some(task_id));
        assert!(entry.rebuild_retry_in_flight);
        assert!(entry.runner.is_budget_paused());
    }

    let config_generation = map
        .inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&1)
        .expect("耗尽重试副屏")
        .config_generation;
    let action = map.complete_recovery_exhaustion(1, generation, config_generation, task_id, 1);
    assert!(matches!(action, super::RecoveryExhaustionAction::Retry(_)));
    let retry_task_id = match map.claim_recovery(1, generation, Some(config_generation)) {
        super::RecoveryClaim::Acquired(snapshot, retry_task_id) => {
            assert_eq!(snapshot.config_generation, config_generation);
            assert!(
                snapshot
                    .pending_sync
                    .as_ref()
                    .is_some_and(|pending| pending.requires_rebuild)
            );
            retry_task_id
        }
        _ => panic!("本轮耗尽后的 pending 不得把自己误判为 Busy"),
    };
    assert_ne!(retry_task_id, task_id);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("耗尽后允许继续恢复");
        assert_eq!(entry.active_rebuild_owner, Some(retry_task_id));
        assert!(entry.rebuild_retry_in_flight);
        assert!(entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// 同 Codec/HW 的重建 pending 不得被原地补偿路径清除或改写。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requires_rebuild_pending_is_never_downgraded_to_inplace() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("待重建副屏");
        entry.pending_sync = Some(
            PendingSubordinateSync::new(
                entry.requested_codec,
                entry.prefer_hw,
                wave8_config(),
                wave8_peer_caps(),
                vec![test_descriptor(1, 64, 64)],
            )
            .with_requires_rebuild(true),
        );
        let before = entry.enc_cfg.clone();
        super::retry_pending_inplace(
            &mut entries,
            &std::collections::HashSet::from([1]),
            &nndesk_proto::domain::stream::plan_display_budgets(500, 2, 60),
        );
        let entry = entries.get(&1).expect("重建 pending 副屏");
        assert_eq!(entry.enc_cfg, before);
        assert!(
            entry
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.requires_rebuild),
            "需要重建的 pending 不得被 Reconfigure 清除"
        );
    }
    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// 旧任务在配置代次推进后失败，只释放所有权，不得覆写或暂停最新的就地配置。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_rebuild_failure_preserves_latest_inplace_configuration() {
    let map = wave8_map();
    let cancel = CancellationToken::new();
    let _fixture = Wave8Fixture::insert_h264_hardware(&map, &cancel);
    let task_id = 41;
    {
        let mut entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get_mut(&1).expect("最新就地配置副屏");
        entry.config_generation = 2;
        entry.enc_cfg.width = 128;
        entry.enc_cfg.height = 128;
        entry.active_rebuild_owner = Some(task_id);
        entry.rebuild_retry_in_flight = true;
        entry.runner.set_budget_paused(false);
    }
    let stale = PendingSubordinateSync::new(
        VideoCodecKind::Hevc,
        true,
        wave8_config(),
        wave8_peer_caps(),
        vec![test_descriptor(1, 64, 64)],
    );
    map.fail_rebuild_owner(1, task_id, 1, stale);
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("旧失败不得破坏最新副屏");
        assert_eq!(entry.config_generation, 2);
        assert_eq!(entry.requested_codec, VideoCodecKind::H264);
        assert_eq!((entry.enc_cfg.width, entry.enc_cfg.height), (128, 128));
        assert!(entry.pending_sync.is_none());
        assert!(entry.active_rebuild_owner.is_none());
        assert!(!entry.rebuild_retry_in_flight);
        assert_eq!(entry.rebuild_retry_attempts, 0);
        assert!(entry.next_rebuild_retry_at.is_none());
        assert!(!entry.runner.is_budget_paused());
    }

    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}

/// 副屏热重建同样遵循独占采集租约分阶段交接，并发布编码器真实 `negotiated_config()` 的降级色度。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subordinate_display_rebuild_uses_exclusive_lease_handoff() {
    struct LeaseCapturer {
        display_id: u16,
        held: bool,
        sent_frame: bool,
        state: Arc<Mutex<(std::collections::HashSet<u16>, Vec<String>)>>,
    }
    impl Drop for LeaseCapturer {
        fn drop(&mut self) {
            if self.held {
                self.held = false;
                let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
                g.0.remove(&self.display_id);
                g.1.push(format!("drop:{}", self.display_id));
            }
        }
    }
    impl ScreenCapturer for LeaseCapturer {
        fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
            Ok(vec![DisplayInfo {
                id: self.display_id,
                ..DisplayInfo::default()
            }])
        }
        fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
            Ok(())
        }
        fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
            if self.sent_frame {
                return Ok(CaptureOutcome::Unchanged);
            }
            self.sent_frame = true;
            Ok(CaptureOutcome::Frame(CapturedFrame {
                display_id: self.display_id,
                width: 160,
                height: 90,
                stride: 160 * 4,
                pixel_format: PixelFormat::Bgra8,
                capture_timestamp_us: 1_000,
                dirty_rects: Vec::new(),
                data: vec![64; 160 * 90 * 4],
                cursor: None,
            }))
        }
        fn backend_label(&self) -> Option<&'static str> {
            Some("DXGI")
        }
        fn suspend_capture_lease(&mut self) -> Result<(), AppError> {
            if self.held {
                self.held = false;
                let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
                g.0.remove(&self.display_id);
                g.1.push(format!("suspend:{}", self.display_id));
            }
            Ok(())
        }
        fn resume_capture_lease(&mut self) -> Result<(), AppError> {
            if !self.held {
                let mut g = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if !g.0.insert(self.display_id) {
                    g.1.push(format!("open_denied:{}", self.display_id));
                    return Err(AppError::Media(
                        "DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned(),
                    ));
                }
                g.1.push(format!("open:{}", self.display_id));
                self.held = true;
                self.sent_frame = false;
            }
            Ok(())
        }
    }
    struct DowngradingEncoder {
        codec: VideoCodecKind,
        hw: bool,
        cfg: EncoderConfig,
        chroma: ChromaSubsampling,
        kf: bool,
    }
    impl VideoEncoder for DowngradingEncoder {
        fn kind(&self) -> VideoCodecKind {
            self.codec
        }
        fn is_hardware(&self) -> bool {
            self.hw
        }
        fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
            self.cfg = cfg.clone();
            Ok(())
        }
        fn negotiated_config(&self) -> Option<EncoderConfig> {
            let mut cfg = self.cfg.clone();
            cfg.chroma = self.chroma;
            cfg.color_depth = ColorDepth::Bit8;
            Some(cfg)
        }
        fn request_keyframe(&mut self) {
            self.kf = true;
        }
        fn encode(
            &mut self,
            _frame: &CapturedFrame,
            out: &mut Vec<u8>,
        ) -> Result<EncodedPacketMeta, AppError> {
            let is_keyframe = self.kf;
            self.kf = false;
            out.clear();
            if self.codec == VideoCodecKind::Hevc && is_keyframe {
                out.extend_from_slice(&[
                    0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x44, 0x01, 0, 0,
                    0, 1, 0x26, 0x01,
                ]);
            } else if is_keyframe {
                out.extend_from_slice(&[
                    0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 1, 0x65, 0x88,
                ]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]);
            }
            Ok(EncodedPacketMeta {
                is_keyframe,
                encode_time_us: 1,
                is_hdr10: false,
                is_chroma_444: self.chroma == ChromaSubsampling::Yuv444,
            })
        }
    }

    let peers = loopback_peers().await;
    let lease_state = Arc::new(Mutex::new((
        std::collections::HashSet::<u16>::new(),
        Vec::<String>::new(),
    )));
    let downgrade = Arc::new(AtomicBool::new(false));
    let downgrade_ov = Arc::clone(&downgrade);
    let override_ctor: EncoderSelectionOverride = Arc::new(move |candidate| {
        let is_hw = candidate.backend == EncoderBackendChoice::Hardware;
        let backend = if is_hw {
            CodecBackendKind::MfGenericHardware
        } else {
            CodecBackendKind::OpenH264Software
        };
        let chroma = if downgrade_ov.load(Ordering::SeqCst) {
            ChromaSubsampling::Yuv420
        } else {
            candidate.config.chroma
        };
        Ok((
            backend,
            Box::new(DowngradingEncoder {
                codec: candidate.codec,
                hw: is_hw,
                cfg: candidate.config.clone(),
                chroma,
                kf: true,
            }),
        ))
    });
    let mut deps = host_deps(
        Arc::new(AtomicUsize::new(0)),
        Arc::new(Mutex::new((160, 90))),
        override_ctor,
    );
    deps.prefer_hardware_encoder = true;
    deps.prefer_vram_zero_copy = false;
    let lease_cap = Arc::clone(&lease_state);
    deps.capturer_factory = Arc::new(move |display_id, _| {
        let mut g = lease_cap.lock().unwrap_or_else(|p| p.into_inner());
        if !g.0.insert(display_id) {
            g.1.push(format!("open_denied:{display_id}"));
            return Err(AppError::Media(
                "DXGI_ERROR_ACCESS_DENIED (0x80070005)".to_owned(),
            ));
        }
        g.1.push(format!("open:{display_id}"));
        Ok(Box::new(LeaseCapturer {
            display_id,
            held: true,
            sent_frame: false,
            state: Arc::clone(&lease_cap),
        }))
    });
    let map = test_map();
    let cancel = CancellationToken::new();
    let mut caps = wave8_peer_caps();
    caps.supported_codecs = vec![VideoCodecKind::Hevc, VideoCodecKind::H264];
    caps.supports_yuv444 = true;
    let displays = vec![test_descriptor(1, 160, 90)];
    let initial_cfg = test_config(12_000);
    map.subscribe_display(
        &deps,
        &peers.host,
        &cancel,
        SubscribeDisplayRequest {
            display_id: 1,
            codec: VideoCodecKind::H264,
            base_cfg: &initial_cfg,
            peer_caps: &caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await
    .expect("subscribe subordinate display 1");

    downgrade.store(true, Ordering::SeqCst);
    let mut next_cfg = initial_cfg.clone();
    next_cfg.chroma = ChromaSubsampling::Yuv444;
    map.sync_all_runners(
        &deps,
        &peers.host,
        &cancel,
        SyncSubordinatesRequest {
            codec: VideoCodecKind::Hevc,
            base_cfg: &next_cfg,
            peer_caps: &caps,
            displays: &displays,
            prefer_hw: true,
        },
    )
    .await;

    {
        let g = lease_state.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!g.1.iter().any(|e| e.starts_with("open_denied:")));
        let suspend_pos = g.1.iter().position(|e| e == "suspend:1").unwrap();
        let second_open_pos =
            g.1.iter()
                .enumerate()
                .filter_map(|(i, e)| (e == "open:1").then_some(i))
                .nth(1)
                .unwrap();
        assert!(suspend_pos < second_open_pos);
    }
    {
        let entries = map.inner.lock().unwrap_or_else(|p| p.into_inner());
        let entry = entries.get(&1).expect("subordinate display 1");
        assert_eq!(entry.codec, VideoCodecKind::Hevc);
        assert_eq!(entry.effective.chroma, ChromaSubsampling::Yuv420);
    }
    cancel.cancel();
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

#[path = "../shared/cursor_wave13_unit_shared.rs"]
mod wave13_contract;

/// Issue #65 B2 回归：验证确认主屏切屏失败或重试耗尽后，仅当编排器逻辑 `active_display_id`
/// 仍停留在失败目标时才回退至采集线程实际仍在抓取的显示器 ID，并通过回环控制通道向观看端
/// 推送纠偏后的权威 `ControlMessage::NegotiateStream`；且更新切屏目标 C 取代 B 后不会发出过期回滚包。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orchestrator_reconcile_active_display_rolls_back_failed_target_without_clobbering_newer_switch()
 {
    use nndesk_proto::AuthMethod;
    use nndesk_proto::{AccessMode, SessionId};
    use nndesk_session_core::{ControlMessage, ViewerConnectRequest, ViewerSessionOrchestrator};

    let orchestrator = test_orchestrator();
    orchestrator.update_displays(vec![
        test_descriptor(0, 1920, 1080),
        test_descriptor(1, 1280, 720),
        test_descriptor(2, 1600, 900),
    ]);
    let now = chrono::Utc::now();
    let pin = orchestrator
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], now, 600, false)
        .expect("pin");

    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("host ep"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("viewer ep"),
    );
    let target = host_ep.local_peer_address().expect("host addr");
    let host_id = host_ep.local_endpoint_id();

    let host_clone = Arc::clone(&orchestrator);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("host handshake")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id,
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    let viewer_session = viewer
        .connect(
            ViewerConnectRequest {
                target,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "viewer-reconcile".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("viewer connect");
    let record = accept_task.await.expect("accept task");
    let sid = record.session_id;
    let peers = loopback_peers().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    assert!(
        orchestrator
            .reconcile_active_display_if_matches(SessionId::new(), 1, 0)
            .is_none()
    );
    assert!(
        orchestrator
            .reconcile_active_display_if_matches(sid, 0, 0)
            .is_none()
    );

    // 场景 1：观看端请求 A(0) -> B(1)，宿主机切屏失败后回退到 A(0) 并推送权威 NegotiateStream(0)
    let mut injector = NoopInputInjector;
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 1 },
            &mut injector,
        )
        .expect("switch to display 1");
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    let mut optimistic_b = record.negotiated.clone();
    optimistic_b.display_id = 1;
    viewer
        .update_negotiated(viewer_session.generation, optimistic_b)
        .expect("viewer tracks requested display 1");
    assert_eq!(viewer.snapshot().active_display_id, Some(1));

    assert!(
        orchestrator
            .reconcile_active_display_if_matches(sid, 2, 0)
            .is_none(),
        "过期失败目标 2 不得覆盖当前逻辑目标 1"
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(1));

    let restored_neg = orchestrator
        .reconcile_active_display_if_matches(sid, 1, 0)
        .expect("匹配失败目标 1 时必须回退至实际采集屏 0 并返回权威协商");
    assert_eq!(restored_neg.display_id, 0);
    assert_eq!(orchestrator.active_display_id(sid), Some(0));

    let latest_neg = orchestrator
        .session_negotiated_if_active_display(sid, restored_neg.display_id)
        .expect("发送前复核必须确认当前活跃屏仍为 0");
    assert_eq!(latest_neg.display_id, 0);
    webrtc_slot
        .send_control_prefer_p2p(&peers.host, &ControlMessage::NegotiateStream(latest_neg))
        .await
        .expect("发送回滚纠偏 NegotiateStream");
    match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("接收回滚 NegotiateStream 超时")
        .expect("读取控制消息")
    {
        Some(ControlMessage::NegotiateStream(received)) => {
            assert_eq!(received.display_id, 0);
            viewer
                .update_negotiated(viewer_session.generation, received)
                .expect("viewer 消费回滚协商");
        }
        other => panic!("期望收到 NegotiateStream(display_id=0)，实际：{other:?}"),
    }
    assert_eq!(viewer.snapshot().active_display_id, Some(0));

    // 场景 2：更新切屏到 C(2) 取代失败目标 B(1) 后，迟到回滚与复核均不得推送过期 NegotiateStream(0)
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 2 },
            &mut injector,
        )
        .expect("switch to display 2");
    assert_eq!(orchestrator.active_display_id(sid), Some(2));
    assert!(
        orchestrator
            .reconcile_active_display_if_matches(sid, 1, 0)
            .is_none(),
        "滞后的 B(1) 回滚不得覆写更新的目标 C(2)"
    );
    assert!(
        orchestrator
            .session_negotiated_if_active_display(sid, 0)
            .is_none(),
        "活跃屏已切换至 C(2) 时发送前复核必须拦截过期 NegotiateStream(0)"
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(2));
    assert!(
        tokio::time::timeout(Duration::from_millis(120), peers.viewer.recv_control())
            .await
            .is_err(),
        "被更新切屏取代的回滚不得发出过期 NegotiateStream(0)"
    );

    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// Issue #65 B2 回归：使用 `Notify` 屏障将滞留在传输层中的旧回滚 `NegotiateStream(A)` 阻塞到
/// 观看端已切换至 `C` 之后再释放，并随后下发已确认切屏的权威 `NegotiateStream(C)`，
/// 证明观看端最终确定性地收敛到 `Some(C)`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_rollback_negotiate_is_overridden_by_ordered_confirmed_switch_negotiate() {
    use nndesk_proto::AuthMethod;
    use nndesk_proto::{AccessMode, SessionId};
    use nndesk_session_core::{ControlMessage, ViewerConnectRequest, ViewerSessionOrchestrator};

    let orchestrator = test_orchestrator();
    orchestrator.update_displays(vec![
        test_descriptor(0, 1920, 1080),
        test_descriptor(1, 1280, 720),
        test_descriptor(2, 2560, 1440),
    ]);
    let now = chrono::Utc::now();
    let pin = orchestrator
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], now, 600, false)
        .expect("pin");

    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer endpoint"),
    );
    let target = host_ep.local_peer_address().expect("host addr");
    let host_id = host_ep.local_endpoint_id();

    let host_clone = Arc::clone(&orchestrator);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("host handshake")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id,
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    let viewer_session = viewer
        .connect(
            ViewerConnectRequest {
                target,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "viewer-b2-barrier".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("viewer connect");
    let record = accept_task.await.expect("accept task");
    let sid = record.session_id;
    let mut injector = NoopInputInjector;
    let peers = loopback_peers().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    // 1. A(0) -> B(1) 切屏失败并回滚到 A(0)，但模拟在途回滚 NegotiateStream(0) 被网络屏障延迟。
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 1 },
            &mut injector,
        )
        .expect("switch to B");
    let restored_a = orchestrator
        .reconcile_active_display_if_matches(sid, 1, 0)
        .expect("rollback B -> A");
    let delayed_a_neg = orchestrator
        .session_negotiated_if_active_display(sid, restored_a.display_id)
        .expect("negotiated A before delay");
    assert_eq!(delayed_a_neg.display_id, 0);

    let rollback_entered = Arc::new(Notify::new());
    let release_rollback = Arc::new(Notify::new());
    let entered_tx = Arc::clone(&rollback_entered);
    let release_rx = Arc::clone(&release_rollback);
    let host_for_delayed = Arc::clone(&peers.host);
    let slot_for_delayed = webrtc_slot.clone();
    let delayed_send_task = tokio::spawn(async move {
        entered_tx.notify_one();
        release_rx.notified().await;
        let msg = ControlMessage::NegotiateStream(delayed_a_neg);
        slot_for_delayed
            .send_control_prefer_p2p(&host_for_delayed, &msg)
            .await
            .expect("send delayed rollback NegotiateStream(A)");
    });
    rollback_entered.notified().await;

    // 2. 在旧回滚 NegotiateStream(A) 尚未抵达观看端时，观看端切换至 C(2) 并由宿主机确认成功。
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 2 },
            &mut injector,
        )
        .expect("switch to C");
    let mut optimistic_c = record.negotiated.clone();
    optimistic_c.display_id = 2;
    viewer
        .update_negotiated(viewer_session.generation, optimistic_c)
        .expect("viewer switches to C");
    assert_eq!(viewer.snapshot().active_display_id, Some(2));
    assert_eq!(orchestrator.active_display_id(sid), Some(2));

    let authoritative_c_neg = orchestrator
        .session_negotiated_if_active_display(sid, 2)
        .expect("authoritative NegotiateStream(C) after confirm");
    assert_eq!(authoritative_c_neg.display_id, 2);

    // 3. 释放被屏障拦截的旧回滚 NegotiateStream(A)，随后在 runner_op_lock 下发出权威 NegotiateStream(C)。
    release_rollback.notify_one();
    delayed_send_task.await.expect("delayed rollback task");
    let first_msg = tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("recv delayed A timeout")
        .expect("recv delayed A err");
    match first_msg {
        Some(ControlMessage::NegotiateStream(neg_a)) => {
            assert_eq!(neg_a.display_id, 0);
            viewer
                .update_negotiated(viewer_session.generation, neg_a)
                .expect("viewer processes delayed A");
            assert_eq!(viewer.snapshot().active_display_id, Some(0));
        }
        other => panic!("期望先收到滞后的 NegotiateStream(A=0)，实际：{other:?}"),
    }

    webrtc_slot
        .send_control_prefer_p2p(
            &peers.host,
            &ControlMessage::NegotiateStream(authoritative_c_neg),
        )
        .await
        .expect("send authoritative NegotiateStream(C)");
    let second_msg = tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("recv authoritative C timeout")
        .expect("recv authoritative C err");
    match second_msg {
        Some(ControlMessage::NegotiateStream(neg_c)) => {
            assert_eq!(neg_c.display_id, 2);
            viewer
                .update_negotiated(viewer_session.generation, neg_c)
                .expect("viewer converges to authoritative C");
        }
        other => panic!("期望后收到权威 NegotiateStream(C=2)，实际：{other:?}"),
    }
    assert_eq!(
        viewer.snapshot().active_display_id,
        Some(2),
        "权威 NegotiateStream(C) 到达后观看端必须确定性收敛到 C(2)"
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(2));
    assert_ne!(sid, SessionId::new());

    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// 模拟物理重编号的采集器：记录每次切屏调用，并仅在命中 `renumber_on_select` 目标后才切换到目标重编号帧 ID。
struct RenumberingCapturer {
    selected: Arc<Mutex<Vec<u16>>>,
    actual_frame_display_id: Arc<Mutex<u16>>,
    renumber_on_select: Option<(u16, u16)>,
    active_device_name: Option<String>,
    device_name_after_switch: Option<String>,
}

impl RenumberingCapturer {
    /// 构造默认不触发重编号切换、持续输出 `actual_frame_display_id` 的采集器。
    fn new(selected: Arc<Mutex<Vec<u16>>>, actual_frame_display_id: Arc<Mutex<u16>>) -> Self {
        Self {
            selected,
            actual_frame_display_id,
            renumber_on_select: None,
            active_device_name: None,
            device_name_after_switch: None,
        }
    }
}

impl ScreenCapturer for RenumberingCapturer {
    /// 返回三块显示器拓扑，满足启动与切屏查询。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![
            DisplayInfo {
                id: 0,
                name: r"\\.\DISPLAY1".to_owned(),
                width: 1920,
                height: 1080,
                is_primary: true,
                ..DisplayInfo::default()
            },
            DisplayInfo {
                id: 1,
                name: r"\\.\DISPLAY2".to_owned(),
                width: 1280,
                height: 720,
                ..DisplayInfo::default()
            },
            DisplayInfo {
                id: 2,
                name: r"\\.\DISPLAY3".to_owned(),
                width: 2560,
                height: 1440,
                ..DisplayInfo::default()
            },
        ])
    }

    /// 记录被调用的切屏目标，并在匹配 `renumber_on_select` 时翻转为重编号后的实际输出帧 ID 与设备名。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        self.selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(display_id);
        if let Some((expected, renumbered)) = self.renumber_on_select
            && display_id == expected
        {
            *self
                .actual_frame_display_id
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = renumbered;
            self.active_device_name = self.device_name_after_switch.clone();
        }
        Ok(())
    }

    /// 设备名精确切屏入口与 `select_display` 复用同一重编号切换语义。
    fn select_display_for_device(
        &mut self,
        display_id: u16,
        _device_name: &str,
    ) -> Result<(), AppError> {
        self.select_display(display_id)
    }

    fn active_display_device_name(&self) -> Option<&str> {
        self.active_device_name.as_deref()
    }

    fn selected_display_id(&self) -> Option<u16> {
        Some(
            *self
                .actual_frame_display_id
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        )
    }

    /// 持续输出带有权威 `actual_frame_display_id` 的真实帧。
    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let display_id = *self
            .actual_frame_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let width = 64u32;
        let height = 64u32;
        let stride = width * 4;
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id,
            width,
            height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1_000,
            dirty_rects: Vec::new(),
            data: vec![64; (stride * height) as usize],
            cursor: None,
        }))
    }
}

/// 辅助创建与真实回环 endpoint 配对的编排器会话，复用 B2 测试夹具避免重复样板。
async fn setup_b2_session_fixture() -> (
    Arc<HostSessionOrchestrator>,
    nndesk_proto::SessionId,
    Arc<IrohTransportEndpoint>,
    Arc<IrohTransportEndpoint>,
    LoopbackPeers,
    nndesk_session_core::ViewerSessionOrchestrator,
    nndesk_proto::SessionGeneration,
    nndesk_proto::StreamNegotiation,
) {
    setup_b2_session_fixture_with_enumerator(None).await
}

/// 构造可选注入显示器枚举器的 B2/B8 会话夹具，避免触碰真实宿主机显示器。
async fn setup_b2_session_fixture_with_enumerator(
    enumerator: Option<
        Arc<dyn Fn() -> Vec<nndesk_session_core::ports::media::DisplayInfo> + Send + Sync>,
    >,
) -> (
    Arc<HostSessionOrchestrator>,
    nndesk_proto::SessionId,
    Arc<IrohTransportEndpoint>,
    Arc<IrohTransportEndpoint>,
    LoopbackPeers,
    nndesk_session_core::ViewerSessionOrchestrator,
    nndesk_proto::SessionGeneration,
    nndesk_proto::StreamNegotiation,
) {
    use nndesk_proto::AccessMode;
    use nndesk_proto::AuthMethod;
    use nndesk_session_core::{ViewerConnectRequest, ViewerSessionOrchestrator};

    let mut orch = HostSessionOrchestrator::new(
        AccessPolicy::default(),
        HostSessionConfig {
            host_name: "wave6-test".to_owned(),
            host_os: DeviceOs::Windows,
            capabilities: CodecCapabilities::default(),
            displays: vec![test_descriptor(0, 1_920, 1_080)],
            default_profile: StreamProfile::balanced(),
        },
        Arc::new(DefaultHostAuthVerifier),
        None,
    )
    .expect("构造 Wave 6 测试编排器");
    if let Some(enumerate) = enumerator {
        orch = orch.with_display_enumerator(enumerate);
    }
    let orchestrator = Arc::new(orch);
    orchestrator.update_displays(vec![
        test_descriptor(0, 1920, 1080),
        test_descriptor(1, 1280, 720),
        test_descriptor(2, 2560, 1440),
    ]);
    let now = chrono::Utc::now();
    let pin = orchestrator
        .rotate_temporary_pin([2, 3, 4, 5, 6, 7, 8, 9], now, 600, false)
        .expect("pin");
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer endpoint"),
    );
    let target = host_ep.local_peer_address().expect("host addr");
    let host_id = host_ep.local_endpoint_id();

    let host_clone = Arc::clone(&orchestrator);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("host handshake")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id,
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    let viewer_session = viewer
        .connect(
            ViewerConnectRequest {
                target,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "viewer-b2-locked".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("viewer connect");
    let record = accept_task.await.expect("accept task");
    let peers = loopback_peers().await;
    (
        orchestrator,
        record.session_id,
        host_ep,
        viewer_ep,
        peers,
        viewer,
        viewer_session.generation,
        record.negotiated,
    )
}

/// B2 回归：主屏从独立初始 ID `3` 出发，请求切屏到 `requested=1` 后仅在 `select_display(1)` 被调用后
/// 才发射重编号帧 `actual=0`；编排器、运行器、光标路由与发出的 `NegotiateStream` 必须经确认路径全部收敛到 `0`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b2_confirm_switch_converges_to_renumbered_actual_display_id() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, viewer, viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    #[cfg(windows)]
    let device_name_after_switch = nndesk_media::CaptureFactory::enumerate_displays()
        .ok()
        .and_then(|displays| {
            displays
                .into_iter()
                .find(|d| d.id == 1)
                .map(|d| d.name)
                .filter(|name| !name.trim().is_empty())
        });
    #[cfg(not(windows))]
    let device_name_after_switch: Option<String> = None;

    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(3u16));
    let mut capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    capturer.renumber_on_select = Some((1, 0));
    capturer.device_name_after_switch = device_name_after_switch;
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        3,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 3,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 3)
            .expect("attach primary runner");
    }

    // 同步等待首帧（display_id=3）真实穿过采集与编码管线，避免仅读到 initial_display_id 初始值就提前切屏。
    let encoded_rx = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .encoded_receiver()
        .clone();
    let sync_deadline = Instant::now() + Duration::from_secs(2);
    let initial_frame = loop {
        match encoded_rx.try_recv() {
            Ok(frame) => break frame,
            Err(err) if err.is_empty() => {
                assert!(
                    Instant::now() < sync_deadline,
                    "未在期限内消费到初始帧 display_id=3"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Err(_) => {
                panic!("等待初始帧期间编码输出通道已关闭");
            }
        }
    };
    assert_eq!(initial_frame.header.display_id, 3);
    assert_eq!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .active_display_id(),
        3
    );

    // 模拟观看端请求切屏至 B(1)，底层在 select_display(1) 后重编号出帧为 0。
    let switch_rev = orchestrator
        .handle_switch_display_control(sid, 1)
        .expect("orchestrator switches to requested display 1");
    assert_eq!(orchestrator.active_display_id(sid), Some(1));

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    crate::session_control::run_locked_explicit_display_switch(
        crate::session_control::ExplicitSwitchArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            subordinate_runners: &streams,
            media_runner: &primary_runner,
            capture_backend: "Stub",
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        1,
        switch_rev,
    )
    .await;

    assert_eq!(
        *selected.lock().unwrap_or_else(|p| p.into_inner()),
        vec![1],
        "必须经由 select_display/select_display_for_device(1) 触发重编号确认路径"
    );
    assert_eq!(
        orchestrator.active_display_id(sid),
        Some(0),
        "编排器必须提交物理重编号后的 actual_display_id=0"
    );
    assert!(
        orchestrator
            .session_negotiated_if_active_display(sid, 0)
            .is_some(),
        "编排器确认路径必须处于已提交的 display_id=0"
    );
    let runner_actual = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .active_display_id();
    assert_eq!(
        runner_actual, 0,
        "确认路径必须使运行器从 3 切换收敛到重编号后的 0"
    );
    assert!(
        !streams.cursor.primary_cursor_route_needs_recovery(0),
        "确认路径完成后主屏光标路由不得处于需要恢复的状态"
    );
    // 接收首帧确认后的 NegotiateStream 必须携带 display_id=0。
    match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("recv NegotiateStream timeout")
        .expect("recv NegotiateStream err")
    {
        Some(ControlMessage::NegotiateStream(neg)) => {
            assert_eq!(neg.display_id, 0);
            viewer
                .update_negotiated(viewer_gen, neg)
                .expect("viewer applies renumbered negotiate");
            assert_eq!(viewer.snapshot().active_display_id, Some(0));
        }
        other => panic!("期望收到 NegotiateStream(display_id=0)，实际：{other:?}"),
    }

    // 验证 confirm_active_display_if_matches 拒绝过期目标覆写。
    assert!(
        orchestrator
            .confirm_active_display_if_matches(sid, 1, 2)
            .is_none()
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(0));

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B2 回归：在真实 `runner_op_lock` 被占用期间，排队的显式/ABR 切屏 B(1) 若在等待锁期间
/// 被新目标 C(2) 取代或回滚至 A(0)，释放锁后必须完全跳过对 B(1) 的物理 `confirm_primary_display_switch`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b2_superseded_queued_switch_skips_physical_confirm_under_runner_op_lock() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let runner = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::clone(&selected),
            Arc::new(Mutex::new(0u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 0)
            .expect("attach primary runner");
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let mut injector = NoopInputInjector;

    // 1. 显式切屏 B(1) 排队等待 runner_op_lock 期间被 C(2) 取代。
    let rev_b = orchestrator
        .handle_switch_display_control(sid, 1)
        .expect("switch to B");
    let guard = runner_op_lock.lock().await;
    let lock_explicit = Arc::clone(&runner_op_lock);
    let orch_explicit = Arc::clone(&orchestrator);
    let streams_explicit = streams.clone();
    let runner_explicit = Arc::clone(&primary_runner);
    let slot_explicit = webrtc_slot.clone();
    let peer_explicit = Arc::clone(&peers.host);
    let explicit_task = tokio::spawn(async move {
        crate::session_control::run_locked_explicit_display_switch(
            crate::session_control::ExplicitSwitchArgs {
                runner_op_lock: &lock_explicit,
                orchestrator: &orch_explicit,
                session_id: sid,
                subordinate_runners: &streams_explicit,
                media_runner: &runner_explicit,
                capture_backend: "Stub",
                webrtc_slot: &slot_explicit,
                peer: &peer_explicit,
            },
            1,
            rev_b,
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 2 },
            &mut injector,
        )
        .expect("supersede B with C");
    drop(guard);
    explicit_task.await.expect("explicit task finished");
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "被 C(2) 取代的显式切屏 B(1) 不得触发物理切屏"
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(2));

    // 2. ABR switch_to_confirm B(1) 排队等待 runner_op_lock 期间被回滚至 A(0)。
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 1 },
            &mut injector,
        )
        .expect("switch to B for ABR");
    let guard = runner_op_lock.lock().await;
    let lock_abr = Arc::clone(&runner_op_lock);
    let orch_abr = Arc::clone(&orchestrator);
    let streams_abr = streams.clone();
    let runner_abr = Arc::clone(&primary_runner);
    let slot_abr = webrtc_slot.clone();
    let peer_abr = Arc::clone(&peers.host);
    let abr_task = tokio::spawn(async move {
        let mut pending = Some(1u16);
        let mut retries = 1u8;
        crate::session_pumps::run_locked_abr_display_switch_confirm(
            crate::session_pumps::AbrSwitchConfirmArgs {
                runner_op_lock: &lock_abr,
                orchestrator: &orch_abr,
                session_id: sid,
                media_runner: &runner_abr,
                streams: &streams_abr,
                webrtc_slot: &slot_abr,
                peer: &peer_abr,
            },
            1,
            &mut pending,
            &mut retries,
            0,
        )
        .await;
        (pending, retries)
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    orchestrator
        .reconcile_active_display_if_matches(sid, 1, 0)
        .expect("rollback B -> A while ABR queued");
    drop(guard);
    let (pending_after, retries_after) = abr_task.await.expect("abr task finished");
    assert_eq!(pending_after, None, "被回滚的 ABR 待办必须清理");
    assert_eq!(retries_after, 0, "被回滚的 ABR 重试计数必须复位");
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "被 A(0) 回滚取代的 ABR 切屏 B(1) 不得触发物理切屏"
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(0));

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B2 回归：显式切屏 B(1) 通过前检并进入 `unsubscribe_display(1).await` 阻塞等待副屏回收期间，
/// 若编排器被更新目标 C(2) 取代，退订完成后二次复核必须拦截并跳过对 B(1) 的物理切屏。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b2_superseded_during_subordinate_teardown_skips_physical_switch() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let primary = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::clone(&selected),
            Arc::new(Mutex::new(0u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(primary)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 0)
            .expect("attach primary runner");
    }

    // 挂载阻塞式副屏 B(1)，确保退订停机精确卡在 `unsubscribe_display(1).await` 内部。
    let sub_entered = Arc::new(AtomicBool::new(false));
    let sub_release = Arc::new(AtomicBool::new(false));
    let _release_guard = ReleaseCaptureOnDrop(Arc::clone(&sub_release));
    let sub_dropped = Arc::new(AtomicBool::new(false));
    let sub_runner = spawn_boxed_runner(
        Box::new(BlockingCapturer {
            entered: Arc::clone(&sub_entered),
            release: Arc::clone(&sub_release),
            sent_frame: false,
            dropped: Arc::clone(&sub_dropped),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    {
        let mut entries = streams.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries.insert(1, test_entry(sub_runner, 1, CancellationToken::new()));
    }

    // 等待阻塞副屏采集线程进入 capture_next，确保后续停机确实受 barrier 控制。
    let entered_deadline = Instant::now() + Duration::from_secs(2);
    while !sub_entered.load(Ordering::Acquire) {
        assert!(
            Instant::now() < entered_deadline,
            "阻塞副屏未进入 capture_next"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // 先切换逻辑目标到 B(1)，让显式切屏任务顺利通过 runner_op_lock 前检并进入 unsubscribe_display(1)。
    let rev_b = orchestrator
        .handle_switch_display_control(sid, 1)
        .expect("switch to B(1)");

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let lock_task = Arc::clone(&runner_op_lock);
    let orch_task = Arc::clone(&orchestrator);
    let streams_task = streams.clone();
    let runner_task = Arc::clone(&primary_runner);
    let slot_task = webrtc_slot.clone();
    let peer_task = Arc::clone(&peers.host);
    let switch_task = tokio::spawn(async move {
        crate::session_control::run_locked_explicit_display_switch(
            crate::session_control::ExplicitSwitchArgs {
                runner_op_lock: &lock_task,
                orchestrator: &orch_task,
                session_id: sid,
                subordinate_runners: &streams_task,
                media_runner: &runner_task,
                capture_backend: "Stub",
                webrtc_slot: &slot_task,
                peer: &peer_task,
            },
            1,
            rev_b,
        )
        .await;
    });

    // 等到副屏 1 已从映射表摘除（证明已通过前检并正在 unsubscribe_display(1).await 的 stop_entry 中阻塞）。
    let teardown_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let still_present = streams
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&1);
        if !still_present {
            break;
        }
        assert!(
            Instant::now() < teardown_deadline,
            "显式切屏任务未进入 unsubscribe_display(1) 退订阶段"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // 确认任务仍在等待副屏回收 barrier，随后将逻辑目标改写为 C(2) 并放行退订。
    assert!(
        !switch_task.is_finished(),
        "释放 barrier 前显式切屏任务必须阻塞在 unsubscribe_display(1).await"
    );
    let mut injector = NoopInputInjector;
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 2 },
            &mut injector,
        )
        .expect("supersede B(1) with C(2) during teardown");
    sub_release.store(true, Ordering::Release);

    switch_task.await.expect("switch task finished");
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "退订副屏期间被 C(2) 取代后不得触发 B(1) 的物理切屏"
    );
    assert_eq!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .active_display_id(),
        0,
        "主采集器 active_display_id 必须保持原值 0"
    );
    assert_eq!(
        orchestrator.active_display_id(sid),
        Some(2),
        "编排器必须保持最新目标 C(2)"
    );

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8 回归：运行期按设备名透明恢复使原屏 A(`\\.\DISPLAY1`) 从 `0` 重编号为 `1`（C 继承 `0`）后，
/// 连续 3 拍 ABR 对账流程必须先收敛编排器、光标路由与观看端协商至 `1` 且零次误切回 `0`；
/// 随后显式切屏 `SwitchDisplay { display_id: 0 }`（目标 C）仍可正常物理切至 `0`；
/// 若在消费恢复事件前编排器已被更新切屏 `2` 取代，则恢复事件必须被丢弃而不覆写 `2`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_runtime_recovery_renumber_reconciles_abr_without_switching_back_to_reassigned_id() {
    use nndesk_session_core::ControlMessage;

    use crate::session_pumps::media::{
        DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
        settle_display_switch, sync_runner_switch_state,
    };

    let (orchestrator, sid, host_ep, viewer_ep, peers, viewer, viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(2, r"\\.\DISPLAY2", 2560, 1440, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(0u16));
    let mut capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    capturer.renumber_on_select = Some((0, 0));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 0)
            .expect("attach primary runner");
    }

    // 1. 等待初始帧 display_id=0 真实穿过管线。
    let encoded_rx = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .encoded_receiver()
        .clone();
    let sync_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match encoded_rx.try_recv() {
            Ok(frame) if frame.header.display_id == 0 => break,
            Ok(_) => {}
            Err(err) if err.is_empty() => {
                assert!(
                    Instant::now() < sync_deadline,
                    "未在期限内消费到初始帧 display_id=0"
                );
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Err(_) => panic!("等待初始帧期间编码输出通道已关闭"),
        }
    }
    assert_eq!(orchestrator.active_display_id(sid), Some(0));

    // 2. 模拟运行期按设备名透明恢复：A 从 0 重编号为 1（C 继承 0），并上报 RuntimeDisplayRecoveryEvent。
    *actual_frame_display_id
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = 1;
    let renumber_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let active = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .active_display_id();
        if active == 1 {
            break;
        }
        assert!(
            Instant::now() < renumber_deadline,
            "运行器未观测到重编号后的真实帧 display_id=1"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    selected.lock().unwrap_or_else(|p| p.into_inner()).clear();
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .expect("primary runner")
            .record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1");
    }

    // 3. 连续 3 拍运行生产 ABR 对账 + sync_runner_switch_state + display_switch_action。
    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let mut last_active_display = orchestrator.active_display_id(sid);
    let mut pending_display_switch: Option<u16> = Some(0);
    let mut display_switch_retries = 1u8;
    let mut last_runner_instance_id: Option<u64> = None;
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::for_startup();
    let rec_injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel_token = CancellationToken::new();
    let mut pending_recovery_negotiation: Option<crate::session_pumps::PendingRecoveryNegotiation> =
        None;
    for tick in 0..3 {
        let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &rec_injector,
                allow_live_enumerate: false,
                cancel: &cancel_token,
                pending_recovery_negotiation: &mut pending_recovery_negotiation,
            },
            &mut last_active_display,
            &mut pending_display_switch,
            &mut display_switch_retries,
        )
        .await;
        assert_eq!(reconciled, tick == 0, "仅第 1 拍应消费恢复事件");
        let current_active = orchestrator.active_display_id(sid);
        if current_active != last_active_display {
            last_active_display = current_active;
            if pending_display_switch != current_active {
                pending_display_switch = current_active;
            }
        }
        let mut switch_to_confirm = None;
        let mut observed_recovery_generation = 0u64;
        {
            let runner_guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
            let current_runner = runner_guard.as_ref().map(|r| {
                observed_recovery_generation = r.runtime_recovery_generation();
                (r.instance_id(), r.active_display_id())
            });
            sync_runner_switch_state(
                &mut last_runner_instance_id,
                &mut pending_display_switch,
                &mut display_switch_retries,
                current_runner,
                current_active,
            );
            let cursor_route_diverged =
                current_active.is_some_and(|t| streams.primary_cursor_route_needs_recovery(t));
            if cursor_route_diverged
                && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                && pending_display_switch.is_none()
                && let Some(target) = current_active
            {
                pending_display_switch = Some(target);
            }
            if let Some(target_display) = pending_display_switch
                && let Some(runner) = runner_guard.as_ref()
            {
                let action = if cursor_route_diverged
                    && display_switch_retries < MAX_DISPLAY_SWITCH_RETRIES
                {
                    DisplaySwitchAction::Send
                } else {
                    display_switch_action(
                        runner.active_display_id(),
                        target_display,
                        display_switch_retries,
                    )
                };
                if action == DisplaySwitchAction::Send {
                    switch_to_confirm = Some(target_display);
                }
                settle_display_switch(
                    action,
                    &mut pending_display_switch,
                    &mut display_switch_retries,
                );
            }
        }
        if let Some(target_display) = switch_to_confirm {
            crate::session_pumps::run_locked_abr_display_switch_confirm(
                crate::session_pumps::AbrSwitchConfirmArgs {
                    runner_op_lock: &runner_op_lock,
                    orchestrator: &orchestrator,
                    session_id: sid,
                    media_runner: &primary_runner,
                    streams: &streams,
                    webrtc_slot: &webrtc_slot,
                    peer: &peers.host,
                },
                target_display,
                &mut pending_display_switch,
                &mut display_switch_retries,
                observed_recovery_generation,
            )
            .await;
        }
        if tick == 0 {
            assert_eq!(orchestrator.active_display_id(sid), Some(1));
            assert_eq!(pending_display_switch, None);
            assert_eq!(display_switch_retries, 0);
            assert!(
                !streams.primary_cursor_route_needs_recovery(1),
                "对账后目标屏 1 的光标路由必须立即转为已收敛"
            );
            match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
                .await
                .expect("recv reconciled NegotiateStream timeout")
                .expect("recv reconciled NegotiateStream err")
            {
                Some(ControlMessage::NegotiateStream(neg)) => {
                    assert_eq!(neg.display_id, 1);
                    viewer
                        .update_negotiated(viewer_gen, neg)
                        .expect("viewer applies reconciled display 1");
                    assert_eq!(viewer.snapshot().active_display_id, Some(1));
                }
                other => panic!("期望收到 NegotiateStream(display_id=1)，实际：{other:?}"),
            }
        }
        assert!(
            selected
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty(),
            "连续 3 拍 ABR 不得把合法重编号后的 A(1) 误切回旧 ID 0"
        );
    }

    // 4. 观看端显式切换到继承 ID 0 的显示器 C：必须正常触发物理切屏并全部收敛到 0。
    let rev_c = orchestrator
        .handle_switch_display_control(sid, 0)
        .expect("explicit switch to C(0)");
    crate::session_control::run_locked_explicit_display_switch(
        crate::session_control::ExplicitSwitchArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            subordinate_runners: &streams,
            media_runner: &primary_runner,
            capture_backend: "Stub",
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        0,
        rev_c,
    )
    .await;
    assert_eq!(
        *selected.lock().unwrap_or_else(|p| p.into_inner()),
        vec![0],
        "显式切屏 C(0) 必须物理执行 select_display(0)"
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(0));
    assert_eq!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .active_display_id(),
        0
    );
    match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("recv explicit NegotiateStream(0) timeout")
        .expect("recv explicit NegotiateStream(0) err")
    {
        Some(ControlMessage::NegotiateStream(neg)) => {
            assert_eq!(neg.display_id, 0);
            viewer
                .update_negotiated(viewer_gen, neg)
                .expect("viewer applies explicit display 0");
            assert_eq!(viewer.snapshot().active_display_id, Some(0));
        }
        other => panic!("期望收到 NegotiateStream(display_id=0)，实际：{other:?}"),
    }

    // 5. 已被更新切屏取代的恢复事件不得覆写新目标 2。
    *actual_frame_display_id
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = 1;
    let stale_deadline = Instant::now() + Duration::from_secs(2);
    while primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .active_display_id()
        != 1
    {
        assert!(Instant::now() < stale_deadline);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .expect("primary runner")
            .record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1");
    }
    let mut injector = NoopInputInjector;
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::SwitchDisplay { display_id: 2 },
            &mut injector,
        )
        .expect("supersede with display 2");
    let superseded = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &rec_injector,
            allow_live_enumerate: false,
            cancel: &cancel_token,
            pending_recovery_negotiation: &mut pending_recovery_negotiation,
        },
        &mut last_active_display,
        &mut pending_display_switch,
        &mut display_switch_retries,
    )
    .await;
    assert!(!superseded, "已被新目标 2 取代的恢复事件不得返回 true");
    assert_eq!(orchestrator.active_display_id(sid), Some(2));

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// 记录拓扑更新/重置事件的测试注入器，用于验证 B8.2 对账期间注入器收到交换后的新坐标/分辨率。
struct RecordingTopologyInjector {
    updates: Arc<Mutex<Vec<Vec<nndesk_session_core::ports::media::DisplayInfo>>>>,
}

impl nndesk_session_core::ports::media::InputInjector for RecordingTopologyInjector {
    fn inject_reliable(
        &mut self,
        _event: &nndesk_session_core::ReliableInputEvent,
    ) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn update_displays(&mut self, displays: Vec<nndesk_session_core::ports::media::DisplayInfo>) {
        self.updates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(displays);
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 构造指定设备名、分辨率与原点坐标的显示描述符。
fn make_named_descriptor(
    id: u16,
    name: &str,
    width: u32,
    height: u32,
    x: i32,
) -> nndesk_proto::DisplayDescriptor {
    nndesk_proto::DisplayDescriptor {
        id,
        name: name.to_owned(),
        model_name: None,
        width,
        height,
        refresh_hz: 60,
        x,
        y: 0,
        is_primary: x == 0,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// 构造指定设备名、分辨率与原点坐标的枚举 `DisplayInfo`。
fn make_named_display_info(
    id: u16,
    name: &str,
    width: u32,
    height: u32,
    x: i32,
) -> nndesk_session_core::ports::media::DisplayInfo {
    nndesk_session_core::ports::media::DisplayInfo {
        id,
        name: name.to_owned(),
        model_name: None,
        width,
        height,
        refresh_hz: 60,
        x,
        y: 0,
        is_primary: x == 0,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// B8.1 回归：ABR 读取空恢复态（`observed_recovery_generation = 0`）后，
/// 若运行期恢复在投递纠偏切屏前将 A 重编号为 `1` 并推进 `recovery_generation = 1`，
/// 则滞后的 `run_locked_abr_display_switch_confirm(..., 0, ..., 0)` 与直调
/// `confirm_primary_display_switch_with_recovery_fence(0, "", Some(0))` 均不得调用 `select_display(0)`；
/// 随后下一拍 ABR 对账应干净收敛至 `1`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_1_abr_fences_stale_switch_when_runtime_recovery_advances_mid_tick() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY1", 1920, 1080, 0),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(0u16));
    let mut capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    capturer.renumber_on_select = Some((0, 0));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 0)
            .expect("attach primary runner");
    }

    let observed_recovery_generation = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .runtime_recovery_generation();
    assert_eq!(observed_recovery_generation, 0);

    // 模拟在 ABR 决策与切屏执行之间发生的运行期恢复重编号 0 -> 1。
    *actual_frame_display_id
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = 1;
    let deadline = Instant::now() + Duration::from_secs(2);
    while primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .active_display_id()
        != 1
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    selected.lock().unwrap_or_else(|p| p.into_inner()).clear();
    let bumped_gen = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1");
    assert_eq!(bumped_gen, 1);

    // 1. 滞后的 ABR confirm 必须跳过物理切屏并清理待办。
    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let mut pending = Some(0u16);
    let mut retries = 1u8;
    crate::session_pumps::run_locked_abr_display_switch_confirm(
        crate::session_pumps::AbrSwitchConfirmArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        0,
        &mut pending,
        &mut retries,
        observed_recovery_generation,
    )
    .await;
    assert_eq!(pending, None);
    assert_eq!(retries, 0);
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "B8.1: 过期 ABR confirm 不得调用 select_display(0)"
    );

    // 2. 直调带旧代次围栏的确认切屏入口必须返回 Conflict 且零次调用 select_display(0)。
    let direct_err = streams
        .confirm_primary_display_switch_with_recovery_fence(0, "", Some(0))
        .await
        .expect_err("stale recovery fence must return Conflict");
    assert!(matches!(direct_err, AppError::Conflict(_)));
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "B8.1: 过期代次围栏不得调用 select_display(0)"
    );

    // 3. 下一拍对账干净收敛至 1，无任何 select_display(0)。
    let mut last_active = orchestrator.active_display_id(sid);
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::for_startup();
    let rec_injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &rec_injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(reconciled);
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("recv NegotiateStream timeout")
        .expect("recv NegotiateStream err")
    {
        Some(ControlMessage::NegotiateStream(neg)) => assert_eq!(neg.display_id, 1),
        other => panic!("期望收到 NegotiateStream(1)，实际：{other:?}"),
    }

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.2 回归（不等分辨率交换）：缓存 `0=A(1920x1080), 1=C(2560x1440)`，
/// 恢复后枚举返回 `0=C(2560x1440), 1=A(1920x1080)`；对账必须先提交新拓扑、同步注入器、
/// 发送 `DisplayTopology`，且 `NegotiateStream(1)` 携带 A 的 `1920x1080`（而非旧 `2560x1440`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_2_runtime_recovery_refreshes_unequal_resolution_swapped_topology() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(1u16));
    let capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 0)
            .expect("attach primary runner");
        guard
            .as_ref()
            .expect("primary runner")
            .record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1");
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let injector_updates = Arc::new(Mutex::new(Vec::new()));
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(RecordingTopologyInjector {
            updates: Arc::clone(&injector_updates),
        })));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(reconciled);

    let (_, updated_displays) = orchestrator.displays_with_generation();
    let disp1 = updated_displays
        .iter()
        .find(|d| d.id == 1)
        .expect("display 1 present");
    assert_eq!(disp1.name, r"\\.\DISPLAY1");
    assert_eq!((disp1.width, disp1.height), (1920, 1080));

    {
        let updates = injector_updates.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(updates.len(), 1, "注入器必须收到一次交换后的拓扑更新");
        let inj_disp1 = updates[0].iter().find(|d| d.id == 1).expect("inj disp 1");
        assert_eq!(inj_disp1.name, r"\\.\DISPLAY1");
        assert_eq!((inj_disp1.width, inj_disp1.height), (1920, 1080));
    }

    let mut saw_topology = false;
    let mut saw_negotiate = None;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::DisplayTopology(list)) => {
                let d1 = list.iter().find(|d| d.id == 1).expect("topo d1");
                assert_eq!(d1.name, r"\\.\DISPLAY1");
                assert_eq!((d1.width, d1.height), (1920, 1080));
                saw_topology = true;
            }
            Some(ControlMessage::NegotiateStream(neg)) => {
                saw_negotiate = Some(neg);
            }
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_topology, "必须发送刷新后的 DisplayTopology");
    let neg = saw_negotiate.expect("必须发送 NegotiateStream");
    assert_eq!(neg.display_id, 1);
    assert_eq!(
        (neg.width, neg.height),
        (1920, 1080),
        "NegotiateStream 必须携带 A 的 1920x1080 而非旧 2560x1440"
    );

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.2 回归（等分辨率坐标交换）：缓存 `0=A(1920x1080, x=0), 1=C(1920x1080, x=1920)`，
/// 恢复后枚举返回 `0=C(1920x1080, x=1920), 1=A(1920x1080, x=0)`；
/// 必须更新编排器拓扑、让注入器把 `id=1` 映射至 `x=0` (`\\.\DISPLAY1`)、发送 `DisplayTopology` 与 `NegotiateStream(1)`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_2_runtime_recovery_refreshes_equal_resolution_swapped_topology() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 1920, 1080, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 1920, 1080, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(1u16));
    let capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 0)
            .expect("attach primary runner");
        guard
            .as_ref()
            .expect("primary runner")
            .record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1");
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let injector_updates = Arc::new(Mutex::new(Vec::new()));
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(RecordingTopologyInjector {
            updates: Arc::clone(&injector_updates),
        })));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(reconciled);

    let (_, updated_displays) = orchestrator.displays_with_generation();
    let disp1 = updated_displays
        .iter()
        .find(|d| d.id == 1)
        .expect("display 1 present");
    assert_eq!(disp1.name, r"\\.\DISPLAY1");
    assert_eq!(disp1.x, 0);

    {
        let updates = injector_updates.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(updates.len(), 1);
        let inj_disp1 = updates[0].iter().find(|d| d.id == 1).expect("inj disp 1");
        assert_eq!(inj_disp1.name, r"\\.\DISPLAY1");
        assert_eq!(inj_disp1.x, 0, "注入器必须将 id=1 映射至 x=0");
    }

    let mut saw_topology = false;
    let mut saw_negotiate = None;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::DisplayTopology(list)) => {
                let d1 = list.iter().find(|d| d.id == 1).expect("topo d1");
                assert_eq!(d1.name, r"\\.\DISPLAY1");
                assert_eq!(d1.x, 0);
                saw_topology = true;
            }
            Some(ControlMessage::NegotiateStream(neg)) => {
                saw_negotiate = Some(neg);
            }
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_topology);
    assert_eq!(saw_negotiate.expect("NegotiateStream").display_id, 1);

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.1 回归（逆序发布窗口保护）：当恢复事件已写入 `(0 -> 1, gen 1)` 但运行器
/// `active_display_id` 仍为 `0`（发布进行中）时，`run_locked_runtime_display_recovery_reconcile`
/// 必须保留事件（绝不得当成过期事件清空）且零次调用 `select_display(0)`；
/// 待 `active_display_id = 1` 发布完成后的下一拍 ABR 必须干净收敛至 `1`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_1_in_progress_publication_retains_recovery_event_until_active_id_updates() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(0u16));
    let capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        // 人为制造逆序窗口：只写事件 (0 -> 1, gen 1)，active_display_id 仍保持 0。
        assert_eq!(r.record_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
        assert_eq!(r.active_display_id(), 0);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    let first_tick = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(!first_tick, "发布进行中不得提前确认");
    assert_eq!(orchestrator.active_display_id(sid), Some(0));
    assert!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .peek_runtime_display_recovery()
            .is_some(),
        "B8.1: 逆序发布窗口内必须保留恢复事件而不得清空"
    );
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );

    // 随后发布 active_display_id = 1，下一拍必须干净对账收敛至 1。
    *actual_frame_display_id
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = 1;
    let deadline = Instant::now() + Duration::from_secs(2);
    while primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .active_display_id()
        != 1
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let second_tick = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(second_tick, "active_display_id 更新后下一拍必须对账成功");
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .peek_runtime_display_recovery()
            .is_none()
    );
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    let mut saw_neg_1 = false;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::NegotiateStream(neg)) => {
                assert_eq!(neg.display_id, 1);
                saw_neg_1 = true;
            }
            Some(ControlMessage::DisplayTopology(_)) => {}
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_neg_1);

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.2 回归（空枚举 / 过期枚举 / 拓扑代次冲突均保留事件直到新拓扑提交成功）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_2_topology_validation_failures_retain_event_until_fresh_topology_commits() {
    use nndesk_session_core::ControlMessage;

    let enum_mode = Arc::new(AtomicUsize::new(0));
    let orch_slot: Arc<Mutex<Option<Arc<HostSessionOrchestrator>>>> = Arc::new(Mutex::new(None));
    let enum_mode_clone = Arc::clone(&enum_mode);
    let orch_slot_clone = Arc::clone(&orch_slot);

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(move || {
            match enum_mode_clone.load(Ordering::SeqCst) {
                // 0: 空枚举
                0 => Vec::new(),
                // 1: 过期枚举（0=A, 1=C）
                1 => vec![
                    make_named_display_info(0, r"\\.\DISPLAY1", 1920, 1080, 0),
                    make_named_display_info(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
                ],
                // 2: 枚举返回新拓扑，但期间并发 update_displays 推动代次且仍不匹配（触发 commit_probe 返回 None）
                2 => {
                    if let Some(orch) = orch_slot_clone
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_ref()
                    {
                        orch.update_displays(vec![
                            make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
                            make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
                        ]);
                    }
                    vec![
                        make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                        make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
                    ]
                }
                // 3: 稳定返回新拓扑（0=C, 1=A）
                _ => vec![
                    make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                    make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
                ],
            }
        })))
        .await;
    *orch_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&orchestrator));
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(1u16));
    let capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let injector_updates = Arc::new(Mutex::new(Vec::new()));
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(RecordingTopologyInjector {
            updates: Arc::clone(&injector_updates),
        })));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    for (mode, label) in [(0, "空枚举"), (1, "过期枚举"), (2, "拓扑代次冲突")] {
        enum_mode.store(mode, Ordering::SeqCst);
        let ok = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await;
        assert!(!ok, "{label}: 未提交匹配拓扑前不得确认");
        assert_eq!(
            orchestrator.active_display_id(sid),
            Some(0),
            "{label}: 逻辑活跃显示 ID 必须保持旧值 0"
        );
        assert!(
            primary_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .expect("primary runner")
                .peek_runtime_display_recovery()
                .is_some(),
            "{label}: 必须保留恢复事件等待下一拍重试"
        );
        assert!(
            injector_updates
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty(),
            "{label}: 不得向注入器写入未验证拓扑"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(80), peers.viewer.recv_control())
                .await
                .is_err(),
            "{label}: 不得发送过期 NegotiateStream"
        );
    }

    // 第 4 拍：新拓扑稳定返回并提交，注入器与 NegotiateStream(1, 1920x1080) 一次性落地。
    enum_mode.store(3, Ordering::SeqCst);
    let ok = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(ok, "稳定刷新拓扑后必须对账成功");
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert_eq!(
        injector_updates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        1
    );
    let mut saw_topology = false;
    let mut saw_negotiate = None;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::DisplayTopology(list)) => {
                let d1 = list.iter().find(|d| d.id == 1).expect("topo d1");
                assert_eq!(d1.name, r"\\.\DISPLAY1");
                assert_eq!((d1.width, d1.height), (1920, 1080));
                saw_topology = true;
            }
            Some(ControlMessage::NegotiateStream(neg)) => saw_negotiate = Some(neg),
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_topology);
    let neg = saw_negotiate.expect("NegotiateStream");
    assert_eq!((neg.display_id, neg.width, neg.height), (1, 1920, 1080));

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.3 回归（自发同后端重编号 → 生产 ABR 零回切）：
/// 真实 `HostMediaRunner` 收到无未决切屏、同 `\\.\DISPLAY1` 设备名但 `display_id` 从 `0` 跳变为 `1` 的帧后，
/// 连续 3 拍 ABR 对账必须自动收敛至 `1` 且零次调用 `select_display(0)`。
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_3_spontaneous_same_backend_renumber_reconciles_abr_without_corrective_switch() {
    use std::sync::atomic::AtomicU16;

    use nndesk_session_core::ControlMessage;

    use crate::session_pumps::media::{
        DisplaySwitchAction, display_switch_action, settle_display_switch, sync_runner_switch_state,
    };

    struct SameDeviceRenumberCapturer {
        selected: Arc<Mutex<Vec<u16>>>,
        current_id: Arc<AtomicU16>,
    }
    impl ScreenCapturer for SameDeviceRenumberCapturer {
        fn displays(
            &self,
        ) -> Result<Vec<nndesk_session_core::ports::media::DisplayInfo>, AppError> {
            let id = self.current_id.load(Ordering::Acquire);
            Ok(vec![make_named_display_info(
                id,
                r"\\.\DISPLAY1",
                1920,
                1080,
                0,
            )])
        }
        fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
            self.selected
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(display_id);
            self.current_id.store(display_id, Ordering::Release);
            Ok(())
        }
        fn select_display_for_device(
            &mut self,
            display_id: u16,
            _device_name: &str,
        ) -> Result<(), AppError> {
            self.select_display(display_id)
        }
        fn active_display_device_name(&self) -> Option<&str> {
            Some(r"\\.\DISPLAY1")
        }
        fn selected_display_id(&self) -> Option<u16> {
            Some(self.current_id.load(Ordering::Acquire))
        }
        fn capture_next(
            &mut self,
            _timeout_ms: u32,
        ) -> Result<nndesk_session_core::ports::media::CaptureOutcome, AppError> {
            let id = self.current_id.load(Ordering::Acquire);
            let width = 64u32;
            let height = 64u32;
            let stride = width * 4;
            Ok(nndesk_session_core::ports::media::CaptureOutcome::Frame(
                nndesk_session_core::ports::media::CapturedFrame {
                    display_id: id,
                    width,
                    height,
                    stride,
                    pixel_format: nndesk_session_core::ports::media::PixelFormat::Bgra8,
                    capture_timestamp_us: 1_000,
                    dirty_rects: Vec::new(),
                    data: vec![64; (stride * height) as usize],
                    cursor: None,
                },
            ))
        }
        fn backend_label(&self) -> Option<&'static str> {
            Some("GDI")
        }
    }

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let selected = Arc::new(Mutex::new(Vec::new()));
    let current_id = Arc::new(AtomicU16::new(0));
    let capturer = SameDeviceRenumberCapturer {
        selected: Arc::clone(&selected),
        current_id: Arc::clone(&current_id),
    };
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let encoded_rx = runner.encoded_receiver().clone();
    assert_eq!(
        encoded_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("initial frame")
            .header
            .display_id,
        0
    );

    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "GDI",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("primary runner"), 0)
            .expect("attach primary runner");
    }

    // 自发同后端重编号（绝不手动调用 record/publish_runtime_display_recovery）。
    current_id.store(1, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        while encoded_rx.try_recv().is_ok() {}
        let snap = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .snapshot_runtime_display_recovery();
        if snap.1 == 1 && snap.2 == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "等待自发重编号事件超时");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 0u8;
    let mut last_instance = None;

    for tick in 0..3 {
        let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await;
        assert_eq!(reconciled, tick == 0);
        let current_active = orchestrator.active_display_id(sid);
        let runner_guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let (event, _, live_id) = runner_guard
            .as_ref()
            .expect("primary runner")
            .snapshot_runtime_display_recovery();
        if event.is_none() {
            let cur_runner = runner_guard.as_ref().map(|r| (r.instance_id(), live_id));
            sync_runner_switch_state(
                &mut last_instance,
                &mut pending,
                &mut retries,
                cur_runner,
                current_active,
            );
            if let Some(target) = pending {
                let action = display_switch_action(live_id, target, retries);
                assert_ne!(action, DisplaySwitchAction::Send, "不得误切回旧数字 ID 0");
                settle_display_switch(action, &mut pending, &mut retries);
            }
        }
    }
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "B8.3: 自发同后端重编号后不得触发任何纠偏 select_display(0)"
    );
    let mut saw_neg = false;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::NegotiateStream(neg)) => {
                assert_eq!(neg.display_id, 1);
                saw_neg = true;
            }
            Some(ControlMessage::DisplayTopology(_)) => {}
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_neg);

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// N8 回归：`NegotiateStream` 发送失败时登记 `(runner_instance_id, recovery_generation, display_id)`；
/// 传输恢复后重试成功并清空；若运行器被替换（`runner_instance_id` 变化），必须直接清空过期重试项。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n8_pending_recovery_negotiation_retries_and_clears_on_runner_replacement() {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, dead_peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    dead_peers.close().await;
    let healthy_peers = loopback_peers().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let runner1 = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(1u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let r1_id = runner1.instance_id();
    let primary_runner = Arc::new(Mutex::new(Some(runner1)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("runner1");
        streams.attach_primary_runner(r, 0).expect("attach r1");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 0u8;

    // 1. 传输失败：事件已对账清除，但 pending_recovery_negotiation 保留完整身份与代际绑定。
    let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &dead_peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(reconciled);
    let (latest_gen, _) = orchestrator.displays_with_generation();
    let expected_pending = crate::session_pumps::PendingRecoveryNegotiation {
        runner_instance_id: r1_id,
        recovery_generation: 1,
        display_id: 1,
        device_name: r"\\.\DISPLAY1".to_owned(),
        validated_topology_gen: latest_gen,
        explicit_selection_revision: 0,
    };
    assert_eq!(pending_neg, Some(expected_pending.clone()));

    // 2. 通道恢复：重试成功发出 NegotiateStream(1, 1920x1080) 并清空 pending_neg。
    let _ = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &healthy_peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert_eq!(pending_neg, None);
    match tokio::time::timeout(Duration::from_secs(2), healthy_peers.viewer.recv_control())
        .await
        .expect("recv retried NegotiateStream timeout")
        .expect("recv retried NegotiateStream err")
    {
        Some(ControlMessage::NegotiateStream(neg)) => {
            assert_eq!((neg.display_id, neg.width, neg.height), (1, 1920, 1080));
        }
        other => panic!("期望收到重试的 NegotiateStream(1)，实际：{other:?}"),
    }

    // 3. 运行器被替换（instance_id 不同但 recovery_generation 与 display_id 巧合相同）：必须立即清空。
    let runner2 = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(1u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let r2_id = runner2.instance_id();
    assert_ne!(r1_id, r2_id);
    assert_eq!(
        runner2.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"),
        1
    );
    assert!(runner2.clear_runtime_display_recovery_if_generation(1));
    let old_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .replace(runner2);
    if let Some(r) = old_runner {
        stop_runner(r).await;
    }
    pending_neg = Some(expected_pending);
    let _ = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &healthy_peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert_eq!(pending_neg, None, "运行器实例变化后必须清空旧重试项");
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            healthy_peers.viewer.recv_control()
        )
        .await
        .is_err(),
        "运行器实例变化后不得发送旧实例的 NegotiateStream"
    );

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(runner) = maybe_runner {
        stop_runner(runner).await;
    }
    healthy_peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// 在注入器同步回调内一次性触发外部拓扑替换，确定性复现 `commit_probe(G)` 与
/// `confirm_runtime_display_recovery(..., G)` 之间的并发拓扑变更窗口。
struct MutatingTopologyInjector {
    orchestrator: Arc<HostSessionOrchestrator>,
    triggered: Arc<AtomicBool>,
    replacement_displays: Vec<nndesk_proto::DisplayDescriptor>,
    updates: Arc<Mutex<Vec<Vec<DisplayInfo>>>>,
}

impl MutatingTopologyInjector {
    /// 首次收到拓扑同步时推进编排器至冲突拓扑，后续仅记录正常同步结果。
    fn record_and_maybe_mutate(&self, displays: Vec<DisplayInfo>) {
        if !self.triggered.swap(true, Ordering::AcqRel) {
            self.orchestrator
                .update_displays(self.replacement_displays.clone());
        } else {
            self.updates
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(displays);
        }
    }
}

impl nndesk_session_core::ports::media::InputInjector for MutatingTopologyInjector {
    fn inject_reliable(
        &mut self,
        _event: &nndesk_session_core::ReliableInputEvent,
    ) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn update_displays(&mut self, displays: Vec<DisplayInfo>) {
        self.record_and_maybe_mutate(displays);
    }
    fn reset_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.record_and_maybe_mutate(displays);
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// B8.4 回归：连续同设备恢复链 `0 -> 1 -> 2`（跨拍延迟枚举 + 枚举期间异步并发推进）
/// 均必须收敛至 `2`，不得因 gen 1 迟到误确认 `1`、误清 gen 2 或把 A 误切回 `0`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_4_consecutive_recoveries_0_1_2_converge_without_switch_back() {
    use nndesk_session_core::ControlMessage;

    // 子用例 A：跨拍延迟枚举使 gen 1 保留，随后合并 gen 2 (0->1->2, prior=[0, 1]) 一次性收敛至 2。
    let enum_mode = Arc::new(AtomicUsize::new(0));
    let enum_mode_a = Arc::clone(&enum_mode);
    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(move || {
            match enum_mode_a.load(Ordering::SeqCst) {
                0 => Vec::new(),
                _ => vec![
                    make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                    make_named_display_info(1, r"\\.\DISPLAY2", 1280, 720, 4480),
                    make_named_display_info(2, r"\\.\DISPLAY1", 1920, 1080, 0),
                ],
            }
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 1920),
        make_named_descriptor(2, r"\\.\DISPLAY3", 2560, 1440, 3200),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(1u16));
    let runner = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::clone(&selected),
            Arc::clone(&actual_frame_display_id),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector_updates = Arc::new(Mutex::new(Vec::new()));
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(RecordingTopologyInjector {
            updates: Arc::clone(&injector_updates),
        })));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    assert!(
        !crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await
    );
    *actual_frame_display_id
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = 2;
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        assert_eq!(r.publish_runtime_display_recovery(1, 2, r"\\.\DISPLAY1"), 2);
        let evt = r.peek_runtime_display_recovery().expect("coalesced event");
        assert_eq!(evt.previous_display_id, 0);
        assert_eq!(evt.prior_display_ids, vec![0, 1]);
        assert_eq!(evt.recovered_display_id, 2);
    }
    enum_mode.store(1, Ordering::SeqCst);
    assert!(
        crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(2));
    assert!(!streams.primary_cursor_route_needs_recovery(2));
    assert_eq!(
        injector_updates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        1
    );
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    let mut saw_neg_2 = false;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::NegotiateStream(neg)) => {
                assert_eq!((neg.display_id, neg.width, neg.height), (2, 1920, 1080));
                saw_neg_2 = true;
            }
            Some(ControlMessage::DisplayTopology(_)) => {}
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_neg_2);
    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);

    // 子用例 B：gen 1 异步枚举阻塞期间并发推进至 gen 2 (1->2)，释放 gen 1 后不得确认 1 或清 gen 2。
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let race_mode = Arc::new(AtomicUsize::new(0));
    let race_mode_c = Arc::clone(&race_mode);
    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(move || {
            if race_mode_c.load(Ordering::SeqCst) == 0 {
                if let Some(tx) = entered_tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = release_rx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                vec![
                    make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                    make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
                    make_named_display_info(2, r"\\.\DISPLAY2", 1280, 720, 4480),
                ]
            } else {
                vec![
                    make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                    make_named_display_info(1, r"\\.\DISPLAY2", 1280, 720, 4480),
                    make_named_display_info(2, r"\\.\DISPLAY1", 1920, 1080, 0),
                ]
            }
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 1920),
        make_named_descriptor(2, r"\\.\DISPLAY3", 2560, 1440, 3200),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(1u16));
    let runner = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::clone(&selected),
            Arc::clone(&actual_frame_display_id),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    let orch_bg = Arc::clone(&orchestrator);
    let lock_bg = Arc::clone(&runner_op_lock);
    let runner_bg = Arc::clone(&primary_runner);
    let streams_bg = streams.clone();
    let slot_bg = webrtc_slot.clone();
    let peer_bg = Arc::clone(&peers.host);
    let injector_bg = Arc::clone(&injector);
    let cancel_bg = cancel.clone();
    let mut sync_bg = sync_state.clone();
    let task = tokio::spawn(async move {
        let mut p_neg = None;
        let mut last = orch_bg.active_display_id(sid);
        let mut p_sw = Some(0u16);
        let mut ret = 1u8;
        crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &lock_bg,
                orchestrator: &orch_bg,
                session_id: sid,
                media_runner: &runner_bg,
                streams: &streams_bg,
                webrtc_slot: &slot_bg,
                peer: &peer_bg,
                sync_state: &mut sync_bg,
                injector: &injector_bg,
                allow_live_enumerate: false,
                cancel: &cancel_bg,
                pending_recovery_negotiation: &mut p_neg,
            },
            &mut last,
            &mut p_sw,
            &mut ret,
        )
        .await
    });
    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("gen 1 enumerator entered");
    })
    .await
    .expect("join entered_rx");

    *actual_frame_display_id
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = 2;
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        assert_eq!(r.publish_runtime_display_recovery(1, 2, r"\\.\DISPLAY1"), 2);
    }
    let _ = release_tx.send(());
    let gen1_ok = task.await.expect("gen 1 task join");
    assert!(!gen1_ok, "异步枚举期间被 gen 2 取代的 gen 1 不得确认");
    assert_eq!(orchestrator.active_display_id(sid), Some(0));
    let retained = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .expect("primary runner")
        .peek_runtime_display_recovery()
        .expect("gen 2 must remain retained");
    assert_eq!(retained.recovery_generation, 2);
    assert_eq!(retained.recovered_display_id, 2);
    assert_eq!(retained.prior_display_ids, vec![0, 1]);

    race_mode.store(1, Ordering::SeqCst);
    assert!(
        crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(2));
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.2 回归：拓扑在 `commit_probe(G)` 与 `confirm_runtime_display_recovery(..., G)` 之间并发推进到 `G+1`
/// 且槽位 `1` 被他屏取代时，必须返回 `StaleTopology`、保留恢复事件并拒绝确认，直到新鲜匹配拓扑 `G+2` 到达。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_2_concurrent_topology_replacement_during_delivery_retains_recovery_until_fresh_match() {
    use nndesk_session_core::{ControlMessage, RuntimeDisplayRecoveryConfirmOutcome};

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    let (base_gen, _) = orchestrator.displays_with_generation();
    // 先直接验证原子确认 API 对过期拓扑代次返回 StaleTopology。
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 1920),
    ]);
    assert_eq!(
        orchestrator.confirm_runtime_display_recovery(sid, &[0], 0, 1, r"\\.\DISPLAY1", base_gen),
        RuntimeDisplayRecoveryConfirmOutcome::StaleTopology
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(0));

    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let runner = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(1u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let triggered = Arc::new(AtomicBool::new(false));
    let updates = Arc::new(Mutex::new(Vec::new()));
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(MutatingTopologyInjector {
            orchestrator: Arc::clone(&orchestrator),
            triggered: Arc::clone(&triggered),
            replacement_displays: vec![
                make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
                make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 1920),
            ],
            updates: Arc::clone(&updates),
        })));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    let first = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(triggered.load(Ordering::Acquire));
    assert!(!first, "投递期间拓扑被并发替换为冲突设备时必须返回 false");
    assert_eq!(orchestrator.active_display_id(sid), Some(0));
    assert!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .peek_runtime_display_recovery()
            .is_some(),
        "StaleTopology 必须保留恢复事件等待下一拍新鲜匹配拓扑"
    );

    // 下一拍新鲜匹配拓扑 G+2 提交后收敛至 1。
    let second = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(second);
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert_eq!(updates.lock().unwrap_or_else(|p| p.into_inner()).len(), 1);
    let mut saw_neg = false;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::NegotiateStream(neg)) => {
                assert_eq!((neg.display_id, neg.width, neg.height), (1, 1920, 1080));
                saw_neg = true;
            }
            Some(ControlMessage::DisplayTopology(_)) => {}
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_neg);

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.3 回归：VRAM 首帧到达前重开 DXGI 至 `1` 后降级 GDI，通过 `publish_vram_gdi_handoff_display_state`
/// 发布 `(0 -> 1, \\.\DISPLAY1)`，后续 ABR 连续 3 拍收敛至 `1` 且零次调用 `select_display(0)`。
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_3_vram_handoff_reopened_before_first_frame_reconciles_abr_without_switch_back() {
    use nndesk_session_core::ControlMessage;

    use crate::session_pumps::media::{
        DisplaySwitchAction, display_switch_action, settle_display_switch, sync_runner_switch_state,
    };

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let selected = Arc::new(Mutex::new(Vec::new()));
    let runner = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::clone(&selected),
            Arc::new(Mutex::new(1u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "GDI",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(
            r.publish_vram_gdi_handoff_display_state(
                0,
                1,
                Some(r"\\.\DISPLAY1"),
                Some(r"\\.\DISPLAY1"),
            ),
            Some(1)
        );
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 0u8;
    let mut last_instance = None;

    for tick in 0..3 {
        let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await;
        assert_eq!(reconciled, tick == 0);
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let (event, _, live_id) = guard
            .as_ref()
            .expect("primary runner")
            .snapshot_runtime_display_recovery();
        if event.is_none() {
            sync_runner_switch_state(
                &mut last_instance,
                &mut pending,
                &mut retries,
                guard.as_ref().map(|r| (r.instance_id(), live_id)),
                orchestrator.active_display_id(sid),
            );
            if let Some(target) = pending {
                let action = display_switch_action(live_id, target, retries);
                assert_ne!(action, DisplaySwitchAction::Send);
                settle_display_switch(action, &mut pending, &mut retries);
            }
        }
    }
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    );
    let mut saw_neg = false;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::NegotiateStream(neg)) => {
                assert_eq!((neg.display_id, neg.width, neg.height), (1, 1920, 1080));
                saw_neg = true;
            }
            Some(ControlMessage::DisplayTopology(_)) => {}
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_neg);

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// N10 回归：无枚举器模式下缓存拓扑缺少恢复 ID 或设备名为空白时，必须保留恢复事件且不得确认。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n10_no_enumerator_missing_or_blank_cached_descriptor_retains_recovery() {
    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let runner = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(1u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }
    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::for_startup();
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 0u8;

    for (label, displays) in [
        (
            "缺少恢复 ID",
            vec![make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0)],
        ),
        (
            "恢复 ID 设备名为空白",
            vec![
                make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
                make_named_descriptor(1, "   ", 1920, 1080, 1920),
            ],
        ),
    ] {
        orchestrator.update_displays(displays);
        let ok = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await;
        assert!(!ok, "{label}: 无枚举器模式必须拒绝确认");
        assert_eq!(orchestrator.active_display_id(sid), Some(0));
        assert!(
            primary_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .expect("primary runner")
                .peek_runtime_display_recovery()
                .is_some(),
            "{label}: 必须保留恢复事件"
        );
    }

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// N11 回归：存在待消费恢复事件 `0 -> 1` 时，显式 `switch_display_confirmed(0)` 成功切回旧 ID `0`
/// 必须清除遗留恢复事件，后续对账拍不得误判为「发布进行中」。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n11_explicit_switch_back_to_previous_id_clears_obsolete_recovery() {
    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY1", 1920, 1080, 0),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let mut capturer =
        RenumberingCapturer::new(Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(1u16)));
    capturer.renumber_on_select = Some((0, 0));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    assert_eq!(
        runner.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"),
        1
    );
    let actual_id = runner
        .switch_display_confirmed(0)
        .expect("explicit switch back to 0");
    assert_eq!(actual_id, 0);
    assert_eq!(
        runner.snapshot_runtime_display_recovery(),
        (None, 2, 0),
        "显式切回旧 ID 0 必须清除遗留恢复事件并递增代次"
    );

    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::for_startup();
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = None;
    let mut retries = 0u8;
    let ok = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(!ok);
    assert_eq!(orchestrator.active_display_id(sid), Some(0));

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.5 回归：合并恢复链 `0 -> 1 -> 2`（`prior_display_ids = [0, 1]`）与显式切屏到中间前驱 ID `1` 并发时，
/// 无论显式切屏是在恢复异步枚举期间到达（子用例 A）还是在恢复开始前已排队（子用例 B），显式切屏都必须胜出。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_5_explicit_selection_of_intermediate_prior_id_wins_over_coalesced_recovery() {
    use nndesk_session_core::ControlMessage;

    // 子用例 A：枚举阻塞期间处理真实 `SwitchDisplay(1)` 并排队 `run_locked_explicit_display_switch(..., 1)`。
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(move || {
            if let Some(tx) = entered_tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().unwrap_or_else(|p| p.into_inner()).take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY2", 1280, 720, 4480),
                make_named_display_info(2, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
        make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 4480),
        make_named_descriptor(2, r"\\.\DISPLAY1", 1920, 1080, 0),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_frame_display_id = Arc::new(Mutex::new(2u16));
    let mut capturer =
        RenumberingCapturer::new(Arc::clone(&selected), Arc::clone(&actual_frame_display_id));
    capturer.renumber_on_select = Some((1, 1));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        2,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
        assert_eq!(r.publish_runtime_display_recovery(1, 2, r"\\.\DISPLAY1"), 2);
        let evt = r.peek_runtime_display_recovery().expect("coalesced event");
        assert_eq!(evt.prior_display_ids, vec![0, 1]);
        assert_eq!(evt.recovered_display_id, 2);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();

    let lock_rec = Arc::clone(&runner_op_lock);
    let orch_rec = Arc::clone(&orchestrator);
    let runner_rec = Arc::clone(&primary_runner);
    let streams_rec = streams.clone();
    let slot_rec = webrtc_slot.clone();
    let peer_rec = Arc::clone(&peers.host);
    let injector_rec = Arc::clone(&injector);
    let cancel_rec = cancel.clone();
    let mut sync_rec = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let recovery_task = tokio::spawn(async move {
        let mut p_neg = None;
        let mut last = orch_rec.active_display_id(sid);
        let mut p_sw = Some(0u16);
        let mut ret = 1u8;
        crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &lock_rec,
                orchestrator: &orch_rec,
                session_id: sid,
                media_runner: &runner_rec,
                streams: &streams_rec,
                webrtc_slot: &slot_rec,
                peer: &peer_rec,
                sync_state: &mut sync_rec,
                injector: &injector_rec,
                allow_live_enumerate: false,
                cancel: &cancel_rec,
                pending_recovery_negotiation: &mut p_neg,
            },
            &mut last,
            &mut p_sw,
            &mut ret,
        )
        .await
    });

    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("enumerator entered");
    })
    .await
    .expect("join entered_rx");

    let rev_sw = orchestrator
        .handle_switch_display_control(sid, 1)
        .expect("explicit switch to intermediate prior id 1");
    let mid_baseline = orchestrator
        .runtime_recovery_baseline(sid)
        .expect("baseline");
    assert_eq!(mid_baseline.active_display_id, 1);
    assert!(mid_baseline.has_pending_explicit_selection);

    let lock_sw = Arc::clone(&runner_op_lock);
    let orch_sw = Arc::clone(&orchestrator);
    let streams_sw = streams.clone();
    let runner_sw = Arc::clone(&primary_runner);
    let slot_sw = webrtc_slot.clone();
    let peer_sw = Arc::clone(&peers.host);
    let switch_task = tokio::spawn(async move {
        crate::session_control::run_locked_explicit_display_switch(
            crate::session_control::ExplicitSwitchArgs {
                runner_op_lock: &lock_sw,
                orchestrator: &orch_sw,
                session_id: sid,
                subordinate_runners: &streams_sw,
                media_runner: &runner_sw,
                capture_backend: "Stub",
                webrtc_slot: &slot_sw,
                peer: &peer_sw,
            },
            1,
            rev_sw,
        )
        .await;
    });

    let _ = release_tx.send(());
    let recovery_ok = recovery_task.await.expect("recovery task");
    switch_task.await.expect("switch task");
    assert!(
        !recovery_ok,
        "子用例 A: 显式切屏到前驱 ID 1 必须使合并恢复失效"
    );
    assert_eq!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_slice(),
        &[1]
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert!(
        !orchestrator
            .runtime_recovery_baseline(sid)
            .expect("baseline after switch")
            .has_pending_explicit_selection
    );
    assert!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .peek_runtime_display_recovery()
            .is_none()
    );
    let mut final_neg = None;
    while let Ok(Ok(Some(msg))) =
        tokio::time::timeout(Duration::from_millis(200), peers.viewer.recv_control()).await
    {
        if let ControlMessage::NegotiateStream(neg) = msg {
            final_neg = Some(neg);
        }
    }
    let final_neg = final_neg.expect("viewer NegotiateStream for explicit switch");
    assert_eq!(
        (final_neg.display_id, final_neg.width, final_neg.height),
        (1, 1280, 720)
    );

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);

    // 子用例 B：在恢复对账开始前 `SwitchDisplay(1)` 已受理排队。
    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY2", 1280, 720, 4480),
                make_named_display_info(2, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
        make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 4480),
        make_named_descriptor(2, r"\\.\DISPLAY1", 1920, 1080, 0),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let selected = Arc::new(Mutex::new(Vec::new()));
    let mut capturer = RenumberingCapturer::new(Arc::clone(&selected), Arc::new(Mutex::new(2u16)));
    capturer.renumber_on_select = Some((1, 1));
    let runner = spawn_boxed_runner(
        Box::new(capturer),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        2,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
        assert_eq!(r.publish_runtime_display_recovery(1, 2, r"\\.\DISPLAY1"), 2);
    }

    let rev_sw = orchestrator
        .handle_switch_display_control(sid, 1)
        .expect("queue explicit switch to 1 before recovery");
    assert!(
        orchestrator
            .runtime_recovery_baseline(sid)
            .expect("baseline before recovery")
            .has_pending_explicit_selection
    );

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;

    let recovery_ok = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(!recovery_ok, "子用例 B: 排队显式切屏必须拦截并清除合并恢复");
    assert!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .peek_runtime_display_recovery()
            .is_none()
    );

    crate::session_control::run_locked_explicit_display_switch(
        crate::session_control::ExplicitSwitchArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            subordinate_runners: &streams,
            media_runner: &primary_runner,
            capture_backend: "Stub",
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        1,
        rev_sw,
    )
    .await;
    assert_eq!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_slice(),
        &[1]
    );
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert!(
        !orchestrator
            .runtime_recovery_baseline(sid)
            .expect("baseline after switch")
            .has_pending_explicit_selection
    );
    match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("recv neg timeout")
        .expect("recv neg err")
    {
        Some(ControlMessage::NegotiateStream(neg)) => {
            assert_eq!((neg.display_id, neg.width, neg.height), (1, 1280, 720));
        }
        other => panic!("意外控制消息：{other:?}"),
    }

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.2 回归：副屏 `unsubscribe_display(1).await` 阻塞期间拓扑被并发替换为 C(2560x1440) 时，
/// 不得提交 `active_display_id = 1` 或向观看端推送 C 的旧协商，必须保留 A 的恢复事件并在下一拍新鲜拓扑 `G+2` 收敛。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_2_topology_replacement_during_subordinate_teardown_retains_recovery_without_stale_negotiation()
 {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let primary = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(1u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let primary_runner = Arc::new(Mutex::new(Some(primary)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("primary runner");
        streams
            .attach_primary_runner(r, 0)
            .expect("attach primary runner");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }

    let sub_entered = Arc::new(AtomicBool::new(false));
    let sub_release = Arc::new(AtomicBool::new(false));
    let _release_guard = ReleaseCaptureOnDrop(Arc::clone(&sub_release));
    let sub_dropped = Arc::new(AtomicBool::new(false));
    let sub_runner = spawn_boxed_runner(
        Box::new(BlockingCapturer {
            entered: Arc::clone(&sub_entered),
            release: Arc::clone(&sub_release),
            sent_frame: false,
            dropped: Arc::clone(&sub_dropped),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    {
        let mut entries = streams.inner.lock().unwrap_or_else(|p| p.into_inner());
        entries.insert(1, test_entry(sub_runner, 1, CancellationToken::new()));
    }
    let entered_deadline = Instant::now() + Duration::from_secs(2);
    while !sub_entered.load(Ordering::Acquire) {
        assert!(
            Instant::now() < entered_deadline,
            "阻塞副屏未进入 capture_next"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();

    let lock_task = Arc::clone(&runner_op_lock);
    let orch_task = Arc::clone(&orchestrator);
    let runner_task = Arc::clone(&primary_runner);
    let streams_task = streams.clone();
    let slot_task = webrtc_slot.clone();
    let peer_task = Arc::clone(&peers.host);
    let injector_task = Arc::clone(&injector);
    let cancel_task = cancel.clone();
    let mut sync_task = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let first_task = tokio::spawn(async move {
        let mut p_neg = None;
        let mut last = orch_task.active_display_id(sid);
        let mut p_sw = Some(0u16);
        let mut ret = 1u8;
        crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &lock_task,
                orchestrator: &orch_task,
                session_id: sid,
                media_runner: &runner_task,
                streams: &streams_task,
                webrtc_slot: &slot_task,
                peer: &peer_task,
                sync_state: &mut sync_task,
                injector: &injector_task,
                allow_live_enumerate: false,
                cancel: &cancel_task,
                pending_recovery_negotiation: &mut p_neg,
            },
            &mut last,
            &mut p_sw,
            &mut ret,
        )
        .await
    });

    let teardown_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let still_present = streams
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&1);
        if !still_present {
            break;
        }
        assert!(
            Instant::now() < teardown_deadline,
            "恢复任务未进入 unsubscribe_display(1) 退订阶段"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // 在副屏退订阻塞窗口内将拓扑推进至 G+1，把槽位 1 替换为 C (2560x1440)。
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    sub_release.store(true, Ordering::Release);

    let first_ok = first_task.await.expect("first recovery task");
    assert!(!first_ok, "副屏退订期间拓扑被替换必须拒绝确认");
    assert_eq!(orchestrator.active_display_id(sid), Some(0));
    assert!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .peek_runtime_display_recovery()
            .is_some(),
        "副屏退订期间拓扑变化必须保留恢复事件"
    );
    while let Ok(Ok(Some(msg))) =
        tokio::time::timeout(Duration::from_millis(150), peers.viewer.recv_control()).await
    {
        if let ControlMessage::NegotiateStream(neg) = msg {
            panic!("不得向观看端发送过期/错误协商：{neg:?}");
        }
    }

    // 下一拍新鲜匹配拓扑 G+2 提交后应正常收敛至 A at 1 (1920x1080)。
    let (latest_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(latest_gen);
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 1u8;
    let second_ok = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(second_ok);
    assert_eq!(orchestrator.active_display_id(sid), Some(1));
    assert!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("primary runner")
            .peek_runtime_display_recovery()
            .is_none()
    );
    let mut saw_neg = false;
    for _ in 0..2 {
        match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
            .await
            .expect("recv control timeout")
            .expect("recv control err")
        {
            Some(ControlMessage::NegotiateStream(neg)) => {
                assert_eq!((neg.display_id, neg.width, neg.height), (1, 1920, 1080));
                saw_neg = true;
            }
            Some(ControlMessage::DisplayTopology(_)) => {}
            other => panic!("意外控制消息：{other:?}"),
        }
    }
    assert!(saw_neg);

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.6 回归：同 ID 连续显式切屏 `1 → 2 → 1` 下，迟到的旧修订失败/成功结算不得清除或回滚新修订；
/// 同时排队中的显式切屏必须围栏全部 ABR 确认/回退入口。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_6_older_explicit_switch_cannot_clear_or_rollback_newer_same_id_selection() {
    use nndesk_session_core::ControlMessage;

    struct BarrierFailFirstCapturer {
        selected: Arc<Mutex<Vec<u16>>>,
        actual_display_id: Arc<Mutex<u16>>,
        first_entered_tx: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
        first_release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        failed_once: bool,
    }
    impl ScreenCapturer for BarrierFailFirstCapturer {
        fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
            Ok(vec![
                make_named_display_info(0, r"\\.\DISPLAY1", 1920, 1080, 0),
                make_named_display_info(1, r"\\.\DISPLAY2", 1280, 720, 1920),
                make_named_display_info(2, r"\\.\DISPLAY3", 2560, 1440, 3200),
            ])
        }
        fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
            self.selected
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(display_id);
            if display_id == 1 && !self.failed_once {
                self.failed_once = true;
                if let Some(tx) = self
                    .first_entered_tx
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                {
                    let _ = tx.send(());
                }
                if let Some(rx) = self
                    .first_release_rx
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
                return Err(AppError::Media("injected first switch failure".to_owned()));
            }
            *self
                .actual_display_id
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = display_id;
            Ok(())
        }
        fn select_display_for_device(
            &mut self,
            display_id: u16,
            _device_name: &str,
        ) -> Result<(), AppError> {
            self.select_display(display_id)
        }
        fn selected_display_id(&self) -> Option<u16> {
            Some(
                *self
                    .actual_display_id
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            )
        }
        fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
            let display_id = *self
                .actual_display_id
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let width = 64u32;
            let height = 64u32;
            let stride = width * 4;
            Ok(CaptureOutcome::Frame(CapturedFrame {
                display_id,
                width,
                height,
                stride,
                pixel_format: PixelFormat::Bgra8,
                capture_timestamp_us: 1_000,
                dirty_rects: Vec::new(),
                data: vec![64; (stride * height) as usize],
                cursor: None,
            }))
        }
    }

    let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture().await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 1920),
        make_named_descriptor(2, r"\\.\DISPLAY3", 2560, 1440, 3200),
    ]);
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let selected = Arc::new(Mutex::new(Vec::new()));
    let actual_display_id = Arc::new(Mutex::new(0u16));
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let runner = spawn_boxed_runner(
        Box::new(BarrierFailFirstCapturer {
            selected: Arc::clone(&selected),
            actual_display_id: Arc::clone(&actual_display_id),
            first_entered_tx: Mutex::new(Some(entered_tx)),
            first_release_rx: Mutex::new(Some(release_rx)),
            failed_once: false,
        }),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        streams
            .attach_primary_runner(guard.as_ref().expect("runner"), 0)
            .expect("attach");
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let rev1 = orchestrator
        .handle_switch_display_control(sid, 1)
        .expect("rev1 switch to 1");
    let lock1 = Arc::clone(&runner_op_lock);
    let orch1 = Arc::clone(&orchestrator);
    let streams1 = streams.clone();
    let runner1 = Arc::clone(&primary_runner);
    let slot1 = webrtc_slot.clone();
    let peer1 = Arc::clone(&peers.host);
    let task1 = tokio::spawn(async move {
        crate::session_control::run_locked_explicit_display_switch(
            crate::session_control::ExplicitSwitchArgs {
                runner_op_lock: &lock1,
                orchestrator: &orch1,
                session_id: sid,
                subordinate_runners: &streams1,
                media_runner: &runner1,
                capture_backend: "Stub",
                webrtc_slot: &slot1,
                peer: &peer1,
            },
            1,
            rev1,
        )
        .await;
    });

    tokio::task::spawn_blocking(move || {
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("first switch entered select_display");
    })
    .await
    .expect("join entered_rx");

    // 并发提交 2(rev2) -> 1(rev3)。
    let rev2 = orchestrator
        .handle_switch_display_control(sid, 2)
        .expect("rev2 switch to 2");
    let rev3 = orchestrator
        .handle_switch_display_control(sid, 1)
        .expect("rev3 switch back to 1");
    assert!(rev1 < rev2 && rev2 < rev3);

    // 子用例 B：旧 rev1 迟到的重编号成功确认(actual_display_id=4)不得清除 rev3 或改动编排器。
    assert_eq!(
        orchestrator.confirm_explicit_display_switch_if_matches(sid, 1, rev1, 4),
        None
    );
    let mid = orchestrator
        .runtime_recovery_baseline(sid)
        .expect("mid baseline");
    assert_eq!(mid.active_display_id, 1);
    assert_eq!(mid.explicit_selection_revision, rev3);
    assert!(mid.has_pending_explicit_selection);

    // 子用例 C：ABR 结算与锁定入口均不得越权清除 rev3 或回滚 1。
    assert_eq!(
        orchestrator.confirm_abr_display_if_no_pending_explicit(sid, 1, 0),
        None
    );
    assert_eq!(
        orchestrator.reconcile_abr_display_if_no_pending_explicit(sid, 1, 0),
        None
    );

    // 放行 rev1 失败返回（实际仍在 0）；rev1 不得清 rev3 或把逻辑目标回滚至 0。
    let _ = release_tx.send(());
    task1.await.expect("task1 finished");
    let after_rev1 = orchestrator
        .runtime_recovery_baseline(sid)
        .expect("after rev1 baseline");
    assert_eq!(after_rev1.active_display_id, 1);
    assert_eq!(after_rev1.explicit_selection_revision, rev3);
    assert!(after_rev1.has_pending_explicit_selection);

    // ABR 锁定确认在 rev3 排队期间必须让出且不触碰 pending 围栏。
    let mut abr_pending = Some(1u16);
    let mut abr_retries = 0u8;
    crate::session_pumps::run_locked_abr_display_switch_confirm(
        crate::session_pumps::AbrSwitchConfirmArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        1,
        &mut abr_pending,
        &mut abr_retries,
        0,
    )
    .await;
    assert!(
        orchestrator
            .runtime_recovery_baseline(sid)
            .expect("after abr baseline")
            .has_pending_explicit_selection
    );
    assert_eq!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_slice(),
        &[1],
        "ABR 在 rev3 排队期间不得触发物理切屏"
    );

    // rev2 已被 rev3 取代，必须直接跳过物理切屏。
    crate::session_control::run_locked_explicit_display_switch(
        crate::session_control::ExplicitSwitchArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            subordinate_runners: &streams,
            media_runner: &primary_runner,
            capture_backend: "Stub",
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        2,
        rev2,
    )
    .await;
    assert_eq!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_slice(),
        &[1]
    );

    // rev3 正式结算并确认物理切屏 1，全部收敛且仅此时清除 pending。
    crate::session_control::run_locked_explicit_display_switch(
        crate::session_control::ExplicitSwitchArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            subordinate_runners: &streams,
            media_runner: &primary_runner,
            capture_backend: "Stub",
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        1,
        rev3,
    )
    .await;
    let final_baseline = orchestrator
        .runtime_recovery_baseline(sid)
        .expect("final baseline");
    assert_eq!(final_baseline.active_display_id, 1);
    assert_eq!(final_baseline.explicit_selection_revision, rev3);
    assert!(!final_baseline.has_pending_explicit_selection);
    assert_eq!(
        primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("runner")
            .active_display_id(),
        1
    );
    match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
        .await
        .expect("recv NegotiateStream(1) timeout")
        .expect("recv NegotiateStream(1) err")
    {
        Some(ControlMessage::NegotiateStream(neg)) => {
            assert_eq!(neg.display_id, 1);
        }
        other => panic!("期望收到 rev3 的 NegotiateStream(1)，实际：{other:?}"),
    }

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.7 回归：恢复协商发送失败后，若同一数字 ID 被拓扑改绑至其他设备（不同分辨率），
/// 重试必须暂缓并保留 pending 状态，直到原设备身份重现后才发送正确几何参数的 `NegotiateStream`。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_7_recovery_negotiation_retry_defers_on_reassigned_display_until_matching_device_returns()
 {
    use nndesk_session_core::ControlMessage;

    let (orchestrator, sid, host_ep, viewer_ep, dead_peers, _viewer, _viewer_gen, _init_neg) =
        setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
            vec![
                make_named_display_info(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
                make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
            ]
        })))
        .await;
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1920),
    ]);
    dead_peers.close().await;
    let healthy_peers = loopback_peers().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();

    let runner1 = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(Mutex::new(1u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let r1_id = runner1.instance_id();
    let primary_runner = Arc::new(Mutex::new(Some(runner1)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    streams.configure_primary_cursor(super::PrimaryCursorConfig {
        display_id: 0,
        binding_generation: 1,
        requested_mode: nndesk_proto::CursorMode::DesktopLocal,
        backend_label: "Stub",
        view_only: false,
        peer_supported: true,
        privacy_active: false,
    });
    {
        let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
        let r = guard.as_ref().expect("runner1");
        streams.attach_primary_runner(r, 0).expect("attach r1");
        assert_eq!(r.publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1"), 1);
    }

    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
    let (init_gen, _) = orchestrator.displays_with_generation();
    let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
    let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
        Arc::new(Mutex::new(Box::new(NoopInputInjector)));
    let cancel = CancellationToken::new();
    let mut pending_neg = None;
    let mut last_active = orchestrator.active_display_id(sid);
    let mut pending = Some(0u16);
    let mut retries = 0u8;

    let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &dead_peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(reconciled);
    let (gen_after_reconcile, _) = orchestrator.displays_with_generation();
    assert_eq!(
        pending_neg,
        Some(crate::session_pumps::PendingRecoveryNegotiation {
            runner_instance_id: r1_id,
            recovery_generation: 1,
            display_id: 1,
            device_name: r"\\.\DISPLAY1".to_owned(),
            validated_topology_gen: gen_after_reconcile,
            explicit_selection_revision: 0,
        })
    );

    // 拓扑将 ID 1 改绑为不同设备 C(2560x1440)，重试必须暂缓且不得向观看端发送错误几何参数。
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY2", 1280, 720, 0),
        make_named_descriptor(1, r"\\.\DISPLAY3", 2560, 1440, 1280),
    ]);
    let _ = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &healthy_peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert!(
        pending_neg.is_some(),
        "ID 1 被改绑他屏时必须保留待重试协商而不丢弃或错发"
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            healthy_peers.viewer.recv_control()
        )
        .await
        .is_err(),
        "ID 1 身份不匹配时不得发出 C(2560x1440) 的 NegotiateStream"
    );

    // 原设备 A(1920x1080) 重新绑定到 ID 1 后重试，必须发送 A 的协商并清空 pending。
    orchestrator.update_displays(vec![
        make_named_descriptor(0, r"\\.\DISPLAY3", 2560, 1440, 1920),
        make_named_descriptor(1, r"\\.\DISPLAY1", 1920, 1080, 0),
    ]);
    let _ = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
        crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            media_runner: &primary_runner,
            streams: &streams,
            webrtc_slot: &webrtc_slot,
            peer: &healthy_peers.host,
            sync_state: &mut sync_state,
            injector: &injector,
            allow_live_enumerate: false,
            cancel: &cancel,
            pending_recovery_negotiation: &mut pending_neg,
        },
        &mut last_active,
        &mut pending,
        &mut retries,
    )
    .await;
    assert_eq!(pending_neg, None);
    match tokio::time::timeout(Duration::from_secs(2), healthy_peers.viewer.recv_control())
        .await
        .expect("recv restored NegotiateStream timeout")
        .expect("recv restored NegotiateStream err")
    {
        Some(ControlMessage::NegotiateStream(neg)) => {
            assert_eq!((neg.display_id, neg.width, neg.height), (1, 1920, 1080));
        }
        other => panic!("期望收到恢复后的 NegotiateStream(1, 1920, 1080)，实际：{other:?}"),
    }

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    healthy_peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// N13 回归：虚拟屏活跃 ID 被拓扑重映射后，必须推进显式切屏修订号并作废旧 ID 的排队标记，
/// 使已排队的旧 `SwitchDisplay(old_virtual_id)` 任务安全跳过。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n13_virtual_display_remap_retires_stale_pending_explicit_selection() {
    use nndesk_proto::AuthMethod;
    use nndesk_proto::{AccessMode, VirtualDisplayMode};
    use nndesk_session_core::{
        ControlMessage, ViewerConnectRequest, ViewerSessionOrchestrator,
        ports::media::{VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
    };

    struct FakeVddPort {
        next_display_id: u16,
    }
    impl VirtualDisplayPort for FakeVddPort {
        fn create_or_activate(
            &self,
            spec: VirtualDisplaySpec,
        ) -> Result<VirtualDisplayHandle, AppError> {
            Ok(VirtualDisplayHandle {
                display_id: self.next_display_id,
                slot: spec.slot,
                mode: spec.mode,
                token: r"n13-vdd-token|\\.\DISPLAY_VDD".to_owned(),
            })
        }
        fn restore_physical_topology(
            &self,
            _handle: &VirtualDisplayHandle,
        ) -> Result<(), AppError> {
            Ok(())
        }
        fn restore_all(&self) -> Result<(), AppError> {
            Ok(())
        }
    }

    let old_virtual_id = 1u16;
    let new_virtual_id = 3u16;
    let orchestrator = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "n13-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: CodecCapabilities::default(),
                displays: vec![test_descriptor(0, 1920, 1080)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(Arc::new(FakeVddPort {
                next_display_id: old_virtual_id,
            })),
        )
        .expect("构造 N13 测试编排器"),
    );
    let now = chrono::Utc::now();
    let pin = orchestrator
        .rotate_temporary_pin([3, 4, 5, 6, 7, 8, 9, 1], now, 600, false)
        .expect("pin");
    let host_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind host endpoint"),
    );
    let viewer_ep = Arc::new(
        IrohTransportEndpoint::bind(EndpointConfig::loopback())
            .await
            .expect("bind viewer endpoint"),
    );
    let target = host_ep.local_peer_address().expect("host addr");
    let host_id = host_ep.local_endpoint_id();
    let host_clone = Arc::clone(&orchestrator);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(5)),
            )
            .await
            .expect("host handshake")
    });
    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep.clone(),
        host_id,
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");
    let _viewer_session = viewer
        .connect(
            ViewerConnectRequest {
                target,
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "viewer-n13".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(5)),
        )
        .await
        .expect("viewer connect");
    let record = accept_task.await.expect("accept task");
    let sid = record.session_id;
    let peers = loopback_peers().await;
    let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
    let selected = Arc::new(Mutex::new(Vec::new()));
    let runner = spawn_boxed_runner(
        Box::new(RenumberingCapturer::new(
            Arc::clone(&selected),
            Arc::new(Mutex::new(0u16)),
        )),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        0,
    );
    let primary_runner = Arc::new(Mutex::new(Some(runner)));
    let streams = SubordinateDisplayMap::new(
        Arc::clone(&primary_runner),
        Arc::new(Mutex::new(test_config(1500))),
    );
    let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));

    let mut inj = NoopInputInjector;
    orchestrator
        .handle_control_message(
            sid,
            &ControlMessage::AttachVirtualDisplay {
                slot: 0,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut inj,
        )
        .expect("attach virtual display");
    assert_eq!(orchestrator.active_display_id(sid), Some(old_virtual_id));

    let old_rev = orchestrator
        .handle_switch_display_control(sid, old_virtual_id)
        .expect("queue SwitchDisplay(old_virtual_id)");
    assert!(
        orchestrator
            .runtime_recovery_baseline(sid)
            .expect("baseline before remap")
            .has_pending_explicit_selection
    );

    assert!(orchestrator.rebind_virtual_display_id(sid, old_virtual_id, new_virtual_id));
    let after_remap = orchestrator
        .runtime_recovery_baseline(sid)
        .expect("baseline after remap");
    assert_eq!(after_remap.active_display_id, new_virtual_id);
    assert!(after_remap.explicit_selection_revision > old_rev);
    assert!(!after_remap.has_pending_explicit_selection);

    crate::session_control::run_locked_explicit_display_switch(
        crate::session_control::ExplicitSwitchArgs {
            runner_op_lock: &runner_op_lock,
            orchestrator: &orchestrator,
            session_id: sid,
            subordinate_runners: &streams,
            media_runner: &primary_runner,
            capture_backend: "Stub",
            webrtc_slot: &webrtc_slot,
            peer: &peers.host,
        },
        old_virtual_id,
        old_rev,
    )
    .await;
    assert!(
        selected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty(),
        "重映射后过期的 SwitchDisplay(old_virtual_id, old_rev) 必须直接跳过"
    );

    let maybe_runner = primary_runner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take();
    if let Some(r) = maybe_runner {
        stop_runner(r).await;
    }
    peers.close().await;
    let _ = orchestrator
        .disconnect_session(
            sid,
            "done",
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
        )
        .await;
    drop(viewer_ep);
    drop(host_ep);
}

/// B8.8 回归：ABR `Confirmed` 与 `Exhausted` 终态结算在等待 `runner_op_lock` 期间
/// 若遇到运行期恢复重编号推进或运行器实例替换，必须放弃发布/回退并保留恢复事件 intact。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b8_8_abr_terminal_settlement_skips_when_runtime_recovery_or_runner_advances_behind_lock() {
    use nndesk_session_core::ControlMessage;

    // 子用例 A：Confirmed + 锁内并发推进恢复 0 -> 1（A 从 0 变为 1，C 在 0）。
    {
        let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
            setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
                vec![
                    make_named_display_info(0, r"\\.\DISPLAY2", 2560, 1440, 1920),
                    make_named_display_info(1, r"\\.\DISPLAY1", 1920, 1080, 0),
                ]
            })))
            .await;
        orchestrator.update_displays(vec![
            make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
            make_named_descriptor(1, r"\\.\DISPLAY2", 2560, 1440, 1920),
        ]);
        let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
        let selected = Arc::new(Mutex::new(Vec::new()));
        let actual_frame_display_id = Arc::new(Mutex::new(0u16));
        let runner = spawn_boxed_runner(
            Box::new(RenumberingCapturer::new(
                Arc::clone(&selected),
                Arc::clone(&actual_frame_display_id),
            )),
            Wave5Encoder {
                codec: VideoCodecKind::H264,
                hardware: false,
                keyframe_pending: false,
                keyframe_requests: Arc::new(AtomicUsize::new(0)),
                configurations: Arc::new(Mutex::new(Vec::new())),
            },
            0,
        );
        let observed_instance_id = runner.instance_id();
        let observed_gen = runner.runtime_recovery_generation();
        assert_eq!(observed_gen, 0);
        let primary_runner = Arc::new(Mutex::new(Some(runner)));
        let streams = SubordinateDisplayMap::new(
            Arc::clone(&primary_runner),
            Arc::new(Mutex::new(test_config(1500))),
        );
        streams.configure_primary_cursor(super::PrimaryCursorConfig {
            display_id: 0,
            binding_generation: 1,
            requested_mode: nndesk_proto::CursorMode::DesktopLocal,
            backend_label: "Stub",
            view_only: false,
            peer_supported: true,
            privacy_active: false,
        });
        {
            let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
            streams
                .attach_primary_runner(guard.as_ref().expect("runner"), 0)
                .expect("attach runner");
        }
        let baseline = orchestrator
            .runtime_recovery_baseline(sid)
            .expect("baseline");
        assert_eq!(baseline.active_display_id, 0);
        assert!(!baseline.has_pending_explicit_selection);

        let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
        let barrier = runner_op_lock.lock().await;
        let lock_bg = Arc::clone(&runner_op_lock);
        let orch_bg = Arc::clone(&orchestrator);
        let runner_bg = Arc::clone(&primary_runner);
        let streams_bg = streams.clone();
        let slot_bg = webrtc_slot.clone();
        let peer_bg = Arc::clone(&peers.host);
        let confirm_task = tokio::spawn(async move {
            crate::session_pumps::run_locked_abr_display_switch_confirmed(
                crate::session_pumps::AbrSwitchConfirmArgs {
                    runner_op_lock: &lock_bg,
                    orchestrator: &orch_bg,
                    session_id: sid,
                    media_runner: &runner_bg,
                    streams: &streams_bg,
                    webrtc_slot: &slot_bg,
                    peer: &peer_bg,
                },
                0,
                observed_instance_id,
                observed_gen,
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !confirm_task.is_finished(),
            "Confirmed 结算必须阻塞等待 runner_op_lock"
        );

        // 在持锁窗口内发布 A 的命名恢复 0 -> 1 并确认运行器活跃显示 ID 已切换到 1。
        *actual_frame_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = 1;
        let deadline = Instant::now() + Duration::from_secs(2);
        while primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("runner")
            .active_display_id()
            != 1
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let bumped_gen = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("runner")
            .publish_runtime_display_recovery(0, 1, r"\\.\DISPLAY1");
        assert_eq!(bumped_gen, 1);

        drop(barrier);
        let settled = confirm_task.await.expect("confirm_task joined");
        assert!(!settled, "锁内恢复推进后 Confirmed 结算必须返回 false");
        assert_eq!(orchestrator.active_display_id(sid), Some(0));
        assert!(
            primary_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .expect("runner")
                .peek_runtime_display_recovery()
                .is_some(),
            "A 的恢复事件 0 -> 1 必须保持 intact"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(80), peers.viewer.recv_control())
                .await
                .is_err(),
            "过期 Confirmed 结算不得向观看端发送 NegotiateStream"
        );

        // 执行运行期恢复对账，验证编排器、注入器、光标路由与观看端协商干净收敛到 A(1, 1920x1080)。
        let injector_updates = Arc::new(Mutex::new(Vec::new()));
        let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
            Arc::new(Mutex::new(Box::new(RecordingTopologyInjector {
                updates: Arc::clone(&injector_updates),
            })));
        let (init_gen, _) = orchestrator.displays_with_generation();
        let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
        let cancel = CancellationToken::new();
        let mut pending_neg = None;
        let mut last_active = orchestrator.active_display_id(sid);
        let mut pending = Some(0u16);
        let mut retries = 0u8;
        let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending,
            &mut retries,
        )
        .await;
        assert!(reconciled);
        assert_eq!(orchestrator.active_display_id(sid), Some(1));
        assert!(
            primary_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .expect("runner")
                .peek_runtime_display_recovery()
                .is_none(),
            "对账完成后恢复事件必须被清空"
        );
        assert!(
            !streams.primary_cursor_route_needs_recovery(1),
            "光标路由必须已收敛至 A(1)"
        );
        {
            let updates = injector_updates.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(updates.len(), 1);
            let d1 = updates[0].iter().find(|d| d.id == 1).expect("inj d1");
            assert_eq!(d1.name, r"\\.\DISPLAY1");
            assert_eq!((d1.width, d1.height), (1920, 1080));
        }
        let mut saw_topo = false;
        let mut saw_neg = None;
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
                .await
                .expect("recv control timeout")
                .expect("recv control err")
            {
                Some(ControlMessage::DisplayTopology(list)) => {
                    let d1 = list.iter().find(|d| d.id == 1).expect("topo d1");
                    assert_eq!(d1.name, r"\\.\DISPLAY1");
                    assert_eq!((d1.width, d1.height), (1920, 1080));
                    saw_topo = true;
                }
                Some(ControlMessage::NegotiateStream(neg)) => {
                    saw_neg = Some(neg);
                }
                other => panic!("意外控制消息：{other:?}"),
            }
        }
        assert!(saw_topo);
        let neg = saw_neg.expect("expected NegotiateStream for A(1)");
        assert_eq!((neg.display_id, neg.width, neg.height), (1, 1920, 1080));

        let maybe_runner = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(r) = maybe_runner {
            stop_runner(r).await;
        }
        peers.close().await;
        let _ = orchestrator
            .disconnect_session(
                sid,
                "done",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        drop(viewer_ep);
        drop(host_ep);
    }

    // 子用例 B1：Exhausted + 锁内同运行器并发恢复 1 -> 2，延后保留待收敛目标并在下一拍无人工清理直接收敛至 B(2, 1600x900)。
    {
        use super::super::media::{
            DisplaySwitchAction, MAX_DISPLAY_SWITCH_RETRIES, display_switch_action,
            settle_display_switch, sync_runner_switch_state,
        };
        use crate::session_pumps::{AbrExhaustedSettlement, apply_abr_exhausted_settlement};

        let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
            setup_b2_session_fixture_with_enumerator(Some(Arc::new(|| {
                vec![
                    make_named_display_info(0, r"\\.\DISPLAY1", 1920, 1080, 0),
                    make_named_display_info(2, r"\\.\DISPLAY2", 1600, 900, 1920),
                ]
            })))
            .await;
        orchestrator.update_displays(vec![
            make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
            make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 1920),
            make_named_descriptor(2, r"\\.\DISPLAY3", 2560, 1440, 3200),
        ]);
        let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
        let selected = Arc::new(Mutex::new(Vec::new()));
        let actual_frame_display_id = Arc::new(Mutex::new(1u16));
        let runner1 = spawn_boxed_runner(
            Box::new(RenumberingCapturer::new(
                Arc::clone(&selected),
                Arc::clone(&actual_frame_display_id),
            )),
            Wave5Encoder {
                codec: VideoCodecKind::H264,
                hardware: false,
                keyframe_pending: false,
                keyframe_requests: Arc::new(AtomicUsize::new(0)),
                configurations: Arc::new(Mutex::new(Vec::new())),
            },
            1,
        );
        let old_instance_id = runner1.instance_id();
        let observed_gen = runner1.runtime_recovery_generation();
        let primary_runner = Arc::new(Mutex::new(Some(runner1)));
        let streams = SubordinateDisplayMap::new(
            Arc::clone(&primary_runner),
            Arc::new(Mutex::new(test_config(1500))),
        );
        streams.configure_primary_cursor(super::PrimaryCursorConfig {
            display_id: 0,
            binding_generation: 1,
            requested_mode: nndesk_proto::CursorMode::DesktopLocal,
            backend_label: "Stub",
            view_only: false,
            peer_supported: true,
            privacy_active: false,
        });
        {
            let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
            streams
                .attach_primary_runner(guard.as_ref().expect("runner1"), 0)
                .expect("attach runner1");
        }
        let baseline = orchestrator
            .runtime_recovery_baseline(sid)
            .expect("baseline");
        assert_eq!(baseline.active_display_id, 0);
        assert!(!baseline.has_pending_explicit_selection);

        let mut pending_display_switch = Some(0u16);
        let mut display_switch_retries = MAX_DISPLAY_SWITCH_RETRIES;
        let action = display_switch_action(1, 0, display_switch_retries);
        assert_eq!(action, DisplaySwitchAction::Exhausted);
        settle_display_switch(
            action,
            &mut pending_display_switch,
            &mut display_switch_retries,
        );
        assert_eq!(pending_display_switch, None);
        assert_eq!(display_switch_retries, MAX_DISPLAY_SWITCH_RETRIES);

        let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
        let barrier = runner_op_lock.lock().await;
        let lock_bg = Arc::clone(&runner_op_lock);
        let orch_bg = Arc::clone(&orchestrator);
        let runner_bg = Arc::clone(&primary_runner);
        let streams_bg = streams.clone();
        let slot_bg = webrtc_slot.clone();
        let peer_bg = Arc::clone(&peers.host);
        let exhaust_task = tokio::spawn(async move {
            crate::session_pumps::run_locked_abr_display_switch_exhausted(
                crate::session_pumps::AbrSwitchConfirmArgs {
                    runner_op_lock: &lock_bg,
                    orchestrator: &orch_bg,
                    session_id: sid,
                    media_runner: &runner_bg,
                    streams: &streams_bg,
                    webrtc_slot: &slot_bg,
                    peer: &peer_bg,
                },
                0,
                old_instance_id,
                observed_gen,
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !exhaust_task.is_finished(),
            "Exhausted 回退必须阻塞等待 runner_op_lock"
        );

        *actual_frame_display_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = 2;
        let deadline = Instant::now() + Duration::from_secs(2);
        while primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("runner1")
            .active_display_id()
            != 2
        {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let bumped_gen = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("runner1")
            .publish_runtime_display_recovery(1, 2, r"\\.\DISPLAY2");
        assert_eq!(bumped_gen, observed_gen + 1);

        drop(barrier);
        let settlement = exhaust_task.await.expect("exhaust_task joined");
        assert_eq!(
            settlement,
            AbrExhaustedSettlement::DeferredForRecovery,
            "同运行器锁内恢复推进后 Exhausted 必须返回 DeferredForRecovery"
        );
        assert_eq!(orchestrator.active_display_id(sid), Some(0));
        assert!(
            primary_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .expect("runner1")
                .peek_runtime_display_recovery()
                .is_some(),
            "恢复事件 1 -> 2 必须保持 intact"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(80), peers.viewer.recv_control())
                .await
                .is_err(),
            "过期 Exhausted 回退不得向观看端发送 NegotiateStream"
        );

        apply_abr_exhausted_settlement(settlement, 0, &mut pending_display_switch);
        assert_eq!(pending_display_switch, Some(0));
        assert_eq!(
            display_switch_retries, MAX_DISPLAY_SWITCH_RETRIES,
            "延后收敛不得补充物理切屏重试预算"
        );

        // 不手动清理恢复事件，保持同一运行器直接执行下一拍恢复对账。
        let injector_updates = Arc::new(Mutex::new(Vec::new()));
        let injector: Arc<Mutex<Box<dyn nndesk_session_core::ports::media::InputInjector>>> =
            Arc::new(Mutex::new(Box::new(RecordingTopologyInjector {
                updates: Arc::clone(&injector_updates),
            })));
        let (init_gen, _) = orchestrator.displays_with_generation();
        let mut sync_state = nndesk_session_core::SessionTopologySyncState::new(init_gen);
        let cancel = CancellationToken::new();
        let mut pending_neg = None;
        let mut last_active = orchestrator.active_display_id(sid);
        let reconciled = crate::session_pumps::run_locked_runtime_display_recovery_reconcile(
            crate::session_pumps::RuntimeDisplayRecoveryReconcileArgs {
                runner_op_lock: &runner_op_lock,
                orchestrator: &orchestrator,
                session_id: sid,
                media_runner: &primary_runner,
                streams: &streams,
                webrtc_slot: &webrtc_slot,
                peer: &peers.host,
                sync_state: &mut sync_state,
                injector: &injector,
                allow_live_enumerate: false,
                cancel: &cancel,
                pending_recovery_negotiation: &mut pending_neg,
            },
            &mut last_active,
            &mut pending_display_switch,
            &mut display_switch_retries,
        )
        .await;
        assert!(
            reconciled,
            "延后的 Exhausted 回退必须在下一拍对账中完成收敛"
        );
        assert_eq!(orchestrator.active_display_id(sid), Some(2));
        assert_eq!(pending_display_switch, None);
        assert_eq!(
            display_switch_retries, MAX_DISPLAY_SWITCH_RETRIES,
            "延后耗尽兜底对账完成后必须保持同运行器实例重试耗尽锁存"
        );
        let current_instance_id = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .expect("runner1")
            .instance_id();
        assert_eq!(
            current_instance_id, old_instance_id,
            "延后耗尽兜底对账完成时运行器实例未更换"
        );
        let mut last_runner_instance_id = Some(old_instance_id);
        sync_runner_switch_state(
            &mut last_runner_instance_id,
            &mut pending_display_switch,
            &mut display_switch_retries,
            Some((old_instance_id, 3)),
            Some(2),
        );
        assert_eq!(pending_display_switch, None);
        assert_eq!(display_switch_retries, MAX_DISPLAY_SWITCH_RETRIES);
        sync_runner_switch_state(
            &mut last_runner_instance_id,
            &mut pending_display_switch,
            &mut display_switch_retries,
            Some((old_instance_id + 1000, 3)),
            Some(2),
        );
        assert_eq!(display_switch_retries, 0);
        assert_eq!(pending_display_switch, Some(2));
        assert!(
            primary_runner
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .expect("runner1")
                .peek_runtime_display_recovery()
                .is_none(),
            "对账完成后恢复事件必须被清空"
        );
        assert!(
            !streams.primary_cursor_route_needs_recovery(2),
            "光标路由必须已收敛至 B(2)"
        );
        assert!(
            selected
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty(),
            "延迟收敛全过程不得发出任何额外物理 select_display 调用"
        );
        {
            let updates = injector_updates.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(updates.len(), 1);
            let d2 = updates[0].iter().find(|d| d.id == 2).expect("inj d2");
            assert_eq!(d2.name, r"\\.\DISPLAY2");
            assert_eq!((d2.width, d2.height), (1600, 900));
        }
        let mut saw_topo = false;
        let mut saw_neg = None;
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(2), peers.viewer.recv_control())
                .await
                .expect("recv control timeout")
                .expect("recv control err")
            {
                Some(ControlMessage::DisplayTopology(list)) => {
                    let d2 = list.iter().find(|d| d.id == 2).expect("topo d2");
                    assert_eq!(d2.name, r"\\.\DISPLAY2");
                    assert_eq!((d2.width, d2.height), (1600, 900));
                    saw_topo = true;
                }
                Some(ControlMessage::NegotiateStream(neg)) => {
                    saw_neg = Some(neg);
                }
                other => panic!("意外控制消息：{other:?}"),
            }
        }
        assert!(saw_topo);
        let neg = saw_neg.expect("expected NegotiateStream for B(2)");
        assert_eq!((neg.display_id, neg.width, neg.height), (2, 1600, 900));

        let maybe_runner = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(r) = maybe_runner {
            stop_runner(r).await;
        }
        peers.close().await;
        let _ = orchestrator
            .disconnect_session(
                sid,
                "done",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        drop(viewer_ep);
        drop(host_ep);
    }

    // 子用例 B2（N15）：锁内替换为 recovery_generation 同为 0 且无恢复事件的新运行器实例，
    // 独立验证 instance_id 围栏返回 SupersededOrReplaced。
    {
        use crate::session_pumps::AbrExhaustedSettlement;

        let (orchestrator, sid, host_ep, viewer_ep, peers, _viewer, _viewer_gen, _init_neg) =
            setup_b2_session_fixture().await;
        orchestrator.update_displays(vec![
            make_named_descriptor(0, r"\\.\DISPLAY1", 1920, 1080, 0),
            make_named_descriptor(1, r"\\.\DISPLAY2", 1280, 720, 1920),
        ]);
        let (webrtc_slot, _ctrl_rx, _dgram_rx) = crate::host_ext_handlers::WebRtcSessionSlot::new();
        let selected = Arc::new(Mutex::new(Vec::new()));
        let runner_a = spawn_boxed_runner(
            Box::new(RenumberingCapturer::new(
                Arc::clone(&selected),
                Arc::new(Mutex::new(1u16)),
            )),
            Wave5Encoder {
                codec: VideoCodecKind::H264,
                hardware: false,
                keyframe_pending: false,
                keyframe_requests: Arc::new(AtomicUsize::new(0)),
                configurations: Arc::new(Mutex::new(Vec::new())),
            },
            1,
        );
        let id_a = runner_a.instance_id();
        assert_eq!(runner_a.runtime_recovery_generation(), 0);
        assert!(runner_a.peek_runtime_display_recovery().is_none());
        let primary_runner = Arc::new(Mutex::new(Some(runner_a)));
        let streams = SubordinateDisplayMap::new(
            Arc::clone(&primary_runner),
            Arc::new(Mutex::new(test_config(1500))),
        );
        streams.configure_primary_cursor(super::PrimaryCursorConfig {
            display_id: 0,
            binding_generation: 1,
            requested_mode: nndesk_proto::CursorMode::DesktopLocal,
            backend_label: "Stub",
            view_only: false,
            peer_supported: true,
            privacy_active: false,
        });
        {
            let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
            streams
                .attach_primary_runner(guard.as_ref().expect("runner_a"), 0)
                .expect("attach runner_a");
        }
        let baseline = orchestrator
            .runtime_recovery_baseline(sid)
            .expect("baseline");
        assert_eq!(baseline.active_display_id, 0);
        assert!(!baseline.has_pending_explicit_selection);

        let runner_op_lock = Arc::new(tokio::sync::Mutex::new(()));
        let barrier = runner_op_lock.lock().await;
        let lock_bg = Arc::clone(&runner_op_lock);
        let orch_bg = Arc::clone(&orchestrator);
        let runner_bg = Arc::clone(&primary_runner);
        let streams_bg = streams.clone();
        let slot_bg = webrtc_slot.clone();
        let peer_bg = Arc::clone(&peers.host);
        let exhaust_task = tokio::spawn(async move {
            crate::session_pumps::run_locked_abr_display_switch_exhausted(
                crate::session_pumps::AbrSwitchConfirmArgs {
                    runner_op_lock: &lock_bg,
                    orchestrator: &orch_bg,
                    session_id: sid,
                    media_runner: &runner_bg,
                    streams: &streams_bg,
                    webrtc_slot: &slot_bg,
                    peer: &peer_bg,
                },
                0,
                id_a,
                0,
            )
            .await
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !exhaust_task.is_finished(),
            "Exhausted 回退必须阻塞等待 runner_op_lock"
        );

        let runner_b = spawn_boxed_runner(
            Box::new(RenumberingCapturer::new(
                Arc::clone(&selected),
                Arc::new(Mutex::new(1u16)),
            )),
            Wave5Encoder {
                codec: VideoCodecKind::H264,
                hardware: false,
                keyframe_pending: false,
                keyframe_requests: Arc::new(AtomicUsize::new(0)),
                configurations: Arc::new(Mutex::new(Vec::new())),
            },
            1,
        );
        let id_b = runner_b.instance_id();
        assert_ne!(id_b, id_a);
        assert_eq!(runner_b.runtime_recovery_generation(), 0);
        assert!(runner_b.peek_runtime_display_recovery().is_none());
        let old_runner = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(runner_b);
        {
            let guard = primary_runner.lock().unwrap_or_else(|p| p.into_inner());
            streams
                .attach_primary_runner(guard.as_ref().expect("runner_b"), 0)
                .expect("attach runner_b");
        }
        drop(barrier);
        if let Some(r) = old_runner {
            stop_runner(r).await;
        }

        let settlement = exhaust_task.await.expect("exhaust_task joined");
        assert_eq!(
            settlement,
            AbrExhaustedSettlement::SupersededOrReplaced,
            "相同 recovery_generation=0 但实例 ID 变化时必须返回 SupersededOrReplaced"
        );
        assert_eq!(orchestrator.active_display_id(sid), Some(0));
        assert!(
            tokio::time::timeout(Duration::from_millis(80), peers.viewer.recv_control())
                .await
                .is_err(),
            "运行器实例替换后不得向观看端发送过期 NegotiateStream"
        );

        let maybe_runner = primary_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(r) = maybe_runner {
            stop_runner(r).await;
        }
        peers.close().await;
        let _ = orchestrator
            .disconnect_session(
                sid,
                "done",
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        drop(viewer_ep);
        drop(host_ep);
    }
}

/// 副屏 `subordinate_media_config` 重建必须继承 `max(old_runner.next_frame_seq(), wire_seq + 1)`。
#[tokio::test]
async fn subordinate_media_config_carries_monotonic_frame_seq() {
    let map = test_map();
    let hook = install_test_hook(&map);
    let peers = loopback_peers().await;

    let cold = map.subordinate_media_config(1, 30, &peers.host);
    assert_eq!(cold.initial_frame_seq, 1, "冷启动副屏起始帧序号应为 1");

    map.wire_seqs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(1, 50);
    let from_wire = map.subordinate_media_config(1, 30, &peers.host);
    assert_eq!(
        from_wire.initial_frame_seq, 51,
        "无旧运行器时应至少从 wire_seq + 1 延续"
    );

    let cancel = CancellationToken::new();
    let runner = spawn_boxed_runner(
        Box::new(Wave5Capturer {
            calls: Arc::new(AtomicUsize::new(0)),
            dimensions: Arc::new(Mutex::new((64, 64))),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let runner_next = runner.next_frame_seq();
    let generation = 7_u64;
    let entry = test_entry(runner, generation, cancel.clone());
    map.inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(1, entry);
    map.wire_seqs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(1, 20);
    let from_both = map.subordinate_media_config(1, 30, &peers.host);
    assert_eq!(
        from_both.initial_frame_seq,
        runner_next.max(21),
        "有旧运行器时应取旧 runner 与 wire_seq + 1 的较大值"
    );
    assert_eq!(hook.media_config_log().len(), 3);

    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
    peers.close().await;
}

/// 副屏桥接在 `recv_timeout` 等待期间收到取消后，交付的在途尾帧不得被送入发送回调。
#[tokio::test]
async fn subordinate_entry_bridge_discards_inflight_frame_after_cancel() {
    let map = test_map();
    let cancel = CancellationToken::new();
    let _cancel_guard = cancel.clone().drop_guard();
    let runner = spawn_boxed_runner(
        Box::new(Wave5Capturer {
            calls: Arc::new(AtomicUsize::new(0)),
            dimensions: Arc::new(Mutex::new((64, 64))),
        }),
        Wave5Encoder {
            codec: VideoCodecKind::H264,
            hardware: false,
            keyframe_pending: false,
            keyframe_requests: Arc::new(AtomicUsize::new(0)),
            configurations: Arc::new(Mutex::new(Vec::new())),
        },
        1,
    );
    let budget_gate = runner.budget_gate();
    let generation = 11_u64;
    let entry = test_entry(runner, generation, cancel.clone());
    map.inner
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(1, entry);

    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let (sent_tx, sent_rx) = std::sync::mpsc::channel();
    let worker_map = map.clone();
    let worker_cancel = cancel.clone();
    let bridge = std::thread::spawn(move || {
        worker_map.run_entry_bridge_loop(
            1,
            generation,
            |_timeout| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(nndesk_session_core::ports::media::EncodedFrame {
                    header: nndesk_proto::VideoFrameHeader {
                        frame_seq: 99,
                        capture_timestamp_us: 99_000,
                        display_id: 1,
                        codec: 1,
                        flags: 0,
                        payload_len: 1,
                        encode_time_us: 100,
                    },
                    payload: vec![0x63],
                })
            },
            budget_gate,
            worker_cancel,
            |header, _payload| {
                sent_tx.send(header.frame_seq).unwrap();
                Ok(())
            },
        );
    });

    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("副屏桥接线程未进入接收阻塞");
    cancel.cancel();
    release_tx.send(()).unwrap();

    bridge.join().expect("副屏桥接线程应在取消后退出");
    assert!(
        sent_rx.try_recv().is_err(),
        "副屏桥接取消后从 recv_timeout 返回的在途尾帧不得继续发送"
    );
    map.shutdown_all(ShutdownDeadline::from_timeout(Duration::from_secs(2)))
        .await;
}
