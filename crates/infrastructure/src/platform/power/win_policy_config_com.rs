//! Windows `IPolicyConfig`（含 `IPolicyConfigVista` 回退 CLSID）未公开 COM 绑定与录音端点枚举实现。
//!
//! 设计要点与安全约束：
//! - 依次尝试 `(CPolicyConfigClient, IPolicyConfig)` -> `(CPolicyConfigClient, IPolicyConfig10)` ->
//!   `(CPolicyConfigClient, IPolicyConfigWin7)` -> `(CPolicyConfigClient, IPolicyConfigVista)` ->
//!   `(CPolicyConfigVistaClient, IPolicyConfigVista)` 五级回退，覆盖全部 Windows 版本；
//! - 所有 COM 裸指针均由 RAII 包装保证在 `CoUninitialize` 前执行 `Release` / `CoTaskMemFree` / `PropVariantClear`。
//!
//! @author kongweiguang

#![cfg(windows)]

mod raw_com;

use windows::Win32::{
    Media::Audio::{
        DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
        eCommunications, eConsole, eMultimedia, eRender,
    },
    System::Com::{CLSCTX_ALL, CoCreateInstance},
};

use self::raw_com::{ComInitGuard, OwnedCoTaskMem, OwnedPolicyConfig, read_device_id_and_name};
use crate::{
    error::InfraError,
    platform::win_audio_endpoint::{
        CaptureEndpointInfo, DefaultCaptureSnapshot, classify_virtual_microphone_rank,
        deduplicate_audio_device_briefs, is_virtual_render_endpoint_name,
    },
};

/// 枚举当前系统中所有在线（`DEVICE_STATE_ACTIVE`）的扬声器/播放输出端点。
pub(crate) fn enumerate_active_render_endpoints()
-> Result<Vec<nndesk_domain::AudioDeviceBrief>, InfraError> {
    let _com = ComInitGuard::init_mta()?;
    {
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|err| InfraError::SystemControl {
            action: "enum_render_endpoints",
            reason: format!("创建 IMMDeviceEnumerator 失败：{err}"),
        })?;
        let default_render_id = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|dev| {
                let id_ptr = unsafe { dev.GetId() }.ok()?;
                let guard = OwnedCoTaskMem(id_ptr);
                unsafe { guard.0.to_string() }.ok()
            });
        let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
            .map_err(|err| InfraError::SystemControl {
                action: "enum_render_endpoints",
                reason: format!("EnumAudioEndpoints(eRender) 失败：{err}"),
            })?;
        let count = unsafe { collection.GetCount() }.unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            if let Ok(dev) = unsafe { collection.Item(idx) }
                && let Ok((id, friendly_name)) = read_device_id_and_name(&dev)
                && !id.is_empty()
            {
                let is_default = default_render_id
                    .as_deref()
                    .is_some_and(|def| def.eq_ignore_ascii_case(&id));
                let is_virtual = is_virtual_render_endpoint_name(&friendly_name);
                out.push(nndesk_domain::AudioDeviceBrief {
                    id,
                    name: friendly_name,
                    is_default,
                    is_virtual,
                });
            }
        }
        Ok(deduplicate_audio_device_briefs(out))
    }
}

/// 枚举当前系统中所有在线（`DEVICE_STATE_ACTIVE`）的录音输入端点。
pub(crate) fn enumerate_active_capture_endpoints() -> Result<Vec<CaptureEndpointInfo>, InfraError> {
    let _com = ComInitGuard::init_mta()?;
    {
        // SAFETY: 创建标准 `MMDeviceEnumerator` 并枚举在线 `eCapture` 设备集合。
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|err| InfraError::SystemControl {
            action: "enum_capture_endpoints",
            reason: format!("创建 IMMDeviceEnumerator 失败：{err}"),
        })?;
        let collection = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) }
            .map_err(|err| InfraError::SystemControl {
                action: "enum_capture_endpoints",
                reason: format!("EnumAudioEndpoints(eCapture) 失败：{err}"),
            })?;
        let count = unsafe { collection.GetCount() }.unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            if let Ok(dev) = unsafe { collection.Item(idx) }
                && let Ok((id, friendly_name)) = read_device_id_and_name(&dev)
                && !id.is_empty()
            {
                let virtual_rank = classify_virtual_microphone_rank(&friendly_name);
                out.push(CaptureEndpointInfo {
                    id,
                    friendly_name,
                    is_virtual_mic: virtual_rank.is_some(),
                    virtual_rank,
                });
            }
        }
        Ok(out)
    }
}

/// 查询指定音频流向（`eRender` 或 `eCapture`）的当前默认设备（`eConsole`、`eCommunications`、`eMultimedia`）Endpoint ID 快照。
///
/// 设计原因：与 `eCapture` 和 `eRender` 复用同一 COM 枚举逻辑，避免两套重复的 `IMMDeviceEnumerator` 资源释放样板。
fn query_default_snapshot_for_flow(
    data_flow: EDataFlow,
    action: &'static str,
) -> Result<DefaultCaptureSnapshot, InfraError> {
    let _com = ComInitGuard::init_mta()?;
    {
        // SAFETY: 创建标准 `MMDeviceEnumerator` 并只读查询指定流向的各角色默认端点 ID。
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|err| InfraError::SystemControl {
            action,
            reason: format!("创建 IMMDeviceEnumerator 失败：{err}"),
        })?;
        let get_role = |role: ERole| -> Option<String> {
            let dev = unsafe { enumerator.GetDefaultAudioEndpoint(data_flow, role) }.ok()?;
            let id_ptr = unsafe { dev.GetId() }.ok()?;
            let guard = OwnedCoTaskMem(id_ptr);
            let s = unsafe { guard.0.to_string() }.ok()?;
            (!s.is_empty()).then_some(s)
        };
        Ok(DefaultCaptureSnapshot {
            console_id: get_role(eConsole),
            communications_id: get_role(eCommunications),
            multimedia_id: get_role(eMultimedia),
        })
    }
}

/// 查询当前系统默认录音设备（`eCapture`：`eConsole`、`eCommunications`、`eMultimedia`）的 Endpoint ID 快照。
pub(crate) fn query_default_capture_snapshot() -> Result<DefaultCaptureSnapshot, InfraError> {
    query_default_snapshot_for_flow(eCapture, "query_default_capture")
}

/// 查询当前系统默认播放设备（`eRender`：`eConsole`、`eCommunications`、`eMultimedia`）的 Endpoint ID 快照。
///
/// 设计原因：供驱动安装（如 Steam 虚拟声卡）在调用 `DiInstallDriverW` 前保存原默认扬声器，安装后还原，防止全机静音。
pub(crate) fn query_default_render_snapshot() -> Result<DefaultCaptureSnapshot, InfraError> {
    query_default_snapshot_for_flow(eRender, "query_default_render")
}

/// 通过 `IPolicyConfig`（含 `IPolicyConfigVista` 回退）将指定音频端点设为目标音频角色默认设备。
fn apply_default_endpoint_roles(
    endpoint_id: &str,
    set_console: bool,
    set_communications: bool,
    set_multimedia: bool,
    empty_reason: &str,
) -> Result<(), InfraError> {
    if endpoint_id.trim().is_empty() {
        return Err(InfraError::invalid_input("endpoint_id", empty_reason));
    }
    let wide_id: Vec<u16> = endpoint_id
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let _com = ComInitGuard::init_mta()?;
    {
        let policy = OwnedPolicyConfig::instantiate()?;
        if set_console {
            policy.set_default(&wide_id, eConsole)?;
        }
        if set_communications {
            policy.set_default(&wide_id, eCommunications)?;
        }
        if set_multimedia {
            policy.set_default(&wide_id, eMultimedia)?;
        }
        Ok(())
    }
}

/// 通过 `IPolicyConfig`（含 `IPolicyConfigVista` 回退）将指定录音端点（`eCapture`）设为目标音频角色默认设备。
pub(crate) fn apply_default_capture_endpoint(
    endpoint_id: &str,
    set_console: bool,
    set_communications: bool,
    set_multimedia: bool,
) -> Result<(), InfraError> {
    apply_default_endpoint_roles(
        endpoint_id,
        set_console,
        set_communications,
        set_multimedia,
        "录音设备 Endpoint ID 不能为空",
    )
}

/// 通过 `IPolicyConfig`（含 `IPolicyConfigVista` 回退）将指定播放端点（`eRender`）设为目标音频角色默认设备。
///
/// 设计原因：Windows `IPolicyConfig::SetDefaultEndpoint` 按 Endpoint ID 区分播放/录音流向，
/// 独立封装 `eRender` 入口以便驱动安装后显式还原原默认扬声器并保持语义清晰。
pub(crate) fn apply_default_render_endpoint(
    endpoint_id: &str,
    set_console: bool,
    set_communications: bool,
    set_multimedia: bool,
) -> Result<(), InfraError> {
    apply_default_endpoint_roles(
        endpoint_id,
        set_console,
        set_communications,
        set_multimedia,
        "播放设备 Endpoint ID 不能为空",
    )
}

/// 驱动安装前采集的系统默认播放（`eRender`）与默认录音（`eCapture`）端点双快照。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DefaultAudioEndpointsSnapshot {
    pub render: DefaultCaptureSnapshot,
    pub capture: DefaultCaptureSnapshot,
}

impl DefaultAudioEndpointsSnapshot {
    /// 判断播放与录音默认端点快照是否均为空（如无头主机此前无任何默认声卡）。
    pub(crate) fn is_empty(&self) -> bool {
        let snap_empty = |snap: &DefaultCaptureSnapshot| {
            snap.console_id.is_none()
                && snap.communications_id.is_none()
                && snap.multimedia_id.is_none()
        };
        snap_empty(&self.render) && snap_empty(&self.capture)
    }
}

/// 采集当前系统默认播放（`eRender`）与默认录音（`eCapture`）端点双快照。
///
/// 设计取舍：单向查询失败（例如无头主机尚无音箱或无麦克风）容错留空，不阻断后续驱动安装，但确保所有已存在的默认设备均被完整记录。
pub(crate) fn capture_default_audio_endpoints_snapshot() -> DefaultAudioEndpointsSnapshot {
    DefaultAudioEndpointsSnapshot {
        render: query_default_render_snapshot().unwrap_or_default(),
        capture: query_default_capture_snapshot().unwrap_or_default(),
    }
}

/// 按快照强制恢复系统原默认播放（`eRender`）与原默认录音（`eCapture`）端点的三类角色。
///
/// 约束说明：单项角色恢复失败不中断其他角色及另一流向的恢复，最大限度避免安装虚拟声卡后全机静音或劫持物理麦克风。
pub(crate) fn restore_default_audio_endpoints_snapshot(
    snapshot: &DefaultAudioEndpointsSnapshot,
) -> Result<(), InfraError> {
    if snapshot.is_empty() {
        return Ok(());
    }
    let mut failures = Vec::new();
    restore_single_flow_roles(
        &snapshot.render,
        "播放(eRender)",
        apply_default_render_endpoint,
        &mut failures,
    );
    restore_single_flow_roles(
        &snapshot.capture,
        "录音(eCapture)",
        apply_default_capture_endpoint,
        &mut failures,
    );
    if failures.is_empty() {
        Ok(())
    } else {
        Err(InfraError::SystemControl {
            action: "restore_default_audio_endpoints",
            reason: failures.join("；"),
        })
    }
}

/// 逐角色恢复单一流向的默认音频端点，确保各角色独立互不阻断。
fn restore_single_flow_roles<F>(
    snap: &DefaultCaptureSnapshot,
    flow_label: &str,
    apply_fn: F,
    failures: &mut Vec<String>,
) where
    F: Fn(&str, bool, bool, bool) -> Result<(), InfraError>,
{
    let roles = [
        (snap.console_id.as_deref(), true, false, false, "eConsole"),
        (
            snap.multimedia_id.as_deref(),
            false,
            false,
            true,
            "eMultimedia",
        ),
        (
            snap.communications_id.as_deref(),
            false,
            true,
            false,
            "eCommunications",
        ),
    ];
    for (maybe_id, set_console, set_comm, set_mm, role_name) in roles {
        if let Some(id) = maybe_id.map(str::trim).filter(|s| !s.is_empty())
            && let Err(err) = apply_fn(id, set_console, set_comm, set_mm)
        {
            failures.push(format!("还原默认{flow_label}/{role_name} 失败：{err}"));
        }
    }
}
