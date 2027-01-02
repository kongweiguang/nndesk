//! 独立应用窗口发现状态机与稳定窗口令牌归属映射（`standalone_discovery` 子模块）。
//!
//! @author kongweiguang

use std::collections::HashMap;

use nndesk_application::{WindowCaptureError as CaptureError, WindowInstanceToken};
use nndesk_infrastructure::platform::win_apps::running::{
    normalize_win_path, try_collect_windows_running_snapshot,
};
use nndesk_media::input::win_window_input::Win32InputSystem;

use super::super::*;
use super::{
    MissingWindowDecision, claim_process_owner, decide_missing_window, eligible_window,
    identity_matches, is_system_notepad_candidate, is_system_notepad_entry, selected_descendants,
    system_notepad_path, verified_process,
};

#[derive(Default)]
pub(crate) struct Discovery {
    pub apps: BTreeMap<String, String>,
    roots: BTreeMap<(String, u32), Root>,
    window_ids: HashMap<(String, WindowInstanceToken), u64>,
    window_misses: HashMap<u64, u32>,
    next: u64,
    pub windows: BTreeMap<u64, (Window, Arc<dyn WindowDiscoveryPort>)>,
    pub selected: HashSet<u64>,
    selected_tokens: HashSet<(String, WindowInstanceToken)>,
    selected_roots: HashSet<u64>,
    selected_tree: HashSet<u64>,
    failed: HashSet<String>,
}

#[derive(Default)]
pub(super) struct Root {
    adapter: Arc<WinWindowDiscoveryAdapter>,
    attached: bool,
    process_create_time_100ns: u64,
    window_tokens: HashSet<WindowInstanceToken>,
}

pub(super) struct PendingWindow {
    window: Window,
    parent_local: Option<u64>,
}

impl Discovery {
    /// 仅允许完整镜像路径或经系统验证的记事本包，禁止按标题或任意 PID 授权。
    ///
    /// 设计原因：窗口编号与附着归属按已验证的原生窗口令牌持久保存，不随临时返回窗口的根进程变化而迁移；
    /// 进程快照失败直接保留既有所有权，短期枚举失败/遗漏按宽限保留，只有确认实例失效或超过宽限才摘除。
    pub fn scan(&mut self) {
        if self.apps.is_empty() {
            return;
        }
        let snapshot = match try_collect_windows_running_snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "枚举系统进程快照失败，保留既有窗口归属");
                return;
            }
        };
        let images: BTreeMap<_, _> = snapshot
            .processes
            .iter()
            .map(|process| (process.pid, normalize_win_path(&process.image_path)))
            .collect();
        let system_notepad = system_notepad_path();
        let mut failed_evidence = HashSet::new();
        let mut allowed = BTreeMap::new();
        let mut owners = BTreeMap::new();
        for attached in [true, false] {
            for ((app, pid), root) in &self.roots {
                if root.attached == attached && root.process_create_time_100ns != 0 {
                    claim_process_owner(&mut owners, *pid, root.process_create_time_100ns, app);
                }
            }
        }
        let mut candidates = Vec::new();
        for (app, path) in &self.apps {
            let system_entry = system_notepad
                .as_ref()
                .is_some_and(|system| is_system_notepad_entry(app, path, system));
            if cfg!(windows)
                && system_notepad.is_none()
                && path.rsplit('\\').next() == Some("notepad.exe")
            {
                failed_evidence.insert(app.clone());
            }
            for (&pid, image) in &images {
                let package = system_entry
                    && image != path
                    && image.rsplit('\\').next() == Some("notepad.exe");
                if image != path && !package {
                    continue;
                }
                match verified_process(pid, image, package) {
                    Some((time, family))
                        if !package
                            || is_system_notepad_candidate(system_entry, family.as_deref()) =>
                    {
                        if claim_process_owner(&mut owners, pid, time, app) {
                            candidates.push((app.clone(), pid, time));
                        } else {
                            failed_evidence.insert(app.clone());
                        }
                    }
                    Some(_) => {}
                    None => {
                        // 短生命周期 Electron 辅助进程校验失败不能毒化同应用健康主窗口。
                        failed_evidence.insert(app.clone());
                    }
                }
            }
        }
        for (app, pid, time) in candidates {
            allowed.insert((app.clone(), pid), time);
            let root = self.roots.entry((app, pid)).or_default();
            if root.process_create_time_100ns != time {
                *root = Root {
                    process_create_time_100ns: time,
                    ..Root::default()
                };
            }
        }
        self.roots.retain(|(app, pid), root| {
            identity_matches(
                allowed.get(&(app.clone(), *pid)),
                root.process_create_time_100ns,
            )
        });

        let mut next = BTreeMap::new();
        let mut seen_tokens: HashSet<(String, WindowInstanceToken)> = HashSet::new();
        let mut enum_errors = HashSet::new();
        let mut pending_roots = Vec::new();
        let root_keys: Vec<_> = allowed.keys().cloned().collect();
        for (app, pid) in root_keys {
            let Some(root) = self.roots.get_mut(&(app.clone(), pid)) else {
                continue;
            };
            let adapter = Arc::clone(&root.adapter);
            let windows = match adapter.enumerate(&app, pid) {
                Ok(windows) => windows,
                Err(CaptureError::InvalidTarget) => {
                    root.window_tokens.clear();
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, app = %app, pid, "应用窗口发现失败，保留既有归属");
                    enum_errors.insert(app.clone());
                    continue;
                }
            };
            let app_windows: HashSet<_> = windows
                .iter()
                .filter(|window| {
                    identity_matches(
                        allowed.get(&(app.clone(), window.token.pid)),
                        window.token.process_create_time_100ns,
                    )
                })
                .map(|window| window.window_id)
                .collect();
            let mut local_tokens = HashMap::new();
            let mut pending = Vec::new();
            let mut root_tokens = HashSet::new();
            for mut window in windows {
                let verified = allowed.get(&(app.clone(), window.token.pid));
                if (window.token.pid == pid || verified.is_some())
                    && !identity_matches(verified, window.token.process_create_time_100ns)
                {
                    continue;
                }
                if !app_windows.contains(&window.window_id)
                    && !(window.kind == Kind::ModalDialog
                        && window
                            .parent_window_id
                            .is_some_and(|owner| app_windows.contains(&owner)))
                {
                    continue;
                }
                if !adapter.validate(&window.token) {
                    continue;
                }
                local_tokens.insert(window.window_id, window.token.clone());
                root_tokens.insert(window.token.clone());
                let parent_local = window.parent_window_id;
                window.app_id = app.clone();
                pending.push(PendingWindow {
                    window,
                    parent_local,
                });
            }
            if !pending.iter().any(|item| item.window.kind == Kind::Main)
                && let Some(main) = pending.iter_mut().find(|item| {
                    item.window.kind == Kind::Secondary && item.window.token.pid == pid
                })
            {
                main.window.kind = Kind::Main;
            }
            root.window_tokens = root_tokens.clone();
            if root.attached {
                for token in root_tokens {
                    self.selected_tokens.insert((app.clone(), token));
                }
            }
            let typed_adapter: Arc<dyn WindowDiscoveryPort> = adapter;
            pending_roots.push((app, typed_adapter, local_tokens, pending));
        }

        for (app, adapter, local_tokens, pending) in pending_roots {
            let mut local_to_global = HashMap::with_capacity(pending.len());
            for item in &pending {
                let token = local_tokens
                    .get(&item.window.window_id)
                    .cloned()
                    .unwrap_or_else(|| item.window.token.clone());
                let key = (app.clone(), token);
                let global = if let Some(&id) = self.window_ids.get(&key) {
                    id
                } else {
                    self.next = self.next.saturating_add(1);
                    let id = self.next;
                    self.window_ids.insert(key, id);
                    id
                };
                local_to_global.insert(item.window.window_id, global);
            }
            for mut item in pending {
                let global = local_to_global[&item.window.window_id];
                let key = (app.clone(), item.window.token.clone());
                if !seen_tokens.insert(key) {
                    continue;
                }
                item.window.window_id = global;
                item.window.parent_window_id = item
                    .parent_local
                    .and_then(|local| local_to_global.get(&local).copied())
                    .filter(|parent| *parent != global);
                self.window_misses.remove(&global);
                next.insert(global, (item.window, adapter.clone()));
            }
        }

        let old_windows = std::mem::take(&mut self.windows);
        for (id, (window, adapter)) in old_windows {
            if next.contains_key(&id) {
                continue;
            }
            let key = (window.app_id.clone(), window.token.clone());
            let still_valid = adapter.validate(&window.token);
            let previous_misses = self.window_misses.get(&id).copied().unwrap_or(0);
            match decide_missing_window(
                still_valid,
                enum_errors.contains(&window.app_id),
                previous_misses,
            ) {
                MissingWindowDecision::Retain { misses } => {
                    if misses != previous_misses {
                        self.window_misses.insert(id, misses);
                    }
                    next.insert(id, (window, adapter));
                }
                MissingWindowDecision::Remove => {
                    self.window_misses.remove(&id);
                    self.window_ids.remove(&key);
                }
            }
        }
        // 父窗口可能属于被剔除的瞬态实例，最终快照中不保留悬空父子编号。
        let live_ids: HashSet<u64> = next.keys().copied().collect();
        for (window, _) in next.values_mut() {
            if window
                .parent_window_id
                .is_some_and(|parent| !live_ids.contains(&parent))
            {
                window.parent_window_id = None;
            }
        }

        let live_tokens: HashSet<_> = next
            .values()
            .map(|(window, _)| (window.app_id.clone(), window.token.clone()))
            .collect();
        self.selected_tokens.retain(|key| live_tokens.contains(key));
        let mut selected = HashSet::new();
        for (id, (window, _)) in &next {
            if self
                .selected_tokens
                .contains(&(window.app_id.clone(), window.token.clone()))
            {
                selected.insert(*id);
            }
        }
        self.selected_roots.retain(|id| next.contains_key(id));
        let edges = next
            .iter()
            .map(|(id, (window, _))| (*id, window.parent_window_id))
            .collect::<Vec<_>>();
        self.selected_tree = selected_descendants(&self.selected_roots, &edges);
        selected.extend(self.selected_tree.iter().copied());
        self.selected = selected;

        let app_has_windows: HashSet<_> = next
            .values()
            .map(|(window, _)| window.app_id.clone())
            .collect();
        let mut failed = HashSet::new();
        for (app, path) in &self.apps {
            if cfg!(windows)
                && system_notepad.is_none()
                && path.rsplit('\\').next() == Some("notepad.exe")
            {
                failed.insert(app.clone());
            }
        }
        for app in failed_evidence.into_iter().chain(enum_errors) {
            if !app_has_windows.contains(&app) {
                failed.insert(app);
            }
        }
        self.windows = next;
        self.failed = failed;
    }

    /// 多实例选择只授予选中进程树，其他候选不进入视频目录；授权落在稳定逻辑窗口令牌上，不绑死临时根进程。
    pub fn attach(&mut self, id: u64) {
        let Some((window, _)) = self.windows.get(&id) else {
            return;
        };
        let app = window.app_id.clone();
        let token = window.token.clone();
        let mut selected = Vec::new();
        for ((root_app, _), root) in self.roots.iter_mut() {
            if *root_app == app && root.window_tokens.contains(&token) {
                root.attached = true;
                selected.extend(
                    root.window_tokens
                        .iter()
                        .cloned()
                        .map(|item| (app.clone(), item)),
                );
            }
        }
        self.selected_tokens.extend(selected);
        self.selected_tokens.insert((app, token));
        self.selected.insert(id);
    }

    /// 重连只恢复用户确认的窗口及后代，避免重新暴露已关闭的祖先窗口。
    pub fn attach_window_tree(&mut self, id: u64) {
        if self.windows.contains_key(&id) {
            self.selected_roots.insert(id);
            self.selected.insert(id);
        }
    }

    /// 后台进程不阻止启动；重连按用户可选择的窗口范围检查。
    pub fn running(&self, app: &str, reattach: bool) -> bool {
        self.windows
            .values()
            .any(|(window, _)| eligible_window(window, app, reattach))
    }

    /// 窗口枚举或包身份读取失败时，不能把未知状态视为没有窗口。
    pub fn discovery_failed(&self, app: &str) -> bool {
        self.failed.contains(app)
    }

    /// 应用级逻辑状态：当前是否只有唯一可交互已验证窗口且无竞争实例，供重连单候选自动恢复判定。
    pub fn single_instance(&self, app: &str) -> bool {
        let mut count = 0usize;
        for (window, _) in self.windows.values() {
            if window.app_id != app
                || matches!(
                    window.kind,
                    Kind::TransientPopup | Kind::WeaklyAssociatedOverlay
                )
            {
                continue;
            }
            count += 1;
            if count > 1 {
                return false;
            }
        }
        count == 1
    }

    /// 只有强归属瞬态进入候选白名单；模态、弱浮层和无关兄弟窗口一律排除。
    pub fn input(&self, id: u64, cancel: &CancellationToken) -> Option<InputTarget> {
        let revoke = cancel.clone();
        let (window, discovery) = self.windows.get(&id)?;
        let owned = self
            .windows
            .iter()
            .filter(|(_, (child, _))| {
                child.parent_window_id == Some(id)
                    && match child.kind {
                        Kind::TransientPopup => child.token.pid == window.token.pid,
                        Kind::Main
                        | Kind::Secondary
                        | Kind::ModalDialog
                        | Kind::WeaklyAssociatedOverlay => false,
                    }
            })
            .map(|(_, (child, _))| child.token.clone())
            .collect();
        Some(InputTarget {
            window: window.clone(),
            discovery: discovery.clone(),
            owned,
            desktop: Arc::new(move || {
                if revoke.is_cancelled() {
                    Err(Pause::FocusLost)
                } else {
                    desktop()
                }
            }),
            system: Arc::new(Win32InputSystem),
        })
    }
}
