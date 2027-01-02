//! WebRtcHostBridge 数据面发送（Datagram / 视频帧 P 帧锁）与优雅关闭方法。
//!
//! @author kongweiguang

use std::{sync::atomic::Ordering, time::Instant};

use nndesk_proto::{DatagramPacket, FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader};
use nndesk_session_core::AppError;
use tokio::sync::oneshot;

use crate::{
    webrtc_host_bridge::WebRtcHostBridge,
    webrtc_host_loop::{MediaBridgeCmd, ReliableBridgeCmd},
};

impl WebRtcHostBridge {
    /// 尝试经 `nndesk-media` 发送音频或输入 Datagram，并等待 SCTP writer 的逐包结果。
    /// 队列满/未就绪立即返回 `Ok(false)`；已入队但 writer 背压或写失败也返回 `false`，
    /// 调用方因此可诚实回退 QUIC，而不是把“进入 mpsc”误报为“已进入 SCTP”。
    pub async fn try_send_datagram(&self, packet: &DatagramPacket) -> Result<bool, AppError> {
        if !self.is_media_ready() {
            return Ok(false);
        }
        let encoded = packet.to_bytes()?;
        let is_audio = matches!(
            packet,
            DatagramPacket::OpusAudio { .. } | DatagramPacket::MicAudio { .. }
        );
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .media_cmd_tx
            .try_send(MediaBridgeCmd::SendAudioDatagram {
                raw: encoded,
                is_audio,
                ack: Some(ack_tx),
            })
            .is_err()
        {
            if is_audio {
                self.audio_datagram_drops.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(false);
        }
        match ack_rx.await {
            Ok(accepted) => Ok(accepted),
            Err(_) => {
                // event loop 在尚未处理该命令时退出；writer 已处理时会通过 ack 返回明确结果。
                if is_audio {
                    self.audio_datagram_drops.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false)
            }
        }
    }

    /// 返回因 `nndesk-media` 命令队列满载/关闭而被拒绝的音频 Datagram 累计次数。
    pub fn audio_datagram_drops(&self) -> u64 {
        self.audio_datagram_drops.load(Ordering::Relaxed)
    }

    /// 尝试通过 `nndesk-media`（`ordered=false, maxRetransmits=0`）发送视频帧：
    /// 锁死态屏幕增量 P 帧在入口零拷贝丢弃并按节流催促新 IDR，完整写出新 IDR 后自动解锁。
    pub fn try_send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<bool, AppError> {
        if !self.is_media_ready() {
            let mut locks = self.pframe_locks.lock().unwrap_or_else(|p| p.into_inner());
            if !self.is_media_ready() {
                locks.record_relay_display(header.display_id);
                return Ok(false);
            }
        }
        header.validate()?;
        let display_id = header.display_id;
        let is_keyframe = (header.flags & FrameFlags::KEY_FRAME) != 0;
        let now = Instant::now();

        if !is_keyframe {
            let mut guard = self
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_locked(display_id) {
                let remind = guard.should_remind_locked_idr(display_id, now);
                drop(guard);
                if remind {
                    (self.on_idr_needed)(display_id);
                }
                return Ok(true);
            }
        }

        let header_bytes = header.to_bytes()?;
        let mut wire = Vec::with_capacity(VIDEO_FRAME_HEADER_SIZE + payload.len());
        wire.extend_from_slice(&header_bytes);
        wire.extend_from_slice(payload);

        if self
            .media_cmd_tx
            .try_send(MediaBridgeCmd::SendVideo {
                display_id,
                is_keyframe,
                wire,
            })
            .is_err()
        {
            let fire = self
                .pframe_locks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .lock_and_should_request_idr(display_id, now);
            if fire {
                (self.on_idr_needed)(display_id);
            }
        }
        Ok(true)
    }

    /// 主动关闭 WebRTC P2P 桥并释放全部本地 ICE UDP 套接字与挂起背压任务。
    pub fn shutdown(&self) {
        self.hard_terminated.store(true, Ordering::Release);
        self.ctrl_ready.store(false, Ordering::Release);
        self.media_ready.store(false, Ordering::Release);
        self.bulk_ready.store(false, Ordering::Release);
        // 优先经独立 watch 通道即时唤醒事件循环，避免命令队列满载时退化到 250ms 轮询或丢失 Shutdown。
        self.teardown.send_replace(None);
        let _ = self.reliable_cmd_tx.try_send(ReliableBridgeCmd::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    };
    use std::time::{Duration, Instant};

    use nndesk_proto::WebRtcSignalKind;
    use tokio::sync::mpsc;

    use crate::{
        webrtc_host_bridge::WebRtcHostBridge,
        webrtc_host_loop::ReliableBridgeCmd,
        webrtc_media_gate::{DisplayPframeLockTable, SharedIceStats},
    };

    /// 构造 `reliable_cmd_tx` 已满载的测试桥句柄，验证软回退与关闭不受队列背压阻塞或丢失。
    fn full_queue_bridge() -> (
        WebRtcHostBridge,
        mpsc::Receiver<ReliableBridgeCmd>,
        tokio::sync::watch::Receiver<Option<String>>,
    ) {
        let (reliable_cmd_tx, reliable_cmd_rx) = mpsc::channel(1);
        reliable_cmd_tx
            .try_send(ReliableBridgeCmd::RemoteIceCandidate("cand".to_owned()))
            .expect("fill reliable_cmd_tx");
        let (teardown, teardown_rx) = tokio::sync::watch::channel(None);
        let (media_cmd_tx, _media_cmd_rx) = mpsc::channel(1);
        let bridge = WebRtcHostBridge {
            reliable_cmd_tx,
            teardown,
            media_cmd_tx,
            started_at: Instant::now(),
            initial_hold_duration: Duration::from_secs(2),
            srflx_candidate: None,
            hard_terminated: Arc::new(AtomicBool::new(false)),
            ctrl_ready: Arc::new(AtomicBool::new(true)),
            media_ready: Arc::new(AtomicBool::new(false)),
            bulk_ready: Arc::new(AtomicBool::new(true)),
            soft_delayed: Arc::new(AtomicBool::new(false)),
            rtt_ms: Arc::new(AtomicU32::new(0)),
            audio_datagram_drops: Arc::new(AtomicU64::new(0)),
            next_even_bulk_stream_id: Arc::new(AtomicU32::new(2)),
            pframe_locks: Arc::new(StdMutex::new(DisplayPframeLockTable::default())),
            ice_stats: Arc::new(StdMutex::new(SharedIceStats::default())),
            on_idr_needed: Arc::new(|_| {}),
        };
        (bridge, reliable_cmd_rx, teardown_rx)
    }

    #[tokio::test]
    async fn shutdown_and_soft_fallback_survive_full_reliable_queue() {
        let (bridge, _cmd_rx, mut teardown_rx) = full_queue_bridge();
        assert!(!bridge.is_soft_fallback_active());

        // 队列满载时收到 soft_timeout：必须立即置位 soft_delayed。
        bridge.handle_signal(WebRtcSignalKind::FallbackRelay, "soft_timeout");
        assert!(bridge.is_soft_fallback_active());

        // 队列满载时调用 shutdown：必须立即唤醒 teardown watch 并清理所有就绪位。
        bridge.shutdown();
        assert!(!bridge.is_alive());
        assert!(!bridge.is_control_ready());
        assert!(!bridge.is_media_ready());
        assert!(!bridge.is_bulk_ready());
        tokio::time::timeout(Duration::from_millis(50), teardown_rx.changed())
            .await
            .expect("teardown watch must wake immediately")
            .expect("teardown sender alive");
        assert_eq!(*teardown_rx.borrow_and_update(), None);

        // 媒体已就绪时忽略迟到 soft_timeout，不得把健康会话误打回软回退态。
        let (ready_bridge, _rx2, _td2) = full_queue_bridge();
        ready_bridge.media_ready.store(true, Ordering::Release);
        ready_bridge.handle_signal(WebRtcSignalKind::FallbackRelay, "soft_timeout");
        assert!(!ready_bridge.is_soft_fallback_active());
    }
}
