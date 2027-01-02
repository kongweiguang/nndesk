//! 窗口回调只投递用户意图，由单写者校验连接和窗口代次。
//! @author kongweiguang

use super::input_hub::{CloseKind, CoalescedWheel, StandaloneInputHub, is_release_input};
use nndesk_proto::RemoteAppWindowCommand;
use nndesk_proto::{QuickLaunchApp, SessionId};
use nndesk_ui::{AppWindowInputEvent, AppWindowQualityPreset, StandaloneAppWindowBridge};
use std::sync::Arc;
use tokio::sync::mpsc::{Sender, error::TrySendError};

/// 输入所有权身份独立于视频 Ticket；普通 Catalog→Bound 重绑期间可以没有新 Ticket。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InputContinuity {
    pub connection_generation: u64,
    pub window_id: u64,
    pub input_epoch: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Ticket {
    pub connection_generation: u64,
    pub window_id: u64,
    pub generation: u64,
    pub stream_slot: Option<u16>,
    pub input_epoch: u64,
}

pub(crate) enum Intent {
    Launch(QuickLaunchApp),
    Input {
        shell: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        event: AppWindowInputEvent,
        /// 粘贴触发键：串行写者必须先在同一控制流上完成剪贴板抢同步，再发送本次输入。
        pre_paste: bool,
    },
    Command(SessionId, Option<Ticket>, RemoteAppWindowCommand),
    RequestIdr(SessionId, Option<Ticket>),
    Quality(SessionId, AppWindowQualityPreset),
    Clipboard(bool),
    Reconnect(SessionId),
    Relaunch(SessionId),
    Select(SessionId, Option<u64>, u64),
    Cancel(SessionId),
    Detach(SessionId),
}

pub(crate) struct Bridge {
    pub shell_id: SessionId,
    pub sender: Sender<Intent>,
    pub input_hub: Arc<StandaloneInputHub>,
    pub ticket: Option<Ticket>,
    pub continuity: Option<InputContinuity>,
    pub candidate_request: Option<u64>,
}

impl Bridge {
    /// 回调只持有发送端（兼容无合并中心的单元测试构造入口）。
    #[cfg(test)]
    pub fn new(
        shell_id: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        candidate_request: Option<u64>,
        sender: Sender<Intent>,
    ) -> Arc<Self> {
        Self::with_input_hub(
            shell_id,
            ticket,
            continuity,
            candidate_request,
            sender,
            Arc::new(StandaloneInputHub::default()),
        )
    }

    /// 绑定共享高频输入合并槽与严格有界生命周期兜底队列。
    pub fn with_input_hub(
        shell_id: SessionId,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        candidate_request: Option<u64>,
        sender: Sender<Intent>,
        input_hub: Arc<StandaloneInputHub>,
    ) -> Arc<Self> {
        Arc::new(Self {
            shell_id,
            ticket,
            continuity,
            candidate_request,
            sender,
            input_hub,
        })
    }

    /// 为同一存活窗口更新票据/连续性/候选请求，保留共享合并中心。
    pub fn rebind(
        &self,
        ticket: Option<Ticket>,
        continuity: Option<InputContinuity>,
        candidate_request: Option<u64>,
    ) -> Arc<Self> {
        Arc::new(Self {
            shell_id: self.shell_id,
            ticket,
            continuity,
            candidate_request,
            sender: self.sender.clone(),
            input_hub: Arc::clone(&self.input_hub),
        })
    }
}

impl StandaloneAppWindowBridge for Bridge {
    /// 高频 `Pointer`/`Wheel` 走按壳合并最新槽隔离可靠通道；
    /// 释放类输入遇队满时原子锁存 `release_all_needed`，确保远端按键永不卡死。
    fn send_input(&self, event: AppWindowInputEvent) {
        match event {
            AppWindowInputEvent::Pointer { pos } => {
                self.input_hub
                    .push_pointer(self.shell_id, self.ticket, self.continuity, pos);
                return;
            }
            AppWindowInputEvent::Wheel {
                pos,
                delta_x,
                delta_y,
                high_resolution,
            } => {
                self.input_hub.push_wheel(
                    self.shell_id,
                    CoalescedWheel {
                        ticket: self.ticket,
                        continuity: self.continuity,
                        pos,
                        delta_x,
                        delta_y,
                        high_resolution,
                    },
                );
                return;
            }
            _ => {}
        }
        let is_release = is_release_input(&event);
        let pre_paste = is_paste_input(&event);
        if matches!(
            self.sender.try_send(Intent::Input {
                shell: self.shell_id,
                ticket: self.ticket,
                continuity: self.continuity,
                pre_paste,
                event,
            }),
            Err(TrySendError::Full(_))
        ) && is_release
        {
            self.input_hub
                .latch_release_all(self.shell_id, self.ticket, self.continuity);
        }
    }
    /// 预览尺寸允许在拥塞时丢弃；最终提交（`commit: true`）遇队满自动转入按壳有界保底队列。
    fn request_resize(&self, width: u32, height: u32, commit: bool) {
        if matches!(
            self.sender.try_send(Intent::Command(
                self.shell_id,
                self.ticket,
                RemoteAppWindowCommand::Resize {
                    width,
                    height,
                    commit,
                },
            )),
            Err(TrySendError::Full(_))
        ) && commit
        {
            self.input_hub
                .enqueue_committed_resize(self.shell_id, self.ticket, width, height);
        }
    }
    /// 焦点请求在宿主验证窗口归属后才允许激活。
    fn request_focus(&self) {
        let _ = self.sender.try_send(Intent::Command(
            self.shell_id,
            self.ticket,
            RemoteAppWindowCommand::Focus,
        ));
    }
    /// 首帧重试只请求当前绑定关键帧，不触发激活或换代。
    fn request_keyframe(&self) {
        let _ = self
            .sender
            .try_send(Intent::RequestIdr(self.shell_id, self.ticket));
    }
    /// 最小化恢复与原始尺寸恢复使用不同协议命令。
    fn request_restore_window(&self) {
        let _ = self.sender.try_send(Intent::Command(
            self.shell_id,
            self.ticket,
            RemoteAppWindowCommand::Restore,
        ));
    }
    /// 原始位置由宿主账本持有，客户端不自行猜测坐标。
    fn request_restore_original_bounds(&self) {
        let _ = self.sender.try_send(Intent::Command(
            self.shell_id,
            self.ticket,
            RemoteAppWindowCommand::RestoreOriginalBounds,
        ));
    }
    /// 画质策略在会话层统一修改，避免多个窗口分别创建连接。
    fn set_quality_preset(&self, preset: AppWindowQualityPreset) {
        let _ = self.sender.try_send(Intent::Quality(self.shell_id, preset));
    }
    /// 剪贴板开关为设备连接级共享状态。
    fn set_clipboard_enabled(&self, enabled: bool) {
        let _ = self.sender.try_send(Intent::Clipboard(enabled));
    }
    /// 用户显式重试也通过单写者串行，主队列满时转入按壳有界生命周期队列确保必达。
    fn reconnect(&self) {
        if matches!(
            self.sender.try_send(Intent::Reconnect(self.shell_id)),
            Err(TrySendError::Full(_))
        ) {
            self.input_hub.enqueue_reconnect(self.shell_id);
        }
    }
    /// 明确的重新打开操作允许按普通启动流程执行，遇队满转入生命周期兜底队列。
    fn relaunch(&self) {
        if matches!(
            self.sender.try_send(Intent::Relaunch(self.shell_id)),
            Err(TrySendError::Full(_))
        ) {
            self.input_hub.enqueue_relaunch(self.shell_id);
        }
    }
    /// 候选编号只在本次连接有效，主队列满时转入兜底队列确保用户选窗不丢失。
    fn select_candidate(&self, window_id: u64) {
        if matches!(
            self.sender.try_send(Intent::Select(
                self.shell_id,
                self.candidate_request,
                window_id,
            )),
            Err(TrySendError::Full(_))
        ) {
            self.input_hub
                .enqueue_select(self.shell_id, self.candidate_request, window_id);
        }
    }
    /// 取消只撤销请求，不能终止远端已经创建的进程；遇队满必达关闭兜底队列防止泄漏。
    fn cancel_launch(&self) {
        if matches!(
            self.sender.try_send(Intent::Cancel(self.shell_id)),
            Err(TrySendError::Full(_))
        ) {
            self.input_hub
                .enqueue_close(self.shell_id, CloseKind::Cancel);
        }
    }
    /// 用户关闭只解绑窗口，并在最后一个壳释放时回收连接；遇队满必达关闭兜底队列。
    fn detach_and_close(&self) {
        if matches!(
            self.sender.try_send(Intent::Detach(self.shell_id)),
            Err(TrySendError::Full(_))
        ) {
            self.input_hub
                .enqueue_close(self.shell_id, CloseKind::Detach);
        }
    }
    /// 返回 GUI 线程正在派发的键盘消息的物理键位。
    fn physical_key_hid(&self) -> Option<u16> {
        crate::win_key_message::current_physical_key_hid()
    }

    /// 读取本机系统滚轮倍率（Windows 经 250ms 线程级 TTL 缓存，兼顾 `WM_SETTINGCHANGE` 同步与热路径零系统调用）。
    fn wheel_system_scroll_scale(&self) -> nndesk_ui::WheelSystemScrollScale {
        crate::session_bridge::cached_local_wheel_system_scroll_scale()
    }
}

/// 判断单应用输入是否为粘贴组合键按下（`Ctrl+V` / `Cmd+V`），与桌面钩子保持同一识别口径。
///
/// 设计原因：RemoteApp 的钩子与 GPUI 两条路径都经此处入队，集中识别才能保证两者行为一致。
pub(crate) fn is_paste_input(event: &AppWindowInputEvent) -> bool {
    const HID_KEY_V: u16 = 0x19;
    matches!(
        event,
        AppWindowInputEvent::Key {
            hid_usage: Some(hid),
            state: nndesk_proto::KeyState::Pressed,
            modifiers,
            ..
        } if *hid == HID_KEY_V
            && (modifiers.contains(nndesk_proto::ModifierFlags::CTRL)
                || modifiers.contains(nndesk_proto::ModifierFlags::META))
    )
}

/// 枚举逐项转换，避免意外将释放事件映射成普通按键。
pub(crate) fn wire_input(event: AppWindowInputEvent) -> nndesk_proto::AppWindowInputEvent {
    use nndesk_proto::AppWindowInputEvent as Wire;
    match event {
        AppWindowInputEvent::Pointer { pos } => Wire::Pointer { pos },
        AppWindowInputEvent::Button { pos, button, state } => Wire::Button { pos, button, state },
        AppWindowInputEvent::Wheel {
            pos,
            delta_x,
            delta_y,
            high_resolution,
        } => Wire::Wheel {
            pos,
            delta_x,
            delta_y,
            high_resolution,
        },
        AppWindowInputEvent::Key {
            scancode,
            hid_usage,
            state,
            modifiers,
        } => Wire::Key {
            scancode,
            hid_usage,
            state,
            modifiers,
        },
        AppWindowInputEvent::Text { text } => Wire::Text { text },
        AppWindowInputEvent::ReleaseAllModifiers => Wire::ReleaseAll,
    }
}
