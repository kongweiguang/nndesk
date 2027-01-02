//! 主控端「使用安全中转连接」（`SetForceRelay`）会话级操作（纯寻址决策已下沉至 `nndesk-client-runtime`）。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

pub use nndesk_client_runtime::force_relay::{
    FORCE_RELAY_UNAVAILABLE_REASON, ForceRelayResolution, HomeRelayProvider,
    apply_force_relay_to_target, force_relay_requires_rebind, resolve_force_relay,
};
use nndesk_session_core::{AppError, ShutdownDeadline};

use crate::viewer_session::LiveViewerSession;

impl LiveViewerSession {
    /// 失败仅交付给同一代会话一次，避免下一次重连重复弹窗。
    pub fn take_force_relay_error(&self) -> Option<String> {
        self.force_relay_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .filter(|(generation, _)| *generation == self.orchestrator.snapshot().generation)
            .map(|(_, message)| message)
    }

    /// 同步预检强制中转是否可用：目标与本机均无中继时返回中文原因，
    /// 供会话桥在派发异步任务前直接向 UI 报错，绝不出现「开关显示已开启、实际仍直连」。
    pub fn precheck_force_relay(&self, enabled: bool) -> Result<(), String> {
        if !enabled {
            return Ok(());
        }
        let target_relay = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .target
            .relay_url
            .clone();
        let resolution = resolve_force_relay(
            true,
            target_relay.as_deref(),
            self.local_home_relay().as_deref(),
        );
        if resolution.has_relay() {
            Ok(())
        } else {
            Err(FORCE_RELAY_UNAVAILABLE_REASON.to_owned())
        }
    }

    /// 仅针对本次会话开启或关闭强制安全中转（Relay）路径：下发 `SetForceRelay` 并在需要切换底层传输路径时平滑重连。
    pub async fn apply_force_relay(self: &Arc<Self>, enabled: bool) -> Result<(), AppError> {
        let _guard = self.force_relay_lock.lock().await;
        let previous = self.force_relay.swap(enabled, Ordering::AcqRel);
        let result = async {
            self.orchestrator.set_force_relay(enabled).await?;
            self.precheck_force_relay(enabled)
                .map_err(AppError::InvalidState)?;
            if let Some(peer) = self.active_transport()
                && force_relay_requires_rebind(
                    enabled,
                    self.active_transport_forced_relay.load(Ordering::Acquire),
                    peer.stats().path_kind,
                )
            {
                self.reconnect_and_restart(
                    if enabled {
                        "切换至强制安全中转路径"
                    } else {
                        "恢复 P2P 直连优先路径"
                    },
                    ShutdownDeadline::from_timeout(Duration::from_secs(10)),
                )
                .await?;
            }
            Ok(())
        }
        .await;
        if let Err(err) = &result {
            self.force_relay.store(previous, Ordering::Release);
            if let Err(rollback) = self.orchestrator.set_force_relay(previous).await {
                tracing::warn!(%rollback, "恢复中继策略失败");
            }
            *self
                .force_relay_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some((
                self.orchestrator.snapshot().generation,
                format!("切换安全中转失败：{err}"),
            ));
        }
        self.notify_all_session_windows();
        result
    }
}
