//! 剪贴板显式 Offer 文件白名单两阶段提交、修订号回滚与查询。
//!
//! 拆分自 `vault/file_access_guard/mod.rs`，确保 `ClipGate` 锁外执行慢速 `canonicalize`，
//! 短临界区内仅执行纯内存集合替换与修订号递增。
//!
//! @author kongweiguang

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use super::{
    ClipboardOfferRollback, HostFileAccessGuard, MAX_OFFERED_CLIPBOARD_FILES,
    paths::{canonical_compare_key, validate_raw_path_syntax},
};

impl HostFileAccessGuard {
    /// 在锁外完成剪贴板 Offer 文件的活体身份核验、语法检查、规范化解析与绝对黑名单过滤。
    ///
    /// 设计约束：本方法绝不修改 `self.offered_files` 白名单状态，便于在 `ClipGate` 锁外执行慢速
    /// 文件系统 `canonicalize`，再由 `commit_clipboard_offered_files` 在短临界区内原子提交。
    pub fn prepare_clipboard_offered_files(&self, raw_paths: &[PathBuf]) -> Vec<PathBuf> {
        if self.verify_console_identity().is_err() {
            return Vec::new();
        }
        let mut accepted_paths = Vec::new();
        let mut accepted_keys = BTreeSet::new();
        for raw in raw_paths.iter().take(MAX_OFFERED_CLIPBOARD_FILES) {
            if validate_raw_path_syntax(raw).is_err() {
                continue;
            }
            let Ok(canonical) = fs::canonicalize(raw) else {
                continue;
            };
            let key = canonical_compare_key(&canonical);
            if self.is_forbidden_key(&key) {
                continue;
            }
            if accepted_keys.insert(key) {
                accepted_paths.push(canonical);
            }
        }
        accepted_paths
    }

    /// 用已规范化的候选路径在纯内存中原子替换当前剪贴板 Offer 文件白名单（零文件系统 I/O）。
    ///
    /// 安全约束：仍执行纯内存语法与绝对黑名单复核并限制上限，既保证锁内提交毫秒级完成，
    /// 又防止外部误传未过滤或超长路径列表突破安全边界。
    pub fn commit_clipboard_offered_files(&self, prepared_canonical: &[PathBuf]) {
        let _ = self.commit_clipboard_offered_files_with_rollback(prepared_canonical);
    }

    /// 用已规范化的候选路径替换白名单并返回修订号绑定的回滚令牌，供发送前漂移或发送失败时精确撤销候选。
    ///
    /// 安全约束：不复活任何在期间被 `clear_clipboard_offered_files` 或更新批次覆盖过的旧授权。
    pub fn commit_clipboard_offered_files_with_rollback(
        &self,
        prepared_canonical: &[PathBuf],
    ) -> Option<ClipboardOfferRollback> {
        let mut accepted_keys = BTreeSet::new();
        for path in prepared_canonical.iter().take(MAX_OFFERED_CLIPBOARD_FILES) {
            if validate_raw_path_syntax(path).is_err() {
                continue;
            }
            let key = canonical_compare_key(path);
            if !self.is_forbidden_key(&key) {
                accepted_keys.insert(key);
            }
        }
        let mut guard = self.offered_files.lock().ok()?;
        let previous_keys = std::mem::replace(&mut guard.keys, accepted_keys);
        guard.revision = guard.revision.wrapping_add(1);
        Some(ClipboardOfferRollback {
            expected_revision: guard.revision,
            previous_keys,
        })
    }

    /// 仅当修订号仍与本次候选提交一致时恢复上一有效白名单快照；否则安全忽略，绝不复活已被清空的授权。
    pub fn rollback_clipboard_offered_files(&self, rollback: ClipboardOfferRollback) -> bool {
        let Ok(mut guard) = self.offered_files.lock() else {
            return false;
        };
        if guard.revision != rollback.expected_revision {
            return false;
        }
        guard.keys = rollback.previous_keys;
        guard.revision = guard.revision.wrapping_add(1);
        true
    }

    /// 登记本轮被控端用户剪贴板复制后通过 `RemoteFilesOffered` 显式授权下载的文件路径集合。
    ///
    /// 约束：复用两阶段准备与提交接口；身份失效时准备结果为空并清空旧白名单，避免身份恢复时重放陈旧授权。
    pub fn replace_clipboard_offered_files(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let accepted_paths = self.prepare_clipboard_offered_files(paths);
        self.commit_clipboard_offered_files(&accepted_paths);
        accepted_paths
    }

    /// 清空剪贴板显式 Offer 文件白名单（当剪贴板被新文本/图片覆盖或会话断开时调用）。
    pub fn clear_clipboard_offered_files(&self) {
        if let Ok(mut guard) = self.offered_files.lock() {
            guard.keys.clear();
            guard.revision = guard.revision.wrapping_add(1);
        }
    }

    /// 判断给定路径规范化后是否命中剪贴板显式 Offer 白名单。
    pub fn is_offered_clipboard_file(&self, path: &Path) -> bool {
        // 查询 Offer 也先完成纯语法和活体身份校验，避免 UNC/设备路径在身份失效时触发系统 I/O。
        if validate_raw_path_syntax(path).is_err() || self.verify_console_identity().is_err() {
            return false;
        }
        let Ok(canonical) = fs::canonicalize(path) else {
            return false;
        };
        let key = canonical_compare_key(&canonical);
        !self.is_forbidden_key(&key)
            && self
                .offered_files
                .lock()
                .ok()
                .is_some_and(|state| state.keys.contains(&key))
    }
}
