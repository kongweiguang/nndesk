//! `SystemClipboardPort` 文件列表增量轮询与回写实现。
//!
//! 拆分自 `clipboard/mod.rs`，隔离文件通道独立游标、无序列号平台每消费者摘要去重与
//! 隐私/虚拟源夹逼防护逻辑。
//!
//! @author kongweiguang

use std::{path::PathBuf, time::Instant};

use super::SystemClipboardPort;
use crate::{
    error::InfraError,
    platform::{
        clipboard_files::{ClipboardFilesCursor, ClipboardFilesPoll, canonical_file_list_digest},
        clipboard_suppressor::ClipboardReadDecision,
    },
};

impl SystemClipboardPort {
    /// 读取剪贴板中的本地文件列表（独立序列号快路径 + 虚拟文件源标记跳过 + 隐私豁免 + 防回环 + 独立文件槽去重）。
    ///
    /// 设计原因：文件通道与文本/图像通道各自维护序列号游标与去重槽，同一轮询周期内交替调用
    /// `poll_changed_files()` / `poll_changed()` / `read()` 不会互相抹掉观测状态；序列号未变时不触碰系统剪贴板锁。
    /// 锁内重取序列并在读取后确认同代，防止并发倒退游标或读取中换代；无序列号时继续按内容去重。
    /// 读取失败（如其他进程暂时占用剪贴板）时不推进游标，保证下一拍自动重试。
    pub fn poll_changed_files(&self) -> Result<Option<Vec<PathBuf>>, InfraError> {
        let mut cursor = self
            .last_polled_files_seq
            .lock()
            .ok()
            .and_then(|last| *last);
        let files = self.poll_changed_files_since(&mut cursor)?;
        if let Ok(mut last) = self.last_polled_files_seq.lock() {
            *last = cursor;
        }
        Ok(files)
    }

    /// 面向单消费者的三态文件列表增量轮询：显式区分 `Changed`、`UnchangedActive` 与 `Absent`。
    ///
    /// 设计原因与约束：
    /// - 无序列号平台（Linux X11/Wayland）在 Tick 2 仍持有同一批文件时返回 `UnchangedActive`，
    ///   让调用方跳过后续文本/图像轮询并保留文件货架；仅在 `Absent` 时才允许回落至文本/图像通道；
    /// - 无序列号分支按消费者独立游标 `cursor.last_digest` 去重（仍拦截远端回声），防止 Desktop 与
    ///   RemoteApp 并发轮询同一 `SystemClipboardPort` 时互相吞没文件供给；
    /// - 读取失败（`Err`）或读后序列/隐私/虚源漂移时绝不修改 `cursor`，确保下一拍自动重试。
    pub fn poll_changed_files_state_since(
        &self,
        cursor: &mut ClipboardFilesCursor,
    ) -> Result<ClipboardFilesPoll, InfraError> {
        self.poll_changed_files_impl(cursor, true)
    }

    /// 面向单消费者的文件列表增量读取（兼容旧 `Option<u64>` 游标薄包装）。
    ///
    /// 设计约束：旧签名无每消费者摘要槽，无序列号平台维持沿用共享文件观测槽以兼容
    /// `poll_changed_files()` 与既有单消费者防风暴语义。
    pub fn poll_changed_files_since(
        &self,
        cursor: &mut Option<u64>,
    ) -> Result<Option<Vec<PathBuf>>, InfraError> {
        let mut rich_cursor = ClipboardFilesCursor {
            seq: *cursor,
            last_digest: None,
        };
        let poll = self.poll_changed_files_impl(&mut rich_cursor, false)?;
        *cursor = rich_cursor.seq;
        Ok(match poll {
            ClipboardFilesPoll::Changed(files) => Some(files),
            ClipboardFilesPoll::UnchangedActive | ClipboardFilesPoll::Absent => None,
        })
    }

    /// 粘贴前抢同步专用探测：仅在无序列号平台（Linux）实时检查剪贴板是否仍持有活跃本地文件，
    /// 防止用户按 `Ctrl+V` 时 `sync_before_paste` 把文件管理器附带的路径文本发往对端覆写文件挂载；
    /// 有序列号平台（Windows/macOS）直接返回 `false`，维持既有 `should_skip_pre_paste_for_offered_files` 快路径。
    pub fn has_active_local_files_for_pre_paste(&self) -> bool {
        if self.backend.change_sequence().is_some() {
            return false;
        }
        self.backend
            .read_files_raw()
            .is_ok_and(|files| !files.is_empty())
    }

    /// 统一实现文件列表轮询核心逻辑；`per_consumer_digest` 控制无序列号路径是否按消费者独立摘要去重。
    fn poll_changed_files_impl(
        &self,
        cursor: &mut ClipboardFilesCursor,
        per_consumer_digest: bool,
    ) -> Result<ClipboardFilesPoll, InfraError> {
        let cur_seq = self.backend.change_sequence();
        if cur_seq.is_some() && cursor.seq == cur_seq {
            return Ok(if cursor.last_digest.is_some() {
                ClipboardFilesPoll::UnchangedActive
            } else {
                ClipboardFilesPoll::Absent
            });
        }
        let mut state = self.lock_guard()?;
        let cur_seq = self.backend.change_sequence();
        let previous_seq = cursor.seq;
        if cur_seq.is_some() && cur_seq == previous_seq {
            return Ok(if cursor.last_digest.is_some() {
                ClipboardFilesPoll::UnchangedActive
            } else {
                ClipboardFilesPoll::Absent
            });
        }
        if self.backend.is_virtual_clipboard_origin()
            || cur_seq.is_some_and(|seq| self.backend.is_own_virtual_sequence(seq))
            || state.is_virtual_offer_sequence(cur_seq)
        {
            if self.backend.change_sequence() != cur_seq {
                return Ok(ClipboardFilesPoll::UnchangedActive);
            }
            state.on_non_payload_format();
            cursor.seq = cur_seq;
            return Ok(ClipboardFilesPoll::UnchangedActive);
        }
        if self.backend.is_privacy_marked() {
            if self.backend.change_sequence() == cur_seq {
                cursor.seq = cur_seq;
            }
            return Ok(ClipboardFilesPoll::UnchangedActive);
        }
        let now = Instant::now();
        let files = self.backend.read_files_raw()?;
        if self.backend.is_privacy_marked()
            || self.backend.is_virtual_clipboard_origin()
            || self.backend.change_sequence() != cur_seq
        {
            return Ok(ClipboardFilesPoll::UnchangedActive);
        }
        if files.is_empty() {
            state.on_file_list_absent();
            cursor.seq = cur_seq;
            cursor.last_digest = None;
            return Ok(ClipboardFilesPoll::Absent);
        }
        let digest = canonical_file_list_digest(&files)?;
        if cur_seq.is_none() {
            cursor.seq = None;
            let decision = if per_consumer_digest {
                state.evaluate_local_file_list_for_cursor(digest, cursor.last_digest, now)
            } else {
                state.evaluate_file_list_read_since(digest, false, now)
            };
            cursor.last_digest = Some(digest);
            return Ok(match decision {
                ClipboardReadDecision::SuppressRemoteEcho
                | ClipboardReadDecision::SuppressUnchangedLocal => {
                    ClipboardFilesPoll::UnchangedActive
                }
                ClipboardReadDecision::Emit => ClipboardFilesPoll::Changed(files),
            });
        }
        if previous_seq.is_some() && cur_seq != previous_seq {
            state.on_file_list_absent();
        }
        // 有序列号且自本消费者游标以来确实换代 → 必须是新一代复制，不能被共享去重槽吞掉。
        let sequence_changed = cur_seq != previous_seq;
        let decision = state.evaluate_file_list_read_since(digest, sequence_changed, now);
        cursor.seq = cur_seq;
        cursor.last_digest = Some(digest);
        Ok(match decision {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => ClipboardFilesPoll::UnchangedActive,
            ClipboardReadDecision::Emit => ClipboardFilesPoll::Changed(files),
        })
    }

    /// 将远端同步到本地的剪贴板文件路径列表写入系统剪贴板，登记防回环指纹并推进文件轮询游标。
    pub fn write_files(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        let digest = canonical_file_list_digest(paths)?;
        let mut state = self.lock_guard()?;
        self.backend.write_files_raw(paths)?;
        state.record_remote_file_write(digest, Instant::now());
        self.mark_files_polled(self.backend.change_sequence());
        Ok(())
    }
}
