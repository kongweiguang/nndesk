//! Windows 活动物理控制台登录用户身份与 Known Folder 目录只读解析子模块。
//!
//! 安全约束：
//! - 仅通过已验证的 `WTSQueryUserToken` 交互用户令牌调用 `SHGetKnownFolderPath`，
//!   绝不根据 ProfileList 或目录名猜测归属用户。
//!
//! @author kongweiguang

use std::path::PathBuf;

#[cfg(windows)]
use super::{OwnedWinHandle, active_console_session_id};

/// 当前物理控制台已登录交互式用户的标准目录集合（供 `LocalSystem` 服务定位真实用户目录）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActiveConsoleUserDirs {
    /// 解析该快照时的活动物理控制台会话 ID，用于后续活体身份核验。
    pub session_id: Option<u32>,
    /// 活动控制台登录用户的真实 SID（用于限制 ProfileList 兜底，禁止跨用户漂移）。
    pub user_sid: Option<String>,
    pub profile: Option<PathBuf>,
    pub desktop: Option<PathBuf>,
    pub downloads: Option<PathBuf>,
    pub documents: Option<PathBuf>,
    pub pictures: Option<PathBuf>,
    pub videos: Option<PathBuf>,
    pub music: Option<PathBuf>,
}

/// 同一次 WTS 查询得到的已验证交互用户上下文；令牌仅在当前内部调用链中持有并自动关闭。
#[cfg(windows)]
struct ActiveConsoleUserContext {
    session_id: u32,
    token: OwnedWinHandle,
    user_sid: String,
}

/// 只读查询当前活动物理控制台的会话 ID 与已验证交互用户 SID，供目录快照和活体身份核验复用。
#[cfg(windows)]
fn query_active_console_user_context() -> Option<ActiveConsoleUserContext> {
    use core::ffi::c_void;
    use windows::Win32::Foundation::HANDLE;

    #[link(name = "wtsapi32")]
    unsafe extern "system" {
        fn WTSQueryUserToken(session_id: u32, ph_token: *mut *mut c_void) -> i32;
    }

    let Some(session_id) = active_console_session_id() else {
        tracing::debug!(stage = "active_console_session", "无活跃物理控制台会话");
        return None;
    };
    let mut raw_token: *mut c_void = core::ptr::null_mut();
    // SAFETY: 仅查询当前活动物理控制台会话的真实登录用户令牌，并立即交由 `OwnedWinHandle` 托管关闭。
    let ok = unsafe { WTSQueryUserToken(session_id, &mut raw_token) };
    if ok == 0 || raw_token.is_null() {
        let error_code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        tracing::debug!(
            stage = "wts_query_user_token",
            error_code,
            "活动控制台会话没有可查询的登录用户令牌"
        );
        return None;
    }
    let token = OwnedWinHandle(HANDLE(raw_token));
    let user_sid = crate::platform::win_user_process::token_user_sid_string_raw(raw_token);
    let Some(user_sid) =
        user_sid.filter(|sid| crate::platform::win_user_process::is_interactive_user_sid(sid))
    else {
        tracing::debug!(stage = "token_user_identity", "未取得已验证的交互用户身份");
        return None;
    };
    Some(ActiveConsoleUserContext {
        session_id,
        token,
        user_sid,
    })
}

/// 返回当前活跃物理控制台的 `(session_id, verified_interactive_user_sid)`；无已验证用户时返回 `None`。
#[cfg(windows)]
pub fn resolve_active_console_user_identity() -> Option<(u32, String)> {
    let context = query_active_console_user_context()?;
    Some((context.session_id, context.user_sid))
}

/// 非 Windows 平台无 Windows 控制台会话令牌概念，返回 `None`。
#[cfg(not(windows))]
pub fn resolve_active_console_user_identity() -> Option<(u32, String)> {
    None
}

/// 在 Windows `LocalSystem` 服务上下文中通过已验证用户令牌与 `SHGetKnownFolderPath`
/// 解析当前物理控制台登录用户的真实 Known Folder；绝不根据 ProfileList 或目录名猜测归属。
#[cfg(windows)]
pub fn resolve_active_console_user_known_dirs() -> Option<ActiveConsoleUserDirs> {
    use core::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GuidRaw {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_Profile  {5E6C858F-0E22-4760-9AFE-EA3317B67173}
    const FOLDERID_PROFILE: GuidRaw = GuidRaw {
        data1: 0x5E6C_858F,
        data2: 0x0E22,
        data3: 0x4760,
        data4: [0x9A, 0xFE, 0xEA, 0x33, 0x17, 0xB6, 0x71, 0x73],
    };
    // FOLDERID_Desktop  {B4BFCC3A-DB2C-424C-B029-7FE99A87C641}
    const FOLDERID_DESKTOP: GuidRaw = GuidRaw {
        data1: 0xB4BF_CC3A,
        data2: 0xDB2C,
        data3: 0x424C,
        data4: [0xB0, 0x29, 0x7F, 0xE9, 0x9A, 0x87, 0xC6, 0x41],
    };
    // FOLDERID_Downloads {374DE290-123F-4565-9164-39C4925E467B}
    const FOLDERID_DOWNLOADS: GuidRaw = GuidRaw {
        data1: 0x374D_E290,
        data2: 0x123F,
        data3: 0x4565,
        data4: [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B],
    };
    // FOLDERID_Documents {FDD39AD0-238F-46AF-ADB4-6C85480369C7}
    const FOLDERID_DOCUMENTS: GuidRaw = GuidRaw {
        data1: 0xFDD3_9AD0,
        data2: 0x238F,
        data3: 0x46AF,
        data4: [0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7],
    };
    // FOLDERID_Pictures {33E28130-4E1E-4676-835A-98395C3BC3BB}
    const FOLDERID_PICTURES: GuidRaw = GuidRaw {
        data1: 0x33E2_8130,
        data2: 0x4E1E,
        data3: 0x4676,
        data4: [0x83, 0x5A, 0x98, 0x39, 0x5C, 0x3B, 0xC3, 0xBB],
    };
    // FOLDERID_Videos {18989B1D-99B5-455B-841C-AB7C74E4DDFC}
    const FOLDERID_VIDEOS: GuidRaw = GuidRaw {
        data1: 0x1898_9B1D,
        data2: 0x99B5,
        data3: 0x455B,
        data4: [0x84, 0x1C, 0xAB, 0x7C, 0x74, 0xE4, 0xDD, 0xFC],
    };
    // FOLDERID_Music {4BD8D571-6D19-48D3-BE97-422220080E43}
    const FOLDERID_MUSIC: GuidRaw = GuidRaw {
        data1: 0x4BD8_D571,
        data2: 0x6D19,
        data3: 0x48D3,
        data4: [0xBE, 0x97, 0x42, 0x22, 0x20, 0x08, 0x0E, 0x43],
    };

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const GuidRaw,
            dw_flags: u32,
            h_token: *mut c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut c_void);
    }

    unsafe fn query_folder(
        token: *mut c_void,
        guid: &GuidRaw,
        stage: &'static str,
    ) -> Option<PathBuf> {
        let mut raw_ptr: *mut u16 = core::ptr::null_mut();
        // SAFETY: `guid` 指向有效静态 GUID，`token` 为已打开的用户令牌，返回指针立即通过 `CoTaskMemFree` 释放。
        let hr = unsafe { SHGetKnownFolderPath(guid, 0, token, &mut raw_ptr) };
        if hr != 0 {
            tracing::debug!(stage, hresult = hr, "解析活动控制台用户 Known Folder 失败");
            return None;
        }
        if raw_ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        while len < 32_768 && unsafe { *raw_ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { core::slice::from_raw_parts(raw_ptr, len) };
        let path_str = String::from_utf16_lossy(slice);
        // SAFETY: `raw_ptr` 由 `SHGetKnownFolderPath` 分配，此处仅释放一次。
        unsafe { CoTaskMemFree(raw_ptr.cast()) };
        let trimmed = path_str.trim();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    }

    let ActiveConsoleUserContext {
        session_id,
        token,
        user_sid,
    } = query_active_console_user_context()?;
    // `token` 在全部 Known Folder 查询期间存活，原始句柄仅用于只读查询。
    let raw_token = token.0.0;
    let dirs = ActiveConsoleUserDirs {
        session_id: Some(session_id),
        user_sid: Some(user_sid),
        profile: unsafe { query_folder(raw_token, &FOLDERID_PROFILE, "folder_profile") },
        desktop: unsafe { query_folder(raw_token, &FOLDERID_DESKTOP, "folder_desktop") },
        downloads: unsafe { query_folder(raw_token, &FOLDERID_DOWNLOADS, "folder_downloads") },
        documents: unsafe { query_folder(raw_token, &FOLDERID_DOCUMENTS, "folder_documents") },
        pictures: unsafe { query_folder(raw_token, &FOLDERID_PICTURES, "folder_pictures") },
        videos: unsafe { query_folder(raw_token, &FOLDERID_VIDEOS, "folder_videos") },
        music: unsafe { query_folder(raw_token, &FOLDERID_MUSIC, "folder_music") },
    };
    if dirs.profile.is_none()
        && dirs.desktop.is_none()
        && dirs.downloads.is_none()
        && dirs.documents.is_none()
        && dirs.pictures.is_none()
        && dirs.videos.is_none()
        && dirs.music.is_none()
    {
        None
    } else {
        Some(dirs)
    }
}

/// 非 Windows 平台无 Windows 控制台会话令牌概念，返回 `None`。
#[cfg(not(windows))]
pub fn resolve_active_console_user_known_dirs() -> Option<ActiveConsoleUserDirs> {
    None
}

/// 读取当前进程令牌所属 SID，仅当其为真实非 `SYSTEM` 交互用户时返回（用于限制 ProfileList 兜底）。
#[cfg(windows)]
pub fn current_process_non_system_user_sid() -> Option<String> {
    use windows::Win32::Security::TOKEN_QUERY;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut raw_token = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: 打开当前进程只读查询令牌，成功后立即交由 `OwnedWinHandle` 关闭。
    let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) };
    if opened.is_err() || raw_token.is_invalid() {
        return None;
    }
    let guard = OwnedWinHandle(raw_token);
    let sid = crate::platform::win_user_process::token_user_sid_string_raw(guard.0.0)?;
    crate::platform::win_user_process::is_interactive_user_sid(&sid).then_some(sid)
}

/// 非 Windows 平台不存在 Windows 登录 SID。
#[cfg(not(windows))]
pub fn current_process_non_system_user_sid() -> Option<String> {
    None
}
