//! Windows 音频默认端点读写后端抽象、`IPolicyConfig` 生产实现与成对虚拟麦探测入口。
//!
//! 拆分自 `power/win_audio_endpoint.rs`。
//!
//! @author kongweiguang

use nndesk_domain::AudioDeviceBrief;

use crate::{
    error::InfraError,
    platform::win_audio_state::{
        CaptureEndpointInfo, DefaultCaptureSnapshot, PairedVirtualMicRoute,
        deduplicate_audio_device_briefs, enumerate_paired_virtual_mic_devices,
        resolve_paired_virtual_mic_devices,
    },
};

/// 录音默认端点读写后端抽象：生产使用 `WindowsPolicyConfigBackend`，集成测试注入零副作用内存模拟后端。
pub trait AudioEndpointBackend: Send + Sync {
    /// 列出全部在线播放输出设备。
    fn list_active_render_endpoints(&self) -> Result<Vec<AudioDeviceBrief>, InfraError> {
        Ok(Vec::new())
    }

    /// 列出全部在线录音输入设备。
    fn list_active_capture_endpoints(&self) -> Result<Vec<CaptureEndpointInfo>, InfraError>;

    /// 读取当前各角色默认录音设备快照。
    fn get_default_capture_snapshot(&self) -> Result<DefaultCaptureSnapshot, InfraError>;

    /// 将 `endpoint_id` 设为对应角色的默认录音设备。
    fn set_default_capture_endpoint(
        &self,
        endpoint_id: &str,
        set_console: bool,
        set_communications: bool,
        set_multimedia: bool,
    ) -> Result<(), InfraError>;
}

/// 基于真实 Windows `IMMDeviceEnumerator` + `IPolicyConfig`（含 `IPolicyConfigVista` 回退）的生产后端。
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPolicyConfigBackend;

impl AudioEndpointBackend for WindowsPolicyConfigBackend {
    fn list_active_render_endpoints(&self) -> Result<Vec<AudioDeviceBrief>, InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::enumerate_active_render_endpoints()
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    fn list_active_capture_endpoints(&self) -> Result<Vec<CaptureEndpointInfo>, InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::enumerate_active_capture_endpoints()
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }

    fn get_default_capture_snapshot(&self) -> Result<DefaultCaptureSnapshot, InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::query_default_capture_snapshot()
        }
        #[cfg(not(windows))]
        {
            Ok(DefaultCaptureSnapshot::default())
        }
    }

    fn set_default_capture_endpoint(
        &self,
        endpoint_id: &str,
        set_console: bool,
        set_communications: bool,
        set_multimedia: bool,
    ) -> Result<(), InfraError> {
        #[cfg(windows)]
        {
            crate::platform::win_policy_config_com::apply_default_capture_endpoint(
                endpoint_id,
                set_console,
                set_communications,
                set_multimedia,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = (endpoint_id, set_console, set_communications, set_multimedia);
            Err(InfraError::Unsupported {
                feature: "virtual_mic_default_switch",
                reason: "当前非 Windows 平台，不支持 IPolicyConfig 默认录音设备切换".to_owned(),
            })
        }
    }
}

/// 只读枚举当前 Windows 主机全部严格同家族成对可用的虚拟麦克风渲染+录音端点（非 Windows 返回空列表）。
pub fn enumerate_paired_virtual_mics() -> Vec<PairedVirtualMicRoute> {
    let backend = WindowsPolicyConfigBackend;
    let Ok(raw_renders) = backend.list_active_render_endpoints() else {
        return Vec::new();
    };
    let Ok(raw_captures) = backend.list_active_capture_endpoints() else {
        return Vec::new();
    };
    let renders = deduplicate_audio_device_briefs(raw_renders);
    let captures = deduplicate_audio_device_briefs(
        raw_captures
            .into_iter()
            .map(|ep| AudioDeviceBrief {
                id: ep.id,
                name: ep.friendly_name,
                is_default: false,
                is_virtual: ep.is_virtual_mic,
            })
            .collect(),
    );
    enumerate_paired_virtual_mic_devices(&renders, &captures)
}

/// 只读探测当前 Windows 主机是否存在严格同家族成对可用的虚拟麦克风渲染+录音端点（非 Windows 返回 `None`）。
pub fn probe_paired_virtual_mic(preferred: Option<&str>) -> Option<PairedVirtualMicRoute> {
    let backend = WindowsPolicyConfigBackend;
    let renders = deduplicate_audio_device_briefs(backend.list_active_render_endpoints().ok()?);
    let captures = deduplicate_audio_device_briefs(
        backend
            .list_active_capture_endpoints()
            .ok()?
            .into_iter()
            .map(|ep| AudioDeviceBrief {
                id: ep.id,
                name: ep.friendly_name,
                is_default: false,
                is_virtual: ep.is_virtual_mic,
            })
            .collect(),
    );
    resolve_paired_virtual_mic_devices(&renders, &captures, preferred)
}

/// 只读探测当前 Windows 主机是否存在严格成对可用的虚拟麦克风端点，供能力上报与驱动健康卡片共用。
pub fn has_paired_virtual_mic_endpoint() -> bool {
    probe_paired_virtual_mic(None).is_some()
}
