//! 桌面宿主并发接管回归测试专用独占采集器替身与无副作用注入桩。
//!
//! 模拟 Windows `IDXGIOutput1::DuplicateOutput` 单句柄互斥与线程退出延迟，
//! 供 `host_takeover_flow.rs` 确定性复现并锁死 `desktop_media_gate` 串行不变量。
//!
//! @author kongweiguang

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nndesk_application::{
    AppError, ReliableInputEvent,
    ports::media::{
        CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
    },
};
use nndesk_desktop::shared_peer::now_unix_us;
use nndesk_infrastructure::{InfraError, SystemControlBackend};
use tokio::sync::Notify;

pub const TEST_WIDTH: u32 = 320;
pub const TEST_HEIGHT: u32 = 240;

/// 独占采集器状态跟踪器：记录活跃句柄数、重叠冲突与可编程建泵暂停门栓。
pub struct ExclusiveCaptureTracker {
    pub live_count: AtomicUsize,
    pub created_count: AtomicUsize,
    pub overlap_detected: AtomicBool,
    drop_delay_ms: AtomicUsize,
    pub pause_on_create_index: AtomicUsize,
    pub pause_entered: Notify,
    pause_release: (Mutex<bool>, Condvar),
    pub first_drop_started: Notify,
}

impl ExclusiveCaptureTracker {
    /// 创建带指定析构延迟（毫秒）的独占采集跟踪器。
    pub fn new(drop_delay_ms: usize) -> Arc<Self> {
        Arc::new(Self {
            live_count: AtomicUsize::new(0),
            created_count: AtomicUsize::new(0),
            overlap_detected: AtomicBool::new(false),
            drop_delay_ms: AtomicUsize::new(drop_delay_ms),
            pause_on_create_index: AtomicUsize::new(usize::MAX),
            pause_entered: Notify::new(),
            pause_release: (Mutex::new(false), Condvar::new()),
            first_drop_started: Notify::new(),
        })
    }

    /// 阻塞当前建泵线程直至测试释放门栓（跨 Tokio/OS 线程安全，避免 `block_on` 嵌套 panic）。
    pub fn wait_pause_release(&self) {
        let (lock, cvar) = &self.pause_release;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !*released {
            let (guard, _) = cvar
                .wait_timeout(released, Duration::from_secs(5))
                .unwrap_or_else(|p| p.into_inner());
            released = guard;
        }
    }

    /// 放行等待中的建泵线程。
    pub fn release_pause(&self) {
        let (lock, cvar) = &self.pause_release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cvar.notify_all();
    }

    /// 模拟 `IDXGIOutput1::DuplicateOutput` 申请独占输出复制句柄；发生重叠立即置位标记并返回错误。
    pub fn acquire(&self) -> Result<usize, AppError> {
        let prev = self.live_count.fetch_add(1, Ordering::SeqCst);
        let idx = self.created_count.fetch_add(1, Ordering::SeqCst);
        if prev > 0 {
            self.overlap_detected.store(true, Ordering::SeqCst);
            self.live_count.fetch_sub(1, Ordering::SeqCst);
            return Err(AppError::Media(format!(
                "DXGI 0x80070057: prev_live={prev}, idx={idx}"
            )));
        }
        Ok(idx)
    }

    /// 模拟采集线程退出与 DXGI 句柄析构耗时。
    pub fn release(&self) {
        self.first_drop_started.notify_waiters();
        let delay = self.drop_delay_ms.load(Ordering::Acquire);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay as u64));
        }
        self.live_count.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 独占采集器替身，析构时机严格对应底层采集线程 join 完成。
pub struct ExclusiveMockCapturer {
    pub tracker: Arc<ExclusiveCaptureTracker>,
    pub frame_idx: u32,
}

impl Drop for ExclusiveMockCapturer {
    fn drop(&mut self) {
        self.tracker.release();
    }
}

impl ScreenCapturer for ExclusiveMockCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![physical_display_info("Physical-Display-0")])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = TEST_WIDTH * 4;
        let mut data = vec![0u8; (stride * TEST_HEIGHT) as usize];
        let val = ((self.frame_idx * 17) & 0xFF) as u8;
        for px in data.as_chunks_mut::<4>().0 {
            *px = [val, 255u8.wrapping_sub(val), 90, 255];
        }
        self.frame_idx = self.frame_idx.wrapping_add(1);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width: TEST_WIDTH,
            height: TEST_HEIGHT,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_us(),
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 构造普通物理主屏信息供测试宿主使用。
pub fn physical_display_info(name: &str) -> DisplayInfo {
    DisplayInfo {
        id: 0,
        name: name.to_owned(),
        model_name: None,
        width: TEST_WIDTH,
        height: TEST_HEIGHT,
        refresh_hz: 30,
        x: 0,
        y: 0,
        is_primary: true,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

/// 无副作用键鼠注入桩。
pub struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _: u16, _: u16, _: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _: i16, _: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 无副作用系统控制桩。
#[derive(Clone, Default)]
pub struct NoopSystemControl;

impl SystemControlBackend for NoopSystemControl {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }
    fn set_remote_input_locked(&self, _: bool) -> Result<(), InfraError> {
        Ok(())
    }
    fn set_privacy_screen(&self, _: bool) -> Result<(), InfraError> {
        Ok(())
    }
}
