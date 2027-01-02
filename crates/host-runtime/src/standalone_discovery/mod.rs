//! 目录路径授权、进程树绑定和跨发现器的会话编号映射。
//! @author kongweiguang

use super::*;
use nndesk_application::ports::system::stable_app_id;
use nndesk_infrastructure::platform::win_apps::{
    running::normalize_win_path, standalone_target_path,
};

const NOTEPAD_PACKAGE: &str = "Microsoft.WindowsNotepad_8wekyb3d8bbwe";

/// 仅系统目录入口可使用包身份特例，快捷方式不能继承该授权。
pub(super) fn is_system_notepad_entry(app: &str, path: &str, system: &str) -> bool {
    path == system && app == stable_app_id(system)
}

/// 只有系统入口本身和经系统查询的微软包族都吻合时才允许不同镜像路径。
pub(super) fn is_system_notepad_candidate(system_entry: bool, family: Option<&str>) -> bool {
    system_entry && family.is_some_and(|value| value.eq_ignore_ascii_case(NOTEPAD_PACKAGE))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LaunchDiscoveryDecision {
    Start,
    Attach,
    Reject,
}

/// 发现不确定时拒绝启动；重连只能附着已确认的合格窗口。
pub(super) fn launch_discovery_decision(
    has_main: bool,
    failed: bool,
    reattach: bool,
) -> LaunchDiscoveryDecision {
    if failed {
        LaunchDiscoveryDecision::Reject
    } else if has_main {
        LaunchDiscoveryDecision::Attach
    } else if reattach {
        LaunchDiscoveryDecision::Reject
    } else {
        LaunchDiscoveryDecision::Start
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn GetPackageFamilyName(
        process: windows_sys::Win32::Foundation::HANDLE,
        length: *mut u32,
        name: *mut u16,
    ) -> i32;
}

/// 直接向系统查询 System32 路径，不能信任环境变量或调用方路径。
pub(super) fn system_notepad_path() -> Option<String> {
    #[cfg(windows)]
    {
        let mut buffer = [0u16; 32768];
        let size =
            unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        if size == 0 || size >= buffer.len() {
            return None;
        }
        let directory = String::from_utf16(&buffer[..size]).ok()?;
        Some(normalize_win_path(&format!(
            "{}\\notepad.exe",
            directory.trim_end_matches('\\')
        )))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 同一进程句柄读取镜像、创建时间及所需包族，防止 PID 复用扩权。
pub(super) fn verified_process(
    pid: u32,
    snapshot_image: &str,
    package: bool,
) -> Option<(u64, Option<String>)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, FILETIME},
            System::Threading::{
                GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                QueryFullProcessImageNameW,
            },
        };
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut image = [0u16; 32768];
        let mut image_length = image.len() as u32;
        let image_ok =
            unsafe { QueryFullProcessImageNameW(handle, 0, image.as_mut_ptr(), &mut image_length) }
                != 0;
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let time_ok =
            unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
                != 0;
        let mut family = [0u16; 256];
        let mut family_length = family.len() as u32;
        let family_status = if package {
            unsafe { GetPackageFamilyName(handle, &mut family_length, family.as_mut_ptr()) }
        } else {
            15700
        };
        unsafe {
            CloseHandle(handle);
        }
        if !image_ok || !time_ok {
            return None;
        }
        let actual = normalize_win_path(&String::from_utf16(&image[..image_length as usize]).ok()?);
        if actual != snapshot_image {
            return None;
        }
        let time = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        if time == 0 {
            return None;
        }
        let family = if family_status == 15700 {
            None
        } else if family_status == 0 && family_length > 0 && family_length as usize <= family.len()
        {
            Some(String::from_utf16(&family[..family_length as usize - 1]).ok()?)
        } else {
            return None;
        };
        Some((time, family))
    }
    #[cfg(not(windows))]
    {
        let _ = (pid, snapshot_image, package);
        None
    }
}

pub(super) mod state;

#[cfg(test)]
#[path = "../../tests/suites/standalone_discovery.rs"]
mod tests;

/// 只沿归属边向下扩展已授权根节点，避免重连时包含祖先或同级窗口。
pub(super) fn selected_descendants(
    roots: &HashSet<u64>,
    edges: &[(u64, Option<u64>)],
) -> HashSet<u64> {
    let mut selected = roots.clone();
    loop {
        let before = selected.len();
        for (id, parent) in edges {
            if parent.is_some_and(|parent| selected.contains(&parent)) {
                selected.insert(*id);
            }
        }
        if selected.len() == before {
            return selected;
        }
    }
}

/// 单次发现遗漏（隐藏、cloak、DWM/几何读取失败等）的宽限扫描次数；约 2 秒（250ms 周期）。
const DISCOVERY_MISS_GRACE_SCANS: u32 = 8;

/// 已跟踪窗口在本次扫描缺失时的生命周期决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MissingWindowDecision {
    /// 暂隐或枚举故障，保留逻辑归属与稳定编号。
    Retain { misses: u32 },
    /// 已确认原生实例失效或超过宽限，允许摘除并回收编号。
    Remove,
}

/// 区分瞬时不可见/枚举失败与确认关闭：实例令牌失效立即摘除，进程快照错误不累计遗漏，正常暂隐限次保留。
pub(super) fn decide_missing_window(
    still_valid: bool,
    enumeration_failed: bool,
    previous_misses: u32,
) -> MissingWindowDecision {
    if !still_valid {
        return MissingWindowDecision::Remove;
    }
    let misses = if enumeration_failed {
        previous_misses
    } else {
        previous_misses.saturating_add(1)
    };
    if misses <= DISCOVERY_MISS_GRACE_SCANS {
        MissingWindowDecision::Retain { misses }
    } else {
        MissingWindowDecision::Remove
    }
}

/// 同 PID 不等于同进程，窗口令牌必须对应已验证的创建时间。
pub(super) fn identity_matches(expected: Option<&u64>, actual: u64) -> bool {
    actual != 0 && expected == Some(&actual)
}

/// 同一进程实例保留首个入口归属，避免不同路径抢占既有窗口。
pub(super) fn claim_process_owner(
    owners: &mut BTreeMap<(u32, u64), String>,
    pid: u32,
    time: u64,
    app: &str,
) -> bool {
    owners
        .entry((pid, time))
        .or_insert_with(|| app.to_owned())
        .as_str()
        == app
}

/// 首次启动要求主窗口，重连允许用户重新选择仍存活的非瞬态窗口。
pub(super) fn eligible_window(window: &Window, app: &str, reattach: bool) -> bool {
    window.app_id == app
        && window.rect.width > 0
        && window.rect.height > 0
        && if reattach {
            !matches!(
                window.kind,
                Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
            )
        } else {
            window.kind == Kind::Main
        }
}

/// 包路径仅用于拒绝潜在重复入口，绝不能据此授予窗口权限。
fn is_packaged_notepad_path(path: &str) -> bool {
    let mut parts = path.rsplit('\\');
    parts.next() == Some("notepad.exe")
        && parts.next() == Some("notepad")
        && parts.next().is_some_and(|package| {
            package.starts_with("microsoft.windowsnotepad_") && package.ends_with("_8wekyb3d8bbwe")
        })
        && parts.next() == Some("windowsapps")
}

/// 系统目录无法查询时保守拒绝可能与包入口冲突的记事本路径。
fn duplicate_image_with_system(
    apps: &BTreeMap<String, String>,
    app: &str,
    image: &str,
    system: Option<&str>,
) -> bool {
    let is_system =
        |path: &str| system.map_or_else(|| path.ends_with("\\notepad.exe"), |value| path == value);
    apps.iter().any(|(other, path)| {
        other != app
            && (path == image
                || (is_system(path) && is_packaged_notepad_path(image))
                || (is_system(image) && is_packaged_notepad_path(path)))
    })
}

/// 未启动前也排斥系统入口与同一应用包，防止并发启动许可。
pub(super) fn duplicate_image(apps: &BTreeMap<String, String>, app: &str, image: &str) -> bool {
    duplicate_image_with_system(apps, app, image, system_notepad_path().as_deref())
}

/// 目录项与稳定标识必须同时一致，启动时仅使用宿主返回的路径和名称。
pub(super) fn resolve(
    app: &str,
    path: &str,
    system: &dyn HostPowerControlPort,
) -> Option<(String, String, String)> {
    if stable_app_id(path) != app {
        return None;
    }
    let entry = system
        .list_apps_catalog_v2()
        .map_err(|error| tracing::warn!(%error,"应用目录不可用"))
        .ok()?
        .into_iter()
        .find(|entry| stable_app_id(&entry.executable_path) == app)?;
    let path = entry.executable_path;
    let image = standalone_target_path(&path)?;
    Some((entry.name, path, image))
}
