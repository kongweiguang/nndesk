//! `DesktopSessionBridge` 装配逻辑：FIFO 可靠输入泵、鼠标合并泵、钩子与锁鼠回调挂载。
//! @author kongweiguang

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use crossbeam_channel::Sender;
use nndesk_application::ReliableInputEvent;
use nndesk_domain::AccessMode;
use nndesk_ui::UiAppBridge;
use tokio::sync::mpsc;
use tracing::warn;

use super::{
    CoalescedMouseEvent, CursorRuntimeOverride, DesktopSessionBridge, HookModifierPolicySnapshot,
    MouseMoveCoalescer, NativeCursorVisibilityState, ReliableInputQueueItem,
    ReliableInputSequenceGate,
    cursor_runtime::{
        ProductionNativeCursorRuntime, register_production_cursor_binding,
        shared_native_cursor_restore_coordinator,
    },
    hook_policy::session_modifier_policy,
};
use crate::{
    desktop_prefs::DesktopPrefsManager,
    port_forward_runtime::PortForwardRuntime,
    runtime::WindowCommand,
    transfer_manager::TransferManager,
    viewer_session::LiveViewerSession,
    win_cursor_lock::new_pointer_lock_handle_with_callback,
    win_key_hook::{
        HookLocalAction, KeyboardCaptureMode, prepare_hook_event_for_policy,
        register_keyboard_capture_hook,
    },
};

const RELIABLE_INPUT_QUEUE_CAPACITY: usize = 512;

/// `DesktopSessionBridge::build_with_spec` 构造参数包，消除长位置参数列表。
pub(super) struct SessionBridgeBuildSpec {
    pub(super) session: Arc<LiveViewerSession>,
    pub(super) secondary_display_id: Option<u16>,
    pub(super) window_cmd_tx: Option<Sender<WindowCommand>>,
    pub(super) transfer_manager: Option<Arc<TransferManager>>,
    pub(super) port_forward_runtime: Option<Arc<PortForwardRuntime>>,
    pub(super) ui_bridge: Option<Arc<dyn UiAppBridge>>,
    pub(super) prefs: Option<Arc<DesktopPrefsManager>>,
    pub(super) cursor_runtime: Option<CursorRuntimeOverride>,
}

impl DesktopSessionBridge {
    /// 所有生产构造器共用的默认装配路径，显式排除测试运行时覆盖。
    pub(super) fn build(
        session: Arc<LiveViewerSession>,
        secondary_display_id: Option<u16>,
        window_cmd_tx: Option<Sender<WindowCommand>>,
        transfer_manager: Option<Arc<TransferManager>>,
        port_forward_runtime: Option<Arc<PortForwardRuntime>>,
        ui_bridge: Option<Arc<dyn UiAppBridge>>,
        prefs: Option<Arc<DesktopPrefsManager>>,
    ) -> Arc<Self> {
        Self::build_with_spec(SessionBridgeBuildSpec {
            session,
            secondary_display_id,
            window_cmd_tx,
            transfer_manager,
            port_forward_runtime,
            ui_bridge,
            prefs,
            cursor_runtime: None,
        })
    }

    /// 装配命令桥接；仅测试覆盖可替换光标运行时，其余输入、窗口和会话逻辑完全共用。
    pub(super) fn build_with_spec(spec: SessionBridgeBuildSpec) -> Arc<Self> {
        let SessionBridgeBuildSpec {
            session,
            secondary_display_id,
            window_cmd_tx,
            transfer_manager,
            port_forward_runtime,
            ui_bridge,
            prefs,
            cursor_runtime,
        } = spec;
        let (tx, mut rx) = mpsc::channel::<ReliableInputQueueItem>(RELIABLE_INPUT_QUEUE_CAPACITY);
        let pending_release_all = Arc::new(AtomicBool::new(false));
        let input_sequence = Arc::new(ReliableInputSequenceGate::new());
        let bridge_slot: Arc<OnceLock<Weak<DesktopSessionBridge>>> = Arc::new(OnceLock::new());
        let orch = Arc::clone(&session.orchestrator);
        let release_flag = Arc::clone(&pending_release_all);
        let sequence_for_pump = Arc::clone(&input_sequence);
        let bridge_slot_for_pump = Arc::clone(&bridge_slot);
        session.runtime.spawn(async move {
            let mut deferred: VecDeque<ReliableInputQueueItem> = VecDeque::new();
            loop {
                let item = match deferred.pop_front() {
                    Some(item) => item,
                    None => match rx.recv().await {
                        Some(item) => item,
                        None => break,
                    },
                };
                let latest = sequence_for_pump.snapshot_epoch();
                let barrier = sequence_for_pump.take_barrier();
                if barrier.is_some() || item.epoch() < latest {
                    // 满溢屏障：丢弃所有旧 epoch 入队事件，保留新 epoch 事件待屏障后执行，
                    // 避免陈旧按住事件在释放屏障后重建卡键。
                    while let Ok(next) = rx.try_recv() {
                        if next.epoch() >= latest {
                            deferred.push_back(next);
                        }
                    }
                    let _ = orch.release_all_modifiers().await;
                    release_flag.store(false, Ordering::Release);
                    if item.epoch() < latest {
                        continue;
                    }
                }
                if item.epoch() < sequence_for_pump.snapshot_epoch() {
                    continue;
                }
                match item {
                    ReliableInputQueueItem::Input {
                        event, pre_paste, ..
                    } => {
                        if pre_paste
                            && let Some(bridge) = bridge_slot_for_pump.get().and_then(Weak::upgrade)
                        {
                            // 在 FIFO 泵内直接 `.await` 完成抢同步：同一绝对截止时间覆盖读取与入队，
                            // 超时后的后台读取不再有任何机会晚于 `V Pressed` 写入控制流。
                            bridge.paste_sync_now().await;
                        }
                        if let Err(err) = orch.send_reliable_input(event).await {
                            warn!("串行 FIFO 泵发送可靠输入事件失败：{err}");
                        }
                    }
                    ReliableInputQueueItem::ReleaseAllModifiers { .. } => {
                        release_flag.store(false, Ordering::Release);
                        let _ = orch.release_all_modifiers().await;
                    }
                }
                if release_flag.swap(false, Ordering::AcqRel) {
                    let _ = orch.release_all_modifiers().await;
                }
            }
            if sequence_for_pump.barrier_pending() || release_flag.swap(false, Ordering::AcqRel) {
                let _ = orch.release_all_modifiers().await;
            }
        });

        let mouse_coalescer = Arc::new(MouseMoveCoalescer::new());
        let coalescer_for_pump = Arc::clone(&mouse_coalescer);
        let mouse_orch = Arc::clone(&session.orchestrator);
        session.runtime.spawn(async move {
            while let Some((item, _drain_guard)) = coalescer_for_pump.recv_guarded().await {
                let seq = mouse_orch.next_mouse_seq();
                match item {
                    CoalescedMouseEvent::Absolute {
                        display_id,
                        x_norm,
                        y_norm,
                    } => {
                        let _ = mouse_orch
                            .send_mouse_move_with_seq(seq, display_id, x_norm, y_norm)
                            .await;
                    }
                    CoalescedMouseEvent::Relative { dx, dy } => {
                        let _ = mouse_orch.send_mouse_relative_with_seq(seq, dx, dy).await;
                    }
                }
            }
        });

        let hook_input_tx = tx.clone();
        let sess_for_hook = Arc::clone(&session);
        let sequence_for_hook = Arc::clone(&input_sequence);
        // 建桥即写入一次策略：UI 首次快照同步前钩子捕获的按键也不能绕过 `Ctrl↔Command` 映射。
        let hook_modifier_policy = Arc::new(HookModifierPolicySnapshot::new(
            session_modifier_policy(&session),
        ));
        let policy_for_hook = Arc::clone(&hook_modifier_policy);
        let hook_sender: Arc<dyn Fn(ReliableInputEvent) + Send + Sync> = Arc::new(move |ev| {
            sess_for_hook.record_user_interaction();
            // 钩子线程零阻塞：策略来自 GPUI 侧维护的单字节快照，只做一次原子读，
            // 且改写与粘贴判定共用同一份策略，杜绝 `Ctrl↔Command` 切换瞬间的判定错位。
            let (event, pre_paste) = prepare_hook_event_for_policy(ev, policy_for_hook.load());
            // 粘贴触发键与事件本身合并成单个 FIFO 项：不再有两次 `try_send` 与跨 epoch 拆分风险。
            let mut item = ReliableInputQueueItem::Input {
                pre_paste,
                event,
                epoch: sequence_for_hook.snapshot_epoch(),
            };
            let mut attempts = 0;
            loop {
                match hook_input_tx.try_send(item) {
                    Ok(()) => break,
                    Err(mpsc::error::TrySendError::Full(returned)) => {
                        // 钩子回调绝不阻塞：推进 epoch 登记屏障，让泵丢弃旧序列并强制全释放后重试一次。
                        let epoch = sequence_for_hook.mark_overflow();
                        item = match returned {
                            ReliableInputQueueItem::Input {
                                event, pre_paste, ..
                            } => ReliableInputQueueItem::Input {
                                event,
                                pre_paste,
                                epoch,
                            },
                            other => other,
                        };
                        attempts += 1;
                        if attempts > 1 {
                            break;
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });
        let hook_window_tx = window_cmd_tx.clone();
        let hook_session_id = session.session_id();
        let hook_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync> =
            Arc::new(move |action| {
                let Some(tx) = &hook_window_tx else {
                    return;
                };
                let action = match action {
                    HookLocalAction::LocalShortcut(action) => action,
                    HookLocalAction::ToggleAppMenu
                    | HookLocalAction::DetachWindow
                    | HookLocalAction::ToggleAppFullscreen => return,
                };
                let _ = tx.send(WindowCommand::SessionLocalShortcut {
                    session_id: hook_session_id,
                    secondary_display_id,
                    action,
                });
            });
        let keyboard_hook = register_keyboard_capture_hook(
            session.session_id(),
            KeyboardCaptureMode::Desktop,
            hook_sender,
            hook_local_action,
        );

        let raw_mouse_coalescer = Arc::clone(&mouse_coalescer);
        let sess_for_raw = Arc::clone(&session);
        let pointer_lock = new_pointer_lock_handle_with_callback(Arc::new(move |dx, dy| {
            if sess_for_raw.snapshot().access_mode != AccessMode::FullControl {
                return;
            }
            sess_for_raw.record_user_interaction();
            let direct_peer = sess_for_raw.direct_mouse_transport();
            let seq = sess_for_raw.orchestrator.next_mouse_seq();
            raw_mouse_coalescer.send_or_coalesce_relative(direct_peer.as_deref(), seq, dx, dy);
        }));

        let initial_ack_seq = session.latest_system_control_ack_seq();
        let initial_security_feedback_seq = session.latest_security_feedback_seq();
        // 生产路径登记真实 OS 运行环境；测试覆盖则共用调用方提供的独立协调器。
        let native_cursor_visibility = match cursor_runtime {
            Some((runtime, coordinator)) => {
                NativeCursorVisibilityState::with_coordinator(runtime, coordinator)
            }
            None => {
                register_production_cursor_binding(&window_cmd_tx, &session.runtime);
                NativeCursorVisibilityState::with_coordinator(
                    Arc::new(ProductionNativeCursorRuntime),
                    shared_native_cursor_restore_coordinator(),
                )
            }
        };
        let bridge = Arc::new(Self {
            session,
            secondary_display_id,
            window_cmd_tx,
            transfer_manager,
            port_forward_runtime,
            ui_bridge,
            prefs,
            window_target: Mutex::new(None),
            reliable_input_tx: tx,
            input_sequence,
            mouse_coalescer,
            pending_release_all,
            pending_pre_paste: AtomicBool::new(false),
            hook_generation: AtomicU64::new(1),
            hook_modifier_policy,
            keyboard_hook,
            pointer_lock,
            native_cursor_visibility,
            local_display_probed: AtomicBool::new(false),
            last_seen_ack_seq: AtomicU64::new(initial_ack_seq),
            last_seen_tracked_ack_seq: AtomicU64::new(initial_ack_seq),
            last_seen_security_feedback_seq: AtomicU64::new(initial_security_feedback_seq),
            reconnect_error: Arc::new(Mutex::new(None)),
        });
        let _ = bridge_slot.set(Arc::downgrade(&bridge));
        bridge
    }
}
