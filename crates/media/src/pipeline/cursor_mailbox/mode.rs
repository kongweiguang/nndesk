//! 光标采集形态共享状态、单调 `cursor_capture_epoch` 与迁移边界发布器（拆离自 `cursor_mailbox.rs`）。
//!
//! @author kongweiguang

use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicU8, AtomicU64, Ordering},
};

use nndesk_proto::CursorCaptureMode;
use nndesk_session_core::{AppError, ports::media::ScreenCapturer};
use tokio::sync::watch;

use super::CursorMailbox;
use crate::{
    input::CursorStateTracker,
    pipeline::cursor_boundary_feed::{
        CursorBoundaryFeed, CursorBoundaryFeedSender, CursorCaptureBoundary,
    },
};

/// 将领域枚举编码进确认原子，未知值统一按最保守的 `Excluded` 处理。
const fn cursor_capture_mode_from_u8(value: u8) -> CursorCaptureMode {
    match value {
        0 => CursorCaptureMode::Embedded,
        1 => CursorCaptureMode::Separate,
        _ => CursorCaptureMode::Excluded,
    }
}

/// 将领域枚举转换为稳定的原子存储值，禁止依赖 Rust 枚举默认判别式。
const fn cursor_capture_mode_to_u8(mode: CursorCaptureMode) -> u8 {
    match mode {
        CursorCaptureMode::Embedded => 0,
        CursorCaptureMode::Separate => 1,
        CursorCaptureMode::Excluded => 2,
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingCursorBoundary {
    revision: u64,
    capture_mode: CursorCaptureMode,
}

/// 将采集代次与最终编码投递连接起来，避免用编码前的预估帧序号冒充迁移边界。
pub(crate) struct CursorBoundaryPublisher {
    sender: watch::Sender<CursorCaptureBoundary>,
    feed_sender: CursorBoundaryFeedSender,
    pending: Mutex<Option<PendingCursorBoundary>>,
}

impl CursorBoundaryPublisher {
    /// 初始边界固定为 revision 0、首个 runner 帧序号 1；后续边界只由真实编码产物推进。
    fn new(initial: CursorCaptureMode) -> Self {
        let initial_boundary = CursorCaptureBoundary {
            revision: 0,
            capture_mode: initial,
            first_runner_frame_seq: 1,
        };
        let (sender, _) = watch::channel(initial_boundary);
        let (feed_sender, _) = CursorBoundaryFeed::new_pair(initial_boundary);
        Self {
            sender,
            feed_sender,
            pending: Mutex::new(None),
        }
    }

    /// 启动握手只确认后端真实形态，不制造运行期迁移边界。
    fn initialize(&self, mode: CursorCaptureMode) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let initial = CursorCaptureBoundary {
            revision: 0,
            capture_mode: mode,
            first_runner_frame_seq: 1,
        };
        self.feed_sender.reset_latest(initial);
        self.sender.send_replace(initial);
    }

    /// 记录最新迁移；快速连续迁移只保留最新 epoch，旧 epoch 产物永远无法发布旧边界。
    fn expect_transition(&self, revision: u64, capture_mode: CursorCaptureMode) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) = Some(PendingCursorBoundary {
            revision,
            capture_mode,
        });
    }

    /// 在编码帧实际进入输出队列前发布其真实帧序号；队列满时由调用方跳过本次发布。
    pub(crate) fn publish_encoded(&self, cursor_capture_epoch: u64, frame_seq: u64) {
        let boundary = {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            let Some(next) = *pending else {
                return;
            };
            if cursor_capture_epoch != next.revision {
                return;
            }
            *pending = None;
            CursorCaptureBoundary {
                revision: next.revision,
                capture_mode: next.capture_mode,
                first_runner_frame_seq: frame_seq.max(1),
            }
        };
        // FIFO 写入与 watch 兼容发布都发生在 encoded_tx.try_send 之前，视频接收后可同步排空。
        self.feed_sender.send_boundary(boundary);
        self.sender.send_replace(boundary);
    }

    fn receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.sender.subscribe()
    }

    fn feed(&self) -> CursorBoundaryFeed {
        self.feed_sender.feed()
    }
}

/// 采集线程与控制面共享的真实模式及单调 `cursor_capture_epoch`。
pub(crate) struct CursorModeControl {
    /// 只给等到完整首图才启动的管线记录光标请求，供初次挂载复用。
    pub(crate) validated_startup_request: Option<CursorCaptureMode>,
    effective_mode: AtomicU8,
    /// 旧宿主迁移用的预编码暂存序号；新边界必须改用 FIFO feed 中的真实投递序号。
    effective_frame_seq: AtomicU64,
    revision: AtomicU64,
    commit_lock: Mutex<()>,
    boundary: CursorBoundaryPublisher,
}

impl CursorModeControl {
    /// 以请求值初始化共享状态；采集器真实值在启动握手完成前再确认一次。
    pub(crate) fn new(initial: CursorCaptureMode) -> Self {
        Self {
            validated_startup_request: None,
            effective_mode: AtomicU8::new(cursor_capture_mode_to_u8(initial)),
            effective_frame_seq: AtomicU64::new(1),
            revision: AtomicU64::new(0),
            commit_lock: Mutex::new(()),
            boundary: CursorBoundaryPublisher::new(initial),
        }
    }

    /// 无锁读取最近确认的真实采集形态。
    pub(crate) fn mode(&self) -> CursorCaptureMode {
        cursor_capture_mode_from_u8(self.effective_mode.load(Ordering::Acquire))
    }

    /// 当前 epoch 同时作为公开边界 revision，失败命令和无变化命令均不推进它。
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// 完成启动握手，将兼容 watch 与 FIFO latest 纠正为后端真实形态而保持 revision 0。
    pub(crate) fn initialize(&self, mode: CursorCaptureMode, effective_frame_seq: u64) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.effective_mode
            .store(cursor_capture_mode_to_u8(mode), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        self.revision.store(0, Ordering::Release);
        self.boundary.initialize(mode);
    }

    /// 提交控制命令的真实回落值；实际形态变化或请求被后端回落都递增 epoch。
    /// 后一种情况即使新旧枚举同为 `Excluded`，也代表采集表示已经历一次后端迁移。
    pub(crate) fn commit_command(
        &self,
        requested: CursorCaptureMode,
        actual: CursorCaptureMode,
        effective_frame_seq: u64,
    ) -> (CursorCaptureMode, u64) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        let previous = self.mode();
        let representation_changed = previous != actual || requested != actual;
        self.effective_mode
            .store(cursor_capture_mode_to_u8(actual), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        let revision = if representation_changed {
            self.revision
                .fetch_add(1, Ordering::AcqRel)
                .saturating_add(1)
        } else {
            self.revision()
        };
        if representation_changed {
            self.boundary.expect_transition(revision, actual);
        }
        (previous, revision)
    }

    /// 后端回落或 SCK 恢复即使目标枚举相同也必须递增 epoch，因为采集表示已经重新确认。
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn commit_forced_transition(
        &self,
        mode: CursorCaptureMode,
        effective_frame_seq: u64,
    ) -> u64 {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        self.effective_mode
            .store(cursor_capture_mode_to_u8(mode), Ordering::Release);
        self.effective_frame_seq
            .store(effective_frame_seq.max(1), Ordering::Release);
        let revision = self
            .revision
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        self.boundary.expect_transition(revision, mode);
        revision
    }

    /// 锁定最终编码投递临界区，并确认样本仍属于当前 epoch。
    /// 与模式提交共用同一把短锁，避免 macOS 异步回调在检查后、发送前被新迁移追平。
    pub(crate) fn lock_epoch(&self, cursor_capture_epoch: u64) -> Option<MutexGuard<'_, ()>> {
        let guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.revision() == cursor_capture_epoch {
            Some(guard)
        } else {
            None
        }
    }

    pub(crate) fn boundary(&self) -> &CursorBoundaryPublisher {
        &self.boundary
    }

    pub(crate) fn boundary_receiver(&self) -> watch::Receiver<CursorCaptureBoundary> {
        self.boundary.receiver()
    }

    pub(crate) fn boundary_feed(&self) -> CursorBoundaryFeed {
        self.boundary.feed()
    }

    /// 在提交短锁内读取平台已应用的 `(revision, mode)`，避免快速反转读到撕裂状态。
    pub(crate) fn applied_state(&self) -> (u64, CursorCaptureMode) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        (self.revision(), self.mode())
    }

    /// 兼容旧宿主的预编码暂存序号；呈现迁移不得用它替代 `CursorCaptureBoundary`。
    pub(crate) fn effective_frame_seq(&self) -> u64 {
        self.effective_frame_seq.load(Ordering::Acquire)
    }
}

/// 在采集线程内应用模式；失败直接返回结构化错误，不污染其他命令的确认状态。
/// 返回 `(旧真实模式, 新真实模式, 新 epoch)`，调用方据此清缓存并等待新 epoch 真实帧。
pub(crate) fn apply_cursor_capture_mode(
    capturer: &mut dyn ScreenCapturer,
    tracker: &mut CursorStateTracker,
    mailbox: &CursorMailbox,
    control: &CursorModeControl,
    requested: CursorCaptureMode,
    effective_frame_seq: u64,
) -> Result<(CursorCaptureMode, CursorCaptureMode, u64), AppError> {
    let actual = capturer.set_cursor_capture_mode(requested)?;
    let (previous, revision) = control.commit_command(requested, actual, effective_frame_seq);
    if actual != previous || requested != actual {
        tracker.reset();
        mailbox.reset();
    }
    Ok((previous, actual, revision))
}
