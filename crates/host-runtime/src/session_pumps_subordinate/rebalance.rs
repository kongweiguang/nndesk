//! 从属副屏带宽重平衡、WebRTC 桥绑定、序列化发帧与 IDR 广播。
//!
//! @author kongweiguang

use super::*;

impl SubordinateDisplayMap {
    pub(crate) fn primary_config(&self, mut cfg: EncoderConfig) -> EncoderConfig {
        let count = self.inner.lock().unwrap_or_else(|p| p.into_inner()).len() + 1;
        let plan =
            nndesk_domain::stream::plan_display_budgets(cfg.bitrate_kbps, count, cfg.target_fps);
        cfg.bitrate_kbps = plan.primary_bitrate_kbps;
        cfg.target_fps = plan.primary_fps;
        cfg
    }

    /// 主屏运行器替换或配置回写后清除旧实例的已应用缓存，强制下一轮向新实例下发权威份额。
    pub(crate) fn invalidate_primary_applied(&self) {
        self.budget.invalidate_applied();
    }

    /// 以同一轮拓扑快照判断是否可以冻结 ABR。
    pub(crate) fn all_idle(&self) -> bool {
        let entries = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        self.budget
            .all_idle(entries.values().map(|entry| &entry.runner))
    }

    /// 绑定当前会话传输，后续没有 peer 参数的拓扑变更也能同步发送端。
    ///
    /// 设计取舍：使用 `Weak` 打破 `peer → IDR 回调 → SubordinateDisplayMap → peer`
    /// 的强引用环；传输已销毁时升级失败，编码重配仍继续，不阻塞会话回收。
    pub(crate) fn bind_peer(&self, peer: &Arc<IrohPeerTransport>) {
        let weak = Arc::downgrade(peer);
        *self.peer.lock().unwrap_or_else(|p| p.into_inner()) = Some(weak.clone());
        if let Some(runtime) = self
            .rebuild_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_mut()
        {
            runtime.peer = weak;
        }
    }

    /// 更新后台重建组合根；无订阅或纯测试 map 没有 runtime 时只跳过自动任务，不影响手动 rebalance。
    pub(super) fn bind_rebuild_runtime(
        &self,
        deps: &SessionPumpDeps,
        peer: &Arc<IrohPeerTransport>,
        session_cancel: &CancellationToken,
    ) {
        self.bind_peer(peer);
        *self
            .rebuild_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(SubordinateRebuildRuntime {
            deps: deps.clone(),
            peer: Arc::downgrade(peer),
            session_cancel: session_cancel.clone(),
        });
    }

    /// 以 ABR 观测到的真实主屏重配编码端，并把同一结果同步给本次显式传入的传输端。
    ///
    /// 设计约束：主屏 ID 只由会话拓扑权威更新，`rebalance_with_primary` 的返回快照原样下发，
    /// 不在宿主或传输层按槽位到达顺序二次计算。
    pub(crate) fn rebalance_with_peer(&self, primary_display_id: u16, peer: &IrohPeerTransport) {
        self.rebalance_inner(Some(peer), Some(primary_display_id));
    }

    /// 先补偿可原地生效的 pending，再按 pending/in-flight 资格完成预算分配；需要重建的流直接保持 paused。
    /// 锁序固定为 `rebalance_lock → inner → budget`；发布完成并释放锁后才启动异步重试。
    pub(super) fn rebalance_inner(
        &self,
        peer: Option<&IrohPeerTransport>,
        primary_override: Option<u16>,
    ) {
        let rebalance_guard = self
            .rebalance_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let rebuild_jobs = self.rebalance_inner_locked(peer, primary_override, &rebalance_guard);
        drop(rebalance_guard);
        for job in rebuild_jobs {
            self.spawn_rebuild_retry(job);
        }
    }

    /// 在调用方持有 `rebalance_lock` 时同步发布预算，并返回必须在解锁后启动的重建任务。
    pub(super) fn rebalance_inner_locked(
        &self,
        peer: Option<&IrohPeerTransport>,
        primary_override: Option<u16>,
        _rebalance_guard: &std::sync::MutexGuard<'_, ()>,
    ) -> Vec<SubordinateRebuildJob> {
        let total = self.total.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let rebuild_runtime = self
            .rebuild_runtime
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let retry_peer = rebuild_runtime
            .as_ref()
            .and_then(|runtime| runtime.peer.upgrade());
        let can_spawn = tokio::runtime::Handle::try_current().is_ok();
        let mut rebuild_jobs = Vec::new();
        let assignment = {
            let mut entries = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(primary_display_id) = primary_override {
                *self
                    .primary_display_id
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = primary_display_id;
            }
            let primary_display_id = *self
                .primary_display_id
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let plan = nndesk_domain::stream::plan_display_budgets(
                total.bitrate_kbps,
                entries.len() + 1,
                total.target_fps,
            );
            let mut display_ids: Vec<u16> = entries.keys().copied().collect();
            display_ids.sort_unstable();
            let mut seen = HashSet::new();
            seen.insert(primary_display_id);
            let active_secondary_ids: HashSet<u16> = display_ids
                .into_iter()
                .filter(|display_id| seen.insert(*display_id))
                .take(plan.active_secondary_count)
                .collect();
            retry_pending_inplace(&mut entries, &active_secondary_ids, &plan);
            let assignment = self.budget.rebalance_with_primary_and_eligibility(
                primary_display_id,
                entries.iter_mut().map(|(&id, entry)| {
                    let eligible = entry.pending_sync.is_none() && !entry.rebuild_retry_in_flight;
                    (id, &entry.runner, &mut entry.enc_cfg, eligible)
                }),
            );

            if can_spawn {
                let now = Instant::now();
                for (display_id, entry) in entries.iter_mut() {
                    let Some(pending) = entry.pending_sync.clone() else {
                        continue;
                    };
                    if (pending.codec == entry.requested_codec
                        && pending.prefer_hw == entry.prefer_hw
                        && !pending.requires_rebuild)
                        || entry.rebuild_retry_in_flight
                        || entry.next_rebuild_retry_at.is_some_and(|at| at > now)
                        || entry.cancel.is_cancelled()
                    {
                        continue;
                    }
                    let Some(runtime) = rebuild_runtime.clone() else {
                        continue;
                    };
                    let Some(peer) = retry_peer.clone() else {
                        continue;
                    };
                    if runtime.session_cancel.is_cancelled() {
                        continue;
                    }
                    let task_id = self.next_rebuild_task_id.fetch_add(1, Ordering::AcqRel);
                    entry.pending_sync = Some(pending.clone());
                    entry.active_rebuild_owner = Some(task_id);
                    entry.rebuild_retry_in_flight = true;
                    entry.next_rebuild_retry_at = None;
                    rebuild_jobs.push(SubordinateRebuildJob {
                        display_id: *display_id,
                        task_id,
                        previous_generation: entry.generation,
                        expected_config_generation: entry.config_generation,
                        pending,
                        runtime,
                        peer,
                        entry_cancel: entry.cancel.clone(),
                    });
                }
            }
            assignment
        };
        if let Some(peer) = peer {
            peer.apply_video_display_budget(&assignment);
        }
        rebuild_jobs
    }

    /// 启动单个有界后台重建；失败只在双代次仍匹配时记录退避，成功由公共提交函数重新激活副屏。
    pub(super) fn spawn_rebuild_retry(&self, job: SubordinateRebuildJob) {
        let map = self.clone();
        tokio::spawn(async move {
            let display_id = job.display_id;
            let task_id = job.task_id;
            let entry_cancel = job.entry_cancel.clone();
            let session_cancel = job.runtime.session_cancel.clone();
            let result = map.rebuild_and_replace(job).await;
            if let Err(err) = result {
                if entry_cancel.is_cancelled() || session_cancel.is_cancelled() {
                    map.clear_rebuild_owner(display_id, task_id);
                } else {
                    tracing::warn!(%err, display_id, "副屏后台重建失败，按退避等待下轮 rebalance");
                }
            }
        });
    }

    /// 兼容恢复、退订等无显式 peer 参数的入口，复用已绑定传输和最新真实主屏。
    pub(crate) fn rebalance(&self) {
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(Weak::upgrade);
        self.rebalance_inner(peer.as_deref(), None);
    }

    /// 绑定同一会话的直连桥，保证多屏共享传输路径。
    pub(crate) fn attach_webrtc_bridge_slot(
        &mut self,
        slot: Arc<Mutex<Option<nndesk_transport::WebRtcHostBridge>>>,
    ) {
        self.webrtc_bridge = slot;
    }

    /// 为主屏与各拆出副屏分别按 `display_id` 分配严格连续递增的 `frame_seq` 并零拷贝同步入队（优先走已升级的 WebRTC P2P）。
    pub(crate) fn send_sequenced_video_frame_owned(
        &self,
        peer: &IrohPeerTransport,
        mut header: nndesk_protocol::VideoFrameHeader,
        payload: Vec<u8>,
        runner_generation: u64,
    ) -> Result<(), AppError> {
        let runner_frame_seq = header.frame_seq;
        let display_id = header.display_id;
        if !self
            .cursor
            .accepts_video_frame(display_id, runner_generation)
        {
            return Ok(());
        }
        let maybe_bridge = self
            .webrtc_bridge
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut seqs = self
            .wire_seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self
            .cursor
            .accepts_video_frame(display_id, runner_generation)
        {
            return Ok(());
        }
        let is_lossless_still = (header.flags & nndesk_protocol::FrameFlags::LOSSLESS_STILL) != 0;
        if is_lossless_still {
            // 非参考无损静帧：不递增 `wire_seqs`、不推进光标迁移边界、不走 WebRTC 通道，
            // 使丢包/抢占时后续运动帧序号仍严格连续不触发误报缺口。
            if let Some(ref bridge) = maybe_bridge
                && bridge.should_hold_relay_video()
            {
                return Ok(());
            }
            let entry = seqs.entry(display_id).or_insert(1);
            header.frame_seq = *entry;
            drop(seqs);
            return peer.try_enqueue_video_frame_owned(header, payload, false);
        }
        if !self
            .cursor
            .prepare_wire_frame(display_id, runner_generation, runner_frame_seq)
        {
            return Ok(());
        }
        if let Some(ref bridge) = maybe_bridge
            && bridge.should_hold_relay_video()
        {
            self.cursor
                .cancel_wire_frame(display_id, runner_generation, runner_frame_seq);
            return Ok(());
        }
        let entry = seqs.entry(display_id).or_insert(1);
        header.frame_seq = *entry;
        *entry = entry.saturating_add(1);
        let wire_frame_seq = header.frame_seq;
        let send_result = match maybe_bridge.as_ref() {
            Some(bridge) => match bridge.try_send_video_frame(&header, &payload) {
                Ok(true) => Ok(()),
                Ok(false) => {
                    let is_keepalive =
                        (header.flags & nndesk_protocol::FrameFlags::STILL_KEEPALIVE) != 0;
                    peer.try_enqueue_video_frame_owned(header, payload, is_keepalive)
                }
                Err(err) => Err(err),
            },
            None => {
                let is_keepalive =
                    (header.flags & nndesk_protocol::FrameFlags::STILL_KEEPALIVE) != 0;
                peer.try_enqueue_video_frame_owned(header, payload, is_keepalive)
            }
        };
        if let Err(err) = send_result {
            *entry = wire_frame_seq;
            self.cursor
                .cancel_wire_frame(display_id, runner_generation, runner_frame_seq);
            return Err(err);
        }
        let outcome = self.cursor.on_wire_frame(
            display_id,
            runner_generation,
            runner_frame_seq,
            wire_frame_seq,
        );
        drop(seqs);
        if outcome.display_switched {
            drop(self.restart_primary_cursor_pump());
        }
        if outcome.needs_capture_reconcile {
            self.cursor.lock().pending_capture_reconcile = true;
            self.cursor.reconcile_notify.notify_one();
        }
        Ok(())
    }

    pub(crate) fn request_idr_for(&self, display_id: u16) -> bool {
        if let Some(entry) = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&display_id)
        {
            entry.runner.request_idr();
            true
        } else {
            false
        }
    }

    pub(crate) fn request_idr_all(&self) {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        for entry in guard.values() {
            entry.runner.request_idr();
        }
    }
}
