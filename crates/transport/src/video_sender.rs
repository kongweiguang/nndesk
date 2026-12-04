//! Plane 2 视频 GoP 保序 Uni-Stream 发送主循环与在途字节水位管理。
//!
//! 根因级防死锁保证：
//! - 任何原因（P 帧超时 Reset `0x1002`、**关键帧 `is_keyframe == true` 写半截超时 Reset**、建流超时、
//!   或零积压队列满队/过期丢帧）导致当前 GoP 参考链不完整时，一律置位 `skip_deltas_until_idr = true`；
//! - 通过无耦合回调 `on_idr_needed: Arc<dyn Fn() + Send + Sync>` 在 `150ms` 节流合并窗口内立即请求全新 IDR，
//!   超过 `500ms` 未收到关键帧则自动唤醒催促，彻底消灭静默吞帧死锁。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{Connection, SendStream, VarInt};
use nndesk_protocol::VIDEO_FRAME_HEADER_SIZE;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{stats::inspect_connection_path, video_queue::VideoFrameBacklog};

pub use crate::video_idr_demand::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write, in_flight_budget_for_link,
};

pub(crate) const VIDEO_KEYFRAME_PRIORITY: i32 = 50;
pub(crate) const VIDEO_DELTA_PRIORITY: i32 = 30;
pub const VIDEO_RESET_ERROR_CODE: u32 = 0x1002;
const BACKPRESSURE_POLL_STEP: Duration = Duration::from_millis(5);

fn net_wire_tx_bytes(conn: &Connection) -> u64 {
    if let Some(stats) = inspect_connection_path(conn).path_stats {
        stats.sent_bytes.saturating_sub(stats.lost_bytes)
    } else {
        conn.stats().udp_tx.bytes
    }
}

struct ActiveGopStream {
    send: SendStream,
    bytes_written: u64,
    tx_base_bytes: u64,
}

impl ActiveGopStream {
    fn new(send: SendStream, conn: &Connection) -> Self {
        Self {
            send,
            bytes_written: 0,
            tx_base_bytes: net_wire_tx_bytes(conn),
        }
    }

    fn estimated_unsent_bytes(&self, conn: &Connection) -> u64 {
        let tx_delta = net_wire_tx_bytes(conn).saturating_sub(self.tx_base_bytes);
        self.bytes_written.saturating_sub(tx_delta)
    }

    fn record_written(&mut self, bytes: usize, conn: &Connection) {
        let tx_now = net_wire_tx_bytes(conn);
        let tx_delta = tx_now.saturating_sub(self.tx_base_bytes);
        let remaining = self.bytes_written.saturating_sub(tx_delta);
        self.bytes_written = remaining.saturating_add(bytes as u64);
        self.tx_base_bytes = tx_now;
    }

    fn supersede_gracefully(mut self, conn: &Connection, code: VarInt) {
        if self.estimated_unsent_bytes(conn) == 0 {
            let _ = self.send.finish();
        } else {
            let _ = self.send.reset(code);
        }
    }

    fn reset(mut self, code: VarInt) {
        let _ = self.send.reset(code);
    }
}

fn sync_and_fire_idr_if_needed(
    idr_state: &SenderIdrDemandState,
    shared_skip_flag: &AtomicBool,
    should_fire: bool,
    on_idr_needed: &IdrNeededCallback,
) {
    shared_skip_flag.store(idr_state.is_skipping_deltas(), Ordering::Release);
    if should_fire {
        on_idr_needed();
    }
}

/// 后台 Plane 2 视频帧 GoP 保序发送循环（支持外部注入无耦合 `on_idr_needed` 自愈回调）。
pub async fn run_video_sender(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    shutdown: CancellationToken,
) {
    let dummy_flag = Arc::new(AtomicBool::new(false));
    run_video_sender_with_flag(
        conn,
        backlog,
        video_notify,
        preempt_notify,
        on_idr_needed,
        dummy_flag,
        shutdown,
    )
    .await;
}

/// 内部带共享原子跳过标志的发送主循环（供 `IrohPeerTransport::set_on_idr_needed` 后置绑定时即时感知）。
pub(crate) async fn run_video_sender_with_flag(
    conn: Connection,
    backlog: Arc<StdMutex<VideoFrameBacklog>>,
    video_notify: Arc<Notify>,
    preempt_notify: Arc<Notify>,
    on_idr_needed: IdrNeededCallback,
    shared_skip_flag: Arc<AtomicBool>,
    shutdown: CancellationToken,
) {
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    let mut active_gop: Option<ActiveGopStream> = None;
    let mut idr_state = SenderIdrDemandState::new();

    loop {
        let wake = video_notify.notified();
        tokio::pin!(wake);
        wake.as_mut().enable();

        let now = Instant::now();
        let scheduled_fire = idr_state.poll_scheduled_callback(now);
        sync_and_fire_idr_if_needed(
            &idr_state,
            &shared_skip_flag,
            scheduled_fire,
            &on_idr_needed,
        );

        let link_snap = inspect_connection_path(&conn);
        let (_, max_bytes) = in_flight_budget_for_link(link_snap.path_kind, link_snap.rtt_ms);

        let (is_empty, queue_drop_broke_gop) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.update_link_state(link_snap.rtt, link_snap.path_kind);
            let _ = guard.prune_expired(now);
            let broke = guard.take_drop_idr_demand();
            (guard.is_empty(), broke)
        };

        if queue_drop_broke_gop {
            if let Some(stalled) = active_gop.take() {
                stalled.reset(reset_code);
            }
            let fire = idr_state.on_gop_broken(Instant::now());
            sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
        }

        if is_empty {
            if let Some(remind_delay) = idr_state.next_wakeup_delay(Instant::now()) {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = wake => continue,
                    _ = tokio::time::sleep(remind_delay) => continue,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = wake => continue,
                }
            }
        }

        let (next_entry, drop_after_pop) = {
            let mut guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = guard.pop_next_with_kind(Instant::now());
            let broke = guard.take_drop_idr_demand();
            (entry, broke)
        };
        if drop_after_pop {
            let has_kf_now = next_entry.as_ref().is_some_and(|(f, _)| f.is_keyframe());
            if !has_kf_now {
                if let Some(stalled) = active_gop.take() {
                    stalled.reset(reset_code);
                }
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
            }
        }
        let Some((frame, is_keepalive)) = next_entry else {
            continue;
        };

        let is_keyframe = frame.is_keyframe();
        if is_keyframe {
            idr_state.on_keyframe_dequeued();
            shared_skip_flag.store(false, Ordering::Release);
        } else if idr_state.is_skipping_deltas() {
            let remind = idr_state.poll_scheduled_callback(Instant::now());
            sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, remind, &on_idr_needed);
            continue;
        }

        let frame_bytes = VIDEO_FRAME_HEADER_SIZE.saturating_add(frame.payload.len());
        let budget = {
            let guard = backlog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.frame_budget(&frame)
        };
        let remaining = budget.saturating_sub(frame.enqueued_at.elapsed());
        if remaining.is_zero() {
            if let Some(stalled) = active_gop.take() {
                stalled.reset(reset_code);
            }
            let superseded_by_idr = mark_reset_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
            }
            continue;
        }

        let header_bytes = match frame.header.to_bytes() {
            Ok(bytes) => bytes,
            Err(err) => {
                warn!(error = %err, "视频帧头编码失败，已跳过并请求新 IDR");
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
                continue;
            }
        };

        if is_keyframe {
            if let Some(old_gop) = active_gop.take() {
                old_gop.supersede_gracefully(&conn, reset_code);
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_superseded_by_keyframe();
            }
        } else if let Some(ref gop) = active_gop {
            let drain_outcome = wait_for_gop_send_budget(GopBudgetWaitCtx {
                conn: &conn,
                gop,
                max_unsent_bytes: max_bytes as u64,
                enqueued_at: frame.enqueued_at,
                budget,
                backlog: &backlog,
                preempt_notify: &preempt_notify,
                shutdown: &shutdown,
            })
            .await;
            match drain_outcome {
                VideoWriteOutcome::Sent => {}
                VideoWriteOutcome::Reset => {
                    if let Some(stalled) = active_gop.take() {
                        stalled.reset(reset_code);
                    }
                    let superseded_by_idr = mark_reset_in_backlog(&backlog, false);
                    if !superseded_by_idr {
                        let fire = idr_state.on_gop_broken(Instant::now());
                        sync_and_fire_idr_if_needed(
                            &idr_state,
                            &shared_skip_flag,
                            fire,
                            &on_idr_needed,
                        );
                    }
                    continue;
                }
                VideoWriteOutcome::ConnectionClosed => break,
            }
        }

        if active_gop.is_none() {
            let open_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
            if open_budget.is_zero() {
                let superseded_by_idr = mark_reset_in_backlog(&backlog, is_keyframe);
                if !superseded_by_idr {
                    let fire = idr_state.on_gop_broken(Instant::now());
                    sync_and_fire_idr_if_needed(
                        &idr_state,
                        &shared_skip_flag,
                        fire,
                        &on_idr_needed,
                    );
                }
                continue;
            }
            let open_res = tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                res = tokio::time::timeout(open_budget, conn.open_uni()) => res,
            };
            let send = match open_res {
                Ok(Ok(stream)) => stream,
                Ok(Err(err)) => {
                    debug!(error = %err, "打开 Plane 2 视频 GoP Uni-Stream 失败，退出发送循环");
                    break;
                }
                Err(_) => {
                    let superseded_by_idr = mark_reset_in_backlog(&backlog, is_keyframe);
                    if !superseded_by_idr {
                        let fire = idr_state.on_gop_broken(Instant::now());
                        sync_and_fire_idr_if_needed(
                            &idr_state,
                            &shared_skip_flag,
                            fire,
                            &on_idr_needed,
                        );
                    }
                    continue;
                }
            };
            let priority = if is_keyframe {
                VIDEO_KEYFRAME_PRIORITY
            } else {
                VIDEO_DELTA_PRIORITY
            };
            let _ = send.set_priority(priority);
            active_gop = Some(ActiveGopStream::new(send, &conn));
        }

        let write_budget = budget.saturating_sub(frame.enqueued_at.elapsed());
        if write_budget.is_zero() {
            if let Some(stalled) = active_gop.take() {
                stalled.reset(reset_code);
            }
            let superseded_by_idr = mark_reset_in_backlog(&backlog, is_keyframe);
            if !superseded_by_idr {
                let fire = idr_state.on_gop_broken(Instant::now());
                sync_and_fire_idr_if_needed(&idr_state, &shared_skip_flag, fire, &on_idr_needed);
            }
            continue;
        }

        let Some(gop) = active_gop.as_mut() else {
            continue;
        };

        let ctx = VideoWriteGuard {
            budget: write_budget,
            is_keyframe,
            backlog: &backlog,
            preempt_notify: &preempt_notify,
            shutdown: &shutdown,
        };
        let write_outcome = {
            let send = &mut gop.send;
            let write_fut = async {
                send.write_all(&header_bytes).await?;
                send.write_all(&frame.payload).await?;
                Ok::<(), iroh::endpoint::WriteError>(())
            };
            execute_guarded_video_write(write_fut, ctx, |err| {
                matches!(err, iroh::endpoint::WriteError::ConnectionLost(_))
            })
            .await
        };

        match write_outcome {
            VideoWriteOutcome::Sent => {
                gop.record_written(frame_bytes, &conn);
                if is_keyframe {
                    idr_state.on_keyframe_sent();
                    shared_skip_flag.store(false, Ordering::Release);
                }
                backlog
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .record_sent_with_kind(is_keepalive);
            }
            VideoWriteOutcome::Reset => {
                if let Some(stalled) = active_gop.take() {
                    stalled.reset(reset_code);
                }
                let superseded_by_idr = mark_reset_in_backlog(&backlog, is_keyframe);
                // 根治原 video_plane.rs:541 漏洞：即使 `is_keyframe == true` 写半截超时 Reset，
                // 只要队列尚无更新 IDR 接替，也必须置位 `skip_deltas_until_idr = true` 并立即索要新 IDR！
                if !superseded_by_idr {
                    let fire = idr_state.on_gop_broken(Instant::now());
                    sync_and_fire_idr_if_needed(
                        &idr_state,
                        &shared_skip_flag,
                        fire,
                        &on_idr_needed,
                    );
                }
            }
            VideoWriteOutcome::ConnectionClosed => {
                if let Some(old) = active_gop.take() {
                    old.reset(reset_code);
                }
                break;
            }
        }
    }

    if let Some(old) = active_gop.take() {
        old.reset(reset_code);
    }
}

fn mark_reset_in_backlog(
    backlog: &Arc<StdMutex<VideoFrameBacklog>>,
    in_flight_was_keyframe: bool,
) -> bool {
    let mut guard = backlog
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let has_newer_kf = if in_flight_was_keyframe {
        guard.has_pending_keyframe()
    } else {
        guard.should_preempt_awaiting_ack()
    };
    if has_newer_kf {
        guard.record_superseded_by_keyframe();
    } else {
        guard.record_in_flight_reset();
    }
    has_newer_kf
}

struct GopBudgetWaitCtx<'a> {
    conn: &'a Connection,
    gop: &'a ActiveGopStream,
    max_unsent_bytes: u64,
    enqueued_at: Instant,
    budget: Duration,
    backlog: &'a Arc<StdMutex<VideoFrameBacklog>>,
    preempt_notify: &'a Arc<Notify>,
    shutdown: &'a CancellationToken,
}

async fn wait_for_gop_send_budget(ctx: GopBudgetWaitCtx<'_>) -> VideoWriteOutcome {
    loop {
        if ctx.gop.estimated_unsent_bytes(ctx.conn) < ctx.max_unsent_bytes {
            return VideoWriteOutcome::Sent;
        }
        let preempted = ctx.preempt_notify.notified();
        tokio::pin!(preempted);
        preempted.as_mut().enable();

        let should_preempt = ctx
            .backlog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_preempt_in_flight(false);
        if should_preempt {
            return VideoWriteOutcome::Reset;
        }

        let remaining = ctx.budget.saturating_sub(ctx.enqueued_at.elapsed());
        if remaining.is_zero() {
            return VideoWriteOutcome::Reset;
        }

        tokio::select! {
            biased;
            _ = ctx.shutdown.cancelled() => return VideoWriteOutcome::ConnectionClosed,
            _ = preempted => {}
            _ = tokio::time::sleep(remaining.min(BACKPRESSURE_POLL_STEP)) => {}
        }
    }
}
