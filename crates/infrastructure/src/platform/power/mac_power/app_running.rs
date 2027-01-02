//! macOS 运行中应用与窗口标题快照：`NSWorkspace.runningApplications` + `CGWindowListCopyWindowInfo`
//! 的只读采集、解析与纯函数匹配。
//!
//! 设计取舍：
//! - 不引入 ObjC 绑定依赖，通过单次只读 JXA（`osascript -l JavaScript`）同时采集
//!   `NSWorkspace.sharedWorkspace.runningApplications`（精确拿 `bundleURL`/`executableURL`/`pid`）
//!   与 `CGWindowListCopyWindowInfo`（普通层级 `layer == 0` 的可见窗口标题），并保留 `ps` 作为降级兜底；
//! - 解析与匹配全部为纯函数，可在任意平台用假 JSON / 假快照做单元测试；
//! - 匹配规则：进程 `bundle_path` 与 `.app` 路径一致，或 `command` 以 `<app>/Contents/MacOS/` 开头
//!   （不把独立 Helper 误判为主应用）；
//! - 窗口标题受 macOS 屏幕录制权限约束，未授权时 `window_titles` 为空但 `is_running` 仍由
//!   `NSWorkspace.runningApplications` 准确给出；外部命令带超时保护，失败降级为空快照。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::{process::Command, sync::mpsc, thread, time::Duration};

use serde::Deserialize;

/// 单个应用最多保留的窗口标题数。
pub const MAX_WINDOW_TITLES_PER_APP: usize = 8;

/// 外部只读采集命令最长等待时间。
#[cfg(target_os = "macos")]
const SNAPSHOT_COMMAND_TIMEOUT: Duration = Duration::from_secs(3);

/// 通过 JXA 同时查询 `NSWorkspace.runningApplications` 与 `CGWindowListCopyWindowInfo`（layer 0 可见窗口）。
#[cfg(target_os = "macos")]
const RUNNING_APPS_AND_WINDOWS_JXA: &str = r#"ObjC.import('AppKit');
ObjC.import('CoreGraphics');
var running = ObjC.unwrap($.NSWorkspace.sharedWorkspace.runningApplications).map(function (a) {
  var b = a.bundleURL;
  var e = a.executableURL;
  return {
    pid: a.processIdentifier,
    bundle_path: b && b.path ? ObjC.unwrap(b.path) : null,
    command: e && e.path ? ObjC.unwrap(e.path) : ""
  };
});
var raw = $.CGWindowListCopyWindowInfo($.kCGWindowListOptionOnScreenOnly | $.kCGWindowListExcludeDesktopElements, 0);
var list = ObjC.deepUnwrap(ObjC.castRefToObject(raw)) || [];
var windows = list.filter(function (w) { return w.kCGWindowLayer === 0 && w.kCGWindowName; }).map(function (w) {
  return { pid: w.kCGWindowOwnerPID, name: w.kCGWindowName };
});
JSON.stringify({ processes: running, windows: windows });"#;

/// 运行中的 macOS 应用进程快照项（支持 `NSWorkspace.runningApplications` 的 `bundle_path` 与 `command`）。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct MacProcess {
    pub pid: u32,
    #[serde(default)]
    pub bundle_path: Option<String>,
    #[serde(default)]
    pub command: String,
}

/// 屏幕上可见窗口（所属进程 pid 与标题）。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
pub struct MacWindow {
    pub pid: u32,
    #[serde(rename = "name")]
    pub title: String,
}

/// macOS 运行状态快照（运行中进程列表 + 可见窗口标题列表）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize)]
pub struct MacRunningSnapshot {
    #[serde(default)]
    pub processes: Vec<MacProcess>,
    #[serde(default)]
    pub windows: Vec<MacWindow>,
}

/// 解析 `ps -axo pid=,comm=` 降级输出（每行 `pid 命令路径`），忽略无法解析的行。
pub fn parse_ps_output(output: &str) -> Vec<MacProcess> {
    output
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let (pid_text, command) = trimmed.split_once(char::is_whitespace)?;
            let command = command.trim();
            (!command.is_empty()).then_some(())?;
            Some(MacProcess {
                pid: pid_text.parse().ok()?,
                bundle_path: None,
                command: command.to_owned(),
            })
        })
        .collect()
}

/// 解析 JXA 输出的完整快照 JSON（`{ processes, windows }`）；非法 JSON 返回空快照并清理空白窗口标题。
pub fn parse_running_snapshot_json(json: &str) -> MacRunningSnapshot {
    let mut snapshot = serde_json::from_str::<MacRunningSnapshot>(json.trim()).unwrap_or_default();
    snapshot.windows = sanitize_windows(snapshot.windows);
    snapshot
}

/// 解析 JXA 输出的纯窗口 JSON 数组；非法 JSON 返回空列表，空标题条目被丢弃。
pub fn parse_window_list_json(json: &str) -> Vec<MacWindow> {
    let raw = serde_json::from_str::<Vec<MacWindow>>(json.trim()).unwrap_or_default();
    sanitize_windows(raw)
}

/// 裁剪窗口标题首尾空白并过滤空标题。
fn sanitize_windows(windows: Vec<MacWindow>) -> Vec<MacWindow> {
    windows
        .into_iter()
        .filter_map(|window| {
            let title = window.title.trim().to_owned();
            (!title.is_empty()).then_some(MacWindow {
                pid: window.pid,
                title,
            })
        })
        .collect()
}

/// 判断进程是否属于指定 `.app` 包：优先匹配 `bundle_path`，其次匹配 `<app>/Contents/MacOS/` 主可执行路径。
pub fn process_belongs_to_app(process: &MacProcess, app_path: &str) -> bool {
    let app = app_path.trim_end_matches('/');
    if app.is_empty() {
        return false;
    }
    if let Some(bundle) = &process.bundle_path
        && bundle.trim_end_matches('/').eq_ignore_ascii_case(app)
    {
        return true;
    }
    process
        .command
        .strip_prefix(app)
        .is_some_and(|rest| rest.starts_with("/Contents/MacOS/"))
}

/// 在快照中匹配指定 `.app`：返回（是否运行中, 去重且有上限的窗口标题）。
pub fn match_running_app(app_path: &str, snapshot: &MacRunningSnapshot) -> (bool, Vec<String>) {
    let pids: Vec<u32> = snapshot
        .processes
        .iter()
        .filter(|process| process_belongs_to_app(process, app_path))
        .map(|process| process.pid)
        .collect();
    if pids.is_empty() {
        return (false, Vec::new());
    }
    let mut titles: Vec<String> = Vec::new();
    for window in &snapshot.windows {
        if titles.len() >= MAX_WINDOW_TITLES_PER_APP {
            break;
        }
        if pids.contains(&window.pid) && !titles.contains(&window.title) {
            titles.push(window.title.clone());
        }
    }
    (true, titles)
}

/// 采集当前 macOS 运行应用快照：优先一次 JXA 采集 `NSWorkspace.runningApplications` + 窗口列表，
/// 失败时降级用 `ps` 补齐运行进程；非 macOS 平台返回空快照。
pub fn collect_running_snapshot() -> MacRunningSnapshot {
    #[cfg(target_os = "macos")]
    {
        if let Some(out) = run_with_timeout(
            "osascript",
            &["-l", "JavaScript", "-e", RUNNING_APPS_AND_WINDOWS_JXA],
        ) {
            let snapshot = parse_running_snapshot_json(&out);
            if !snapshot.processes.is_empty() || !snapshot.windows.is_empty() {
                return snapshot;
            }
        }
        let processes = run_with_timeout("ps", &["-axo", "pid=,comm="])
            .map(|out| parse_ps_output(&out))
            .unwrap_or_default();
        MacRunningSnapshot {
            processes,
            windows: Vec::new(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        MacRunningSnapshot::default()
    }
}

/// 在独立线程中运行只读系统命令并限时等待标准输出；超时、失败或非零退出返回 `None`。
#[cfg(target_os = "macos")]
fn run_with_timeout(program: &'static str, args: &[&str]) -> Option<String> {
    let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let output = Command::new(program).args(&owned_args).output().ok();
        let _ = tx.send(output);
    });
    let output = rx.recv_timeout(SNAPSHOT_COMMAND_TIMEOUT).ok()??;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}
