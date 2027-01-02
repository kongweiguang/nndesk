//! 非 Windows 平台键鼠输入注入占位实现，保持工作区跨平台干净编译。
//!
//! @author kongweiguang

use nndesk_proto::ReliableInputEvent;
use nndesk_session_core::{AppError, ports::media::InputInjector};

/// 非 Windows 平台输入注入占位器，所有注入请求返回明确错误。
#[derive(Clone, Debug)]
pub struct StubInputInjector {
    reason: String,
}

impl StubInputInjector {
    /// 使用指定原因构造占位输入注入器。
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl InputInjector for StubInputInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Err(AppError::Media(self.reason.clone()))
    }

    fn inject_mouse_move(
        &mut self,
        _display_id: u16,
        _x_norm: u16,
        _y_norm: u16,
    ) -> Result<(), AppError> {
        Err(AppError::Media(self.reason.clone()))
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Err(AppError::Media(self.reason.clone()))
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}
