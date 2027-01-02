//! 非 Windows 平台及无桌面会话环境下的屏幕采集降级占位策略，返回显式错误而不破坏跨平台编译。
//!
//! @author kongweiguang

use nndesk_session_core::{
    AppError,
    ports::media::{CaptureOutcome, DisplayInfo, ScreenCapturer},
};

/// 跨平台屏幕采集兜底实现，拒绝静默伪造黑屏帧，所有方法返回明确中文诊断。
#[derive(Clone, Debug)]
pub struct StubScreenCapturer {
    reason: String,
}

impl StubScreenCapturer {
    /// 以指定降级原因构造采集器占位策略。
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl ScreenCapturer for StubScreenCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(Vec::new())
    }

    fn select_display(&mut self, display_id: u16) -> Result<(), AppError> {
        Err(AppError::Media(format!(
            "无法切换到显示器 #{display_id}：{}",
            self.reason
        )))
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        Err(AppError::Media(self.reason.clone()))
    }
}
