//! 被控端编排器对端握手锁及待确认虚拟屏挂载回滚器。
//!
//! @author kongweiguang

use super::{ActiveHostSession, HostSessionOrchestrator};
use crate::{error::AppError, executor::ShutdownDeadline, ports::media::VirtualDisplayHandle};
use nndesk_domain::{EndpointIdentity, SessionId};
use nndesk_protocol::{DisplayDescriptor, StreamNegotiation};
use std::sync::{Arc, Weak};

impl HostSessionOrchestrator {
    /// 获取或惰性创建按 `peer_id` 隔离的异步握手互斥锁，并自动回收已无活跃握手的弱引用条目。
    ///
    /// 设计原因：同一主控端并发重连时必须串行化完整握手至会话登记，确保后一条连接在鉴权后必然顶替前一条会话，
    /// 彻底根治双活跃视频会话与双编码泵竞态；采用 `Weak` 存储防止海量随机 `EndpointIdentity` 造成内存泄漏。
    pub(crate) fn peer_handshake_mutex(
        &self,
        peer_id: &EndpointIdentity,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self
            .peer_handshake_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.get(peer_id).and_then(Weak::upgrade) {
            return existing;
        }
        guard.retain(|_, weak| weak.strong_count() > 0);
        let mutex = Arc::new(tokio::sync::Mutex::new(()));
        guard.insert(peer_id.clone(), Arc::downgrade(&mutex));
        mutex
    }

    /// 撤权与准入串行，旧编号只映射同一对端及逻辑会话；记录限最近 4096 项。
    pub async fn revoke_standalone_session(&self, session_id: SessionId) -> Option<SessionId> {
        let _admission = self.admission.lock().await;
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let claim = state
            .sessions
            .get(&session_id)
            .map(|session| &session.record)
            .filter(|record| {
                record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
            })
            .map(|record| (record.peer_endpoint.clone(), record.logical_session_id))
            .or_else(|| {
                state
                    .replaced_app_sessions
                    .iter()
                    .find(|(id, _, _)| *id == session_id)
                    .map(|(_, peer, logical)| (peer.clone(), *logical))
            })?;
        let active = state
            .sessions
            .values()
            .find(|session| {
                session.record.connection_purpose
                    == crate::ports::transport::ConnectionPurpose::StandaloneApp
                    && session.record.peer_endpoint == claim.0
                    && session.record.logical_session_id == claim.1
            })
            .map(|session| session.record.session_id);
        if !state.revoked_app_claims.contains(&claim) {
            if state.revoked_app_claims.len() == 4096 {
                state.revoked_app_claims.pop_front();
            }
            state.revoked_app_claims.push_back(claim);
        }
        active
    }

    /// 断开并回收单个入站会话（被动断网/通道结束路径）：移出活跃表、按常驻开关策略处理虚拟屏，再有界关闭底层传输。
    pub async fn disconnect_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        self.disconnect_session_inner(session_id, reason, deadline, false)
            .await
    }

    /// 主动踢出先封禁单应用逻辑身份并定位最新连接，桌面则只强制卸载指定会话的虚拟屏。
    pub async fn revoke_session(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
    ) -> Result<bool, AppError> {
        let revoke = self.revoke_standalone_session(session_id);
        let target = tokio::time::timeout(deadline.remaining(), revoke)
            .await
            .map_err(|_| AppError::Timeout("等待交互会话撤权超时".into()))?
            .unwrap_or(session_id);
        self.disconnect_session_inner(target, reason, deadline, true)
            .await
    }

    /// 先在硬件锁内摘除会话并交接槽位，再无锁关闭传输；驱动失败也要关闭连接并优先反馈清理错误。
    async fn disconnect_session_inner(
        &self,
        session_id: SessionId,
        reason: &str,
        deadline: ShutdownDeadline,
        force_restore: bool,
    ) -> Result<bool, AppError> {
        let Some((session, restore)) = self.remove_session_and_restore(session_id, force_restore)
        else {
            return Ok(false);
        };
        let close = session.transport.close(reason, deadline.as_instant()).await;
        restore.and(close)?;
        Ok(true)
    }

    /// 按统一绝对截止时间关闭所有活跃入站连接，并无条件还原所有已激活虚拟显示器拓扑。
    pub async fn shutdown_all(&self, deadline: ShutdownDeadline) -> Result<(), AppError> {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            guard.slot_registry.clear_all();
            guard.retained_virtual_displays.clear();
            if !guard.last_physical_displays.is_empty() {
                guard.config.displays = guard.last_physical_displays.clone();
            } else {
                guard.config.displays.retain(|d| !d.is_virtual);
            }
            guard.bump_topology_generation_with_reset(true);
            guard.sessions.drain().map(|(_, value)| value).collect()
        };

        for mut session in drained {
            {
                let _vdd_guard = self
                    .virtual_display_op_lock
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(port) = self.virtual_display_port.as_deref() {
                    let _ = session.display_slots.restore_all_for_session(port);
                }
            }
            let _ = session
                .transport
                .close("host shutting down", deadline.as_instant())
                .await;
        }

        let restore_all_res = {
            let _vdd_guard = self
                .virtual_display_op_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.virtual_display_port
                .as_ref()
                .map_or(Ok(()), |port| port.restore_all())
        };
        restore_all_res?;
        Ok(())
    }
}

/// 挂载前一次临界区内读取的完整会话基线，供 `PendingDisplayAttach` 精确回滚原地改分辨率与新建挂载。
pub(super) struct DisplayAttachFullBaseline {
    pub(super) restore_active: Option<DisplayDescriptor>,
    pub(super) before: Vec<VirtualDisplayHandle>,
    pub(super) before_displays: Vec<DisplayDescriptor>,
    pub(super) restore_negotiated: StreamNegotiation,
}

/// 一次虚拟屏挂载或原地改分辨率尝试的状态记录：分别追踪拓扑可见、采集绑定与对端送达三态。
///
/// 设计原因：拓扑提交后 runner 绑定仍可能失败，而 runner 已绑定后广播暂时失败绝不能拆除仍在工作的屏幕；
/// 同时，原地改分辨率（`InPlaceResize`）超时只允许回切旧分辨率与会话状态，绝不得误走 `rollback_unbound_attachment`
/// 或 `rollback_unconfirmed_attachment` 卸载已有在线虚拟屏。
#[derive(Clone, Debug, Default)]
pub struct PendingDisplayAttach {
    before: Vec<VirtualDisplayHandle>,
    before_displays: Vec<DisplayDescriptor>,
    restore_active: Option<DisplayDescriptor>,
    restore_negotiated: Option<StreamNegotiation>,
    attachment: Option<VirtualDisplayHandle>,
    topology_generation: Option<u64>,
    op: Option<crate::host::display_slots::VirtualDisplayAttachOp>,
    topology_visible: bool,
    capture_bound: bool,
    peer_delivered: bool,
}

/// 原地改分辨率超时回滚所需的拓扑快照与句柄证据上下文。
pub struct InPlaceResizeRollback<'a> {
    pub session_id: SessionId,
    pub expected_topology_generation: Option<u64>,
    pub topology_visible: bool,
    pub previous: &'a VirtualDisplayHandle,
    pub current: &'a VirtualDisplayHandle,
    pub before_displays: &'a [DisplayDescriptor],
    pub restore_active: Option<&'a DisplayDescriptor>,
    pub restore_negotiated: Option<&'a StreamNegotiation>,
}

impl PendingDisplayAttach {
    /// 在同一次临界区内读取挂载前主流身份、协商参数、拓扑快照与已登记句柄，并初始化三态跟踪字段。
    pub fn begin(host: &HostSessionOrchestrator, session_id: SessionId) -> Self {
        match host.display_attach_full_baseline(session_id) {
            Some(base) => Self {
                before: base.before,
                before_displays: base.before_displays,
                restore_active: base.restore_active,
                restore_negotiated: Some(base.restore_negotiated),
                attachment: None,
                topology_generation: None,
                op: None,
                topology_visible: false,
                capture_bound: false,
                peer_delivered: false,
            },
            None => Self::default(),
        }
    }

    /// 记录当前尝试的精确虚拟屏句柄与其拓扑代际，供失败时拒绝迟到回滚。
    pub fn observe_attachment(&mut self, generation: u64, handle: VirtualDisplayHandle) {
        self.topology_generation = Some(generation);
        self.attachment = Some(handle);
    }

    /// 在控制消息完成驱动挂载/改分辨率后，记录本次明确的操作分类（`Create` / `Replace` / `InPlaceResize`）。
    pub fn observe_attached(&mut self, host: &HostSessionOrchestrator, session_id: SessionId) {
        self.op = host.take_last_virtual_display_attach_op(session_id);
    }

    /// 本次尝试是否走了原地改分辨率路径（用于指导轮询校验期望新分辨率并区分超时回滚策略）。
    pub fn is_in_place_resize(&self) -> bool {
        matches!(
            self.op,
            Some(crate::host::display_slots::VirtualDisplayAttachOp::InPlaceResize { .. })
        )
    }

    /// 记录拓扑可见性，单独保留其代际以支持可见但未绑定的屏幕定向回收或原地模式回切。
    pub fn observe_topology_visibility(&mut self, generation: Option<u64>) {
        if let Some(generation) = generation {
            self.topology_generation = Some(generation);
            self.topology_visible = true;
        }
    }

    /// 记录 runner 已成功确认绑定；此状态决定是否允许回滚本次新屏或原地改分辨率。
    pub fn observe_capture_binding(&mut self, bound: bool) {
        self.capture_bound |= bound;
    }

    /// 记录对端是否收到拓扑；送达失败不清除已经成功的采集绑定。
    pub fn observe_peer_delivery(&mut self, delivered: bool) {
        self.peer_delivered |= delivered;
    }

    /// 本次挂载是否已进入当前被控端拓扑。
    pub fn is_topology_visible(&self) -> bool {
        self.topology_visible
    }

    /// 本次屏幕是否已成功绑定采集 runner，可据此区分可见与可用。
    pub fn is_capture_bound(&self) -> bool {
        self.capture_bound
    }

    /// 对端是否至少收到一次本次挂载拓扑。
    pub fn is_peer_delivered(&self) -> bool {
        self.peer_delivered
    }

    /// 仅回滚尚未绑定采集 runner 的尝试：已绑定屏即使送达失败也保留；
    /// 原地改分辨率仅回切旧分辨率与会话状态且绝不拆屏；新建/替换才按代际与句柄定向回收。
    pub fn rollback(
        &self,
        host: &HostSessionOrchestrator,
        session_id: SessionId,
    ) -> Result<(), AppError> {
        if self.capture_bound {
            return Ok(());
        }
        if let Some(crate::host::display_slots::VirtualDisplayAttachOp::InPlaceResize {
            previous,
            current,
        }) = &self.op
        {
            return host.rollback_unconfirmed_in_place_resize(InPlaceResizeRollback {
                session_id,
                expected_topology_generation: self.topology_generation,
                topology_visible: self.topology_visible,
                previous,
                current,
                before_displays: &self.before_displays,
                restore_active: self.restore_active.as_ref(),
                restore_negotiated: self.restore_negotiated.as_ref(),
            });
        }
        if let (Some(handle), Some(generation)) = (&self.attachment, self.topology_generation) {
            host.rollback_unbound_attachment(
                session_id,
                generation,
                handle,
                self.restore_active.as_ref(),
            )?;
            return Ok(());
        }
        host.rollback_unconfirmed_attachment(session_id, &self.before, self.restore_active.as_ref())
    }
}
