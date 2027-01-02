//! 独立应用单路有界激活控制器：每次本地显式操作只发起一次系统前台尝试并等待确认。
//!
//! 设计原因：将 Win32 调用与时钟注入隔离，既避免焦点抢占循环，也能确定性地回归成功、
//! 拒绝、超时、目标覆盖与旧代次失效边界。
//!
//! @author kongweiguang

use nndesk_proto::AppWindowPauseReason as Pause;
use nndesk_session_core::host::standalone_app::WindowSession;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// 单次显式激活的确认截止时间，超时后只发软提示且保持视频流存活。
pub(crate) const ACTIVATION_CONFIRM_TIMEOUT: Duration = Duration::from_millis(500);

static NEXT_ACTIVATION_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// 进程级单调激活请求编号；共享结果/取消表按此编号隔离，跨会话不得复用。
pub(crate) fn next_request_id() -> u64 {
    NEXT_ACTIVATION_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

/// 显式窗口操作类型；Restore 需先恢复最小化窗口再尝试前台。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationCommand {
    Focus,
    Restore,
}

/// 激活任务使用的原生窗口实例身份，HWND 重用也不能让旧请求获得执行资格。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationWindowInstance {
    pub handle: u64,
    pub pid: u32,
    pub process_create_time_100ns: u64,
}

impl ActivationWindowInstance {
    /// 从已验证发现令牌构造任务身份，拒绝空句柄和空进程实例。
    pub(crate) fn from_token(token: &nndesk_session_core::WindowInstanceToken) -> Option<Self> {
        (token.handle.0 != 0 && token.pid != 0 && token.process_create_time_100ns != 0).then_some(
            Self {
                handle: token.handle.0,
                pid: token.pid,
                process_create_time_100ns: token.process_create_time_100ns,
            },
        )
    }
}

/// 一次已通过会话、代次、令牌与桌面校验的激活请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationRequest {
    pub request_id: u64,
    pub window_id: u64,
    pub generation: u64,
    pub handle: u64,
    pub window_instance: ActivationWindowInstance,
    pub command: ActivationCommand,
}

/// 激活控制器所需的最小系统观测与动作集合，测试可完全替换。
pub(crate) struct ActivationHooks<'a> {
    pub is_foreground: Box<dyn Fn(u64) -> bool + 'a>,
    pub is_iconic: Box<dyn Fn(u64) -> bool + 'a>,
    pub show_restore: Box<dyn Fn(u64) + 'a>,
    pub set_foreground: Box<dyn Fn(ActivationRequest, Instant) -> bool + 'a>,
    pub occluded: Box<dyn Fn(u64) -> bool + 'a>,
}

/// 将激活结果落回会话目录的当前代次；最小化恢复等合法换代不得丢弃已确认效果。
pub(crate) fn current_generation(session: &WindowSession, window_id: u64) -> Option<u64> {
    session
        .catalog()
        .find(|item| item.window_id == window_id)
        .map(|item| item.generation)
}

/// 控制器向外输出的单一确认或失败结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActivationEffect {
    Confirmed {
        window_id: u64,
        generation: u64,
    },
    Failed {
        window_id: u64,
        generation: u64,
        reason: Pause,
    },
}

/// worker 的异步执行结果；失败原因为 worker 所在线程采集，不回传 Session 主循环阻塞查询。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ActivationOutcome {
    pub succeeded: bool,
    pub reason: Pause,
}

impl ActivationOutcome {
    /// 构造成功结果，原因字段仅占位，不用于成功判定。
    pub(crate) const fn succeeded() -> Self {
        Self {
            succeeded: true,
            reason: Pause::FocusLost,
        }
    }

    /// 构造带稳定原因的失败结果。
    pub(crate) const fn failed(reason: Pause) -> Self {
        Self {
            succeeded: false,
            reason,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PendingActivation {
    request_id: u64,
    window_id: u64,
    generation: u64,
    handle: u64,
    window_instance: ActivationWindowInstance,
    command: ActivationCommand,
    started_at: Instant,
    foreground_issued: bool,
}

impl PendingActivation {
    /// 还原 worker 执行所需的完整请求和绝对截止时间，防止裸 HWND 旧任务迟到执行。
    pub(super) fn request(&self) -> ActivationRequest {
        ActivationRequest {
            request_id: self.request_id,
            window_id: self.window_id,
            generation: self.generation,
            handle: self.handle,
            window_instance: self.window_instance,
            command: self.command,
        }
    }

    /// 该请求不可再执行的绝对截止时间。
    pub(super) fn deadline(&self) -> Instant {
        self.started_at + ACTIVATION_CONFIRM_TIMEOUT
    }
}

/// 每条连接唯一待确认激活；新显式目标直接取代旧目标且不叠加重试循环。
#[derive(Default)]
pub(crate) struct ActivationController {
    pending: Option<PendingActivation>,
}

impl ActivationController {
    /// 返回待确认请求的完整身份，供主循环非阻塞取结果和取消过期 worker。
    pub(crate) fn pending_request(&self) -> Option<ActivationRequest> {
        self.pending.map(|pending| pending.request())
    }

    /// 返回当前请求的绝对截止时间，供主循环到期时立即置取消标记。
    pub(crate) fn pending_deadline(&self) -> Option<Instant> {
        self.pending.map(|pending| pending.deadline())
    }

    /// 是否仍在等待最小化还原完成；此阶段不能提前重扫或发起前台抢占。
    pub(crate) fn awaiting_restore(&self) -> bool {
        self.pending
            .is_some_and(|pending| !pending.foreground_issued)
    }

    /// 会话撤权或目标失效时静默取消，不发出误导性暂停通告。
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    /// 仅为指定窗口取消待确认激活，关闭单窗不影响其他应用。
    pub(crate) fn cancel_window(&mut self, window_id: u64) {
        if self
            .pending
            .is_some_and(|pending| pending.window_id == window_id)
        {
            self.pending = None;
        }
    }

    /// 生产异步入口：只投递有界任务，绝不在 Session 线程等待 Win32 激活结果。
    pub(crate) fn begin_async(
        &mut self,
        request: ActivationRequest,
        hooks: &ActivationHooks<'_>,
        now: Instant,
    ) -> Vec<ActivationEffect> {
        if let Some(pending) = self.pending {
            if pending.window_id == request.window_id
                && pending.generation == request.generation
                && pending.handle == request.handle
            {
                return Vec::new();
            }
            self.pending = None;
        }
        if (hooks.is_foreground)(request.handle) {
            return vec![ActivationEffect::Confirmed {
                window_id: request.window_id,
                generation: request.generation,
            }];
        }
        let pending = PendingActivation {
            request_id: request.request_id,
            window_id: request.window_id,
            generation: request.generation,
            handle: request.handle,
            window_instance: request.window_instance,
            command: request.command,
            started_at: now,
            foreground_issued: false,
        };
        if request.command == ActivationCommand::Restore && (hooks.is_iconic)(request.handle) {
            (hooks.show_restore)(request.handle);
            self.pending = Some(pending);
            return Vec::new();
        }
        self.attempt_foreground_async(pending, hooks)
    }

    /// 异步提交前台请求；提交失败直接保守失败，不做主线程遮挡采样。
    pub(super) fn attempt_foreground_async(
        &mut self,
        mut pending: PendingActivation,
        hooks: &ActivationHooks<'_>,
    ) -> Vec<ActivationEffect> {
        if !(hooks.set_foreground)(pending.request(), pending.deadline()) {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: Pause::FocusLost,
            }];
        }
        if (hooks.is_foreground)(pending.handle) {
            self.pending = None;
            return vec![ActivationEffect::Confirmed {
                window_id: pending.window_id,
                generation: pending.generation,
            }];
        }
        pending.foreground_issued = true;
        self.pending = Some(pending);
        Vec::new()
    }

    /// 非阻塞消费 worker 结果，并在绝对截止时间立即超时结算。
    pub(crate) fn poll_async(
        &mut self,
        now: Instant,
        hooks: &ActivationHooks<'_>,
        result: Option<ActivationOutcome>,
    ) -> Vec<ActivationEffect> {
        let Some(pending) = self.pending else {
            return Vec::new();
        };
        if !pending.foreground_issued {
            if (hooks.is_iconic)(pending.handle) {
                if now >= pending.deadline() {
                    self.pending = None;
                    return vec![ActivationEffect::Failed {
                        window_id: pending.window_id,
                        generation: pending.generation,
                        reason: Pause::FocusLost,
                    }];
                }
                return Vec::new();
            }
            return self.attempt_foreground_async(pending, hooks);
        }
        if (hooks.is_foreground)(pending.handle) {
            self.pending = None;
            return vec![ActivationEffect::Confirmed {
                window_id: pending.window_id,
                generation: pending.generation,
            }];
        }
        if let Some(outcome) = result
            && !outcome.succeeded
        {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: outcome.reason,
            }];
        }
        if now >= pending.deadline() {
            self.pending = None;
            return vec![ActivationEffect::Failed {
                window_id: pending.window_id,
                generation: pending.generation,
                reason: result.map_or(Pause::FocusLost, |outcome| outcome.reason),
            }];
        }
        Vec::new()
    }
}

/// 失败时若多采样点确认被外部窗口覆盖则报告遮挡，否则报告失焦。
pub(super) fn failure_reason(handle: u64, hooks: &ActivationHooks<'_>) -> Pause {
    if (hooks.occluded)(handle) {
        Pause::Occluded
    } else {
        Pause::FocusLost
    }
}

/// 线程输入队列临时附着守卫，仅在实际附着成功时创建并在离开作用域时配对解绑。
pub(super) struct ThreadInputAttach {
    current: u32,
    other: u32,
    detach: Option<Box<dyn FnOnce(u32, u32)>>,
}

impl ThreadInputAttach {
    /// 以惰性 `then` 构造守卫；附着失败时不会创建守卫，因此永不触发未配对解绑。
    pub(super) fn attach_with(
        current: u32,
        other: u32,
        attach: impl FnOnce(u32, u32) -> bool,
        detach: impl FnOnce(u32, u32) + 'static,
    ) -> Option<Self> {
        attach(current, other).then(|| Self {
            current,
            other,
            detach: Some(Box::new(detach)),
        })
    }
}

impl Drop for ThreadInputAttach {
    /// 守卫析构必须释放其独占持有的线程附着关系。
    fn drop(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach(self.current, self.other);
        }
    }
}

mod executor;
mod occlusion;
#[cfg(windows)]
mod system;
mod topmost;

#[cfg(test)]
use executor::MAX_ACTIVATION_TARGETS;
pub(crate) use executor::{ActivationExecutor, ActivationTask, ActivationValidator};
use occlusion::*;
use topmost::*;

///生产系统钩子；仅 Windows 独立应用会话使用。
#[cfg(windows)]
pub(crate) fn system_hooks(validate: ActivationValidator) -> ActivationHooks<'static> {
    system::hooks(validate)
}

/// 非 Windows 平台没有原生独立窗口激活能力，明确拒绝而不伪造成功。
#[cfg(not(windows))]
pub(crate) fn system_hooks(_validate: ActivationValidator) -> ActivationHooks<'static> {
    ActivationHooks {
        is_foreground: Box::new(|_| false),
        is_iconic: Box::new(|_| false),
        show_restore: Box::new(|_| {}),
        set_foreground: Box::new(|_, _| false),
        occluded: Box::new(|_| false),
    }
}

/// 非阻塞领取指定请求的 worker 结果。
#[cfg(windows)]
pub(crate) fn take_activation_result(request_id: u64) -> Option<ActivationOutcome> {
    system::global().take_result(request_id)
}

/// 非 Windows 没有 worker 结果。
#[cfg(not(windows))]
pub(crate) fn take_activation_result(_request_id: u64) -> Option<ActivationOutcome> {
    None
}

/// 撤销指定激活请求，防止过期任务继续执行后续阶段。
#[cfg(windows)]
pub(crate) fn cancel_activation(request_id: u64) {
    system::global().cancel(request_id);
}

/// 非 Windows 无需取消 worker。
#[cfg(not(windows))]
pub(crate) fn cancel_activation(_request_id: u64) {}

/// 撤销指定窗口的当前激活任务。
#[cfg(windows)]
pub(crate) fn cancel_activation_window(handle: u64) {
    system::global().cancel_window(handle);
}

/// 非 Windows 无需取消 worker。
#[cfg(not(windows))]
pub(crate) fn cancel_activation_window(_handle: u64) {}

/// 会话或窗口清理入口：先核对窗口实例身份再主动尝试清除残留置顶，失效则立即淘汰记录。
#[cfg(windows)]
pub(crate) fn cleanup_activation_window(token: &nndesk_session_core::WindowInstanceToken) {
    let _ = system::topmost_recovery().cleanup_window_token(token);
}

/// 非 Windows 无需清理窗口置顶残留。
#[cfg(not(windows))]
pub(crate) fn cleanup_activation_window(_token: &nndesk_session_core::WindowInstanceToken) {}

#[cfg(test)]
use std::sync::{Arc, atomic::AtomicBool};

#[cfg(test)]
#[path = "../../tests/suites/standalone_activation.rs"]
mod tests;
