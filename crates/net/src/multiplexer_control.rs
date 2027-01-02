//! IrohPeerTransport 的显示槽生命周期、ABR 采样输入与零拷贝视频入队控制面接口。
//!
//! @author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::endpoint::Connection;
use nndesk_proto::{ControlMessage, ProtocolError, VideoFrameHeader};
use nndesk_session_core::{AppError, ports::transport::VideoSendBackpressureToken};
use tracing::debug;

use crate::{
    abr::{AbrLinkActivity, AbrSample},
    abr_config::RelayCapPolicy,
    multiplexer::IrohPeerTransport,
    video_display_hub::{DisplayIdrNeededCallback, VideoDisplayBackpressureHub},
    video_queue::{QueuedVideoFrame, VideoQueueMetrics},
    video_receiver::VideoRecvEvent,
    video_sender::IdrNeededCallback,
};

impl IrohPeerTransport {
    /// 非阻塞有序入队；主流污染后立即拒绝，避免其他平面继续使用失效会话。
    pub fn try_enqueue_control(&self, message: ControlMessage) -> bool {
        if self.shutdown.is_cancelled()
            || self.conn.close_reason().is_some()
            || self.mux.writer.is_primary_poisoned()
        {
            return false;
        }
        self.mux.writer.enqueue(message)
    }

    /// 附加强制中转路径守卫；只有强制中转拨号完成的连接才会携带。
    pub(crate) fn attach_force_relay_guard(&mut self, guard: crate::force_relay::RelayOnlyGuard) {
        self.force_relay_guard = Some(guard);
    }

    /// 返回强制中转路径真实状态；非强制中转连接为 `None`。
    pub fn force_relay_path_state(&self) -> Option<crate::force_relay::RelayOnlyState> {
        self.force_relay_guard.as_ref().map(|guard| guard.state())
    }

    /// 绑定旧版无参发送端 GoP 断链自愈回调（任一屏幕断链即触发）。
    ///
    /// 兼容约束：若同时注册了 `set_on_display_idr_needed`，按屏回调优先，本回调不再被调用；
    /// 若绑定瞬间已有屏幕处于等待 IDR 状态，将立即触发一次回调消除建链竞态。
    pub fn set_on_idr_needed(&self, callback: IdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        *self
            .idr_callbacks
            .legacy
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
        if !self.video_hub.skipping_displays().is_empty() {
            immediate();
            self.video_hub.wake_all();
        }
    }

    /// 绑定按屏幕精确索要 IDR 的发送端自愈回调：仅为 GoP 断链的那块屏幕（`display_id`）请求关键帧，
    /// 副屏断链绝不再连带强制主屏重出 IDR。绑定瞬间已在等待 IDR 的屏幕会逐个立即补发一次。
    pub fn set_on_display_idr_needed(&self, callback: DisplayIdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        *self
            .idr_callbacks
            .per_display
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
        let skipping = self.video_hub.skipping_displays();
        for display_id in &skipping {
            immediate(*display_id);
        }
        if !skipping.is_empty() {
            self.video_hub.wake_all();
        }
    }

    /// 绑定接收端入站视频流 `StreamReset` / 半截断开即时回调，供主控端 0ms 下发 `RequestIdr`；
    /// 受影响屏幕通过 `recv_video_event` 的 `StreamReset { display_id }` 精确上报。
    pub fn set_on_recv_stream_reset(&self, callback: IdrNeededCallback) {
        let immediate = Arc::clone(&callback);
        *self
            .receiver_reset_cb
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(callback);
        if self.incoming_video.is_awaiting_idr_after_reset() {
            immediate();
        }
    }

    /// 预注册显示槽，同时同步反馈生命期和有界淘汰，避免跨槽残留计数。
    pub fn register_expected_video_display(&self, display_id: u16) {
        let mut tracker = self
            .mux
            .feedback_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let generation = self
            .mux
            .received_epoch
            .load(std::sync::atomic::Ordering::Acquire);
        let (_, reset, victim) =
            tracker.prepare_display(generation, display_id, std::time::Instant::now());
        if let Some(victim) = victim {
            self.incoming_video.release_display(victim);
        }
        if reset {
            self.incoming_video.release_display(display_id);
        }
        self.incoming_video.register_display(display_id);
    }

    /// 退订屏幕（`UnsubscribeDisplay`）后回收该 `display_id` 的发送槽位与接收槽位（幂等），
    /// 防止已退订副屏的等待 IDR 状态持续催促或残留帧占用缓冲配额。
    pub fn release_display(&self, display_id: u16) {
        let _ = self.video_hub.release_display(display_id);
        let mut tracker = self
            .mux
            .feedback_tracker
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        tracker.reset_display(display_id);
        self.incoming_video.release_display(display_id);
    }

    /// 返回当前活跃的 Plane 2 发送屏幕槽位（升序）。
    pub fn active_video_send_displays(&self) -> Vec<u16> {
        self.video_hub.active_displays()
    }

    /// 获取指定屏幕 `display_id` 的跨层无锁编码背压采样令牌（默认按本连接该屏幕槽位状态刷新；
    /// 若通过 `set_video_backpressure_hub` 绑定了跨会话共享中心，则自动反映全部活跃订阅者的聚合状态）。
    pub fn video_send_backpressure_token(&self, display_id: u16) -> VideoSendBackpressureToken {
        self.video_hub.backpressure_token(display_id)
    }

    /// 返回当前关联的多订阅者屏幕背压聚合中心句柄。
    pub fn video_backpressure_hub(&self) -> Arc<VideoDisplayBackpressureHub> {
        self.video_hub.backpressure_hub()
    }

    /// 将本连接全部屏幕发送槽位绑定至跨会话共享的 `VideoDisplayBackpressureHub`，
    /// 实现“仅当同一 `display_id` 的全部活跃订阅会话均积压 > 25ms 时才触发上游编码背压”。
    pub fn set_video_backpressure_hub(&self, hub: Arc<VideoDisplayBackpressureHub>) {
        self.video_hub.set_backpressure_hub(hub);
    }

    /// 同步更新本连接视频目标码率（kbps）：立即作用于现有及后续新建屏幕发送槽位的大体积 4K IDR 动态预算缩放。
    pub fn set_video_target_bitrate_kbps(&self, bitrate_kbps: u32) {
        self.video_hub.set_target_bitrate_kbps(bitrate_kbps);
    }

    /// 同步更新本连接活跃中继码率上限策略，使发送端交付速率 `R_b` 的 `policy_cap_bps` 与 ABR 保持一致。
    ///
    /// 设计约束：公共默认 N0 仍编码为 `0` 并严格维持 4 Mbps 保护线，自建私有中继按配置区间归一化后无锁生效。
    pub fn set_video_relay_cap_policy(&self, policy: RelayCapPolicy) {
        self.video_hub.set_relay_cap_policy(policy);
    }

    /// 将编码端本轮权威多屏分配原样交给发送枢纽，保证两侧启停同一批显示器。
    ///
    /// 设计约束：调用方必须使用 `StreamBudget` 本次重配返回的同一个快照，不能在传输层
    /// 再按到达顺序推算主屏；新建槽位也会继承该快照直至下一次权威重配。
    pub fn apply_video_display_budget(
        &self,
        assignment: &nndesk_proto::domain::stream::DisplayBudgetAssignment,
    ) {
        self.video_hub.apply_display_budget(assignment);
    }

    /// 返回当前已同步的视频目标码率（kbps，未显式设置时为 `0`，由发送协程按实时 QUIC `cwnd/srtt` 自动驱动）。
    pub fn video_target_bitrate_kbps(&self) -> u32 {
        self.video_hub.target_bitrate_kbps()
    }

    /// 查询指定活跃屏幕发送槽位针对给定待发帧计算出的实时传输预算（槽位尚未创建时返回 `None`）。
    pub fn display_video_frame_budget(
        &self,
        display_id: u16,
        frame: &QueuedVideoFrame,
    ) -> Option<Duration> {
        self.video_hub.display_frame_budget(display_id, frame)
    }

    /// 返回指定屏幕发送槽位的独立指标（槽位不存在时为 `None`）。
    pub fn display_video_queue_metrics(&self, display_id: u16) -> Option<VideoQueueMetrics> {
        self.video_hub.display_metrics(display_id)
    }

    /// 接收下一条强类型 Plane 2 视频事件（区分正常 `Frame` 与流中断 `StreamReset`）。
    pub async fn recv_video_event(&self) -> Result<Option<VideoRecvEvent>, AppError> {
        Ok(self.incoming_video.pop_event().await)
    }

    /// 非阻塞读取并清除最早挂起的入站流 `StreamReset` 信号。
    pub fn take_received_stream_reset(&self) -> Option<Option<u16>> {
        self.incoming_video.take_stream_reset()
    }

    /// 发送一帧显式标记为 1~2fps 静态桌面保活脉冲的重复 P 帧（不解除 ABR `IdleHold` 空闲冻结态）。
    pub async fn send_keepalive_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), AppError> {
        self.enqueue_video_frame(header, payload, true)
    }

    /// 原子采样供 `AbrController::observe_with_activity` 使用的完整网络与视频队列活动指标。
    pub fn sample_abr_inputs(&self, host_in_keepalive_mode: bool) -> (AbrSample, AbrLinkActivity) {
        let (stats, rtt_ms_f32, delta_sent_packets, win_min, base_min, quic_path_id) = {
            let mut tracker = self
                .stats_tracker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let stats = self.sample_active(&mut tracker);
            (
                stats,
                tracker.last_rtt_ms_f32(),
                tracker.last_delta_sent_packets(),
                tracker.window_min_rtt_ms(),
                tracker.baseline_min_rtt_ms(),
                tracker.active_path_id(),
            )
        };
        let qm = self.video_queue_metrics();
        let (delta_regular, delta_keepalive, delta_resets) = self
            .abr_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .advance(&qm);
        let (effective_regular, effective_keepalive) = if host_in_keepalive_mode {
            (0, delta_regular.saturating_add(delta_keepalive))
        } else {
            (delta_regular, delta_keepalive)
        };
        // 使用独立断链信号而非总丢帧数，避免单次 GoP 断链级联跳过的依赖 P 帧被放大为 ABR Severe 死亡螺旋。
        let sample = AbrSample {
            stats,
            dropped_video_frames: qm.total_network_loss_signals(),
            sampled_at: Instant::now(),
        };
        let activity = AbrLinkActivity {
            rtt_ms_f32: Some(rtt_ms_f32),
            window_min_rtt_ms: win_min,
            baseline_min_rtt_ms: base_min,
            windows_source_rtt_ms: Some(rtt_ms_f32),
            quic_path_id,
            window_sent_packets: Some(delta_sent_packets),
            regular_video_frames_sent: effective_regular,
            keepalive_frames_sent: effective_keepalive,
            delta_stream_resets: delta_resets,
        };
        (sample, activity)
    }

    /// 返回最近采样窗口的 RTT 一阶差分平滑抖动（毫秒，RFC 3550 风格 1/16 指数平滑）。
    pub fn rtt_jitter_ms(&self) -> f32 {
        self.stats_tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last_jitter_ms()
    }

    /// 返回 Plane 2 全部屏幕（含已退役槽位）聚合后的连接级调度与拥塞丢帧指标，供 ABR 与测试观测。
    pub fn video_queue_metrics(&self) -> VideoQueueMetrics {
        let mut total = self.video_hub.aggregate_metrics();
        let rx = self
            .rx_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .metrics();
        total.accumulate(&rx);
        total
    }

    /// 返回底层 Iroh `Connection` 的只读引用，供上层按需观测原始路径事件或诊断信息。
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// 零拷贝同步入队一帧所有权视频载荷至其 `display_id` 专属的 Plane 2 零积压发送队列。
    ///
    /// 设计原因与约束：
    /// - 每块屏幕拥有独立队列与发送协程，副屏关键帧/超时淘汰绝不波及主屏待发 P 帧；
    /// - 仅需微秒级内存锁与 `Notify` 唤醒，无任何网络异步等待，可在编码桥接阻塞线程中直接调用。
    pub fn try_enqueue_video_frame_owned(
        &self,
        header: VideoFrameHeader,
        payload: impl Into<Bytes>,
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        let payload = payload.into();
        header.validate()?;
        if header.payload_len as usize != payload.len() {
            return Err(AppError::Protocol(ProtocolError::InvalidPayload {
                reason: format!(
                    "视频帧头声明长度 {} 与实际载荷长度 {} 不一致",
                    header.payload_len,
                    payload.len()
                ),
            }));
        }
        if self.shutdown.is_cancelled() || self.conn.close_reason().is_some() {
            return Err(AppError::Transport(
                "连接已关闭，无法继续发送视频帧".to_owned(),
            ));
        }

        let frame = QueuedVideoFrame {
            header,
            payload,
            enqueued_at: Instant::now(),
        };
        let evicted = self.video_hub.enqueue(frame, is_keepalive);
        if !evicted.is_empty() {
            debug!(
                display_id = header.display_id,
                dropped_count = evicted.len(),
                dropped_seqs = ?evicted,
                "Plane 2 屏幕专属零积压队列淘汰旧帧"
            );
        }
        Ok(())
    }

    /// 内部共享入队实现（同时服务常规视频帧与静态保活脉冲帧），通过池化 Slab 避免每帧堆分配。
    pub(crate) fn enqueue_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
        is_keepalive: bool,
    ) -> Result<(), AppError> {
        let pooled_payload = self.video_slab.freeze_copy(payload);
        self.try_enqueue_video_frame_owned(*header, pooled_payload, is_keepalive)
    }
}
