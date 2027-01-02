//! 主控端按端点 ID 分层的会话媒体偏好持久化（已下沉至零 UI 依赖的 `nndesk-client-runtime`）。
//!
//! @author kongweiguang

pub use nndesk_client_runtime::device_prefs::{
    DeviceSessionPrefs, MAX_DEVICE_MEDIA_PREFS, SESSION_DEVICE_PREFS_FILE,
    SessionDevicePrefsStore, clamp_audio_volume, effective_prefer_hardware_codec,
};
