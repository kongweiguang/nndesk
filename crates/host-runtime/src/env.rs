//! 被控端统一运行时环境抽象与跨会话并发守卫。
//!
//! 设计约束：
//! - 通过 `HostEnvironment`、`SessionPowerGuard`、`VirtualClipboardMount` 等极简边界隔离
//!   「桌面内嵌被控端（`EmbeddedDesktopEnv`）」与「无头系统服务（`HeadlessServiceEnv`）」；
//! - 统一持有 `DesktopMediaGate`，强制桌面 DXGI/SCK 采集管线按「旧采集线程彻底 join 释放
//!   → 新采集线程启动」严格串行化，根治 `DXGI 0x80070057` 竞态（B07）；
//! - 统一提供 `StartingPeerGuard` RAII 守卫，保证入站握手在插入 `active_sessions` 前被取消
//!   或出错时必清理 `starting_peers`，杜绝幽灵占位泄漏。
//!
//! @author kongweiguang

use std::{collections::HashSet, future::Future, path::PathBuf, pin::Pin, sync::Arc};

use nndesk_domain::SessionId;
use parking_lot::Mutex as FastMutex;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// 桌面采集管线串行互斥门：保证旧会话采集句柄释放完毕后，新桌面采集才允许创建。
#[derive(Clone, Default)]
pub struct DesktopMediaGate {
    inner: Arc<AsyncMutex<()>>,
}

impl DesktopMediaGate {
    /// 创建一个新的桌面采集串行互斥门。
    pub fn new() -> Self {
        Self::default()
    }

    /// 异步获取独占串行门禁，并在守卫析构前阻止其他桌面视频会话并发拆建硬件采集器。
    pub async fn acquire(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.inner).lock_owned().await
    }
}

/// `starting_peers` 入站建泵占位集合的 RAII 守卫。
///
/// 设计原因：握手被取消、鉴权拒绝或提前 return 时若漏删 `starting_peers` 条目，
/// 后续连接与活跃会话统计会长期卡死；通过 `Drop` 自动移除保证所有退出路径无泄漏。
pub struct StartingPeerGuard {
    peers: Arc<FastMutex<HashSet<SessionId>>>,
    session_id: SessionId,
    armed: bool,
}

impl StartingPeerGuard {
    /// 将 `session_id` 登记到 `starting_peers` 并返回自动清理守卫。
    pub fn insert(peers: Arc<FastMutex<HashSet<SessionId>>>, session_id: SessionId) -> Self {
        peers.lock().insert(session_id);
        Self {
            peers,
            session_id,
            armed: true,
        }
    }

    /// 仅在会话已正式写入 `active_sessions` 并从 `starting_peers` 原子摘除后调用，解除析构清理。
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartingPeerGuard {
    fn drop(&mut self) {
        if self.armed {
            self.peers.lock().remove(&self.session_id);
        }
    }
}

/// 单会话虚拟剪贴板挂载句柄的最小统一抽象。
///
/// 设计原因：无头服务使用 `session_vclip_bridge`，桌面端使用 `DesktopVirtualClipboardMount`；
/// 两者在停机路径上的唯一共同契约是幂等撤回挂载。
pub trait VirtualClipboardMount: Send + Sync {
    /// 幂等撤回当前会话向操作系统发布的虚拟剪贴板供给。
    fn withdraw(&self);
}

/// 空虚拟剪贴板挂载实现，供无 GUI/单元测试与默认场景复用。
pub struct NoopVirtualClipboardMount;

impl VirtualClipboardMount for NoopVirtualClipboardMount {
    fn withdraw(&self) {}
}

/// 单会话电源/隐私/视口自适应守卫的最小统一抽象。
pub trait SessionPowerGuard: Send + Sync {
    /// 同对端重连顶替旧会话时抑制视口恢复，避免窗口闪烁还原。
    fn suppress_viewport_restore_for_reconnect(&self);

    /// 标记本会话已改动远端活动窗口视口，正常断开时需要尝试恢复。
    fn mark_viewport_fit_touched(&self);

    /// 异步有界恢复会话持有的隐私屏、输入锁与活动窗口视口账本。
    fn restore_bounded<'a>(
        &'a self,
        active_client_exit: bool,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// 运行期宿主形态分类（桌面内嵌 vs 无头系统服务）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostRuntimeKind {
    EmbeddedDesktop,
    HeadlessService,
}

/// 统一被控端运行时环境边界，隔离桌面内嵌与无头服务在身份/目录/IPC/权限上的差异。
pub trait HostEnvironment: Send + Sync + 'static {
    /// 返回当前运行环境类型。
    fn kind(&self) -> HostRuntimeKind;

    /// 返回当前进程是否运行于系统特权服务令牌（如 Windows `LocalSystem`）下。
    fn is_system_service(&self) -> bool;

    /// 返回用于文件安全边界隔离的显式配置根目录（若已指定）。
    fn explicit_config_root(&self) -> Option<&PathBuf>;

    /// 返回当前默认接收文件下载目录。
    fn download_dir(&self) -> PathBuf;
}

/// 桌面内嵌被控端运行环境。
#[derive(Debug, Clone)]
pub struct EmbeddedDesktopEnv {
    config_root: Option<PathBuf>,
    download_dir: PathBuf,
}

impl EmbeddedDesktopEnv {
    /// 构造桌面内嵌被控端环境描述。
    pub fn new(config_root: Option<PathBuf>, download_dir: PathBuf) -> Self {
        Self {
            config_root,
            download_dir,
        }
    }
}

impl HostEnvironment for EmbeddedDesktopEnv {
    fn kind(&self) -> HostRuntimeKind {
        HostRuntimeKind::EmbeddedDesktop
    }

    fn is_system_service(&self) -> bool {
        false
    }

    fn explicit_config_root(&self) -> Option<&PathBuf> {
        self.config_root.as_ref()
    }

    fn download_dir(&self) -> PathBuf {
        self.download_dir.clone()
    }
}

/// 无头守护进程 / Windows Session-0 系统服务运行环境。
#[derive(Debug, Clone)]
pub struct HeadlessServiceEnv {
    config_root: Option<PathBuf>,
    download_dir: PathBuf,
    is_system_service: bool,
}

impl HeadlessServiceEnv {
    /// 构造无头服务被控端环境描述。
    pub fn new(
        config_root: Option<PathBuf>,
        download_dir: PathBuf,
        is_system_service: bool,
    ) -> Self {
        Self {
            config_root,
            download_dir,
            is_system_service,
        }
    }
}

impl HostEnvironment for HeadlessServiceEnv {
    fn kind(&self) -> HostRuntimeKind {
        HostRuntimeKind::HeadlessService
    }

    fn is_system_service(&self) -> bool {
        self.is_system_service
    }

    fn explicit_config_root(&self) -> Option<&PathBuf> {
        self.config_root.as_ref()
    }

    fn download_dir(&self) -> PathBuf {
        self.download_dir.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starting_peer_guard_cleans_up_on_drop_unless_disarmed() {
        let peers = Arc::new(FastMutex::new(HashSet::new()));
        let sid_cancelled = SessionId::new();
        {
            let _guard = StartingPeerGuard::insert(Arc::clone(&peers), sid_cancelled);
            assert!(peers.lock().contains(&sid_cancelled));
        }
        assert!(!peers.lock().contains(&sid_cancelled));

        let sid_committed = SessionId::new();
        {
            let mut guard = StartingPeerGuard::insert(Arc::clone(&peers), sid_committed);
            guard.disarm();
        }
        assert!(peers.lock().contains(&sid_committed));
    }

    #[tokio::test]
    async fn desktop_media_gate_serializes_teardown_before_startup() {
        let gate = DesktopMediaGate::new();
        let events = Arc::new(FastMutex::new(Vec::<&'static str>::new()));

        let g1 = gate.acquire().await;
        let gate2 = gate.clone();
        let events2 = Arc::clone(&events);
        let startup = tokio::spawn(async move {
            let _g2 = gate2.acquire().await;
            events2.lock().push("startup_acquired");
        });

        tokio::task::yield_now().await;
        events.lock().push("teardown_done");
        drop(g1);

        startup.await.ok();
        assert_eq!(*events.lock(), vec!["teardown_done", "startup_acquired"]);
    }
}
