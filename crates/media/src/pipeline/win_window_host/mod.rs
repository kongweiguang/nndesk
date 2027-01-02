//! 窗口捕获与编码共享一个线程，设备资源不得跨窗口迁移。
//! 窗口编码器与普通主屏共用同一候选回退策略，帧头必须携带实际编码器类型与真实色彩标志。
//! @author kongweiguang

mod picker;
mod worker;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use nndesk_application::{
    AppError, ShutdownDeadline, WindowCaptureTarget, WindowDiscoveryPort,
    ports::media::{EncodedFrame, EncoderConfig, H264ProfileHint},
};
use nndesk_domain::VideoCodecKind;

#[cfg(windows)]
pub use self::picker::select_window_encoder_cpu;
pub use self::picker::{try_build_window_gpu_backend, window_video_frame_header};
use crate::codec::EncoderSelectionOverride;

/// 窗口媒体失败后的最大自动重试次数，避免硬件长时间不可用时每秒无限重建循环。
pub const MAX_WINDOW_MEDIA_RETRIES: u8 = 2;

/// 判断窗口媒体失败是否仍允许按退避策略重试一次。
pub const fn window_media_retry_allowed(status: &WindowMediaStatus, failed_attempts: u8) -> bool {
    matches!(status, WindowMediaStatus::Failed) && failed_attempts < MAX_WINDOW_MEDIA_RETRIES
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowMediaStatus {
    Minimized,
    Closed,
    Denied,
    Failed,
    Resized(u32, u32),
}

pub struct WindowMediaSpec {
    pub discovery: Arc<dyn WindowDiscoveryPort>,
    pub target: WindowCaptureTarget,
    pub slot: u16,
    pub codec: VideoCodecKind,
    pub hardware: bool,
    pub vram: bool,
    pub config: EncoderConfig,
    /// 对端 H.264 档次要求，启动与回退到 H.264 时必须一致传递。
    pub h264_profile_hint: H264ProfileHint,
    /// 对端支持的编码标准集合，用于裁剪回退候选。
    pub peer_supported_codecs: Vec<VideoCodecKind>,
    /// 仅测试/诊断注入的候选构造覆盖，生产必须为 `None`。
    pub encoder_override: Option<EncoderSelectionOverride>,
    pub send: Box<dyn Fn(EncodedFrame) -> bool + Send>,
    pub status: Box<dyn Fn(WindowMediaStatus) + Send>,
    pub allowed: Box<dyn Fn() -> bool + Send>,
}

pub(super) struct Control {
    pub(super) stop: AtomicBool,
    pub(super) idr: AtomicBool,
    pub(super) idle: AtomicBool,
    pub(super) config: Mutex<EncoderConfig>,
}

pub struct WindowMediaRunner {
    control: Arc<Control>,
    worker: Option<JoinHandle<()>>,
}

impl WindowMediaRunner {
    /// 设备初始化放在专属线程，失败只回报当前绑定，不影响连接上的其他编码器。
    pub fn spawn(spec: WindowMediaSpec) -> Result<Self, AppError> {
        let control = Arc::new(Control {
            stop: false.into(),
            idr: true.into(),
            idle: false.into(),
            config: Mutex::new(spec.config.clone()),
        });
        let state = control.clone();
        let worker = thread::Builder::new()
            .name(format!("app-video-{}", spec.slot))
            .spawn(move || {
                let com_scope = crate::codec::win_mf_common::MediaThreadComScope;
                let status = worker::run(&spec, &state).unwrap_or_else(|error| {
                    tracing::warn!(%error, "窗口编码失败");
                    WindowMediaStatus::Failed
                });
                if !state.stop.load(Ordering::Acquire) {
                    (spec.status)(status);
                }
                drop(spec);
                drop(com_scope);
            })
            .map_err(|error| AppError::Media(error.to_string()))?;
        Ok(Self {
            control,
            worker: Some(worker),
        })
    }

    /// 查询工作线程是否已退出；已退出实例不得通过 reconfigure 伪装成可恢复 Runner。
    pub fn is_finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }

    /// 只保留最新预算，避免积压的旧 ABR 决策覆盖热切换后的值。
    pub fn reconfigure(&self, config: EncoderConfig) {
        *self
            .control
            .config
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = config;
    }

    /// 静止期间也能唤醒编码器重发缓存帧。
    pub fn request_idr(&self) {
        self.control.idr.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    /// 仅全部窗口静止时才允许连接冻结 ABR。
    pub fn idle(&self) -> bool {
        self.control.idle.load(Ordering::Acquire)
    }

    /// 先阻断输出再唤醒节拍器，超时分离线程避免析构时重复等待。
    pub fn shutdown(&mut self) -> Result<(), AppError> {
        let Some(worker) = self.worker.as_ref() else {
            return Ok(());
        };
        self.control.stop.store(true, Ordering::Release);
        worker.thread().unpark();
        let result = super::join_with_deadline(
            &mut self.worker,
            ShutdownDeadline::from_timeout(Duration::from_secs(2)),
            "窗口编码器",
        );
        if result.is_err() {
            self.worker.take();
        }
        result
    }
}

impl Drop for WindowMediaRunner {
    /// 异常退出同样撤销发送许可，避免后台持续采集。
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            tracing::error!(%error, "窗口媒体回收失败");
        }
    }
}
