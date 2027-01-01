//! 高优先级独立 OS 媒体线程运行器模块：桥接同步采集/编解码与异步传输/渲染层，
//! 零阻塞投递并严格遵循 `ShutdownDeadline` 优雅退出与资源回收。
//!
//! @author kongweiguang

pub mod cursor_boundary_feed;
pub mod cursor_mailbox;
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
#[path = "../../tests/suites/pipeline_thread_exit.rs"]
mod thread_exit_tests;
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
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, ShutdownDeadline, ports::media::EncoderConfig,
    ports::transport::VideoSendBackpressureToken,
};
use nndesk_domain::CursorCaptureMode;

pub use cursor_mailbox::{
    CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary, CursorMailbox,
    cursor_observation_from_info,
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
pub use viewer_runner::{
    DECODER_REBUILD_ERROR_THRESHOLD, DecoderRebuilder, VIEWER_IDR_STALL_RETRY_INTERVAL,
    ViewerIdrNeededCallback, ViewerMediaRunner, ViewerMediaStats,
};

/// 运行期按设备名身份透明恢复后上报的合法重编号事件（如 DXGI→GDI 降级后 A 从 `0` 重编号为 `1`）。
///
/// 设计原因：供宿主 ABR 同步环在发纠偏切屏前将编排器、光标绑定与观看端协商迁移至真实恢复 ID，
/// 避免把合法重编号误判为采集漂移而切回已被他屏 C 占用的旧数字 ID。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeDisplayRecoveryEvent {
    pub previous_display_id: u16,
    /// 未中断恢复链内按出现顺序去重的前驱逻辑显示 ID 集合（首元素等于 `previous_display_id`）。
    pub prior_display_ids: Vec<u16>,
    pub recovered_display_id: u16,
    pub device_name: String,
    pub runner_instance_id: u64,
    pub recovery_generation: u64,
}

impl RuntimeDisplayRecoveryEvent {
    /// 判断编排器当前逻辑显示 ID 或发布前观测到的旧显示 ID 是否属于本恢复链的前驱集合。
    pub fn accepts_previous_display_id(&self, display_id: u16) -> bool {
        self.prior_display_ids.contains(&display_id)
    }
}

/// 在 GDI 交接（VRAM→CPU GDI 或 DXGI→CPU GDI）时，按「上次已发布 ID」与「GDI 实际绑定设备名」
/// 原子决定是否发布运行期重编号恢复事件。
///
/// 设计原因：仅当旧设备名与实际 GDI 设备名均非空且忽略大小写一致时，若 `published_display_id != gdi_display_id`
/// 才发布恢复事件；ID 未变则仅执行 `Release` 写入；若 `build_primary()` 等兜底选中了另一物理设备，
/// 或任一设备名缺失，绝不伪造旧设备恢复事件，而是直接清除遗留恢复事件并发布新的 `gdi_display_id`。
#[cfg(windows)]
pub(crate) fn publish_gdi_recovery_handoff(
    counters: &still_keepalive::SharedHostCounters,
    active_display_id: &AtomicU16,
    published_display_id: u16,
    gdi_display_id: u16,
    previous_device_name: Option<&str>,
    actual_gdi_device_name: Option<&str>,
) -> Option<u64> {
    let prev_trimmed = previous_device_name
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let actual_trimmed = actual_gdi_device_name
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(prev), Some(actual)) = (prev_trimmed, actual_trimmed)
        && prev.eq_ignore_ascii_case(actual)
    {
        if published_display_id != gdi_display_id {
            let recovery_gen = counters.publish_runtime_display_recovery(
                active_display_id,
                published_display_id,
                gdi_display_id,
                actual,
            );
            return (recovery_gen != 0).then_some(recovery_gen);
        }
        active_display_id.store(gdi_display_id, Ordering::Release);
        return None;
    }
    counters
        .clear_runtime_display_recovery_and_store_active_display(active_display_id, gdi_display_id);
    None
}

/// 在真实帧提交时判断是否发生同后端、无未决显式切屏且设备名相同的自发重编号，
/// 并在单把恢复互斥锁内原子发布恢复事件、`recovery_generation` 与新 `active_display_id`。
///
/// 约束：显式切屏完成、设备身份变更或任一设备名缺失时仅执行常规 `Release` 存储并返回 `None`，
/// 避免把主动切屏或跨屏兜底误报为透明重编号恢复。
pub(crate) fn publish_frame_display_transition(
    counters: &still_keepalive::SharedHostCounters,
    shared_active_display_id: &AtomicU16,
    previous_display_id: u16,
    frame_display_id: u16,
    had_pending_switch: bool,
    previous_device_name: Option<&str>,
    current_device_name: Option<&str>,
) -> Option<u64> {
    if !had_pending_switch
        && previous_display_id != frame_display_id
        && let (Some(prev_name), Some(curr_name)) = (previous_device_name, current_device_name)
    {
        let prev_trimmed = prev_name.trim();
        let curr_trimmed = curr_name.trim();
        if !prev_trimmed.is_empty()
            && !curr_trimmed.is_empty()
            && prev_trimmed.eq_ignore_ascii_case(curr_trimmed)
        {
            let recovery_gen = counters.publish_runtime_display_recovery(
                shared_active_display_id,
                previous_display_id,
                frame_display_id,
                curr_trimmed,
            );
            return (recovery_gen != 0).then_some(recovery_gen);
        }
    }
    shared_active_display_id.store(frame_display_id, Ordering::Release);
    None
}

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

/// 等待真实帧确认的切屏命令；回复通道始终属于单个 command_id，超时或取代不会串台。
pub(crate) struct PendingDisplaySwitch {
    pub(crate) command_id: u64,
    pub(crate) target_display_id: u16,
    #[cfg(windows)]
    pub(crate) target_device_name: Option<String>,
    /// 发起切屏前原采集器绑定的真实 Windows `DeviceName`，供回滚时在 GDI 后端按身份精确重选。
    #[cfg(windows)]
    pub(crate) previous_device_name: Option<String>,
    pub(crate) reply: crossbeam_channel::Sender<(u64, Result<u16, AppError>)>,
    /// 发起切换前最后一个真实帧确认的显示器，超时后必须恢复到该 ID。
    pub(crate) previous_display_id: u16,
    pub(crate) deadline: Instant,
    pub(crate) cancelled: Arc<AtomicBool>,
}

/// 校验真实捕获帧是否足以确认当前待决切屏，防止 A → B 期间把仍在输出的旧屏 A 帧误确认为成功。
///
/// 设计约束：
/// - Windows 上只要 `pending.target_device_name` 与 `active_device_name` 均为非空字符串，
///   就强制要求大小写不敏感 `DeviceName` 一致：即便 `captured_display_id != previous_display_id`
///   遇到设备名冲突也拒绝确认，同时允许合法重编号后设备名一致的帧通过；
/// - 任一设备名缺失（如非 Windows 或测试替身）时回退既有的 ID 比对语义。
pub(crate) fn should_accept_confirmed_display_frame(
    pending: &PendingDisplaySwitch,
    captured_display_id: u16,
    active_device_name: Option<&str>,
) -> bool {
    #[cfg(windows)]
    if let (Some(expected), Some(actual)) =
        (pending.target_device_name.as_deref(), active_device_name)
    {
        let expected = expected.trim();
        let actual = actual.trim();
        if !expected.is_empty() && !actual.is_empty() {
            return expected.eq_ignore_ascii_case(actual);
        }
    }
    #[cfg(not(windows))]
    let _ = active_device_name;
    pending.target_display_id == pending.previous_display_id
        || captured_display_id != pending.previous_display_id
}

/// 查询确认等待是否已被调用方取消或已超过绝对期限。
pub(crate) fn is_pending_display_switch_expired(pending: &PendingDisplaySwitch) -> bool {
    pending.cancelled.load(Ordering::Acquire) || Instant::now() >= pending.deadline
}

/// 根据采集器选择结果注册等待真实帧的命令；立即返回值只代表选择成功，不作为最终实际 ID。
pub(crate) fn register_pending_display_switch(
    slot: &mut Option<PendingDisplaySwitch>,
    pending: PendingDisplaySwitch,
    confirmation: Result<u16, AppError>,
) {
    match confirmation {
        Ok(_) => {
            cancel_pending_display_switch(slot);
            *slot = Some(pending);
        }
        Err(err) => {
            let _ = pending.reply.try_send((pending.command_id, Err(err)));
        }
    }
}

/// 主动取代旧切屏等待时只向旧命令自己的通道返回错误，绝不复用或转发其回复句柄。
pub(crate) fn cancel_pending_display_switch(slot: &mut Option<PendingDisplaySwitch>) {
    if let Some(pending) = slot.take() {
        let _ = pending.reply.try_send((
            pending.command_id,
            Err(AppError::InvalidState(
                "显示器切换已被后续命令取代".to_owned(),
            )),
        ));
    }
}

/// Windows 高精度多媒体定时器 RAII 守卫（`timeBeginPeriod(1)` / `timeEndPeriod(1)`）：
/// - Windows 默认调度时钟粒度为 `15.625ms`，未开启 1ms 粒度时 `thread::sleep(2..=4ms)` 实际休眠 `15.6ms`，
///   直接拖慢采集步进与首帧响应；
/// - 仅在活跃媒体线程生命周期内持有，线程退出析构时严格配对 `timeEndPeriod(1)` 归还系统节电时钟。
pub struct HighResTimerGuard {
    #[cfg(windows)]
    active: bool,
}

impl HighResTimerGuard {
    /// 请求 1ms 系统定时器分辨率（非 Windows 平台为空操作）。
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            const TIMERR_NOERROR: u32 = 0;
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeBeginPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: Win32 多媒体定时器标准 API，仅在返回 `TIMERR_NOERROR` 时标记以便 Drop 配对释放。
            let ok = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
            Self { active: ok }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for HighResTimerGuard {
    /// 线程退出时配对归还 `timeEndPeriod(1)` 系统时钟分辨率。
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            #[link(name = "winmm")]
            unsafe extern "system" {
                fn timeEndPeriod(uperiod: u32) -> u32;
            }
            // SAFETY: 与 `timeBeginPeriod(1)` 严格成对释放，避免长期占用系统全局高精度时钟。
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// 将当前媒体专用 OS 线程提升至高于普通优先级，并在 Windows 上初始化该线程专属的 COM 多线程套间。
pub fn elevate_current_thread_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        let _ = crate::codec::win_mf_common::ensure_thread_com_initialized();
        // SAFETY: 仅调整当前线程调度优先级，无内存或句柄生命周期风险。
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }
    }
}

/// 在给定 `ShutdownDeadline` 预算内有界等待 OS 线程退出；若超时保留句柄供后续重试回收。
pub(crate) fn join_with_deadline(
    handle_slot: &mut Option<JoinHandle<()>>,
    deadline: ShutdownDeadline,
    thread_label: &str,
) -> Result<(), AppError> {
    let Some(handle) = handle_slot.as_ref() else {
        return Ok(());
    };
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };

        let millis = deadline.remaining().as_millis().saturating_add(1);
        let timeout = millis.min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: JoinHandle 保持所有权，等待期间系统句柄有效。
        let result = unsafe { WaitForSingleObject(HANDLE(handle.as_raw_handle()), timeout) };
        if result == WAIT_TIMEOUT {
            return Err(AppError::Timeout(format!(
                "媒体线程 {thread_label} 未能在关闭截止时间内退出"
            )));
        }
        if result != WAIT_OBJECT_0 {
            return Err(AppError::Internal(format!(
                "等待媒体线程 {thread_label} 退出失败：{result:?}"
            )));
        }
    }
    #[cfg(not(windows))]
    while !handle.is_finished() {
        if deadline.is_expired() {
            return Err(AppError::Timeout(format!(
                "媒体线程 {thread_label} 未能在关闭截止时间内退出"
            )));
        }
        let step = deadline.remaining().min(Duration::from_millis(5));
        let start = Instant::now();
        std::thread::sleep(step);
        if start.elapsed().is_zero() {
            std::thread::yield_now();
        }
    }
    if let Some(finished) = handle_slot.take() {
        finished
            .join()
            .map_err(|_| AppError::Internal(format!("媒体线程 {thread_label} 异常 panic 退出")))?;
    }
    Ok(())
}
