//! 从属副屏媒体配置构造、桥接发送循环与恢复占用判定。
//!
//! @author kongweiguang

use super::*;

impl SubordinateDisplayMap {
    /// 四类副屏启动/重建的唯一配置构造点，强制绑定当前屏幕的发送背压 token 与单调起始帧序号。
    /// 运行钩子可观察实际配置；回调前已释放钩子锁，避免回调反向访问映射时死锁。
    pub(super) fn subordinate_media_config(
        &self,
        display_id: u16,
        target_fps: u16,
        peer: &IrohPeerTransport,
    ) -> HostMediaConfig {
        self.cursor.ensure_subordinate_display(display_id);
        let old_runner_seq = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .map_or(0, |entry| entry.runner.next_frame_seq());
        let current_wire_seq = self
            .wire_seqs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
            .copied()
            .unwrap_or(0);
        // 新运行器起始帧序号必须不低于旧 runner 与会话级 wire_seq+1，保持内部序号与光标代次单调连续。
        let carry_seq = old_runner_seq
            .max(current_wire_seq.saturating_add(1))
            .max(1);
        let mut config = HostMediaConfig {
            initial_display_id: display_id,
            target_fps,
            capture_timeout_ms: 16,
            encoded_queue_depth: 4,
            cursor_queue_depth: 4,
            ..HostMediaConfig::default()
        }
        .with_initial_frame_seq(carry_seq)
        .with_cursor_capture_mode(self.cursor.actual_capture_mode(display_id))
        .with_backpressure_token(peer.video_send_backpressure_token(display_id));
        let maybe_peer_arc = self
            .peer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(peer_arc) = maybe_peer_arc {
            config = config.with_still_refinement_flag(
                self.still_refinement_enabled_flag(),
                super::super::media::build_still_refinement_link_probe(
                    peer_arc,
                    display_id,
                    Arc::clone(&self.total),
                ),
            );
        }
        let hook = {
            let guard = self.runtime_hook.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        if let Some(hook) = hook {
            hook.on_media_config(&config);
        }
        config
    }

    /// 副屏编码队列桥接核心循环；通过接收闭包解耦通道类型，以便确定性验证取消后丢弃在途尾帧。
    pub(super) fn run_entry_bridge_loop<R, F>(
        &self,
        display_id: u16,
        generation: u64,
        mut recv_next: R,
        budget_gate: nndesk_media::pipeline::host_runner::HostBudgetGate,
        cancel: CancellationToken,
        mut send_frame: F,
    ) where
        R: FnMut(
            Duration,
        ) -> Result<
            nndesk_application::ports::media::EncodedFrame,
            std::sync::mpsc::RecvTimeoutError,
        >,
        F: FnMut(nndesk_protocol::VideoFrameHeader, Vec<u8>) -> Result<(), AppError>,
    {
        let mut budget_cursor =
            nndesk_media::pipeline::host_runner::HostBudgetGateCursor::new(&budget_gate);
        while !cancel.is_cancelled() {
            if !self.owns_generation(display_id, generation) {
                break;
            }
            match recv_next(Duration::from_millis(25)) {
                Ok(mut frame) => {
                    // `recv_timeout` 等待期间可能已取消，送出前必须立即复查避免转发在途尾帧。
                    if cancel.is_cancelled() || !self.owns_generation(display_id, generation) {
                        break;
                    }
                    let is_keyframe =
                        (frame.header.flags & nndesk_protocol::FrameFlags::KEY_FRAME) != 0;
                    if !budget_cursor.should_forward(
                        &budget_gate,
                        frame.header.frame_seq,
                        is_keyframe,
                    ) {
                        continue;
                    }
                    frame.header.display_id = display_id;
                    if send_frame(frame.header, frame.payload).is_err() {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    /// 为新建或恢复后的副屏运行器挂载独立编码队列桥接任务。
    /// 注册结果屏障必须先于 `owns_generation`；等待期间不持有拓扑锁。
    /// 发送出口按预算代次、最低活跃序号和恢复 IDR 隔离快速暂停/恢复残留帧。
    pub(super) fn spawn_entry_bridge(
        &self,
        display_id: u16,
        generation: u64,
        runner: &HostMediaRunner,
        peer: Arc<IrohPeerTransport>,
        cancel: CancellationToken,
        registered_rx: std::sync::mpsc::Receiver<bool>,
    ) -> JoinHandle<()> {
        let rx = runner.encoded_receiver().clone();
        let budget_gate = runner.budget_gate();
        let seq_sender = self.clone();
        let c_bridge = cancel;
        tokio::task::spawn_blocking(move || {
            if !wait_for_entry_registration(&registered_rx, &c_bridge) {
                return;
            }
            seq_sender.run_entry_bridge_loop(
                display_id,
                generation,
                |timeout| {
                    rx.recv_timeout(timeout).map_err(|err| {
                        if err.is_timeout() {
                            std::sync::mpsc::RecvTimeoutError::Timeout
                        } else {
                            std::sync::mpsc::RecvTimeoutError::Disconnected
                        }
                    })
                },
                budget_gate,
                c_bridge,
                |header, payload| {
                    seq_sender.send_sequenced_video_frame_owned(&peer, header, payload, generation)
                },
            );
        })
    }

    /// 确认当前映射仍拥有该显示器的指定代次，旧候选或已退订实例不得继续发布。
    pub(super) fn owns_generation(&self, display_id: u16, generation: u64) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get(&display_id) else {
            return false;
        };
        if entry.generation != generation {
            return false;
        }
        let identity = entry.runner.runner_id();
        if self
            .cursor
            .runner_binding_matches(display_id, generation, identity)
        {
            return true;
        }
        // 直接 Map 挂载也必须补齐真实光标绑定；身份或代次冲突时宁可停桥也不转发无边界帧。
        self.cursor.ensure_subordinate_display(display_id);
        self.cursor.attach_runner_with_generation(
            display_id,
            generation,
            runner_cursor_snapshot(&entry.runner),
        )
    }

    /// 在锁内为编码恢复事件裁决替换权；退避重试必须匹配配置代次，新事件则读取最新配置。
    /// 无 owner 但仍 in-flight 的耗尽重试可接管自己的 pending，避免被误判为其他任务而永久 Busy。
    pub(super) fn claim_recovery(
        &self,
        display_id: u16,
        watched_generation: u64,
        expected_config_generation: Option<u64>,
    ) -> RecoveryClaim {
        let hook = {
            let guard = self.runtime_hook.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        if let Some(hook) = hook {
            hook.on_recovery_claim();
        }
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(&display_id) else {
            return RecoveryClaim::Stale;
        };
        if entry.generation != watched_generation {
            return RecoveryClaim::Stale;
        }
        if expected_config_generation.is_some_and(|expected| entry.config_generation != expected) {
            return RecoveryClaim::StaleConfig;
        }
        let pending_needs_rebuild = entry.pending_sync.as_ref().is_some_and(|pending| {
            pending.requires_rebuild
                || pending.codec != entry.requested_codec
                || pending.prefer_hw != entry.prefer_hw
        });
        let retrying_exhausted_recovery =
            entry.active_rebuild_owner.is_none() && entry.rebuild_retry_in_flight;
        if entry.active_rebuild_owner.is_some()
            || (pending_needs_rebuild && !retrying_exhausted_recovery)
        {
            return RecoveryClaim::Busy;
        }
        // 接管 inplace pending 前在同一锁内升级为重建需求，后续原地重试不得清除在途状态。
        if let Some(pending) = entry.pending_sync.as_mut() {
            pending.requires_rebuild = true;
        }
        let task_id = self.next_rebuild_task_id.fetch_add(1, Ordering::AcqRel);
        entry.active_rebuild_owner = Some(task_id);
        entry.rebuild_retry_in_flight = true;
        let snapshot = SubordinateRecoverySnapshot {
            requested_codec: entry.requested_codec,
            requested_chroma: entry.requested_chroma,
            requested_color_depth: entry.requested_color_depth,
            effective: entry.effective,
            prefer_hw: entry.prefer_hw,
            enc_cfg: entry.enc_cfg.clone(),
            pending_sync: entry.pending_sync.clone(),
            config_generation: entry.config_generation,
            peer_caps: entry.peer_caps.clone(),
            displays: entry.displays.clone(),
        };
        RecoveryClaim::Acquired(Box::new(snapshot), task_id)
    }

    /// 释放耗尽任务的所有权，但不写 pending 或覆盖配置；同配置故障保持 paused 并退避重试。
    pub(super) fn complete_recovery_exhaustion(
        &self,
        display_id: u16,
        watched_generation: u64,
        expected_config_generation: u64,
        task_id: u64,
        attempt: u32,
    ) -> RecoveryExhaustionAction {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = guard.get_mut(&display_id) else {
            return RecoveryExhaustionAction::Exit;
        };
        let owns_task = entry.active_rebuild_owner == Some(task_id);
        if owns_task {
            entry.active_rebuild_owner = None;
        }
        if entry.generation != watched_generation || entry.cancel.is_cancelled() {
            if owns_task {
                entry.rebuild_retry_in_flight = false;
            }
            return RecoveryExhaustionAction::Exit;
        }
        if entry.config_generation != expected_config_generation {
            if owns_task {
                entry.rebuild_retry_in_flight = false;
            }
            return RecoveryExhaustionAction::WaitForChange;
        }
        if entry.active_rebuild_owner.is_some() {
            return RecoveryExhaustionAction::WaitForChange;
        }
        // 故障 runner 仍是当前实例：保留 in-flight 资格以拒绝预算误恢复，且不写任何新配置。
        entry.rebuild_retry_in_flight = true;
        entry.runner.set_budget_paused(true);
        RecoveryExhaustionAction::Retry(rebuild_retry_backoff(attempt))
    }

    /// 优先使用钩子提供的精确等待，否则执行生产真实有界退避；等待前已释放钩子锁。
    pub(super) async fn wait_recovery_backoff(&self, backoff: Duration) {
        let hook = {
            let guard = self.runtime_hook.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        if let Some(wait) = hook.and_then(|hook| hook.manual_backoff_wait(backoff)) {
            wait.await;
            return;
        }
        tokio::time::sleep(backoff).await;
    }

    /// 拔除虚拟屏或恢复物理拓扑后自动清理已移除显示器的从属运行器。
    /// 拔屏后立即归还连接带宽，无需等待线程退出。
    pub async fn prune_removed_displays(&self, active_ids: &HashSet<u16>) {
        self.cursor.prune_displays_not_in(active_ids);
        let stale: Vec<(u16, SubordinateEntry)> = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let keys: Vec<u16> = guard
                .keys()
                .copied()
                .filter(|id| !active_ids.contains(id))
                .collect();
            keys.into_iter()
                .filter_map(|id| guard.remove(&id).map(|entry| (id, entry)))
                .collect()
        };
        self.rebalance();
        for (display_id, entry) in stale {
            self.cursor.remove_display(display_id);
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    /// 覆盖主动退订、切屏以及虚拟屏移除三条归还路径。
    pub async fn unsubscribe_display(&self, display_id: u16) {
        let removed = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&display_id);
        // 即使媒体运行器从未安装，也必须无条件回收预登记副屏，避免幽灵项永久阻塞收敛。
        self.cursor.remove_display(display_id);
        if let Some(entry) = removed {
            self.rebalance();
            stop_entry(
                entry,
                ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            )
            .await;
        }
    }

    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) {
        let entries: Vec<(u16, SubordinateEntry)> = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain()
            .collect();
        for (display_id, entry) in entries {
            self.cursor.remove_display(display_id);
            stop_entry(entry, deadline).await;
        }
    }
}

pub(super) async fn stop_entry(mut entry: SubordinateEntry, deadline: ShutdownDeadline) {
    entry.cancel.cancel();
    let remaining = deadline.remaining();
    let stop_runner = tokio::task::spawn_blocking(move || {
        let _ = entry.runner.shutdown(deadline);
    });
    if !remaining.is_zero() {
        let _ = tokio::time::timeout(remaining, stop_runner).await;
    }
    for mut handle in entry.tasks {
        let grace = deadline.remaining().min(Duration::from_millis(200));
        if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
            continue;
        }
        handle.abort();
    }
}
