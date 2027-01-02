//! 高优先级独立 OS 媒体线程运行器模块：桥接同步采集/编解码与异步传输/渲染层，
//! 零阻塞投递并严格遵循 `ShutdownDeadline` 优雅退出与资源回收。
//!
//! @author kongweiguang

pub mod cursor_boundary_feed;
pub mod cursor_mailbox;
mod display_recovery;
pub mod host_recovery;
pub mod host_runner;
#[cfg(target_os = "macos")]
mod mac_frame_limit;
#[cfg(any(target_os = "macos", test))]
mod mac_reconfigure;
#[cfg(target_os = "macos")]
pub mod mac_vram_host;
pub mod still_keepalive;
pub mod still_refinement;
mod still_refinement_platform;
pub mod stream_budget;
#[cfg(all(test, windows))]
mod thread_exit_tests;
mod thread_guard;
mod viewer_codec_switch;
mod viewer_recovery;
pub mod viewer_runner;
#[cfg(windows)]
pub mod win_vram_host;
#[cfg(windows)]
pub mod win_window_host;

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError,
    ports::media::EncoderConfig,
    ports::transport::VideoSendBackpressureToken,
};
use nndesk_domain::CursorCaptureMode;

pub use cursor_mailbox::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary, CursorMailbox,
    cursor_observation_from_info,
};
pub use display_recovery::RuntimeDisplayRecoveryEvent;
#[cfg(windows)]
pub(crate) use display_recovery::publish_gdi_recovery_handoff;
pub(crate) use display_recovery::{
    PendingDisplaySwitch, cancel_pending_display_switch, is_pending_display_switch_expired,
    publish_frame_display_transition, register_pending_display_switch,
    should_accept_confirmed_display_frame,
};
pub use host_recovery::{
    ENCODER_RECOVERY_MIN_INTERVAL, ENCODER_RUNTIME_FAILURE_THRESHOLD, EncoderFailureKind,
    EncoderFailureTracker, HostEncoderFailure,
};
pub use host_runner::{
    HostCaptureLeaseHandle, HostCursorCommandHandle, HostEncoderRecoveryReceiver,
    HostFatalExitReceiver, HostMediaRunner, HostMediaStats,
};
pub use still_keepalive::{
    DEFAULT_STILL_KEEPALIVE_INTERVAL, STILL_FRAME_REFINEMENT_COUNT,
    STILL_FRAME_REFINEMENT_INTERVAL, STILL_REFINEMENT_CONVERGED_BYTES, StillPacingTracker,
    UnchangedEncodeAction, frames_visually_identical,
};
pub use still_refinement::{
    STILL_REFINEMENT_IDLE_DELAY, STILL_REFINEMENT_MAX_BYTES, STILL_REFINEMENT_MAX_DECODED_BYTES,
    STILL_REFINEMENT_MAX_DIMENSION, STILL_REFINEMENT_MAX_LOSS_PCT, STILL_REFINEMENT_MAX_RTT_MS,
    STILL_REFINEMENT_MIN_BITRATE_KBPS, STILL_REFINEMENT_VRAM_COOLDOWN, StillRefinementLinkHealth,
    StillRefinementLinkProbe, StillRefinementTracker, decode_lossless_still_to_bgra,
    encode_frame_to_lossless_still_png, should_bypass_still_refinement,
};
pub(crate) use thread_guard::join_with_deadline;
pub use thread_guard::{HighResTimerGuard, elevate_current_thread_priority};
pub use viewer_runner::{
    DECODER_REBUILD_ERROR_THRESHOLD, DecoderRebuilder, VIEWER_IDR_STALL_RETRY_INTERVAL,
    ViewerIdrNeededCallback, ViewerMediaRunner, ViewerMediaStats,
};

/// 被控端可选编码背压探针钩子：当下游网络发送队列拥塞时返回 `true`，提示采集环暂缓冗余 P 帧编码。
#[derive(Clone)]
pub struct HostEncodeBackpressureHook(Arc<dyn Fn() -> bool + Send + Sync>);

impl fmt::Debug for HostEncodeBackpressureHook {
    /// 输出背压探测钩子的简短调试摘要，避免闭包无法自动派生 `Debug`。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostEncodeBackpressureHook(..)")
    }
}

impl HostEncodeBackpressureHook {
    /// 由任意线程安全布尔探测闭包构造背压钩子。
    pub fn new(probe: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(probe))
    }

    /// 由共享 `AtomicBool` 标志位构造零分配背压钩子。
    pub fn from_atomic_flag(flag: Arc<AtomicBool>) -> Self {
        Self::new(move || flag.load(Ordering::Acquire))
    }

    /// 查询当前下游发送通道是否处于背压拥塞状态。
    pub fn is_backpressured(&self) -> bool {
        (self.0)()
    }
}

/// 被控端媒体管线启动参数。
#[derive(Clone, Debug)]
pub struct HostMediaConfig {
    pub initial_display_id: u16,
    /// Mac 普通采集与零拷贝共用的协商输出上限。显示器上报继续使用物理尺寸。
    #[cfg(target_os = "macos")]
    pub mac_capture_limit: Option<(u32, u32)>,
    pub target_fps: u16,
    pub capture_timeout_ms: u32,
    pub encoded_queue_depth: usize,
    pub cursor_queue_depth: usize,
    /// 采集线程启动及热切换时请求的光标合成形态；实际降级结果以运行器确认值为准。
    pub cursor_capture_mode: CursorCaptureMode,
    /// 首帧序号（默认 `1`）；热重建 `HostMediaRunner` 时延续旧实例的 `next_frame_seq()` 防止序号倒退。
    pub initial_frame_seq: u64,
    /// 画面细化收敛后的静态保活重复 P 帧间隔（默认 `750ms` ≈ `1.33fps`）。
    pub keepalive_interval: Duration,
    /// 可选下游发送背压抑制钩子（供传输层 `VideoSendBackpressureToken` 或测试注入接入）。
    pub backpressure_hook: Option<HostEncodeBackpressureHook>,
    /// 双端是否同时协商 `FEAT_STILL_REFINEMENT`（共享原子标志，支持握手后迟到的 `PeerCapabilitiesExt` 即时生效；默认 `false`）。
    pub still_refinement_enabled: Arc<AtomicBool>,
    /// 可选实时链路健康探针，决定静止 400ms 时是否允许发送无损 RGB24 Fast PNG 补帧。
    pub still_refinement_link_probe: Option<StillRefinementLinkProbe>,
}

impl Default for HostMediaConfig {
    /// 构建 60fps、16ms 采集超时与 750ms 静态保活周期的默认被控端媒体配置。
    fn default() -> Self {
        Self {
            initial_display_id: 0,
            #[cfg(target_os = "macos")]
            mac_capture_limit: None,
            target_fps: 60,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 16,
            cursor_capture_mode: CursorCaptureMode::Excluded,
            initial_frame_seq: 1,
            keepalive_interval: DEFAULT_STILL_KEEPALIVE_INTERVAL,
            backpressure_hook: None,
            still_refinement_enabled: Arc::new(AtomicBool::new(false)),
            still_refinement_link_probe: None,
        }
    }
}

impl HostMediaConfig {
    /// 同一采集运行器可跨屏复用，只保存双端能力交集。按当前屏幕宽高等比缩小。
    #[cfg(target_os = "macos")]
    pub fn with_mac_capture_capabilities(
        mut self,
        host: &nndesk_protocol::CodecCapabilities,
        peer: &nndesk_protocol::CodecCapabilities,
    ) -> Self {
        self.mac_capture_limit = Some((
            host.max_width.min(peer.max_width),
            host.max_height.min(peer.max_height),
        ));
        self
    }

    /// 设置启动时请求的光标采集形态；后端不支持时由 `set_cursor_capture_mode` 返回真实降级值。
    pub fn with_cursor_capture_mode(mut self, mode: CursorCaptureMode) -> Self {
        self.cursor_capture_mode = mode;
        self
    }

    /// 指定起始帧序号（下限钳制为 `1`），用于跨媒体运行器热重建保持单调递增序列号。
    pub fn with_initial_frame_seq(mut self, seq: u64) -> Self {
        self.initial_frame_seq = seq.max(1);
        self
    }

    /// 自定义静态画面细化完成后的保活脉冲周期（供集成与回归测试确定性缩短保活节拍）。
    pub fn with_keepalive_interval(mut self, interval: Duration) -> Self {
        self.keepalive_interval = interval;
        self
    }

    /// 挂载自定义下游发送背压抑制探测钩子。
    pub fn with_backpressure_hook(mut self, hook: HostEncodeBackpressureHook) -> Self {
        self.backpressure_hook = Some(hook);
        self
    }

    /// 挂载基于共享 `AtomicBool` 的下游发送背压标志。
    pub fn with_backpressure_flag(self, flag: Arc<AtomicBool>) -> Self {
        self.with_backpressure_hook(HostEncodeBackpressureHook::from_atomic_flag(flag))
    }

    /// 挂载传输层共享 `VideoSendBackpressureToken` 无锁背压令牌。
    pub fn with_backpressure_token(self, token: VideoSendBackpressureToken) -> Self {
        self.with_backpressure_hook(HostEncodeBackpressureHook::new(move || {
            token.is_backpressured()
        }))
    }

    /// 查询当前配置是否触发下游发送背压抑制。
    pub fn is_backpressured(&self) -> bool {
        self.backpressure_hook
            .as_ref()
            .is_some_and(HostEncodeBackpressureHook::is_backpressured)
    }

    /// 配置 Wave B 静止 400ms 无损 RGB24 Fast PNG 补帧开关与链路健康探针。
    pub fn with_still_refinement(
        self,
        enabled: bool,
        link_probe: StillRefinementLinkProbe,
    ) -> Self {
        self.with_still_refinement_flag(Arc::new(AtomicBool::new(enabled)), link_probe)
    }

    /// 挂载可动态更新的 `FEAT_STILL_REFINEMENT` 协商原子开关与链路健康探针。
    pub fn with_still_refinement_flag(
        mut self,
        enabled: Arc<AtomicBool>,
        link_probe: StillRefinementLinkProbe,
    ) -> Self {
        self.still_refinement_enabled = enabled;
        self.still_refinement_link_probe = Some(link_probe);
        self
    }

    /// 读取当前时刻 `FEAT_STILL_REFINEMENT` 协商开关是否启用。
    pub fn is_still_refinement_enabled(&self) -> bool {
        self.still_refinement_enabled.load(Ordering::Acquire)
    }
}

/// 异步控制层向被控端媒体线程下发的热更新指令。
#[derive(Clone, Debug)]
pub enum HostPipelineCommand {
    RequestIdr,
    Reconfigure(EncoderConfig),
    SwitchDisplay(u16),
    /// 带独立命令 ID 和有界回复通道的确认切屏，避免快速命令互相冒领完成状态。
    SwitchDisplayConfirmed {
        command_id: u64,
        display_id: u16,
        reply: crossbeam_channel::Sender<(u64, Result<u16, AppError>)>,
        /// 与调用方共享的绝对期限；媒体线程不得在期限后提交晚到帧。
        deadline: Instant,
        /// 调用方超时或放弃等待时置位，唤醒媒体线程回滚到上次确认显示器。
        cancelled: Arc<AtomicBool>,
        /// 自动 ABR 纠偏切屏携带的期望恢复代次；为 `Some(gen)` 且与运行器当前代次不一致时
        /// 立即返回 `AppError::Conflict` 且不触发底层 `select_display`。
        expected_recovery_generation: Option<u64>,
    },
    /// 在采集线程内应用光标形态，仅当前命令的回复通道接收真实结果或结构化错误。
    SetCursorCaptureMode {
        command_id: u64,
        mode: CursorCaptureMode,
        reply: crossbeam_channel::Sender<(u64, Result<CursorCaptureMode, AppError>)>,
    },
    /// 临时暂停采集租约（如释放 DXGI 输出复制句柄）以便替代管线独占同屏初始化。
    SuspendCaptureLease(std::sync::mpsc::SyncSender<Result<(), AppError>>),
    /// 恢复此前暂停的采集租约；失败时媒体线程须主动发送致命退出并结束循环，禁止静默假死。
    ResumeCaptureLease(std::sync::mpsc::SyncSender<Result<(), AppError>>),
    Stop,
}
