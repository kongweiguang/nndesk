//! Windows DXGI 拓扑切换宽限窗口、降级判定与恢复身份锁存纯函数（拆离自 `host_runner.rs`）。
//!
//! @author kongweiguang

#![cfg(windows)]

use std::time::{Duration, Instant};

use nndesk_session_core::AppError;

/// 独占超级屏或物理显示器热插拔切换期间，DXGI 旧输出消失后等待 `SwitchDisplay` 指令到达的上限。
/// 同时限制重试次数（60 次）与总墙钟窗口（5 秒），避免单次 DXGI 采集阻塞较长时退避时间无限拉长。
pub(crate) const MAX_MISSING_DISPLAY_TRANSITION_RETRIES: u32 = 60;
pub(crate) const MAX_MISSING_DISPLAY_TRANSITION_WINDOW: Duration = Duration::from_secs(5);
pub(crate) const MISSING_DISPLAY_TRANSITION_POLL: Duration = Duration::from_millis(50);

/// 判断当前 `AppError::NotFound` 是否仍在拓扑切换宽限窗口内（纯函数供无 sleep 确定性单测锁死双边界）。
pub(crate) fn should_retry_missing_display_transition(
    err: &AppError,
    retries: &mut u32,
    retry_since: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if !matches!(err, AppError::NotFound(_)) {
        return false;
    }
    let started = *retry_since.get_or_insert(now);
    if *retries >= MAX_MISSING_DISPLAY_TRANSITION_RETRIES
        || now.saturating_duration_since(started) > MAX_MISSING_DISPLAY_TRANSITION_WINDOW
    {
        return false;
    }
    *retries += 1;
    true
}

/// 运行期普通 DXGI→GDI 恢复的设备身份锁存策略：
/// - 只要 `current_device_name` 去除空白后非空，**必须**仅调用 `build_for_device` 精确重建同一物理设备，
///   即便失败也严禁退化为 `build_by_id`，防止原设备 A 失联或重编号后误绑继承旧编号的他屏 C；
/// - 仅当 `current_device_name` 为 `None` 或空白时，才调用 `build_by_id(current_display_id)`。
pub(crate) fn recover_runtime_gdi_with<T>(
    current_display_id: u16,
    current_device_name: Option<&str>,
    build_for_device: impl FnOnce(u16, &str) -> Result<T, AppError>,
    build_by_id: impl FnOnce(u16) -> Result<T, AppError>,
) -> Result<T, AppError> {
    if let Some(trimmed) = current_device_name.map(str::trim).filter(|s| !s.is_empty()) {
        return build_for_device(current_display_id, trimmed);
    }
    build_by_id(current_display_id)
}

/// 判定 Windows 采集错误是否属于可透明降级为 GDI 的确定性 DXGI/D3D11 失败；
/// 瞬态锁屏/安全桌面访问错误与不存在显示器绝不放行降级，避免掩盖权限与配置根因。
pub(crate) fn is_degradable_dxgi_capture_failure(err: &AppError) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    let is_dxgi_failure = crate::capture::is_dxgi_capture_unsupported_error(err)
        || lower.contains("dxgi")
        || lower.contains("d3d11")
        || lower.contains("duplicateoutput");
    is_dxgi_failure && crate::capture::should_fallback_windows_dxgi_to_gdi(err)
}

/// 判定切屏失败后是否需要重新调用 `select_display(previous_display_id)` 恢复原采集输出。
pub(crate) fn should_reselect_previous_after_switch_error(
    backend_label: Option<&str>,
    err: &AppError,
) -> bool {
    backend_label == Some("DXGI")
        && !matches!(err, AppError::NotFound(_))
        && !crate::capture::is_dxgi_gdi_only_target_error(err)
}
