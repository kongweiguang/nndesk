//! `InMemoryUiBridge` 的账号同步、扩展界面偏好与服务器探测校验逻辑辅助模块。
//!
//! @author kongweiguang

use std::collections::HashMap;

use chrono::Utc;
use nndesk_application::ports::{storage::AppSettings, transport::RelayPolicy};
use nndesk_domain::{
    DEFAULT_TRANSFER_CHUNK_SIZE, Device, DeviceId, PortForwardDirection, PortMappingRule,
    PortProtocol, QuickLaunchApp, TransferDirection, TransferState, TransferTask, TransferTaskSpec,
    TransportPathKind,
};
use uuid::Uuid;

use super::{
    AccountSessionSnapshot, FsDirectoryListing, InMemoryBridgeState, InstalledAppDescriptor,
    PortForwardRuleView, RemoteFsEntry, RemoteFsEntryKind, ServerProbeResult, TransferProgressItem,
    UiExtraPreferences,
};

/// 校验服务器地址、用户名与密码并建立内存态账号会话。
pub(super) fn login_account(
    state: &mut InMemoryBridgeState,
    server_url: &str,
    username: &str,
    password: &str,
) -> Result<AccountSessionSnapshot, String> {
    let server = server_url.trim();
    let user = username.trim();
    if server.is_empty() {
        return Err("请先在「设置 → 网络」配置自建服务器地址".to_owned());
    }
    if user.is_empty() || password.is_empty() {
        return Err("请输入用户名与密码".to_owned());
    }
    let advertised_relay_url = Some(server.trim_end_matches('/').to_owned());
    let snap = AccountSessionSnapshot {
        signed_in: true,
        username: Some(user.to_owned()),
        server_url: server.to_owned(),
        sync_summary: format!("已同步 {} 台设备", state.devices.len()),
        last_synced_at: Some(Utc::now().format("%H:%M:%S").to_string()),
        advertised_relay_url,
        relay_quic_port: Some(7842),
    };
    state.account = snap.clone();
    state.ui_prefs.server_url = server.to_owned();
    Ok(snap)
}

/// 退出内存态账号会话并恢复未登录状态。
pub(super) fn logout_account(state: &mut InMemoryBridgeState) {
    let server_url = state.ui_prefs.server_url.clone();
    state.account = AccountSessionSnapshot {
        server_url,
        ..AccountSessionSnapshot::default()
    };
}

/// 模拟立即同步账号下设备并返回已同步设备数。
pub(super) fn sync_account_devices(state: &mut InMemoryBridgeState) -> Result<usize, String> {
    if !state.account.signed_in {
        return Err("请先登录账号后再同步设备".to_owned());
    }
    let count = state.devices.len();
    state.account.sync_summary = format!("已同步 {count} 台设备");
    state.account.last_synced_at = Some(Utc::now().format("%H:%M:%S").to_string());
    Ok(count)
}

/// 校验自建服务器地址格式并返回模拟探测延迟。
pub(super) fn test_server_connection(server_url: &str) -> Result<ServerProbeResult, String> {
    let trimmed = server_url.trim();
    if trimmed.is_empty() {
        return Err(
            "请输入自建服务器地址（如 https://nndesk.example.com 或 192.168.1.10:8787）".to_owned(),
        );
    }
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") && !trimmed.contains(':')
    {
        return Err("服务器地址需以 http://、https:// 开头或包含 IP:端口".to_owned());
    }
    Ok(ServerProbeResult {
        latency_ms: 8,
        relay_status: "自建中继就绪".to_owned(),
        relay_url: Some(trimmed.trim_end_matches('/').to_owned()),
        relay_quic_port: Some(7842),
    })
}

/// 一键更新内存态 `settings.relay_policy` 为指定自建私有中继并递增修订号。
pub(super) fn apply_custom_relay(
    state: &mut InMemoryBridgeState,
    relay_url: &str,
) -> Result<AppSettings, String> {
    let trimmed = relay_url.trim();
    if trimmed.is_empty() {
        return Err("自建中继地址不能为空".to_owned());
    }
    state.settings.relay_policy = RelayPolicy::Custom(vec![trimmed.to_owned()]);
    state.settings.revision = state.settings.revision.saturating_add(1);
    Ok(state.settings.clone())
}

/// 保存扩展界面偏好，并同步未登录快照中的服务器地址。
pub(super) fn save_ui_preferences(state: &mut InMemoryBridgeState, prefs: UiExtraPreferences) {
    state.account.server_url = prefs.server_url.clone();
    state.ui_prefs = prefs;
}

/// 校验端口范围与绑定冲突，并在内存态新增一条已激活的 TCP 端口映射规则。
pub(super) fn add_port_forward_rule(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
) -> Result<PortForwardRuleView, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    let target_host = remote_host.trim().to_owned();
    let rule = PortMappingRule {
        id: Uuid::new_v4(),
        name: format!("TCP :{local_port} → {target_host}:{remote_port}"),
        protocol: PortProtocol::Tcp,
        direction: PortForwardDirection::LocalToRemote,
        bind_host: "127.0.0.1".to_owned(),
        bind_port: local_port,
        target_host,
        target_port: remote_port,
        enabled: true,
    };
    rule.validate().map_err(|err| err.to_string())?;
    if state
        .port_forward_rules
        .iter()
        .any(|existing| existing.rule.conflicts_with(&rule))
    {
        return Err(format!(
            "本地端口 {local_port} 已被其他映射规则占用，请更换监听端口"
        ));
    }
    let active_local_addr = Some(format!("{}:{}", rule.bind_host, rule.bind_port));
    let view = PortForwardRuleView {
        rule,
        active_local_addr,
    };
    state.port_forward_rules.push(view.clone());
    Ok(view)
}

/// 启停指定内存态端口映射规则，并同步更新活跃本地监听地址。
pub(super) fn toggle_port_forward_rule(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    rule_id: Uuid,
    enabled: bool,
) -> Result<PortForwardRuleView, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    let entry = state
        .port_forward_rules
        .iter_mut()
        .find(|item| item.rule.id == rule_id)
        .ok_or_else(|| "未找到目标端口映射规则".to_owned())?;
    entry.rule.enabled = enabled;
    entry.active_local_addr = if enabled {
        Some(format!("{}:{}", entry.rule.bind_host, entry.rule.bind_port))
    } else {
        None
    };
    Ok(entry.clone())
}

/// 移除指定内存态端口映射规则。
pub(super) fn remove_port_forward_rule(
    state: &mut InMemoryBridgeState,
    rule_id: Uuid,
) -> Result<(), String> {
    let before = state.port_forward_rules.len();
    state
        .port_forward_rules
        .retain(|item| item.rule.id != rule_id);
    if state.port_forward_rules.len() == before {
        return Err("未找到目标端口映射规则".to_owned());
    }
    Ok(())
}

/// 构造内存态默认本机文件树（含「此电脑」根盘符与示例目录文件），供无磁盘测试稳定验证。
pub(super) fn default_local_fs() -> HashMap<String, Vec<RemoteFsEntry>> {
    let mut map = HashMap::new();
    map.insert(
        String::new(),
        vec![
            RemoteFsEntry {
                name: "本地磁盘 (C:)".to_owned(),
                path: r"C:\".to_owned(),
                kind: RemoteFsEntryKind::Drive,
                size_bytes: 0,
                modified_unix_secs: 0,
            },
            RemoteFsEntry {
                name: "桌面".to_owned(),
                path: r"C:\Users\Local\Desktop".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
            RemoteFsEntry {
                name: "下载".to_owned(),
                path: r"C:\Users\Local\Downloads".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
        ],
    );
    map.insert(
        r"C:\".to_owned(),
        vec![RemoteFsEntry {
            name: "Users".to_owned(),
            path: r"C:\Users".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"C:\Users".to_owned(),
        vec![RemoteFsEntry {
            name: "Local".to_owned(),
            path: r"C:\Users\Local".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"C:\Users\Local".to_owned(),
        vec![
            RemoteFsEntry {
                name: "Desktop".to_owned(),
                path: r"C:\Users\Local\Desktop".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
            RemoteFsEntry {
                name: "Downloads".to_owned(),
                path: r"C:\Users\Local\Downloads".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
        ],
    );
    map.insert(
        r"C:\Users\Local\Desktop".to_owned(),
        vec![RemoteFsEntry {
            name: "release-notes.md".to_owned(),
            path: r"C:\Users\Local\Desktop\release-notes.md".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 4096,
            modified_unix_secs: 1_735_100_000,
        }],
    );
    map.insert(
        r"C:\Users\Local\Downloads".to_owned(),
        vec![RemoteFsEntry {
            name: "archive.zip".to_owned(),
            path: r"C:\Users\Local\Downloads\archive.zip".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 2_097_152,
            modified_unix_secs: 1_735_200_000,
        }],
    );
    map
}

/// 构造内存态默认远端文件树，供双栏文件传输浏览器与单测校验跨端列目录与新建文件夹闭环。
pub(super) fn default_remote_fs() -> HashMap<String, Vec<RemoteFsEntry>> {
    let mut map = HashMap::new();
    map.insert(
        String::new(),
        vec![
            RemoteFsEntry {
                name: "系统盘 (C:)".to_owned(),
                path: r"C:\".to_owned(),
                kind: RemoteFsEntryKind::Drive,
                size_bytes: 0,
                modified_unix_secs: 0,
            },
            RemoteFsEntry {
                name: "工作盘 (D:)".to_owned(),
                path: r"D:\".to_owned(),
                kind: RemoteFsEntryKind::Drive,
                size_bytes: 0,
                modified_unix_secs: 0,
            },
            RemoteFsEntry {
                name: "桌面".to_owned(),
                path: r"C:\Users\Remote\Desktop".to_owned(),
                kind: RemoteFsEntryKind::Directory,
                size_bytes: 0,
                modified_unix_secs: 1_735_000_000,
            },
        ],
    );
    map.insert(
        r"C:\".to_owned(),
        vec![RemoteFsEntry {
            name: "Users".to_owned(),
            path: r"C:\Users".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"D:\".to_owned(),
        vec![RemoteFsEntry {
            name: "Work".to_owned(),
            path: r"D:\Work".to_owned(),
            kind: RemoteFsEntryKind::Directory,
            size_bytes: 0,
            modified_unix_secs: 1_735_000_000,
        }],
    );
    map.insert(
        r"D:\Work".to_owned(),
        vec![RemoteFsEntry {
            name: "report.pdf".to_owned(),
            path: r"D:\Work\report.pdf".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 524_288,
            modified_unix_secs: 1_735_300_000,
        }],
    );
    map.insert(
        r"C:\Users\Remote\Desktop".to_owned(),
        vec![RemoteFsEntry {
            name: "remote-log.txt".to_owned(),
            path: r"C:\Users\Remote\Desktop\remote-log.txt".to_owned(),
            kind: RemoteFsEntryKind::File,
            size_bytes: 16_384,
            modified_unix_secs: 1_735_400_000,
        }],
    );
    map
}

/// 构造内存态默认远端已安装应用示例，供快速启动应用管理弹窗测试挑选添加。
pub(super) fn default_remote_installed_apps() -> Vec<InstalledAppDescriptor> {
    vec![
        InstalledAppDescriptor {
            name: "Microsoft Edge".to_owned(),
            executable_path: r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
                .to_owned(),
            icon_key: Some("edge".to_owned()),
        },
        InstalledAppDescriptor {
            name: "Visual Studio Code".to_owned(),
            executable_path: r"C:\Users\Remote\AppData\Local\Programs\Microsoft VS Code\Code.exe"
                .to_owned(),
            icon_key: Some("code".to_owned()),
        },
        InstalledAppDescriptor {
            name: "Windows Terminal".to_owned(),
            executable_path: "wt.exe".to_owned(),
            icon_key: Some("terminal".to_owned()),
        },
    ]
}

/// 校验并写入指定设备的快速启动应用，复用领域聚合 `Device::upsert_quick_app` 不变量。
pub(super) fn upsert_quick_app(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    app: QuickLaunchApp,
) -> Result<Device, String> {
    let device = state
        .devices
        .iter_mut()
        .find(|item| item.id == device_id)
        .ok_or_else(|| "未找到目标设备".to_owned())?;
    device
        .upsert_quick_app(app, Utc::now())
        .map_err(|err| err.to_string())?;
    Ok(device.clone())
}

/// 从指定设备移除快速启动应用；目标设备或应用不存在时返回可读中文错误。
pub(super) fn remove_quick_app(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    app_id: Uuid,
) -> Result<Device, String> {
    let device = state
        .devices
        .iter_mut()
        .find(|item| item.id == device_id)
        .ok_or_else(|| "未找到目标设备".to_owned())?;
    if !device.remove_quick_app(app_id, Utc::now()) {
        return Err("未找到目标快速启动应用".to_owned());
    }
    Ok(device.clone())
}

/// 返回内存态模拟的远端已安装应用列表，先校验目标设备存在。
pub(super) fn list_remote_installed_apps(
    state: &InMemoryBridgeState,
    device_id: DeviceId,
) -> Result<Vec<InstalledAppDescriptor>, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    Ok(state.remote_installed_apps.clone())
}

/// 校验设备存在与应用字段合法后记录快速启动调用，供测试断言一键拉起闭环。
pub(super) fn launch_quick_app(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    app: QuickLaunchApp,
) -> Result<(), String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    app.validate().map_err(|err| err.to_string())?;
    state.launched_quick_apps.push((device_id, app));
    Ok(())
}

/// 读取内存文件树指定路径的目录快照并自动推导父目录路径。
pub(super) fn list_fs_dir(
    fs_tree: &HashMap<String, Vec<RemoteFsEntry>>,
    path: &str,
) -> Result<FsDirectoryListing, String> {
    let normalized = normalize_fs_path(path);
    let entries = fs_tree
        .get(&normalized)
        .cloned()
        .ok_or_else(|| format!("目录不存在：{path}"))?;
    let parent = compute_parent_path(&normalized);
    Ok(FsDirectoryListing {
        path: normalized,
        parent,
        entries,
    })
}

/// 在内存文件树指定父目录下创建新子文件夹，校验名称合法性与重名冲突。
pub(super) fn create_fs_dir(
    fs_tree: &mut HashMap<String, Vec<RemoteFsEntry>>,
    parent_path: &str,
    name: &str,
) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
    {
        return Err("文件夹名称不合法，不能包含路径分隔符".to_owned());
    }
    let normalized_parent = normalize_fs_path(parent_path);
    if normalized_parent.is_empty() {
        return Err("不能在「此电脑」根视图直接新建文件夹".to_owned());
    }
    let children = fs_tree
        .get_mut(&normalized_parent)
        .ok_or_else(|| format!("父目录不存在：{parent_path}"))?;
    if children
        .iter()
        .any(|entry| entry.name.eq_ignore_ascii_case(trimmed))
    {
        return Err(format!("文件夹「{trimmed}」已存在"));
    }
    let created_path = join_mock_path(&normalized_parent, trimmed);
    children.push(RemoteFsEntry {
        name: trimmed.to_owned(),
        path: created_path.clone(),
        kind: RemoteFsEntryKind::Directory,
        size_bytes: 0,
        modified_unix_secs: Utc::now().timestamp(),
    });
    fs_tree.entry(created_path.clone()).or_default();
    Ok(created_path)
}

/// 在内存态构造指定方向与目标目录的批量文件传输任务。
pub(super) fn enqueue_dir_transfers(
    state: &mut InMemoryBridgeState,
    device_id: DeviceId,
    direction: TransferDirection,
    source_paths: Vec<String>,
    target_dir: String,
) -> Result<Vec<TransferProgressItem>, String> {
    if !state.devices.iter().any(|item| item.id == device_id) {
        return Err("未找到目标设备".to_owned());
    }
    if source_paths.is_empty() {
        return Err("请至少选择一个待传输文件".to_owned());
    }
    let target_trimmed = target_dir.trim();
    if target_trimmed.is_empty() {
        return Err("目标目录不能为空".to_owned());
    }
    let now = Utc::now();
    let mut created = Vec::new();
    for src in source_paths {
        let file_name = src
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or("file.bin")
            .to_owned();
        let dest = join_mock_path(target_trimmed, &file_name);
        let (local_path, remote_path) = match direction {
            TransferDirection::Upload => (src, dest),
            TransferDirection::Download => (dest, src),
        };
        let task = TransferTask::new(
            TransferTaskSpec {
                direction,
                file_name,
                local_path,
                remote_path,
                total_bytes: 1_048_576,
                chunk_size: DEFAULT_TRANSFER_CHUNK_SIZE,
                expected_blake3: None,
            },
            now,
        )
        .map_err(|err| err.to_string())?;
        let item = TransferProgressItem {
            task,
            throughput_bytes_per_sec: 0,
            path_kind: TransportPathKind::DirectLan,
        };
        state.transfers.push(item.clone());
        created.push(item);
    }
    Ok(created)
}

/// 批量暂停全部处于 `InProgress` 状态的内存传输任务。
pub(super) fn pause_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if item.task.state == TransferState::InProgress {
            let _ = item.task.transition_to(TransferState::Paused, now);
            item.throughput_bytes_per_sec = 0;
        }
    }
}

/// 批量恢复全部处于 `Paused` 状态的内存传输任务。
pub(super) fn resume_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if item.task.state == TransferState::Paused {
            let _ = item.task.transition_to(TransferState::InProgress, now);
        }
    }
}

/// 批量取消全部未完结的内存传输任务。
pub(super) fn cancel_all_transfers(state: &mut InMemoryBridgeState) {
    let now = Utc::now();
    for item in &mut state.transfers {
        if matches!(
            item.task.state,
            TransferState::Queued
                | TransferState::InProgress
                | TransferState::Paused
                | TransferState::Verifying
        ) {
            let _ = item.task.transition_to(TransferState::Cancelled, now);
            item.throughput_bytes_per_sec = 0;
        }
    }
}

/// 清除全部已完成、已取消与已失败的内存传输记录。
pub(super) fn clear_finished_transfers(state: &mut InMemoryBridgeState) {
    state.transfers.retain(|item| {
        !matches!(
            item.task.state,
            TransferState::Completed | TransferState::Cancelled | TransferState::Failed
        )
    });
}

/// 规整模拟目录路径（保留 Windows 盘符根如 `C:\`，去除普通子目录末尾分隔符）。
fn normalize_fs_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.len() == 3 && trimmed.as_bytes()[1] == b':' && trimmed.ends_with(['\\', '/']) {
        return format!("{}:\\", &trimmed[..1]);
    }
    if trimmed == "/" {
        return "/".to_owned();
    }
    trimmed.trim_end_matches(['\\', '/']).to_owned()
}

/// 推导内存模拟路径的上级目录；盘符根或 `/` 的上级为 `None`（回到「此电脑」）。
fn compute_parent_path(path: &str) -> Option<String> {
    if path.is_empty() || path == "/" {
        return None;
    }
    if path.len() == 3 && path.as_bytes()[1] == b':' && path.ends_with('\\') {
        return None;
    }
    let sep = if path.contains('\\') { '\\' } else { '/' };
    let idx = path.rfind(sep)?;
    let prefix = &path[..idx];
    if prefix.is_empty() {
        return Some("/".to_owned());
    }
    if prefix.len() == 2 && prefix.as_bytes()[1] == b':' {
        return Some(format!("{prefix}\\"));
    }
    Some(prefix.to_owned())
}

/// 拼接父目录与子名称，兼容 Windows 反斜杠与 Unix 正斜杠风格。
fn join_mock_path(parent: &str, name: &str) -> String {
    let sep = if parent.contains('\\') || parent.contains(':') {
        '\\'
    } else {
        '/'
    };
    if parent.ends_with(['\\', '/']) {
        format!("{parent}{name}")
    } else {
        format!("{parent}{sep}{name}")
    }
}
