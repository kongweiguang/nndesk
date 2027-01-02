//! 单应用连接只持有一套剪贴板资源。
//! @author kongweiguang

mod poll;
use self::poll::{ClipboardPollArgs, paste_sync_with_clipboard, spawn_poll};

use crate::{
    runtime::DesktopRuntime, viewer_pumps::LatestClipboardWriter,
    virtual_clip_bridge::DesktopVirtualClipboardMount,
};
use nndesk_application::{
    ControlMessage,
    ports::{system::ClipboardPort, transport::PeerTransport},
    tools::VirtualClipboardShelf,
};
use nndesk_protocol::FEAT_BIDIR_VIRTUAL_FILE_TREE;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

struct ActiveClipboard {
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    writer: LatestClipboardWriter,
    shelf: Arc<VirtualClipboardShelf>,
    /// 出站去重代次：远端覆写本机剪贴板后作废旧摘要，否则 `A → B → A` 的第二次 `A` 会被静默丢弃。
    outbound: nndesk_infrastructure::ClipboardOutboundGuard,
}

pub(crate) struct StandaloneClipboard {
    runtime: Arc<DesktopRuntime>,
    transport: Arc<dyn PeerTransport>,
    enabled: AtomicBool,
    features: Arc<AtomicU64>,
    /// 当前会话最近一次成功向对端供给文件时的剪贴板序列号（`0` 表示无活跃文件供给序列）。
    /// 用于拦截混合格式剪贴板（`CF_HDROP + CF_UNICODETEXT`）在粘贴前抢同步时重发同序列文本。
    last_offered_file_seq: Arc<AtomicU64>,
    /// 粘贴前抢同步与剪贴板文件供给发送的会话级异步仲裁锁，防止读取期间并发发出的文件挂载被误撤销。
    clipboard_send_arbiter: Arc<tokio::sync::Mutex<()>>,
    cancel: CancellationToken,
    active: Mutex<Option<ActiveClipboard>>,
    retired: Mutex<Vec<JoinHandle<()>>>,
    mount: DesktopVirtualClipboardMount,
}

impl StandaloneClipboard {
    /// 按连接隔离资源，避免撤销其他会话的文件挂载。
    pub(crate) fn start(
        runtime: Arc<DesktopRuntime>,
        transport: Arc<dyn PeerTransport>,
        enabled: bool,
        cancel: CancellationToken,
    ) -> Self {
        let this = Self {
            runtime,
            transport,
            enabled: AtomicBool::new(false),
            features: Arc::new(AtomicU64::new(0)),
            last_offered_file_seq: Arc::new(AtomicU64::new(0)),
            clipboard_send_arbiter: Arc::new(tokio::sync::Mutex::new(())),
            cancel,
            active: Mutex::new(None),
            retired: Mutex::new(Vec::new()),
            mount: DesktopVirtualClipboardMount::new(),
        };
        this.set_enabled(enabled);
        this
    }

    /// 控制消息由会话泵独占读取，此处只消费已分发的剪贴板消息。
    pub(crate) fn handle_control(&self, message: &ControlMessage) {
        if let ControlMessage::PeerCapabilitiesExt { feature_bits, .. } = message {
            self.features.store(*feature_bits, Ordering::Release);
            return;
        }
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !self.enabled.load(Ordering::Acquire) || self.cancel.is_cancelled() {
            return;
        }
        match message {
            ControlMessage::ClipboardUpdate(payload) => {
                self.mount.withdraw();
                if let Some(ActiveClipboard {
                    writer, outbound, ..
                }) = active.as_ref()
                {
                    outbound.invalidate();
                    writer.submit(payload.clone());
                }
            }
            ControlMessage::ClipboardVirtualFilesOffer {
                withdrawn, entries, ..
            } if self.features.load(Ordering::Acquire) & FEAT_BIDIR_VIRTUAL_FILE_TREE != 0 => {
                if *withdrawn || entries.is_empty() {
                    self.mount.withdraw();
                } else {
                    let weak = Arc::downgrade(&self.transport);
                    self.mount.mount_tree(
                        self.runtime.runtime_handle.clone(),
                        Arc::new(move || weak.upgrade()),
                        entries,
                        Some(self.runtime.clipboard.clone()),
                    );
                }
            }
            _ => {}
        }
    }

    /// 每次启用使用新的取消令牌，旧请求不能继续读取已撤回的文件。
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.retired
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .retain(|task| !task.is_finished());
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if enabled == self.enabled.load(Ordering::Acquire) {
            return;
        }
        self.enabled.store(enabled, Ordering::Release);
        if let Some(ActiveClipboard {
            cancel,
            tasks,
            shelf,
            ..
        }) = active.take()
        {
            cancel.cancel();
            shelf.clear_and_withdraw();
            self.retired
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .extend(tasks);
        }
        self.last_offered_file_seq.store(0, Ordering::Release);
        self.mount.withdraw();
        if !enabled || self.cancel.is_cancelled() {
            return;
        }
        let token = self.cancel.child_token();
        let shelf = Arc::new(VirtualClipboardShelf::new());
        let _entered = self.runtime.runtime_handle.enter();
        let writer = LatestClipboardWriter::default();
        let clip: Arc<dyn ClipboardPort> = self.runtime.clipboard.clone();
        let write = writer.spawn_worker(clip, token.clone());
        let bulk = crate::virtual_clip_bridge::spawn_viewer_virtual_file_bulk_rx_task(
            self.transport.clone(),
            self.runtime.file_transfer.clone(),
            shelf.clone(),
            token.clone(),
        );
        let outbound = nndesk_infrastructure::ClipboardOutboundGuard::new();
        let poll = spawn_poll(ClipboardPollArgs {
            clipboard: self.runtime.clipboard.clone(),
            transport: self.transport.clone(),
            shelf: shelf.clone(),
            features: self.features.clone(),
            last_offered_file_seq: self.last_offered_file_seq.clone(),
            clipboard_send_arbiter: self.clipboard_send_arbiter.clone(),
            outbound: outbound.clone(),
            cancel: token.clone(),
        });
        *active = Some(ActiveClipboard {
            cancel: token,
            tasks: vec![write, bulk, poll],
            writer,
            shelf,
            outbound,
        });
    }

    /// 粘贴前抢同步：远程应用路径必须先把最新剪贴板送入控制流，再发送 `AppWindowInput`。
    ///
    /// 设计原因：宿主只能在“已经收到 `ClipboardUpdate`”时等待写入落盘；按键先到的语序里宿主
    /// 无任何待写内容可等，于是必然粘贴旧内容。这里在串行写者（actor）内直接完成抢同步，
    /// 保证两条消息在同一条控制流上严格先后。
    pub(crate) async fn paste_sync(&self, cancel: &CancellationToken) {
        if !self.enabled.load(Ordering::Acquire)
            || self.cancel.is_cancelled()
            || cancel.is_cancelled()
        {
            return;
        }
        paste_sync_with_clipboard(
            &self.runtime.clipboard,
            &self.transport,
            &self.last_offered_file_seq,
            &self.clipboard_send_arbiter,
            cancel,
        )
        .await;
    }

    /// 先撤销权限和系统挂载，再在统一期限内回收任务，避免末窗关闭被单个任务拖住。
    pub(crate) async fn shutdown(&mut self) {
        self.set_enabled(false);
        let tasks = std::mem::take(
            &mut *self
                .retired
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        for mut task in tasks {
            match tokio::time::timeout_at(deadline, &mut task).await {
                Ok(Err(error)) => tracing::warn!(%error, "剪贴板任务退出异常"),
                Err(_) => {
                    task.abort();
                    tracing::warn!("剪贴板任务退出超时，已取消");
                }
                Ok(Ok(())) => {}
            }
        }
    }
}

impl Drop for StandaloneClipboard {
    /// 异常退出同样撤销本连接的授权，不能依赖调用者总能完成异步回收。
    fn drop(&mut self) {
        self.set_enabled(false);
    }
}

/// 同时限制写入时间并响应启用周期取消；单次可恢复失败只记录告警并让调用方继续轮询。
async fn send_clipboard_control(
    transport: &Arc<dyn PeerTransport>,
    message: &ControlMessage,
    cancel: &CancellationToken,
) -> bool {
    let (outcome, error) =
        nndesk_application::deliver_clipboard_control(transport.as_ref(), cancel, message).await;
    if let Some(error) = error {
        tracing::warn!(%error, "单应用剪贴板发送失败，保留轮询等待下一拍重试");
    }
    outcome == nndesk_application::ClipboardDelivery::Sent
}

#[cfg(test)]
#[path = "../../../tests/suites/standalone_clipboard.rs"]
mod tests;
