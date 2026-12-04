//! 音频系统端点路由与崩溃自愈端口 Trait：枚举输入/输出设备，安全切换虚拟麦克风为系统默认录音端点并幂等还原。
//!
//! @author kongweiguang

use nndesk_domain::AudioDeviceBrief;

use crate::error::AppError;

/// 被控端与主控端共享的系统音频端点管理及默认录音设备路由端口（如 Windows `IPolicyConfig`）。
pub trait AudioEndpointPort: Send + Sync {
    /// 枚举当前系统可用的全部播放（输出）音频端点。
    fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError>;

    /// 枚举当前系统可用的全部麦克风/虚拟声卡（输入）音频端点。
    fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError>;

    /// 将指定（或自动探测到的虚拟声卡如 VB-Cable / Steam Streaming Mic）录音端点临时设为系统默认录音设备。
    ///
    /// 设计约束：实现层在修改系统默认端点前，必须先将用户原本的物理默认麦克风 Endpoint ID 原子落盘至
    /// `audio_endpoint_state.json`，确保进程崩溃或断电重启后仍能无损还原物理麦。
    fn activate_virtual_mic_as_default(
        &self,
        preferred_device_id: Option<&str>,
    ) -> Result<Option<AudioDeviceBrief>, AppError>;

    /// 关闭麦克风透传或远控会话断开时，恢复切换前持久化的用户原物理默认麦克风；无挂起备份时幂等返回 `Ok(false)`。
    fn restore_original_default_mic(&self) -> Result<bool, AppError>;

    /// 进程冷启动时扫描残留的 `audio_endpoint_state.json` 并执行自愈还原，防止异常退出导致用户物理麦克风失声。
    fn recover_stale_endpoint_on_startup(&self) -> Result<bool, AppError> {
        self.restore_original_default_mic()
    }
}
