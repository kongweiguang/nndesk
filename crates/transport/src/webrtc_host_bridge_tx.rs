//! WebRtcHostBridge 数据面发送（Datagram / 视频帧 P 帧锁）与优雅关闭方法。
//!
//! @author kongweiguang

use std::{sync::atomic::Ordering, time::Instant};

use nndesk_application::AppError;
use nndesk_protocol::{DatagramPacket, FrameFlags, VIDEO_FRAME_HEADER_SIZE, VideoFrameHeader};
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
        let _ = self.reliable_cmd_tx.try_send(ReliableBridgeCmd::Shutdown);
    }
}
