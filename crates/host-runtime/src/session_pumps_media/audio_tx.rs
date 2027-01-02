//! 无头被控端系统环回音频采集有界队列与异步发送泵（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::ports::media::AudioFrame;
use nndesk_media::{AudioCapturerFactory, has_audio_capture_endpoint};
use nndesk_protocol::DatagramPacket;
use nndesk_transport::IrohPeerTransport;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::host_ext_handlers::WebRtcSessionSlot;

/// 可丢弃音频帧队列上限（8 × 10ms = 80ms，满时丢弃最旧帧保留最新音频）。
const MAX_QUEUED_HEADLESS_AUDIO_FRAMES: usize = 8;
/// 连续发送失败退避阈值与退避时长（仅短暂退避，绝不永久退出音频发送泵）。
const HEADLESS_SEND_ERROR_BACKOFF_THRESHOLD: u32 = 10;
const HEADLESS_SEND_ERROR_BACKOFF: Duration = Duration::from_millis(100);

struct HeadlessAudioFrameQueueState {
    frames: std::collections::VecDeque<AudioFrame>,
    closed: bool,
}

/// 无头被控端音频采集线程与异步发送任务共享的有界帧队列（无额外 crate 依赖，队列满时丢弃最旧帧并显式计数）。
pub(super) struct HeadlessAudioFrameQueue {
    state: Mutex<HeadlessAudioFrameQueueState>,
    notify: Notify,
    capacity: usize,
    dropped_frames: std::sync::atomic::AtomicU64,
    send_errors: std::sync::atomic::AtomicU64,
}

impl HeadlessAudioFrameQueue {
    /// 创建指定容量的可丢弃音频帧队列。
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(HeadlessAudioFrameQueueState {
                frames: std::collections::VecDeque::with_capacity(capacity + 1),
                closed: false,
            }),
            notify: Notify::new(),
            capacity: capacity.max(1),
            dropped_frames: std::sync::atomic::AtomicU64::new(0),
            send_errors: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 非阻塞推入一帧：队列已满时丢弃最旧陈旧帧并累计丢弃计数，然后唤醒异步发送任务。
    pub(super) fn push_drop_oldest(&self, frame: AudioFrame) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return;
        }
        if state.frames.len() >= self.capacity {
            state.frames.pop_front();
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
        }
        state.frames.push_back(frame);
        drop(state);
        self.notify.notify_one();
    }

    /// 标记采集线程退出并唤醒异步发送任务，避免采集失败后发送任务永久空等。
    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        drop(state);
        self.notify.notify_one();
    }

    /// 在同一把锁下读取队首帧和 closed；返回 `(frame, closed)`，最终帧不可能在闭队列检查中丢失。
    pub(super) fn pop_frame_or_closed(&self) -> (Option<AudioFrame>, bool) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let frame = state.frames.pop_front();
        let closed = state.closed;
        (frame, closed)
    }

    /// 记录一次瞬时/畸形音频数据报发送错误。
    pub(super) fn record_send_error(&self) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// 返回累计因队列满丢弃的帧数。
    pub(super) fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    /// 返回累计发送错误次数。
    pub(super) fn send_errors(&self) -> u64 {
        self.send_errors.load(Ordering::Relaxed)
    }
}

/// 先订阅广播再取设备快照，使快照之后的改动在本轮采集器的整个生命周期内都可观察。
pub(super) fn observe_output_device<'a>(
    selected: &Mutex<Option<String>>,
    changes: &'a Notify,
) -> (Option<String>, tokio::sync::futures::Notified<'a>) {
    let changed = changes.notified();
    let device = selected.lock().unwrap_or_else(|p| p.into_inner()).clone();
    (device, changed)
}

/// 每轮采集共用同一设备变更订阅，以覆盖配置采集器及异步发送数据报期间的热切换。
pub(in crate::session_pumps) fn spawn_audio_tx_task(
    peer_audio: Arc<IrohPeerTransport>,
    webrtc_slot: WebRtcSessionSlot,
    audio_enabled: Arc<AtomicBool>,
    selected_output_device: Arc<Mutex<Option<String>>>,
    audio_notify: Arc<Notify>,
    session_cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if !has_audio_capture_endpoint() {
            debug!("当前平台无可用系统环回音频采集端点，跳过无头宿主音频发送泵");
            return;
        }
        loop {
            if session_cancel.is_cancelled() {
                break;
            }
            if !audio_enabled.load(Ordering::SeqCst) {
                let notified = audio_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !audio_enabled.load(Ordering::SeqCst) {
                    tokio::select! {
                        _ = session_cancel.cancelled() => break,
                        _ = notified => continue,
                    }
                }
            }

            let Ok(mut capturer) = AudioCapturerFactory::create_system_loopback() else {
                tokio::select! {
                    _ = session_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => continue,
                }
            };
            let (target_dev, changed) =
                observe_output_device(&selected_output_device, &audio_notify);
            tokio::pin!(changed);
            if target_dev.is_some() {
                let _ = capturer.select_device(target_dev.as_deref());
            }
            let audio_stop = session_cancel.child_token();
            let queue = Arc::new(HeadlessAudioFrameQueue::new(
                MAX_QUEUED_HEADLESS_AUDIO_FRAMES,
            ));
            let queue_cap = Arc::clone(&queue);
            let c_audio = audio_stop.clone();
            let enabled_cap = Arc::clone(&audio_enabled);
            let cap_handle = tokio::task::spawn_blocking(move || {
                while !c_audio.is_cancelled() && enabled_cap.load(Ordering::SeqCst) {
                    match capturer.capture_next(20) {
                        Ok(Some(frame)) => queue_cap.push_drop_oldest(frame),
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
                queue_cap.close();
            });

            let mut consecutive_send_errors: u32 = 0;
            loop {
                if session_cancel.is_cancelled()
                    || audio_stop.is_cancelled()
                    || !audio_enabled.load(Ordering::SeqCst)
                {
                    break;
                }
                let frame = loop {
                    // 先注册唤醒，再做取消/换代优先检查和原子 pop，避免背压下饿死控制面。
                    let notified = queue.notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    tokio::select! {
                        biased;
                        _ = session_cancel.cancelled() => break None,
                        _ = audio_stop.cancelled() => break None,
                        _ = &mut changed => break None,
                        _ = tokio::task::yield_now() => {}
                    }
                    if !audio_enabled.load(Ordering::SeqCst) {
                        break None;
                    }
                    let (frame, closed) = queue.pop_frame_or_closed();
                    if let Some(frame) = frame {
                        break Some(frame);
                    }
                    if closed {
                        break None;
                    }
                    tokio::select! {
                        _ = audio_stop.cancelled() => break None,
                        _ = &mut changed => break None,
                        _ = &mut notified => {}
                    }
                };
                let Some(frame) = frame else {
                    break;
                };
                let pkt = DatagramPacket::OpusAudio {
                    seq: frame.seq,
                    timestamp_us: frame.timestamp_us,
                    channels: frame.channels,
                    frame_ms: frame.frame_ms,
                    payload: frame.payload,
                };
                if webrtc_slot
                    .send_datagram_prefer_p2p(&peer_audio, &pkt)
                    .await
                    .is_err()
                {
                    // 单条瞬时/畸形音频数据报错误不得永久杀死发送泵：计数跳过并在连续失败时限次退避。
                    queue.record_send_error();
                    consecutive_send_errors = consecutive_send_errors.saturating_add(1);
                    if consecutive_send_errors >= HEADLESS_SEND_ERROR_BACKOFF_THRESHOLD {
                        consecutive_send_errors = 0;
                        tokio::select! {
                            _ = session_cancel.cancelled() => break,
                            _ = tokio::time::sleep(HEADLESS_SEND_ERROR_BACKOFF) => {}
                        }
                    }
                } else {
                    consecutive_send_errors = 0;
                }
            }
            audio_stop.cancel();
            let _ = tokio::time::timeout(Duration::from_millis(500), cap_handle).await;
            let dropped = queue.dropped_frames();
            let errors = queue.send_errors();
            if dropped > 0 || errors > 0 {
                debug!(
                    dropped_audio_frames = dropped,
                    audio_send_errors = errors,
                    "无头被控端音频发送泵统计（队列满丢弃旧帧 / 瞬时发送错误计数）"
                );
            }
        }
    })
}
