//! macOS 1×1 全透明 `NSCursor` 协同压制与恢复的安全 Rust 封装。
//!
//! 设计约束（Issue #98）：
//! - 仅在 `target_os = "macos"` 下链接 `mac_cursor.m` 提供的 AppKit 桥接符号；
//! - Windows / Linux 等非 macOS 目标提供零开销空桩，确保全平台编译零告警；
//! - 本模块不自行判断隐藏状态，调用方（`session_bridge_os`）必须保证**仅在 `CGDisplayHideCursor(0) == 0`
//!   确认成功后**才调用 `apply_transparent_nscursor`，并在 `CGDisplayShowCursor(0)` 配对归零后调用恢复。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn nndesk_mac_apply_transparent_nscursor();
    fn nndesk_mac_restore_arrow_and_invalidate_cursor_rects();
}

/// 幂等启用/重申 macOS 1×1 全透明 `NSCursor`（不改动 `CGDisplayHideCursor` 隐藏深度）。
///
/// 非 macOS 平台为零开销空操作。
#[inline]
pub fn apply_transparent_nscursor() {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: Objective-C 实现内部校验 `NSApp != nil` 且强制在主线程执行。
        unsafe {
            nndesk_mac_apply_transparent_nscursor();
        }
    }
}

/// 恢复 macOS `arrowCursor` 并对可见窗口调用 `invalidateCursorRectsForView:` 交还 GPUI 光标矩形。
///
/// 非 macOS 平台为零开销空操作。
#[inline]
pub fn restore_arrow_and_invalidate_cursor_rects() {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: Objective-C 实现内部校验 `NSApp != nil` 且强制在主线程执行。
        unsafe {
            nndesk_mac_restore_arrow_and_invalidate_cursor_rects();
        }
    }
}
