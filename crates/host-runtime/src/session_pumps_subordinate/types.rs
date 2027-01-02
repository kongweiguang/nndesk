//! 从属副屏状态结构、空注入器与恢复/重建重试辅助。
//!
//! @author kongweiguang

use super::*;

pub(super) fn runner_cursor_snapshot(runner: &HostMediaRunner) -> CursorRunnerSnapshot {
    CursorRunnerSnapshot::from_runner(runner)
}

/// 免视频流轻量 Plane 0+3 会话专用零副作用输入注入器。
pub struct NoopInputInjector;

impl InputInjector for NoopInputInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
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

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}
}

/// 在 entry 提交前阻塞桥接任务；25ms 超时只用于及时观察取消，等待期间不持有拓扑锁。
/// 只有 `Ok(true)` 放行，`Ok(false)`、发送端断连或会话取消都安全终止，避免未注册任务抢跑转发。
pub(super) fn wait_for_entry_registration(
    registered_rx: &std::sync::mpsc::Receiver<bool>,
    cancel: &CancellationToken,
) -> bool {
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        match registered_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(true) => return true,
            Ok(false) => return false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// 原地重配或重建尚未提交的完整目标配置；编码配置同时保留码率、帧率、色彩和分辨率。
#[derive(Clone)]
pub(super) struct PendingSubordinateSync {
    pub(super) codec: VideoCodecKind,
    pub(super) prefer_hw: bool,
    pub(super) enc_cfg: EncoderConfig,
    pub(super) peer_caps: CodecCapabilities,
    pub(super) displays: Vec<nndesk_proto::DisplayDescriptor>,
    /// 是否必须构造新编码器；运行期编码故障不得降级成原地 Reconfigure。
    pub(super) requires_rebuild: bool,
}

impl PendingSubordinateSync {
    /// 封装一次待补偿请求；默认允许同格式原地重试，重建需求必须显式标记，避免运行期故障被降级。
    pub(super) fn new(
        codec: VideoCodecKind,
        prefer_hw: bool,
        enc_cfg: EncoderConfig,
        peer_caps: CodecCapabilities,
        displays: Vec<nndesk_proto::DisplayDescriptor>,
    ) -> Self {
        Self {
            codec,
            prefer_hw,
            enc_cfg,
            peer_caps,
            displays,
            requires_rebuild: false,
        }
    }

    /// 显式标记重建需求，防止后台 rebalance 把 Codec/HW 或编码恢复请求误当成格式补偿。
    pub(super) fn with_requires_rebuild(mut self, requires_rebuild: bool) -> Self {
        self.requires_rebuild = requires_rebuild;
        self
    }
}

pub(super) struct SubordinateEntry {
    pub(super) runner: HostMediaRunner,
    /// 用户/主会话请求的编码标准，用于判断是否需要因显式切换重建。
    pub(super) requested_codec: VideoCodecKind,
    /// 用户显式请求的色度/色深，与有效降级格式分离以识别同编码色彩变更。
    pub(super) requested_chroma: nndesk_proto::ChromaSubsampling,
    pub(super) requested_color_depth: nndesk_proto::ColorDepth,
    /// 实际生效编码标准，可能因硬件会话耗尽独立降级。
    pub(super) codec: VideoCodecKind,
    pub(super) effective: EffectiveVideoFormat,
    pub(super) prefer_hw: bool,
    pub(super) enc_cfg: EncoderConfig,
    pub(super) pending_sync: Option<PendingSubordinateSync>,
    pub(super) generation: u64,
    /// 用户配置请求代次，与 runner 替换代次正交；每次显式 sync 递增且旧任务不得回写。
    pub(super) config_generation: u64,
    /// 当前拥有副屏替换权的重建任务；与 runner/configuration 代次共同组成提交三元组。
    pub(super) active_rebuild_owner: Option<u64>,
    /// Codec/HW 重建是否已在执行；同时用于显式重建期间禁止预算临时恢复旧流。
    pub(super) rebuild_retry_in_flight: bool,
    pub(super) next_rebuild_retry_at: Option<Instant>,
    pub(super) rebuild_retry_attempts: u32,
    pub(super) peer_caps: CodecCapabilities,
    pub(super) displays: Vec<nndesk_proto::DisplayDescriptor>,
    pub(super) cancel: CancellationToken,
    pub(super) tasks: Vec<JoinHandle<()>>,
}

/// 供异步恢复任务读取的从属副屏不可变快照。
pub(super) struct SubordinateRecoverySnapshot {
    pub(super) pending_sync: Option<PendingSubordinateSync>,
    pub(super) config_generation: u64,
    pub(super) requested_codec: VideoCodecKind,
    pub(super) requested_chroma: nndesk_proto::ChromaSubsampling,
    pub(super) requested_color_depth: nndesk_proto::ColorDepth,
    pub(super) effective: EffectiveVideoFormat,
    pub(super) prefer_hw: bool,
    pub(super) enc_cfg: EncoderConfig,
    pub(super) peer_caps: CodecCapabilities,
    pub(super) displays: Vec<nndesk_proto::DisplayDescriptor>,
}

/// 副屏独立恢复所需组合根依赖集合，避免恢复任务参数列表膨胀。
#[derive(Clone)]
pub(super) struct SubordinateRecoveryRuntime {
    pub(super) ops: Arc<dyn SubordinateHostOps>,
    pub(super) peer: Arc<IrohPeerTransport>,
    pub(super) session_cancel: CancellationToken,
}

/// 后台重建所需的弱传输绑定；任务启动时才升级 peer，避免 map 与传输形成强引用环。
#[derive(Clone)]
pub(super) struct SubordinateRebuildRuntime {
    pub(super) ops: Arc<dyn SubordinateHostOps>,
    pub(super) peer: Weak<IrohPeerTransport>,
    pub(super) session_cancel: CancellationToken,
}

/// 已经在拓扑锁内捕获的重建任务，释放锁后才异步执行，双代次用于提交时二次验真。
pub(super) struct SubordinateRebuildJob {
    pub(super) display_id: u16,
    pub(super) task_id: u64,
    pub(super) previous_generation: u64,
    pub(super) expected_config_generation: u64,
    pub(super) pending: PendingSubordinateSync,
    pub(super) runtime: SubordinateRebuildRuntime,
    pub(super) peer: Arc<IrohPeerTransport>,
    pub(super) entry_cancel: CancellationToken,
}

/// 统一候选提交结果：配置过期但当前 runner 存活、以及替换/删除必须由调用方区别对待。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CandidateCommitOutcome {
    Committed,
    StaleConfigOnly,
    SupersededOrRemoved,
}

/// 提交所需的候选、注册屏障和恢复监听上下文，避免三路重建各自实现提交流程。
pub(super) struct CandidateSubmission {
    pub(super) display_id: u16,
    pub(super) expected_runner_generation: u64,
    pub(super) expected_config_generation: u64,
    pub(super) task_id: u64,
    pub(super) replacement: Option<SubordinateEntry>,
    pub(super) new_cancel: CancellationToken,
    pub(super) reg_tx: std::sync::mpsc::SyncSender<bool>,
    pub(super) runtime: SubordinateRecoveryRuntime,
    pub(super) recovery_rx: HostEncoderRecoveryReceiver,
    pub(super) suspended_old_lease: Option<nndesk_media::HostCaptureLeaseHandle>,
}

/// 副屏两阶段租约交接参数包，聚合代次围栏、所有权与媒体启动配置。
pub(super) struct SubordinateHandoffRequest<'a> {
    pub(super) display_id: u16,
    pub(super) expected_runner_generation: u64,
    pub(super) expected_config_generation: u64,
    pub(super) task_id: u64,
    pub(super) ops: &'a dyn SubordinateHostOps,
    pub(super) effective_prefer_hw: bool,
    pub(super) request: EncoderSelectionRequest,
    pub(super) media_config: HostMediaConfig,
    pub(super) pool: FrameBufferPool,
}

/// 编码恢复事件在锁内的所有权裁决结果。
pub(super) enum RecoveryClaim {
    Acquired(Box<SubordinateRecoverySnapshot>, u64),
    Busy,
    StaleConfig,
    Stale,
}

/// 恢复构造耗尽后的处置；只有仍监听同一故障配置时才允许退避重试。
pub(super) enum RecoveryExhaustionAction {
    Retry(Duration),
    WaitForChange,
    Exit,
}

/// 重建失败按 250ms、500ms、1s、2s 指数退避，避免紧周期 rebalance 形成重建风暴。
pub(super) fn rebuild_retry_backoff(attempts: u32) -> Duration {
    let exponent = attempts.saturating_sub(1).min(3);
    Duration::from_millis(250u64.saturating_mul(1u64 << exponent))
}

/// 基础候选链尚未应用 `resume_after`；此处镜像 select_encoder 的裁剪，准确判断恢复后是否仍有候选。
pub(super) fn recovery_has_candidates(request: &EncoderSelectionRequest) -> bool {
    let candidates = plan_encoder_candidates(request);
    let Some(current) = request.resume_after else {
        return !candidates.is_empty();
    };
    let Some(current_index) = candidates.iter().position(|candidate| {
        candidate.codec == current.codec
            && candidate.config.chroma == current.chroma
            && candidate.config.color_depth == current.color_depth
            && (candidate.backend == nndesk_media::EncoderBackendChoice::Hardware)
                == current.hw_accelerated
    }) else {
        return !candidates.is_empty();
    };
    current_index + 1 < candidates.len()
}

/// 末位候选或退避重启时从完整候选链恢复，避免 for_recovery 在 OpenH264 末位产生空链。
/// 重启仍从当前生效编码标准开始，避免跳回已经失败的旧请求编码；
/// 硬编偏好由调用方先经宿主统一准入解析，确保 `recovery_has_candidates` 与实际启动使用同一候选链。
pub(super) fn recovery_selection_request(
    snapshot: &SubordinateRecoverySnapshot,
    target: &PendingSubordinateSync,
    effective_prefer_hw: bool,
    restart_full_chain: bool,
) -> EncoderSelectionRequest {
    let new_request = || {
        EncoderSelectionRequest::new(
            snapshot.effective.codec,
            target.enc_cfg.clone(),
            effective_prefer_hw,
            target.peer_caps.supported_codecs.clone(),
            resolve_h264_profile_hint(&target.peer_caps),
        )
    };
    if restart_full_chain {
        return new_request();
    }
    let request = EncoderSelectionRequest::for_recovery(
        snapshot.effective,
        target.enc_cfg.clone(),
        effective_prefer_hw,
        target.peer_caps.supported_codecs.clone(),
        resolve_h264_profile_hint(&target.peer_caps),
    );
    if !recovery_has_candidates(&request) {
        new_request()
    } else {
        request
    }
}

/// 清除后台重试标记；新用户请求和成功提交都从干净状态开始，过期任务无法清理新代次。
pub(super) fn reset_rebuild_retry(entry: &mut SubordinateEntry) {
    entry.rebuild_retry_in_flight = false;
    entry.next_rebuild_retry_at = None;
    entry.rebuild_retry_attempts = 0;
}

/// 选择副屏同步码率：活跃流使用 plan 份额，暂停流固定使用编码器最低待命码率。
pub(super) fn secondary_sync_bitrate(
    active_secondary: bool,
    plan: &nndesk_proto::domain::stream::DisplayBudgetPlan,
) -> u32 {
    if active_secondary {
        plan.secondary_bitrate_kbps
    } else {
        nndesk_proto::domain::stream::MIN_ENCODER_BITRATE_KBPS
    }
}

/// 仅补偿未标记 `requires_rebuild` 且 Codec/HW 相同的 pending；运行期故障不得降级成 Reconfigure。
/// 存在 `active_rebuild_owner` 时直接跳过，避免与在途重建竞态并提前解除故障暂停。
/// 成功后才提交请求与生效配置，失败则保留 pending，由下方统一暂停并修正权威 assignment。
pub(super) fn retry_pending_inplace(
    entries: &mut HashMap<u16, SubordinateEntry>,
    active_secondary_ids: &HashSet<u16>,
    plan: &nndesk_proto::domain::stream::DisplayBudgetPlan,
) {
    for (display_id, entry) in entries.iter_mut() {
        // 重建 owner 已持有替换权时禁止原地补偿，避免清空 in-flight 并提前恢复故障 runner。
        if entry.active_rebuild_owner.is_some() {
            continue;
        }
        let Some(pending) = entry.pending_sync.clone() else {
            continue;
        };
        if pending.requires_rebuild
            || pending.codec != entry.requested_codec
            || pending.prefer_hw != entry.prefer_hw
        {
            continue;
        }
        let active = active_secondary_ids.contains(display_id);
        let mut cfg = pending.enc_cfg.clone();
        cfg.bitrate_kbps = secondary_sync_bitrate(active, plan);
        cfg.target_fps = plan.secondary_fps;
        match entry.runner.reconfigure(cfg.clone()) {
            Ok(()) => {
                entry.requested_chroma = cfg.chroma;
                entry.requested_color_depth = cfg.color_depth;
                entry.effective.chroma = cfg.chroma;
                entry.effective.color_depth = cfg.color_depth;
                entry.enc_cfg = cfg;
                entry.peer_caps = pending.peer_caps;
                entry.displays = pending.displays;
                entry.pending_sync = None;
                reset_rebuild_retry(entry);
            }
            Err(err) => {
                tracing::warn!(%err, display_id, "pending 副屏格式补偿失败，保持暂停待下轮重试");
            }
        }
    }
}

/// 副屏运行期观察钩子：生产默认不安装，测试无需在源码中保留 `cfg(test)` 分支即可观察行为。
/// 调用方必须先克隆钩子并释放 `runtime_hook` 锁，再执行回调或等待，避免锁序倒置及跨 await 持锁。
pub(super) trait SubordinateRuntimeHook: Send + Sync {
    /// 观察实际构造的副屏媒体配置。
    fn on_media_config(&self, config: &HostMediaConfig);

    /// 记录一次恢复所有权裁决。
    fn on_recovery_claim(&self);

    /// 返回可选的自定义退避等待；返回 `None` 时继续使用生产真实定时器。
    fn manual_backoff_wait(
        &self,
        backoff: Duration,
    ) -> Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>;
}
