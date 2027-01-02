//! SubordinateDisplayMap 主结构体定义与光标协调/切屏确认。
//!
//! @author kongweiguang

use super::*;


/// 单会话内按 `display_id` 去重托管的从属副屏 `HostMediaRunner` 映射表与按屏隔离的视频序号分配器。
#[derive(Clone)]
pub(crate) struct SubordinateDisplayMap {
    pub(super) inner: Arc<Mutex<HashMap<u16, SubordinateEntry>>>,
    pub(super) primary: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(super) cursor: HostCursorRegistry,
    pub(super) primary_cursor_cancel: Arc<Mutex<Option<CancellationToken>>>,
    pub(super) primary_cursor_session_cancel: Arc<Mutex<Option<CancellationToken>>>,
    pub(super) primary_runner_generation: Arc<AtomicU64>,
    pub(super) budget: Arc<nndesk_media::pipeline::stream_budget::StreamBudget>,
    pub(super) total: Arc<Mutex<EncoderConfig>>,
    pub(super) wire_seqs: Arc<Mutex<HashMap<u16, u64>>>,
    pub(super) webrtc_bridge: Arc<Mutex<Option<nndesk_transport::WebRtcHostBridge>>>,
    /// 最近一次 ABR 观测到的真实主屏；默认 0 仅用于尚未取得会话拓扑的启动过渡。
    pub(super) primary_display_id: Arc<Mutex<u16>>,
    /// 会话传输弱绑定，供没有 peer 参数的退订、拔屏及恢复路径同步同一权威快照。
    pub(super) peer: Arc<Mutex<Option<Weak<IrohPeerTransport>>>>,
    pub(super) rebuild_runtime: Arc<Mutex<Option<SubordinateRebuildRuntime>>>,
    pub(super) next_generation: Arc<AtomicU64>,
    pub(super) next_rebuild_task_id: Arc<AtomicU64>,
    /// 串行化“快照读取→权威预算发布”；锁序固定为 rebalance_lock → inner → budget。
    pub(super) rebalance_lock: Arc<Mutex<()>>,
    /// 双端是否同时协商 `FEAT_STILL_REFINEMENT`。
    pub(super) still_refinement_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// 运行期观察与退避钩子；默认 `None`，调用前必须克隆并释放锁。
    pub(super) runtime_hook: Arc<Mutex<Option<Arc<dyn SubordinateRuntimeHook>>>>,
}

impl SubordinateDisplayMap {
    /// 跨控制泵和 ABR 共享连接总量，避免按已分摊的主屏码率再次折半。
    /// 真实主屏初始为 0 仅覆盖拓扑尚未就绪的过渡；peer 使用弱绑定，避免与 IDR 回调形成引用环。
    pub(crate) fn new(
        primary: Arc<Mutex<Option<HostMediaRunner>>>,
        total: Arc<Mutex<EncoderConfig>>,
    ) -> Self {
        Self {
            budget: Arc::new(nndesk_media::pipeline::stream_budget::StreamBudget::new(
                Arc::clone(&primary),
                Arc::clone(&total),
            )),
            primary,
            cursor: HostCursorRegistry::default(),
            primary_cursor_cancel: Arc::new(Mutex::new(None)),
            primary_cursor_session_cancel: Arc::new(Mutex::new(None)),
            primary_runner_generation: Arc::new(AtomicU64::new(0)),
            total,
            inner: Arc::new(Mutex::new(HashMap::new())),
            wire_seqs: Arc::new(Mutex::new(HashMap::new())),
            webrtc_bridge: Arc::new(Mutex::new(None)),
            primary_display_id: Arc::new(Mutex::new(0)),
            peer: Arc::new(Mutex::new(None)),
            rebuild_runtime: Arc::new(Mutex::new(None)),
            next_generation: Arc::new(AtomicU64::new(1)),
            next_rebuild_task_id: Arc::new(AtomicU64::new(1)),
            rebalance_lock: Arc::new(Mutex::new(())),
            still_refinement_enabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            runtime_hook: Arc::new(Mutex::new(None)),
        }
    }

    /// 设置当前会话是否已双端协商启用 `FEAT_STILL_REFINEMENT`。
    pub(crate) fn set_still_refinement_enabled(&self, enabled: bool) {
        self.still_refinement_enabled
            .store(enabled, Ordering::Release);
    }

    /// 克隆可跨媒体重建与迟到 `PeerCapabilitiesExt` 实时同步的协商原子标志。
    pub(crate) fn still_refinement_enabled_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.still_refinement_enabled)
    }

    /// 返回共享的活跃编码器配置引用，供静止补帧探针实时读取目标码率。
    pub(crate) fn active_enc_cfg_arc(&self) -> Arc<Mutex<EncoderConfig>> {
        Arc::clone(&self.total)
    }

    /// 配置主屏光标首帧策略，返回应写入 HostMediaConfig 的计划采集形态。
    pub(crate) fn configure_primary_cursor(
        &self,
        config: PrimaryCursorConfig<'_>,
    ) -> CursorCaptureMode {
        self.cursor.configure_primary(config)
    }

    /// 登记副屏请求 Profile，返回首帧采集形态以及请求是否相对旧流发生变化。
    pub(crate) fn prepare_subordinate_cursor(
        &self,
        display_id: u16,
        requested_mode: CursorMode,
        backend_label: &str,
    ) -> (CursorCaptureMode, bool) {
        self.cursor
            .prepare_display(display_id, requested_mode, backend_label)
    }

    /// 查询副屏是否已活跃，重复订阅时需要原地应用新的光标 Profile。
    pub(crate) fn contains_subordinate(&self, display_id: u16) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&display_id)
    }

    /// 返回主屏最近确认的真实采集形态，供编码器重建保持光标配置。
    pub(crate) fn primary_cursor_capture_mode(&self) -> CursorCaptureMode {
        self.cursor
            .primary_display_id()
            .map_or(CursorCaptureMode::Excluded, |display_id| {
                self.cursor.actual_capture_mode(display_id)
            })
    }

    /// 只读判断光标 Profile 是否变化，热重配失败时不修改注册表。
    pub(crate) fn cursor_requested_mode_changed(&self, mode: CursorMode) -> bool {
        self.cursor.requested_mode_changed(mode)
    }

    /// 检查目标主屏当前是否允许安装替换运行器；供 Profile 提交前失败快返。
    pub(crate) fn can_attach_primary_runner(&self, target_display_id: u16) -> bool {
        self.cursor.can_attach_primary_runner(target_display_id)
    }

    /// 暴露同源注册表句柄给共享隐私/捕获策略重试工作线程。
    pub(crate) fn cursor_registry(&self) -> HostCursorRegistry {
        self.cursor.clone()
    }

    /// 为副屏订阅事务创建临时登记守卫，失败或取消时只回收未挂载项。
    pub(crate) fn provisional_cursor_guard(&self, display_id: u16) -> ProvisionalCursorGuard {
        ProvisionalCursorGuard::new(self.cursor.clone(), display_id)
    }

    /// 为成功的组合重建计算首帧光标形态，不提前提交请求状态。
    pub(crate) fn plan_primary_cursor_mode_for(&self, mode: CursorMode) -> CursorCaptureMode {
        self.cursor
            .primary_display_id()
            .map_or(CursorCaptureMode::Excluded, |display_id| {
                self.cursor.plan_capture_mode_for(display_id, mode)
            })
    }

    /// 将主会话 Profile 的光标模式传播到主屏和全部副屏。
    pub(crate) fn set_cursor_requested_mode(&self, mode: CursorMode) -> bool {
        self.cursor.set_requested_mode(mode)
    }

    /// 更新物理隐私状态，返回是否需要重新规划主副屏采集形态。
    pub(crate) fn set_cursor_privacy_active(&self, active: bool) -> bool {
        self.cursor.set_privacy_active(active)
    }

    /// 绑定会话唯一有界发布器，主屏、副屏和迟到能力补发共享同一条 FIFO。
    pub(crate) fn attach_cursor_publisher(&self, publisher: CursorPublisher) {
        self.cursor.attach_publisher(publisher);
    }

    /// 处理首次或迟到的对端能力声明，并立即补发所有流的当前呈现与快照。
    pub(crate) fn handle_peer_capabilities(&self, feature_bits: u64) {
        self.set_still_refinement_enabled(
            (feature_bits & nndesk_protocol::FEAT_STILL_REFINEMENT) != 0,
        );
        let _ = self
            .cursor
            .set_peer_supports_cursor_presentation(peer_supports_cursor_presentation(feature_bits));
    }

    /// 按替换运行器的显式目标显示器接入真实边界订阅，并返回视频桥必须携带的代次；
    /// 待确认切屏必须转移给新代次而不能回落读取旧主屏绑定。
    pub(crate) fn attach_primary_runner(
        &self,
        runner: &HostMediaRunner,
        target_display_id: u16,
    ) -> Option<u64> {
        let generation = self
            .primary_runner_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        let attached = self.cursor.attach_primary_runner_with_generation(
            target_display_id,
            generation,
            runner_cursor_snapshot(runner),
        );
        if attached {
            Some(generation)
        } else {
            let _ = self.primary_runner_generation.compare_exchange(
                generation,
                generation.saturating_sub(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            None
        }
    }

    /// 与控制上下文共享当前主屏 generation，恢复、视频和光标回调使用同一 fenced ID。
    pub(crate) fn primary_runner_generation_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.primary_runner_generation)
    }

    /// 重启主屏边界泵并取消旧泵，编码器重建和确认切屏不会留下旧消费者。
    pub(crate) fn spawn_primary_cursor_pump(
        &self,
        cancel: &CancellationToken,
    ) -> Option<JoinHandle<()>> {
        *self
            .primary_cursor_session_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(cancel.clone());
        self.restart_primary_cursor_pump()
    }

    /// 使用会话取消令牌重建主屏泵；确认切屏的首个真实帧可在此处直接调用。
    pub(super) fn restart_primary_cursor_pump(&self) -> Option<JoinHandle<()>> {
        let display_id = self.cursor.primary_display_id()?;
        let session_cancel = self
            .primary_cursor_session_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        let pump_cancel = session_cancel.child_token();
        let previous = self
            .primary_cursor_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(pump_cancel.clone());
        if let Some(previous) = previous {
            previous.cancel();
        }
        self.cursor.spawn_pump(display_id, pump_cancel)
    }

    /// 在视频注册屏障放行前迁移副屏邮箱，并绑定条目自身的 runner generation。
    pub(crate) fn attach_subordinate_runner(
        &self,
        display_id: u16,
        generation: u64,
        snapshot: CursorRunnerSnapshot,
    ) -> bool {
        self.cursor
            .attach_runner_with_generation(display_id, generation, snapshot)
    }

    /// 为已提交副屏启动按显示器隔离的边界感知邮箱泵。
    pub(crate) fn spawn_subordinate_cursor_pump(
        &self,
        display_id: u16,
        cancel: CancellationToken,
    ) -> Option<JoinHandle<()>> {
        self.cursor.spawn_pump(display_id, cancel)
    }

    /// 在阻塞线程内串行执行有界运行器指令，成功等待边界 watch，失败诚实重发布旧形态。
    pub(crate) async fn apply_cursor_capture_modes(&self) {
        let map = self.clone();
        let _ = tokio::task::spawn_blocking(move || map.apply_cursor_capture_modes_blocking())
            .await
            .unwrap_or_default();
    }

    /// 周期恢复同时核对真实采集屏与光标路由；待切目标或已安装路由偏离时触发重新确认。
    pub(crate) fn primary_cursor_route_needs_recovery(&self, target_display_id: u16) -> bool {
        self.cursor
            .primary_cursor_route_needs_recovery(target_display_id)
    }

    /// 微秒级主屏锁内复制独立命令句柄，释放轴槽锁后再执行最长 2000ms 的阻塞确认。
    pub(crate) fn reconcile_primary_cursor_capture(&self) {
        if !self.cursor.has_pending_capture_reconcile() {
            return;
        }
        let handle = {
            let guard = self.primary.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().map(HostMediaRunner::cursor_command_handle)
        };
        let Some(handle) = handle else {
            return;
        };
        let Some(display_id) = self.cursor.primary_display_id() else {
            return;
        };
        let Some(generation) = self.cursor.runner_generation(display_id) else {
            return;
        };
        let _ = self.cursor.reconcile_primary_capture_with(
            display_id,
            generation,
            handle.runner_id(),
            &handle,
        );
    }

    /// 短锁快照主屏与全部副屏命令句柄，立即释放运行器/映射锁后再逐流校验并阻塞应用。
    pub(crate) fn reconcile_all_cursor_captures(&self) {
        if !self.cursor.has_pending_capture_reconcile() {
            return;
        }
        self.reconcile_primary_cursor_capture();
        let handles: Vec<(u16, u64, HostCursorCommandHandle)> = {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .iter()
                .map(|(display_id, entry)| {
                    (
                        *display_id,
                        entry.generation,
                        entry.runner.cursor_command_handle(),
                    )
                })
                .collect()
        };
        for (display_id, generation, handle) in handles {
            if !self.cursor.has_pending_capture_reconcile() {
                break;
            }
            let _ = self.cursor.reconcile_primary_capture_with(
                display_id,
                generation,
                handle.runner_id(),
                &handle,
            );
        }
    }

    /// 将全量栅栏重放整体移出 Tokio 工作线程，供初始化和媒体重建路径等待。
    pub(crate) async fn reconcile_cursor_capture_modes(&self) {
        let map = self.clone();
        let _ = tokio::task::spawn_blocking(move || map.reconcile_all_cursor_captures()).await;
    }

    /// 主副屏命令均携带当前 generation，过期 runner 的迟到回复不得推进协商状态。
    pub(super) fn apply_cursor_capture_modes_blocking(&self) -> Vec<ControlMessage> {
        self.reconcile_all_cursor_captures();
        Vec::new()
    }

    /// 组合重建失败后只恢复请求 Profile；线缆重发布由已恢复协商之后的统一入口执行。
    pub(crate) fn rollback_cursor_requested_mode(&self, mode: CursorMode) {
        self.cursor.set_requested_mode(mode);
    }

    /// 返回未被会话发布器直接入队的重发布消息，生产路径通常已通过有界 FIFO 完成发送。
    pub(crate) fn reannounce_cursor_presentations(&self) -> Vec<ControlMessage> {
        self.cursor.reannounce_all()
    }

    /// 在阻塞线程确认真实显示身份，随后暂存新绑定并取消旧泵；首个目标帧负责原子安装。
    /// `expected_recovery_generation` 为 `Some(gen)` 时用于自动 ABR 纠偏切屏围栏，
    /// 代次变化会在底层 `select_display` 执行前直接返回 `AppError::Conflict`。
    pub(super) fn confirm_primary_display_switch_blocking(
        &self,
        display_id: u16,
        backend_label: &str,
        expected_recovery_generation: Option<u64>,
    ) -> Result<u16, AppError> {
        let guard = self.primary.lock().unwrap_or_else(|p| p.into_inner());
        let runner = guard
            .as_ref()
            .ok_or_else(|| AppError::InvalidState("主屏运行器尚未就绪，无法确认切屏".to_owned()))?;
        let previous_display = self
            .cursor
            .primary_display_id()
            .ok_or_else(|| AppError::InvalidState("主屏光标绑定尚未就绪".to_owned()))?;
        let generation = self
            .cursor
            .runner_generation(previous_display)
            .ok_or_else(|| AppError::InvalidState("主屏 runner generation 尚未就绪".to_owned()))?;
        let actual = match expected_recovery_generation {
            Some(expected_gen) => {
                runner.switch_display_confirmed_if_recovery_gen(display_id, expected_gen)?
            }
            None => runner.switch_display_confirmed(display_id)?,
        };
        if !self.cursor.prepare_primary_display_switch(
            actual,
            backend_label,
            generation,
            runner_cursor_snapshot(runner),
        ) {
            return Err(AppError::Conflict("切屏时主屏 runner 已被替换".to_owned()));
        }
        if let Some(previous) = self
            .primary_cursor_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            previous.cancel();
        }
        runner.request_idr();
        Ok(actual)
    }

    /// 显式与拓扑驱动切屏共用同一确认、取消旧泵和绑定暂存事务（不带恢复代次围栏）。
    pub(crate) async fn confirm_primary_display_switch(
        &self,
        display_id: u16,
        backend_label: &str,
    ) -> Result<u16, AppError> {
        self.confirm_primary_display_switch_with_recovery_fence(display_id, backend_label, None)
            .await
    }

    /// 带可选运行期显示恢复代次围栏的确认切屏入口；自动 ABR 纠偏传入 `Some(observed_gen)`，
    /// 防止并发恢复重编号后误将旧数字 ID 下发到底层采集器。
    pub(crate) async fn confirm_primary_display_switch_with_recovery_fence(
        &self,
        display_id: u16,
        backend_label: &str,
        expected_recovery_generation: Option<u64>,
    ) -> Result<u16, AppError> {
        let map = self.clone();
        let backend_label = backend_label.to_owned();
        tokio::task::spawn_blocking(move || {
            map.confirm_primary_display_switch_blocking(
                display_id,
                &backend_label,
                expected_recovery_generation,
            )
        })
        .await
        .map_err(|err| AppError::Internal(format!("确认切屏任务失败：{err}")))?
    }

    /// 在运行期透明恢复产生合法重编号后，仅当主屏运行器实例与真实采集 ID 匹配时
    /// 原子暂存新的光标绑定并请求 IDR，使 `primary_cursor_route_needs_recovery(recovered_display_id)`
    /// 立即转为 `false`，并在下一真实编码帧安装新 Scope。
    pub(crate) fn reconcile_primary_display_after_runtime_recovery(
        &self,
        recovered_display_id: u16,
        expected_runner_instance_id: u64,
        backend_label: &str,
    ) -> bool {
        let guard = self.primary.lock().unwrap_or_else(|p| p.into_inner());
        let Some(runner) = guard.as_ref() else {
            return false;
        };
        if runner.instance_id() != expected_runner_instance_id
            || runner.active_display_id() != recovered_display_id
        {
            return false;
        }
        let Some(previous_display) = self.cursor.primary_display_id() else {
            return false;
        };
        let Some(generation) = self.cursor.runner_generation(previous_display) else {
            return false;
        };
        if !self.cursor.prepare_primary_display_switch(
            recovered_display_id,
            backend_label,
            generation,
            runner_cursor_snapshot(runner),
        ) {
            return false;
        }
        if let Some(previous) = self
            .primary_cursor_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            previous.cancel();
        }
        runner.request_idr();
        true
    }

}
