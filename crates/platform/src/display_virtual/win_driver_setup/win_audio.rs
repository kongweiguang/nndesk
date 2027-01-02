//! Windows Steam 官方 WHQL 虚拟音频驱动安装与默认声卡保护还原实现。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, FreeLibrary, GetLastError},
        System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
    },
    core::PCWSTR,
};

use super::{find_steam_audio_driver_infs, win_vdd::ensure_elevated};
use crate::{
    error::InfraError,
    platform::{
        win_audio_endpoint::probe_paired_virtual_mic,
        win_policy_config_com::{
            capture_default_audio_endpoints_snapshot, restore_default_audio_endpoints_snapshot,
        },
        win_power_win32::to_wide_null,
    },
};

/// 等待 Windows `AudioEndpointBuilder` 建成 Steam 虚拟声卡 WASAPI 端点的最长时长（6 秒）。
const STEAM_AUDIO_PNP_WAIT_TIMEOUT: Duration = Duration::from_secs(6);
/// 轮询 Steam 虚拟声卡 WASAPI 端点就绪状态的间隔（250ms）。
const STEAM_AUDIO_PNP_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// `newdev.dll!DiInstallDriverW` 函数原型。
type DiInstallDriverWFn = unsafe extern "system" fn(
    hwnd_parent: isize,
    full_inf_path: *const u16,
    flags: u32,
    need_reboot: *mut i32,
) -> i32;

struct OwnedHModule(windows::Win32::Foundation::HMODULE);
impl Drop for OwnedHModule {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 `LoadLibraryExW` 加载的系统 DLL 句柄。
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
}

/// 安装本机 Steam 官方 WHQL 虚拟音频驱动，并严格保护用户原默认播放/录音设备不被劫持。
///
/// 根因防护流程（参照 `ref/Sunshine/src/platform/windows/audio.cpp`）：
/// 1. 调用 `DiInstallDriverW` 前采集系统原默认播放（`eRender`）与默认录音（`eCapture`）端点快照；
/// 2. 依次安装检测到的 Steam `.inf` 驱动；
/// 3. 安装完成后以 250ms 步进、上限 6 秒轮询 `probe_paired_virtual_mic(None)`，等待 Windows `AudioEndpointBuilder` 建成 WASAPI 端点；
/// 4. 无论轮询就绪、超时还是中途部分失败，最终均强制通过 `IPolicyConfig` 将用户原默认播放与录音设备恢复回去。
pub(super) fn setup_steam_virtual_audio_win() -> Result<String, InfraError> {
    let infs = find_steam_audio_driver_infs();
    if infs.is_empty() {
        return Err(InfraError::Unsupported {
            feature: "steam_virtual_audio_missing",
            reason: "未在本机检测到完整的 Steam 官方 WHQL 虚拟音频驱动（需包含 SteamStreamingMicrophone.inf，请先安装 Steam 或前往获取 VB-Cable）"
                .to_owned(),
        });
    }
    ensure_elevated(
        "setup_steam_virtual_audio",
        "启用 Steam WHQL 虚拟音频驱动需要管理员权限",
    )?;

    let dll_wide = to_wide_null("newdev.dll");
    // SAFETY: 显式传入 `LOAD_LIBRARY_SEARCH_SYSTEM32` 仅从 System32 加载官方 `newdev.dll`，防止 DLL 劫持。
    let module = unsafe {
        LoadLibraryExW(
            PCWSTR(dll_wide.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }
    .map_err(|err| InfraError::SystemControl {
        action: "setup_steam_virtual_audio",
        reason: format!("加载系统 newdev.dll 失败：{err}"),
    })?;
    let _lib_guard = OwnedHModule(module);

    // SAFETY: 在已加载的 `newdev.dll` 中查找导出符号 `DiInstallDriverW`。
    let proc_addr = unsafe { GetProcAddress(module, windows::core::s!("DiInstallDriverW")) }
        .ok_or_else(|| InfraError::SystemControl {
            action: "setup_steam_virtual_audio",
            reason: "系统 newdev.dll 缺少 DiInstallDriverW 导出函数".to_owned(),
        })?;
    // SAFETY: `DiInstallDriverW` Win32 ABI 签名为 `BOOL WINAPI DiInstallDriverW(HWND, LPCWSTR, DWORD, PBOOL)`。
    let di_install_driver: DiInstallDriverWFn =
        unsafe { std::mem::transmute::<_, DiInstallDriverWFn>(proc_addr) };

    // 1. 安装前保存原默认播放设备（eRender）与默认录音设备（eCapture）快照，防止 Windows 自动将默认声卡切到 Steam 虚拟设备导致全机静音。
    let default_audio_backup = capture_default_audio_endpoints_snapshot();

    // 2. 依次安装检测到的 .inf；遇错不提前 return，确保已安装半程时仍能执行第 4 步恢复默认声卡。
    let mut installed_names = Vec::with_capacity(infs.len());
    let mut any_reboot = false;
    let mut install_error: Option<InfraError> = None;
    for inf in &infs {
        let wide_path = to_wide_null(&inf.to_string_lossy());
        let mut need_reboot: i32 = 0;
        // SAFETY: 传入有效 NUL 结尾 INF 完整路径与可写 `need_reboot` 指针。
        let ok = unsafe { di_install_driver(0, wide_path.as_ptr(), 0, &mut need_reboot) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            install_error = Some(if err == ERROR_ACCESS_DENIED {
                InfraError::PermissionDenied {
                    action: "setup_steam_virtual_audio",
                    reason: format!(
                        "安装 {} 被拒绝访问（ERROR_ACCESS_DENIED）：请以管理员身份运行",
                        inf.display()
                    ),
                }
            } else {
                InfraError::SystemControl {
                    action: "setup_steam_virtual_audio",
                    reason: format!(
                        "调用 DiInstallDriverW 安装 {} 失败（Win32 错误码 {}）",
                        inf.display(),
                        err.0
                    ),
                }
            });
            break;
        }
        if need_reboot != 0 {
            any_reboot = true;
        }
        installed_names.push(
            inf.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("SteamAudio.inf")
                .to_owned(),
        );
    }

    // 3. 安装完成后轮询等待 Windows AudioEndpointBuilder 建成 WASAPI 端点（上限 6 秒，每 250ms 探测一次，就绪即提前结束）。
    let mut paired_ready = false;
    if install_error.is_none() {
        if probe_paired_virtual_mic(None).is_some() {
            paired_ready = true;
        } else {
            let deadline = Instant::now() + STEAM_AUDIO_PNP_WAIT_TIMEOUT;
            while Instant::now() < deadline {
                std::thread::sleep(STEAM_AUDIO_PNP_POLL_INTERVAL);
                if probe_paired_virtual_mic(None).is_some() {
                    paired_ready = true;
                    break;
                }
            }
        }
    }

    // 4. 无论轮询是否超时或安装是否中途失败，强制通过 IPolicyConfig 将用户原默认播放与录音设备恢复回去。
    if let Err(restore_err) = restore_default_audio_endpoints_snapshot(&default_audio_backup) {
        tracing::warn!(
            error = %restore_err,
            "启用 Steam 虚拟声卡后还原系统原默认音频设备出现部分失败"
        );
    }

    if let Some(err) = install_error {
        return Err(err);
    }

    let reboot_note = if any_reboot {
        "（系统提示可能需要重启后生效）"
    } else {
        ""
    };
    let pnp_note = if paired_ready {
        ""
    } else {
        "（驱动已注册，系统音频端点仍在初始化中，可稍后点击刷新）"
    };
    Ok(format!(
        "已启用 Steam 官方 WHQL 虚拟音频驱动：{}{reboot_note}{pnp_note}",
        installed_names.join("、")
    ))
}
