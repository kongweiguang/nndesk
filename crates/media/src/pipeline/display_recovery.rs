//! 运行期显示器透明重编号恢复事件、GDI 交接与切屏确认辅助函数（拆离自 `pipeline/mod.rs`）。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU16, Ordering},
};
use std::time::Instant;

use nndesk_session_core::AppError;

#[cfg(windows)]
use super::still_keepalive;

/// 运行期按设备名身份透明恢复后上报的合法重编号事件（如 DXGI→GDI 降级后 A 从 `0` 重编号为 `1`）。
///
/// 设计原因：供宿主 ABR 同步环在发纠偏切屏前将编排器、光标绑定与观看端协商迁移至真实恢复 ID，
/// 避免把合法重编号误判为采集漂移而切回已被他屏 C 占用的旧数字 ID。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeDisplayRecoveryEvent {
    pub previous_display_id: u16,
    /// 未中断恢复链内按出现顺序去重的前驱逻辑显示 ID 集合（首元素等于 `previous_display_id`）。
    pub prior_display_ids: Vec<u16>,
    pub recovered_display_id: u16,
    pub device_name: String,
    pub runner_instance_id: u64,
    pub recovery_generation: u64,
}

impl RuntimeDisplayRecoveryEvent {
    /// 判断编排器当前逻辑显示 ID 或发布前观测到的旧显示 ID 是否属于本恢复链的前驱集合。
    pub fn accepts_previous_display_id(&self, display_id: u16) -> bool {
        self.prior_display_ids.contains(&display_id)
    }
}

/// 在 GDI 交接（VRAM→CPU GDI 或 DXGI→CPU GDI）时，按「上次已发布 ID」与「GDI 实际绑定设备名」
/// 原子决定是否发布运行期重编号恢复事件。
///
/// 设计原因：仅当旧设备名与实际 GDI 设备名均非空且忽略大小写一致时，若 `published_display_id != gdi_display_id`
/// 才发布恢复事件；ID 未变则仅执行 `Release` 写入；若 `build_primary()` 等兜底选中了另一物理设备，
/// 或任一设备名缺失，绝不伪造旧设备恢复事件，而是直接清除遗留恢复事件并发布新的 `gdi_display_id`。
#[cfg(windows)]
pub(crate) fn publish_gdi_recovery_handoff(
    counters: &still_keepalive::SharedHostCounters,
    active_display_id: &AtomicU16,
    published_display_id: u16,
    gdi_display_id: u16,
    previous_device_name: Option<&str>,
    actual_gdi_device_name: Option<&str>,
) -> Option<u64> {
    let prev_trimmed = previous_device_name
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let actual_trimmed = actual_gdi_device_name
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(prev), Some(actual)) = (prev_trimmed, actual_trimmed)
        && prev.eq_ignore_ascii_case(actual)
    {
        if published_display_id != gdi_display_id {
            let recovery_gen = counters.publish_runtime_display_recovery(
                active_display_id,
                published_display_id,
                gdi_display_id,
                actual,
            );
            return (recovery_gen != 0).then_some(recovery_gen);
        }
        active_display_id.store(gdi_display_id, Ordering::Release);
        return None;
    }
    counters
        .clear_runtime_display_recovery_and_store_active_display(active_display_id, gdi_display_id);
    None
}

/// 在真实帧提交时判断是否发生同后端、无未决显式切屏且设备名相同的自发重编号，
/// 并在单把恢复互斥锁内原子发布恢复事件、`recovery_generation` 与新 `active_display_id`。
///
/// 约束：显式切屏完成、设备身份变更或任一设备名缺失时仅执行常规 `Release` 存储并返回 `None`，
/// 避免把主动切屏或跨屏兜底误报为透明重编号恢复。
pub(crate) fn publish_frame_display_transition(
    counters: &super::still_keepalive::SharedHostCounters,
    shared_active_display_id: &AtomicU16,
    previous_display_id: u16,
    frame_display_id: u16,
    had_pending_switch: bool,
    previous_device_name: Option<&str>,
    current_device_name: Option<&str>,
) -> Option<u64> {
    if !had_pending_switch
        && previous_display_id != frame_display_id
        && let (Some(prev_name), Some(curr_name)) = (previous_device_name, current_device_name)
    {
        let prev_trimmed = prev_name.trim();
        let curr_trimmed = curr_name.trim();
        if !prev_trimmed.is_empty()
            && !curr_trimmed.is_empty()
            && prev_trimmed.eq_ignore_ascii_case(curr_trimmed)
        {
            let recovery_gen = counters.publish_runtime_display_recovery(
                shared_active_display_id,
                previous_display_id,
                frame_display_id,
                curr_trimmed,
            );
            return (recovery_gen != 0).then_some(recovery_gen);
        }
    }
    shared_active_display_id.store(frame_display_id, Ordering::Release);
    None
}

/// 等待真实帧确认的切屏命令；回复通道始终属于单个 command_id，超时或取代不会串台。
pub(crate) struct PendingDisplaySwitch {
    pub(crate) command_id: u64,
    pub(crate) target_display_id: u16,
    #[cfg(windows)]
    pub(crate) target_device_name: Option<String>,
    /// 发起切屏前原采集器绑定的真实 Windows `DeviceName`，供回滚时在 GDI 后端按身份精确重选。
    #[cfg(windows)]
    pub(crate) previous_device_name: Option<String>,
    pub(crate) reply: crossbeam_channel::Sender<(u64, Result<u16, AppError>)>,
    /// 发起切换前最后一个真实帧确认的显示器，超时后必须恢复到该 ID。
    pub(crate) previous_display_id: u16,
    pub(crate) deadline: Instant,
    pub(crate) cancelled: Arc<AtomicBool>,
}

/// 校验真实捕获帧是否足以确认当前待决切屏，防止 A → B 期间把仍在输出的旧屏 A 帧误确认为成功。
///
/// 设计约束：
/// - Windows 上只要 `pending.target_device_name` 与 `active_device_name` 均为非空字符串，
///   就强制要求大小写不敏感 `DeviceName` 一致：即便 `captured_display_id != previous_display_id`
///   遇到设备名冲突也拒绝确认，同时允许合法重编号后设备名一致的帧通过；
/// - 任一设备名缺失（如非 Windows 或测试替身）时回退既有的 ID 比对语义。
pub(crate) fn should_accept_confirmed_display_frame(
    pending: &PendingDisplaySwitch,
    captured_display_id: u16,
    active_device_name: Option<&str>,
) -> bool {
    #[cfg(windows)]
    if let (Some(expected), Some(actual)) =
        (pending.target_device_name.as_deref(), active_device_name)
    {
        let expected = expected.trim();
        let actual = actual.trim();
        if !expected.is_empty() && !actual.is_empty() {
            return expected.eq_ignore_ascii_case(actual);
        }
    }
    #[cfg(not(windows))]
    let _ = active_device_name;
    pending.target_display_id == pending.previous_display_id
        || captured_display_id != pending.previous_display_id
}

/// 查询确认等待是否已被调用方取消或已超过绝对期限。
pub(crate) fn is_pending_display_switch_expired(pending: &PendingDisplaySwitch) -> bool {
    pending.cancelled.load(Ordering::Acquire) || Instant::now() >= pending.deadline
}

/// 根据采集器选择结果注册等待真实帧的命令；立即返回值只代表选择成功，不作为最终实际 ID。
pub(crate) fn register_pending_display_switch(
    slot: &mut Option<PendingDisplaySwitch>,
    pending: PendingDisplaySwitch,
    confirmation: Result<u16, AppError>,
) {
    match confirmation {
        Ok(_) => {
            cancel_pending_display_switch(slot);
            *slot = Some(pending);
        }
        Err(err) => {
            let _ = pending.reply.try_send((pending.command_id, Err(err)));
        }
    }
}

/// 主动取代旧切屏等待时只向旧命令自己的通道返回错误，绝不复用或转发其回复句柄。
pub(crate) fn cancel_pending_display_switch(slot: &mut Option<PendingDisplaySwitch>) {
    if let Some(pending) = slot.take() {
        let _ = pending.reply.try_send((
            pending.command_id,
            Err(AppError::InvalidState(
                "显示器切换已被后续命令取代".to_owned(),
            )),
        ));
    }
}
