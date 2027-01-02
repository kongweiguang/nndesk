//! 无头被控端单连接多屏从属编码器注册表（`SubordinateDisplayMap`）、免视频轻量会话空注入器与 Plane 1 Datagram 泵。
//!
//! @author kongweiguang

#[path = "../session_pumps_datagram.rs"]
mod datagram;

pub(super) use datagram::{DatagramRxArgs, spawn_datagram_rx_task};

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use nndesk_application::{
    AppError, CodecCapabilities, ControlMessage, CursorCaptureMode, CursorMode, ReliableInputEvent,
    ShutdownDeadline,
    ports::media::{DisplayInfo, EncoderConfig, InputInjector},
    resolve_h264_profile_hint,
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    DEFAULT_FRAME_POOL_MAX_BYTES, EffectiveVideoFormat, EncoderSelectionRequest, FrameBufferPool,
    HostCursorCommandHandle, HostEncoderRecoveryReceiver, HostMediaConfig, HostMediaRunner,
    plan_encoder_candidates,
};
use nndesk_transport::IrohPeerTransport;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    SessionPumpDeps, prepare_host_media_encoder,
    session_cursor::{
        CursorPublisher, CursorRunnerSnapshot, HostCursorRegistry, PrimaryCursorConfig,
        ProvisionalCursorGuard, peer_supports_cursor_presentation,
    },
    spawn_prepared_host_media_runner, start_host_media_runner_with_meta,
};

/// 读取运行器真实邮箱、边界 watch 和稳定身份，供所有主副屏挂载路径复用。
mod bridge;
mod cursor;
mod handoff;
mod lifecycle;
mod ops;
mod rebalance;
mod recovery;
mod types;

use self::bridge::stop_entry;
pub use self::cursor::SubordinateDisplayMap;
use self::ops::ops_from_session_deps;
pub use self::ops::{
    BoxedSubordinateFuture, PreparedSubordinateEncoder, StartedSubordinateMedia, SubordinateHostOps,
};
pub use self::recovery::{SubscribeDisplayRequest, SyncSubordinatesRequest};
pub use self::types::NoopInputInjector;
use self::types::{
    CandidateCommitOutcome, CandidateSubmission, PendingSubordinateSync, RecoveryClaim,
    RecoveryExhaustionAction, SubordinateEntry, SubordinateHandoffRequest, SubordinateRebuildJob,
    SubordinateRebuildRuntime, SubordinateRecoveryRuntime, SubordinateRecoverySnapshot,
    SubordinateRuntimeHook, rebuild_retry_backoff, recovery_selection_request, reset_rebuild_retry,
    retry_pending_inplace, runner_cursor_snapshot, secondary_sync_bitrate,
    wait_for_entry_registration,
};

#[cfg(test)]
#[path = "../../tests/units/subordinate_wave5.rs"]
mod subordinate_wave5_tests;
