//! 无头被控端单入站会话运行句柄（`RunningHostSession`）与有界优雅回收实现（拆离自 `session_pumps.rs`）。
//!
//! 设计约束：
//! - 确保单会话断开、重连顶替或宿主机整体关闭时，同步撤回会话级虚拟文件剪贴板挂载与授权货架，
//!   释放修饰键、还原默认麦克风与系统安全控制，并按 `ShutdownDeadline` 回收主/副屏媒体线程与后台任务。
//!
//! @author kongweiguang

use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AudioEndpointPort, ShutdownDeadline,
    ports::{
        media::{AudioPlayer, InputInjector},
        system::HostPowerControlPort,
    },
    tools::VirtualClipboardShelf,
};
use nndesk_domain::{AccessMode, SessionId};
use nndesk_media::HostMediaRunner;
use nndesk_transport::IrohPeerTransport;
use tokio::{
    sync::{Mutex as AsyncMutex, Notify},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

use super::subordinate::SubordinateDisplayMap;
use crate::{
    host_ext_handlers::WebRtcSessionSlot,
    session_control::{SessionControlState, restore_system_control_bounded},
    session_vclip_bridge::HostVirtualClipboardMount,
};

/// 记录单会话最近一次成功发布的 `PeerCapabilitiesExt` 完整状态指纹。
///
/// 设计原因与约束：
/// - 同时包含动态视频能力位、`hw_encode` 与 `capture_backend`，确保热重建变更任一字段
///   均能经由同一串行发布任务去重或补发，避免旧快照晚于新状态覆盖远端。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublishedPeerCapabilitiesState {
    pub video_caps_bits: u64,
    pub hw_encode: bool,
    pub capture_backend: &'static str,
}

const CAPABILITY_PUBLISH_RETRY_DELAY: Duration = Duration::from_millis(250);

/// 串行且合并地向单个桌面视频会话发布最新的动态视频能力扩展消息。
///
/// 设计原因与约束：
/// - 同一会话全生命周期内仅允许本任务发送能力更新与重通告，消除异步发送乱序覆盖（旧 HEVC 晚于新 H.264 抵达）；
/// - 每次发送前重新读取实时 `(host_capabilities, hw_encode, capture_backend)`，并在成功后继续检查并发漂移以自动合并中间状态；
/// - 发送失败后保留 dirty 状态并以有界间隔重试，取消令牌可打断退避或发送，停机不受重试拖延；
/// - `force_publish` 支持在状态指纹未变化时仍强制重发（如热重建完成或对端请求能力回复）。
pub async fn run_video_capabilities_publisher<ReadState, SendMsg, SendFut>(
    notify: Arc<Notify>,
    force_publish: Arc<AtomicBool>,
    published_state: Arc<Mutex<Option<PublishedPeerCapabilitiesState>>>,
    cancel: CancellationToken,
    mut read_state: ReadState,
    mut send_msg: SendMsg,
) where
    ReadState: FnMut() -> (nndesk_protocol::CodecCapabilities, bool, &'static str),
    SendMsg: FnMut(nndesk_protocol::CodecCapabilities, bool, &'static str) -> SendFut,
    SendFut: Future<Output = bool>,
{
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = notify.notified() => {}
        }
        while !cancel.is_cancelled() {
            let (host_caps, hw_encode, capture_backend) = read_state();
            let target = PublishedPeerCapabilitiesState {
                video_caps_bits: nndesk_protocol::encode_host_video_capability_bits(&host_caps),
                hw_encode,
                capture_backend,
            };
            let forced = force_publish.swap(false, Ordering::AcqRel);
            let already_published = published_state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_some_and(|prev| *prev == target);
            if !forced && already_published {
                break;
            }
            let sent = tokio::select! {
                _ = cancel.cancelled() => return,
                ok = send_msg(host_caps, hw_encode, capture_backend) => ok,
            };
            if !sent {
                force_publish.store(true, Ordering::Release);
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(CAPABILITY_PUBLISH_RETRY_DELAY) => {}
                }
                continue;
            }
            *published_state.lock().unwrap_or_else(|p| p.into_inner()) = Some(target);
        }
    }
}

/// 单个入站会话运行句柄。
pub struct RunningHostSession {
    pub(super) app: Option<super::app::AppPump>,
    pub(super) session_id: SessionId,
    pub(crate) interactive: bool,
    pub(super) video_free: bool,
    pub(super) peer: Arc<IrohPeerTransport>,
    pub(super) webrtc_slot: WebRtcSessionSlot,
    pub(super) granted_mode: AccessMode,
    pub(super) published_video_caps_state: Arc<Mutex<Option<PublishedPeerCapabilitiesState>>>,
    pub(super) video_caps_notify: Option<Arc<Notify>>,
    pub(super) cancel: CancellationToken,
    pub(super) reclaim_notify: CancellationToken,
    pub(super) media_runner: Arc<Mutex<Option<HostMediaRunner>>>,
    pub(super) subordinate_runners: SubordinateDisplayMap,
    pub(super) injector: Arc<Mutex<Box<dyn InputInjector>>>,
    pub(super) system_control: Arc<dyn HostPowerControlPort>,
    pub(super) audio_endpoint: Option<Arc<dyn AudioEndpointPort>>,
    pub(super) control_state: Arc<SessionControlState>,
    pub(super) virtual_clip_shelf: Arc<VirtualClipboardShelf>,
    pub(super) vclip_mount: Arc<HostVirtualClipboardMount>,
    pub(super) mic_passthrough_enabled: Arc<AtomicBool>,
    pub(super) voice_intercom_enabled: Arc<AtomicBool>,
    pub(super) mic_player: Arc<Mutex<Option<Box<dyn AudioPlayer>>>>,
    pub(super) voice_op_lock: Arc<AsyncMutex<()>>,
    pub(super) tasks: Vec<JoinHandle<()>>,
}

impl RunningHostSession {
    /// 返回当前运行会话的唯一会话 ID。
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 返回当前会话绑定的底层 `IrohPeerTransport` 句柄。
    pub fn peer(&self) -> &Arc<IrohPeerTransport> {
        &self.peer
    }

    /// 返回本会话的子取消令牌副本。
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// 返回控制泵完成有序清理（释放超级屏并按 `handled_closing` 恢复账本/显示）后才触发的回收通知令牌。
    pub fn reclaim_token(&self) -> CancellationToken {
        self.reclaim_notify.clone()
    }

    /// 返回本会话是否已进入取消态。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// 判断是否为持有桌面采集管线（需串行通过 `desktop_media_gate`）的桌面视频会话。
    ///
    /// 设计约束：独立应用泵与免视频轻量工具会话不走桌面 DXGI/SCK 输出复制，不纳入互斥门。
    pub(crate) fn is_desktop_video_session(&self) -> bool {
        self.app.is_none() && !self.video_free
    }

    /// 返回活跃桌面视频会话的 `PeerCapabilitiesExt` 串行发布唤醒句柄；免视频、独立应用或已取消会话返回 `None`。
    pub(crate) fn video_caps_notify(&self) -> Option<Arc<Notify>> {
        if self.app.is_some() || self.video_free || self.is_cancelled() {
            return None;
        }
        self.video_caps_notify.clone()
    }

    /// 若插入 `active_sessions` 前宿主动态视频能力位已变更（或初始发送未确认），返回待唤醒的串行发布句柄。
    pub(crate) fn video_caps_notify_if_stale(&self, current_bits: u64) -> Option<Arc<Notify>> {
        let notify = self.video_caps_notify()?;
        let stale = self
            .published_video_caps_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_none_or(|state| state.video_caps_bits != current_bits);
        stale.then_some(notify)
    }

    /// 按绝对截止时间执行正常退出的全量资源与系统状态有界回收。
    pub async fn shutdown(self, deadline: ShutdownDeadline) {
        self.shutdown_inner(deadline, true).await;
    }

    /// 同对端重连顶替旧会话时回收旧管线：保留视口账本交由新会话继承，避免闪退还原窗口。
    pub async fn shutdown_for_reconnect(self, deadline: ShutdownDeadline) {
        self.control_state
            .viewport_fit_touched
            .store(false, Ordering::SeqCst);
        self.shutdown_inner(deadline, false).await;
    }

    /// 供宿主 `Drop` 在同步上下文中快速终止单会话：
    /// 取消全部子令牌并 `abort()` 全部后台任务（严禁调用 `block_on` / `block_in_place`），
    /// 随后析构字段时由 `HostMediaRunner::drop` 回收底层采集/编码线程。
    pub(crate) fn cancel_and_abort_for_drop(self) {
        self.cancel.cancel();
        self.reclaim_notify.cancel();
        self.webrtc_slot.shutdown();
        for handle in self.tasks {
            handle.abort();
        }
    }

    /// 统一回收逻辑：撤回虚拟剪贴板挂载与货架、清理语音与输入修饰键、按 `active_client_exit` 恢复系统控制并关闭媒体与任务。
    async fn shutdown_inner(self, deadline: ShutdownDeadline, active_client_exit: bool) {
        self.cancel.cancel();
        self.reclaim_notify.cancel();
        if let Some(app) = self.app {
            if tokio::time::timeout(deadline.remaining(), app.shutdown())
                .await
                .is_err()
            {
                tracing::error!("独立应用泵关闭超过截止时间");
            }
            self.vclip_mount.withdraw();
            let _ = self.virtual_clip_shelf.clear_and_withdraw();
            self.webrtc_slot.shutdown();
            for mut task in self.tasks {
                if tokio::time::timeout(deadline.remaining(), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                }
            }
            return;
        }
        self.vclip_mount.withdraw();
        let _ = self.virtual_clip_shelf.clear_and_withdraw();
        self.webrtc_slot.shutdown();
        let voice_wait = deadline.remaining().min(Duration::from_secs(2));
        let _voice_guard = if voice_wait.is_zero() {
            None
        } else {
            tokio::time::timeout(voice_wait, self.voice_op_lock.lock())
                .await
                .ok()
        };
        self.mic_passthrough_enabled.store(false, Ordering::SeqCst);
        self.voice_intercom_enabled.store(false, Ordering::SeqCst);
        *self.mic_player.lock().unwrap_or_else(|p| p.into_inner()) = None;
        if let Some(ref ep) = self.audio_endpoint {
            let _ = ep.restore_original_default_mic();
        }
        drop(_voice_guard);
        if self.granted_mode == AccessMode::FullControl {
            let _ = self
                .injector
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release_all_modifiers();
            restore_system_control_bounded(
                self.system_control.clone(),
                Arc::clone(&self.control_state),
                active_client_exit,
            )
            .await;
        }
        self.subordinate_runners.shutdown_all(deadline).await;
        let runner = self
            .media_runner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut runner) = runner {
            let remaining = deadline.remaining();
            let stop_task = tokio::task::spawn_blocking(move || {
                let _ = runner.shutdown(deadline);
            });
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, stop_task).await;
            }
        }
        for mut handle in self.tasks {
            let grace = deadline.remaining().min(Duration::from_millis(250));
            if !grace.is_zero() && tokio::time::timeout(grace, &mut handle).await.is_ok() {
                continue;
            }
            handle.abort();
            let remaining = deadline.remaining();
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }
    }
}
