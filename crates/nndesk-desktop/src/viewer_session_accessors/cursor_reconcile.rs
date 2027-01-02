//! `LiveViewerSession` 的光标模式调和与诊断错误脱敏子模块。
//! @author kongweiguang

use std::{sync::atomic::Ordering, time::Instant};

use nndesk_domain::StreamProfile;

use super::super::{
    CursorModeRequestFloor, LastReconciledCursorPresentation, LiveViewerSession,
    ObservedDisplayBinding,
};

impl LiveViewerSession {
    /// 记录用户主动发起的乐观 `StreamProfile` 更新，防止异步发送与远端回包窗口期内被 240ms 快照轮询覆盖。
    ///
    /// P1-03/P1-04/P2-01：整个记录基线 + 更新 profile 过程在同一调和锁临界区内完成：
    /// - 当 `cursor_mode` 实际变化时，以**单次协调器锁**调用
    ///   `confirmed_presentation_identity(active_primary_display_id)` 原子取得完整的
    ///   `ConfirmedCursorPresentationIdentity`（连接代次、显示器、流绑定代次与 confirmed epoch
    ///   出自同一份状态，绝不拼接滞后的 `observed_bindings` 缓存）；
    /// - 直接由该身份构造 `CursorModeRequestFloor`（尚无已确认呈现时为 `None`）；
    /// - 同一临界区内更新 `request.profile` / `optimistic_profile` 等全部字段，
    ///   使调和回调根本无法插入“基线已记、profile 尚未写入”的窗口。
    pub fn remember_profile(&self, profile: StreamProfile) {
        // P2-01：先持有调和锁，整个“记录基线 + 写入 profile”作为单个原子临界区。
        let mut reconciliation = self
            .cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        // 检测 cursor_mode 是否变化：变化时以单次协调器锁原子取得完整转换身份基线。
        let previous_mode = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .cursor_mode;
        if previous_mode != profile.cursor_mode {
            let primary_display_id = self.orchestrator.snapshot().active_display_id.unwrap_or(0);
            let identity = self
                .cursor_coordinator
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .confirmed_presentation_identity(primary_display_id);
            reconciliation.request_floor = identity.map(|identity| CursorModeRequestFloor {
                connection_generation: identity.connection_generation,
                display_id: identity.display_id,
                stream_binding_generation: identity.stream_binding_generation,
                epoch: identity.epoch,
            });
        }

        *self
            .synced_negotiated_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        *self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), profile.clone()));
        self.audio_enabled.store(
            profile.audio_enabled && self.enable_audio_playback,
            Ordering::Relaxed,
        );
        self.clipboard_sync
            .store(profile.clipboard_sync, Ordering::Relaxed);
        *self
            .desired_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = profile.clone();
        self.request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile = profile;
        drop(reconciliation);
    }

    /// 诊断/测试读取：当前是否记录着用户请求 `cursor_mode` 的完整转换身份基线。
    pub fn has_cursor_mode_request_floor(&self) -> bool {
        self.cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .request_floor
            .is_some()
    }

    /// 根据协调器返回的精确 `CommittedCursorPresentation` 调和本地 `profile.cursor_mode`。
    ///
    /// 场景（P1-01/P1-02/P1-03）：用户切换游戏预设（`cursor_mode = GameRelativeLocked`）后宿主候选重建失败，
    /// 宿主回滚并重新广播保留的 `requested_mode = DesktopLocal`。若查看方不调和，
    /// 本地将永久卡在 `GameRelativeLocked`，且 `NegotiateStream` 清除乐观锁或 1500ms 守卫过期后
    /// 快照会复活被拒模式。
    ///
    /// 与旧版 `reconcile_cursor_mode_from_host` 的关键区别（P1-01）：
    /// 调和**仅**由协调器在**本次调用真实提交**迁移时返回的 `CommittedCursorPresentation` 驱动，
    /// 绝不把「消息受理成功」与「之前已提交的 epoch」错误配对。
    /// 控制消息到达路径（`on_presentation_changed_committed`）与帧呈现路径
    /// （`on_frame_presented_committed`）共用本方法，确保挂起的未来帧迁移在真正提交前绝不调和。
    ///
    /// P1-05/P1-04：控制到达与帧到达两条路径可能在协调器锁外并发回调，本方法必须先获取
    /// 单把调和串行化锁（`cursor_mode_reconciliation`），在临界区内原子完成：
    /// 1. 校验 `committed.connection_generation` 与当前协调器连接代次一致（拒绝旧连接迁移）；
    /// 2. 记录该显示器单调流绑定身份（对所有显示器均记录，供基线与诊断），
    ///    随后立即执行**主显示器门禁**：非当前主显示器的公告（含新绑定副屏）
    ///    直接返回 `false`，**绝不触碰 `request_floor` 或 `last_reconciled`**（P2-01）；
    /// 3. 校验与 `last_reconciled` 的单调性：同连接内旧流绑定代次，或同绑定下
    ///    `committed.epoch <= last.epoch` 的迁移均视为被超越，立即拒绝；
    /// 4. 请求基线门禁：仅当与 `request_floor` 的完整转换身份
    ///    `(connection_generation, display_id, stream_binding_generation)` 一致时，
    ///    才拒绝 `epoch <= floor.epoch`；主显示器上的新绑定代次使旧基线失效，
    ///    绝不拿旧绑定的大 epoch 误拒绝新绑定从 1/2 重新计数的回滚；
    /// 5. 应用 `orchestrator.reconcile_confirmed_cursor_mode` + `request.profile` + `optimistic_profile`，
    ///    并在释放锁前原子记账 `last_reconciled`、清除已消费/已超越的请求基线。
    ///
    /// 返回是否发生了调和（调用方据此递增 `cursor_revision` 驱动 UI 立即重绘）。
    pub fn reconcile_committed_cursor_presentation(
        &self,
        committed: &nndesk_application::CommittedCursorPresentation,
    ) -> bool {
        // P1-05/P1-04：先获取唯一调和串行化锁，将门禁、profile 应用与记账原子化。
        let mut reconciliation = self
            .cursor_mode_reconciliation
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        // 连接代次核验：拒绝旧连接代次的迟到已提交迁移。
        let current_connection_generation = self
            .cursor_coordinator
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .connection_generation();
        if committed.connection_generation != current_connection_generation {
            return false;
        }

        // P1-04：记录该显示器单调递增的流绑定身份（所有显示器均记录），
        // 供 `remember_profile` 解析完整基线与诊断使用。
        let update_binding = !matches!(
            reconciliation.observed_bindings.get(&committed.display_id),
            Some(existing)
                if existing.connection_generation == committed.connection_generation
                    && existing.stream_binding_generation
                        >= committed.stream_binding_generation
        );
        if update_binding {
            reconciliation.observed_bindings.insert(
                committed.display_id,
                ObservedDisplayBinding {
                    connection_generation: committed.connection_generation,
                    stream_binding_generation: committed.stream_binding_generation,
                },
            );
        }

        // P2-01：主显示器门禁必须先于 `request_floor`/`last_reconciled` 的检查与修改。
        // 副屏（即使带更新的流绑定代次）绝不能清除当前主显示器的请求基线，
        // 否则迟到的主屏旧 epoch 回调将有机会推翻用户的新模式选择。
        let primary_display_id = self.orchestrator.snapshot().active_display_id.unwrap_or(0);
        if committed.display_id != primary_display_id {
            return false;
        }

        // 权威单调门禁：同连接内旧流绑定代次，或同绑定下不严格更新的 epoch，均视为被超越。
        if let Some(last) = reconciliation.last_reconciled
            && last.connection_generation == committed.connection_generation
        {
            let older_binding =
                committed.stream_binding_generation < last.stream_binding_generation;
            let superseded_epoch = committed.stream_binding_generation
                == last.stream_binding_generation
                && committed.epoch <= last.epoch;
            if older_binding || superseded_epoch {
                return false;
            }
        }

        // 门禁 2（P1-04）：请求基线按完整转换身份作用域化。
        // 同一 `(connection, display, binding)` 下才拿 `epoch <= floor.epoch` 拒绝迟到的
        // 请求前公告；主显示器上的更新绑定代次使旧基线失效，不阻塞新绑定回滚调和。
        if let Some(floor) = reconciliation.request_floor
            && floor.connection_generation == committed.connection_generation
            && floor.display_id == committed.display_id
        {
            if committed.stream_binding_generation < floor.stream_binding_generation {
                // 同显示器旧绑定代次：陈旧迁移，拒绝。
                return false;
            }
            if committed.stream_binding_generation == floor.stream_binding_generation
                && committed.epoch <= floor.epoch
            {
                // 同一转换身份下未严格新于请求基线的 epoch：拒绝。
                return false;
            }
        }
        // 主显示器切换或主显示器上更新的流绑定代次使旧基线被超越，清除之。
        if let Some(floor) = reconciliation.request_floor
            && floor.connection_generation == committed.connection_generation
            && (floor.display_id != committed.display_id
                || floor.stream_binding_generation < committed.stream_binding_generation)
        {
            reconciliation.request_floor = None;
        }

        // 已通过全部门禁：在应用副作用前先记账本次已处理迁移，并清除已消费的请求基线，
        // 使后续低 epoch 迟到迁移与旧基线均无法再影响调和结果。
        reconciliation.last_reconciled = Some(LastReconciledCursorPresentation {
            connection_generation: committed.connection_generation,
            stream_binding_generation: committed.stream_binding_generation,
            epoch: committed.epoch,
        });
        reconciliation.request_floor = None;

        let host_requested_mode = committed.requested_mode;
        let current_mode = self
            .request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .cursor_mode;
        if current_mode == host_requested_mode {
            // 模式一致：宿主接受了请求，清除基线后无需调和。
            return false;
        }

        // P1-02：耐久更新活会话编排器的 profile（不发送线缆 UpdateProfile），
        // 防止 NegotiateStream 清除乐观锁或守卫过期后快照复活被拒模式。
        self.orchestrator
            .reconcile_confirmed_cursor_mode(host_requested_mode);
        // 同步更新期望配置与请求配置中的 cursor_mode。
        self.desired_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .cursor_mode = host_requested_mode;
        self.request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .profile
            .cursor_mode = host_requested_mode;
        // 清除乐观覆盖中过期的 cursor_mode，保留其余乐观画质字段。
        let mut optimistic = self
            .optimistic_profile
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some((_, profile)) = optimistic.as_mut()
            && profile.cursor_mode != host_requested_mode
        {
            profile.cursor_mode = host_requested_mode;
        }
        drop(optimistic);
        true
    }
}

/// 诊断错误摘要脱敏上限（Unicode 字符数），避免超长堆栈或嵌套日志撑爆诊断 JSON。
const MAX_DIAG_ERROR_CHARS: usize = 300;

/// 对导出诊断 JSON 的错误摘要执行脱敏与安全截断：
/// 隐去 `nnd1:...` 协助票据、`Bearer ...` 凭据以及常见本机用户目录路径片段，防止泄露敏感信息。
pub fn redact_diagnostic_error(raw: &str) -> String {
    let mut sanitized = raw.replace(['\r', '\n'], " ");
    sanitized = redact_token_prefix(&sanitized, "nnd1:", "<ticket>");
    sanitized = redact_token_prefix(&sanitized, "Bearer ", "<token>");
    sanitized = redact_token_prefix(&sanitized, "bearer ", "<token>");
    sanitized = redact_user_path_segments(&sanitized);
    let collapsed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_DIAG_ERROR_CHARS {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(MAX_DIAG_ERROR_CHARS).collect();
        out.push('…');
        out
    }
}

/// 将指定前缀起至空白或分隔符结束的令牌片段替换为占位符。
fn redact_token_prefix(input: &str, prefix: &str, placeholder: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(prefix) {
        out.push_str(&rest[..idx]);
        if prefix.ends_with(' ') {
            out.push_str(prefix);
        }
        out.push_str(placeholder);
        let after = &rest[idx + prefix.len()..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '"' | '\''))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// 隐藏常见 Windows / macOS / Linux 用户目录名与后续个人子路径，保留诊断错误语义。
fn redact_user_path_segments(input: &str) -> String {
    let mut out = input.to_owned();
    for marker in ["\\Users\\", "/Users/", "/home/"] {
        let mut rebuilt = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(idx) = rest.find(marker) {
            rebuilt.push_str(&rest[..idx]);
            rebuilt.push_str(marker);
            rebuilt.push_str("<redacted>");
            let after = &rest[idx + marker.len()..];
            let end = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '"' | '\'')
                })
                .unwrap_or(after.len());
            rest = &after[end..];
        }
        rebuilt.push_str(rest);
        out = rebuilt;
    }
    out
}
