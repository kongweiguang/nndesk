//! Windows VRAM 零拷贝采集故障降级至 CPU GDI 的策略辅助函数（拆离自 `win_vram_host.rs`）。
//!
//! @author kongweiguang

use std::sync::Mutex;

use nndesk_session_core::AppError;
use tokio::sync::watch;
use tracing::{error, warn};

use crate::pipeline::host_runner::is_degradable_dxgi_capture_failure;

/// VRAM 采集遇到可降级 DXGI/D3D11 失败时透明重建为 CPU GDI 采集，不终止会话；
/// 仅当错误不可降级或 GDI 不可用时才写入面向用户的致命退出原因，原始错误只进入 tracing。
pub(crate) fn try_degrade_vram_capture_failure<T>(
    err: &AppError,
    display_id: u16,
    capture_backend_label: &Mutex<Option<&'static str>>,
    fatal_exit: &watch::Sender<Option<String>>,
    build_gdi: impl FnOnce(u16) -> Result<T, AppError>,
) -> Option<T> {
    if !is_degradable_dxgi_capture_failure(err) {
        error!(display_id, error = %err, "VRAM 零拷贝采集发生不可降级错误，终止媒体线程");
        let _ = fatal_exit.send(Some(
            "被控端显存采集发生不可恢复错误，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动状态"
                .to_owned(),
        ));
        return None;
    }
    match build_gdi(display_id) {
        Ok(capturer) => {
            *capture_backend_label
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some("GDI");
            warn!(
                display_id,
                error = %err,
                "VRAM 零拷贝 DXGI 采集失败，已透明降级为 CPU GDI 采集并保持会话在线"
            );
            Some(capturer)
        }
        Err(gdi_err) => {
            error!(
                display_id,
                error = %err,
                fallback_error = %gdi_err,
                "VRAM 零拷贝采集降级 GDI 失败，终止媒体线程"
            );
            let _ = fatal_exit.send(Some(
                "被控端显存采集发生不可恢复错误，无法继续共享画面，请重新连接；若问题持续，请检查显卡驱动状态"
                    .to_owned(),
            ));
            None
        }
    }
}

/// 解析 VRAM 故障降级 GDI 的目标 `(display_id, device_name)`：
/// - 存在未决显式切屏时，严格沿用切屏锁存的目标编号与设备名；
/// - 普通运行期恢复时，优先沿用当前采集器仍持有的非空白 `DeviceName`，
///   仅在该名称缺失或为空白时才回退查询规范拓扑，防止重编号后把当前槽位的新屏误当原设备。
pub fn resolve_vram_runtime_gdi_target(
    pending_target: Option<(u16, Option<&str>)>,
    current_display_id: u16,
    current_device_name: Option<&str>,
    fallback_canonical_name: impl FnOnce(u16) -> Option<String>,
) -> (u16, Option<String>) {
    if let Some((id, name)) = pending_target {
        return (id, name.map(str::to_owned));
    }
    if let Some(trimmed) = current_device_name.map(str::trim).filter(|s| !s.is_empty()) {
        return (current_display_id, Some(trimmed.to_owned()));
    }
    (
        current_display_id,
        fallback_canonical_name(current_display_id),
    )
}

/// 构造 VRAM 故障降级时的精确 GDI 采集器：
/// - 只要解析到非空白 `target_device_name`，无论显式切屏、`GdiOnly` 还是普通运行期恢复，
///   一律走 `build_for_device` 精确锁定同一物理设备；
/// - 缺少有效设备名时，显式切屏或 `GdiOnly` 目标严禁退化按数字 ID 抓取，直接返回 `AppError::NotFound`；
///   仅无名普通运行期恢复允许回落 `build_by_id`。
pub fn build_vram_exact_gdi_with<T>(
    exact_id: u16,
    target_device_name: Option<&str>,
    has_pending_switch: bool,
    is_gdi_only_target: bool,
    build_for_device: impl FnOnce(u16, &str) -> Result<T, AppError>,
    build_by_id: impl FnOnce(u16) -> Result<T, AppError>,
) -> Result<T, AppError> {
    if let Some(trimmed) = target_device_name.map(str::trim).filter(|s| !s.is_empty()) {
        return build_for_device(exact_id, trimmed);
    }
    if has_pending_switch || is_gdi_only_target {
        return Err(AppError::NotFound(format!(
            "显式切屏或 GdiOnly 目标 #{exact_id} 缺少有效设备名"
        )));
    }
    build_by_id(exact_id)
}

/// 为 VRAM 采集或切屏失败构造 GDI 降级采集器：
/// - 处于显式切屏（`has_pending_switch`）或目标为合法 `GdiOnly` 时，**严禁**回落 `None`/主屏，
///   仅允许构造精确 `display_id`；
/// - 其余非切屏运行期故障仍保留精确目标优先、不可用时回退主屏的兼容恢复。
pub(crate) fn build_gdi_fallback_for_vram_error<T>(
    display_id: u16,
    has_pending_switch: bool,
    is_gdi_only_target: bool,
    build_exact: impl FnOnce(u16) -> Result<T, AppError>,
    build_primary: impl FnOnce() -> Result<T, AppError>,
) -> Result<T, AppError> {
    let exact = build_exact(display_id);
    if has_pending_switch || is_gdi_only_target {
        return exact;
    }
    exact.or_else(|_| build_primary())
}
