//! macOS CoreGraphics 原始硬件相对鼠标位移采样后端：
//! - 调用 `CGAssociateMouseAndMouseCursorPosition(false)` 解耦系统光标与物理鼠标位移；
//! - 在锁鼠生命周期内以 500Hz 采样线程读取 `CGGetLastMouseDelta` 硬件增量并无损拆分投递。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{RawMouseDeltaCallback, emit_split_raw_delta};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGAssociateMouseAndMouseCursorPosition(connected: bool) -> i32;
    fn CGGetLastMouseDelta(delta_x: *mut i32, delta_y: *mut i32);
}

/// 解耦 macOS 系统光标与物理鼠标位移，并启动 500Hz 硬件位移采样线程。
pub(super) fn activate(
    on_delta: RawMouseDeltaCallback,
    worker_slot: &Mutex<Option<Arc<AtomicBool>>>,
) -> bool {
    let status = unsafe { CGAssociateMouseAndMouseCursorPosition(false) };
    if status != 0 {
        return false;
    }
    let mut flush_x = 0i32;
    let mut flush_y = 0i32;
    unsafe {
        CGGetLastMouseDelta(&mut flush_x, &mut flush_y);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_loop = Arc::clone(&stop);
    let spawned = std::thread::Builder::new()
        .name("nndesk-macos-raw-mouse".to_owned())
        .spawn(move || {
            while !stop_loop.load(Ordering::Acquire) {
                let mut dx = 0i32;
                let mut dy = 0i32;
                unsafe {
                    CGGetLastMouseDelta(&mut dx, &mut dy);
                }
                if dx != 0 || dy != 0 {
                    emit_split_raw_delta(dx, dy, &*on_delta);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
        .is_ok();
    if !spawned {
        release_association();
        return false;
    }
    *worker_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(stop);
    true
}

/// 恢复 macOS 物理鼠标与系统光标的正常关联。
pub(super) fn release_association() {
    unsafe {
        let _ = CGAssociateMouseAndMouseCursorPosition(true);
    }
}
