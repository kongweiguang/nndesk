//! `DesktopSessionBridge` 粘贴前剪贴板抢同步与远端虚拟文件摘要/拖出/另存桥接实现。
//! @author kongweiguang

use std::sync::Arc;

use nndesk_platform::platform::virtual_file_source::VirtualFileChunkSource;
use nndesk_ui::OfferedRemoteFilesSummary;

use super::build_virtual_descriptors;

impl crate::session_bridge::DesktopSessionBridge {
    /// 会话内按下 `Ctrl+V` / `Cmd+V` 时的抢同步【请求】标记。
    ///
    /// 设计原因：UI/钩子线程绝不能阻塞在剪贴板读取上；这里只置位，真正读取与入队由可靠输入泵在
    /// 同一个 FIFO 项内 `.await` 完成，使“抢同步 → `V Pressed`”的顺序、截止时间与失败语义只有一套。
    pub(crate) fn pre_paste_clipboard_sync_impl(&self) {
        self.pending_pre_paste
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// 粘贴前抢同步：在调用方（FIFO 泵）内完成读取与有序入队，共用同一个绝对截止时间。
    ///
    /// 关键约束：
    /// - 不再 spawn 后台任务再阻塞等待：超时的读取结果直接丢弃，不可能晚于按键写入控制流；
    /// - 不信任历史游标：即使本会话曾“发送成功”却被宿主因非归属丢弃，粘贴时也会重新读取并重发；
    /// - 只在真正成功入队/发送后才推进 `last_synced_clipboard_seq`。
    pub(crate) async fn paste_sync_now(&self) {
        use nndesk_platform::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;
        use nndesk_session_core::ControlMessage;
        use std::sync::atomic::Ordering;

        if !self.session.clipboard_sync.load(Ordering::Relaxed) {
            return;
        }
        let Some(transport) = self.session.active_transport() else {
            return;
        };
        let sys_clip = self.session.system_clipboard();
        let Some(trait_clip) = self.session.clipboard.clone() else {
            return;
        };
        let deadline = tokio::time::Instant::now() + PRE_PASTE_SYNC_BUDGET;
        let seq_before_read = sys_clip
            .as_ref()
            .and_then(|sc| sc.peek_change_sequence())
            .or_else(|| trait_clip.change_sequence());
        let offered_file_seq = self.session.last_offered_file_seq.load(Ordering::Acquire);
        if crate::host_net_diag::should_skip_pre_paste_for_offered_files(
            seq_before_read,
            offered_file_seq,
        ) {
            return;
        }

        // 无序列号平台（Linux）在抢同步读取文本前先探测活跃本地文件，超时或命中均保守跳过，
        // 防止粘贴时把文件管理器附带的路径文本发往 Windows 覆写文件挂载。
        if seq_before_read.is_none()
            && let Some(sc) = sys_clip.as_ref()
        {
            let sc_bg = std::sync::Arc::clone(sc);
            let has_active_files = tokio::time::timeout_at(
                deadline,
                tokio::task::spawn_blocking(move || sc_bg.has_active_local_files_for_pre_paste()),
            )
            .await
            .map_or(true, |joined| joined.unwrap_or(true));
            if has_active_files {
                return;
            }
        }

        // 统一绝对截止时间：读取超限就不发送任何内容，且不会再有任何后台任务补发。
        let maybe_payload = match sys_clip.as_ref() {
            Some(sc) => {
                let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
                if budget.is_zero() {
                    return;
                }
                tokio::time::timeout(budget, sc.sync_before_paste(None, budget))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
            }
            None => {
                let clip = trait_clip.clone();
                tokio::time::timeout_at(deadline, async move { clip.read().await })
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .flatten()
            }
        };
        let Some(payload) = maybe_payload else {
            return;
        };
        if !nndesk_platform::clipboard_payload_fits_control_frame(&payload) {
            tracing::warn!(
                bytes = nndesk_session_core::clipboard_payload_len(&payload),
                "粘贴前剪贴板载荷超过单帧预算，本轮不同步"
            );
            return;
        }
        // 在发送前获取会话级异步仲裁锁（受同一绝对截止时间约束），阻止并发完成的文件供给被误撤销。
        let Ok(_send_guard) =
            tokio::time::timeout_at(deadline, self.session.clipboard_send_arbiter.lock()).await
        else {
            tracing::warn!("粘贴前剪贴板同步等待发送仲裁超时，本轮按键继续转发");
            return;
        };
        if !self.session.clipboard_sync.load(Ordering::Acquire)
            || self.session.closed_by_user.load(Ordering::Acquire)
        {
            return;
        }
        let current_seq = sys_clip
            .as_ref()
            .and_then(|sc| sc.peek_change_sequence())
            .or_else(|| trait_clip.change_sequence());
        let current_offered_file_seq = self.session.last_offered_file_seq.load(Ordering::Acquire);
        if current_seq != seq_before_read
            || crate::host_net_diag::should_skip_pre_paste_for_offered_files(
                current_seq,
                current_offered_file_seq,
            )
        {
            return;
        }
        let msg = ControlMessage::ClipboardUpdate(payload);
        let mut sent = self
            .session
            .current_iroh_transport()
            .is_some_and(|iroh| iroh.try_enqueue_control(msg.clone()));
        if !sent {
            sent = tokio::time::timeout_at(deadline, transport.send_control(&msg))
                .await
                .is_ok_and(|result| result.is_ok());
        }
        if sent && let Some(seq) = current_seq {
            self.session
                .last_synced_clipboard_seq
                .store(seq, Ordering::Release);
            // 仅用 CAS 清零仲裁锁内观察到的旧文件供给序列号，避免并发新文件供给的序列号被覆盖。
            if current_offered_file_seq != 0 && current_offered_file_seq != seq {
                let _ = self.session.last_offered_file_seq.compare_exchange(
                    current_offered_file_seq,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
            }
        }
    }

    /// 读取当前会话缓存的远端剪贴板供给文件轻量摘要（供会话顶缘胶囊渲染）。
    pub(crate) fn offered_remote_files_summary_impl(&self) -> Option<OfferedRemoteFilesSummary> {
        let guard = self
            .session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let (offer_id, files) = guard.as_ref()?;
        let (descriptors, _) = build_virtual_descriptors(files.clone());
        let first = descriptors.first()?;
        let total_bytes = descriptors
            .iter()
            .fold(0_u64, |acc, d| acc.saturating_add(d.size));
        Some(OfferedRemoteFilesSummary {
            offer_id: *offer_id,
            file_count: descriptors.len(),
            primary_file_name: first.name.clone(),
            total_bytes,
        })
    }

    /// 返回当前会话是否缓存有可按需拉流的远端剪贴板文件。
    pub(crate) fn has_offered_remote_files_impl(&self) -> bool {
        self.offered_remote_files_summary_impl().is_some()
    }

    /// 在独立 STA 线程非阻塞启动 Windows 原生 `DoDragDrop` 虚拟文件流式拖出（GPUI 主线程 0ms 返回）。
    pub(crate) fn begin_virtual_file_drag_out_impl(&self) -> Result<(), String> {
        {
            let mut active = self
                .session
                .active_drag_out
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(ref existing) = *active
                && !existing.is_finished()
            {
                return Ok(());
            }
            *active = None;
        }
        let offered = self
            .session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|(_, files)| files.clone())
            .unwrap_or_default();
        let (descriptors, valid_offers) = build_virtual_descriptors(offered);
        if descriptors.is_empty() {
            return Err("当前无可供拖出的远端剪贴板文件".to_owned());
        }
        let source: Arc<dyn VirtualFileChunkSource> = Arc::new(
            super::super::Plane3VirtualFileChunkSource::for_session(&self.session, valid_offers),
        );
        let owner_tid = nndesk_platform::current_os_thread_id();
        let handle =
            nndesk_platform::spawn_virtual_file_drag_out(descriptors, source, owner_tid, None)
                .map_err(|err| format!("启动虚拟文件流式拖出失败：{err}"))?;
        *self
            .session
            .active_drag_out
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    /// 用户显式点击「保存至下载」后（在后台线程池调用），将当前远端剪贴板文件流式落盘至本机下载目录并返回可读摘要。
    pub(crate) fn save_offered_remote_files_impl(&self) -> Result<String, String> {
        let offered = self
            .session
            .offered_remote_files
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|(_, files)| files.clone())
            .unwrap_or_default();
        let (descriptors, valid_offers) = build_virtual_descriptors(offered);
        if descriptors.is_empty() {
            return Err("当前远端剪贴板文件已过期或被清空".to_owned());
        }
        let dest_dir = dirs::download_dir()
            .or_else(dirs::desktop_dir)
            .ok_or_else(|| "无法定位本机下载或桌面目录".to_owned())?;
        let source: Arc<dyn VirtualFileChunkSource> = Arc::new(
            super::super::Plane3VirtualFileChunkSource::for_session(&self.session, valid_offers),
        );
        let mut last_saved = None;
        for (idx, desc) in descriptors.iter().enumerate() {
            let path = nndesk_platform::platform::mac_file_promise_drop::write_promised_file(
                &dest_dir,
                idx,
                desc,
                Arc::clone(&source),
            )
            .map_err(|err| format!("保存「{}」失败：{err}", desc.name))?;
            last_saved = Some(path);
        }
        if descriptors.len() == 1
            && let Some(saved_path) = last_saved
        {
            Ok(format!("已流式保存至 {}", saved_path.final_path.display()))
        } else {
            Ok(format!(
                "已将 {} 个远端文件保存至 {}",
                descriptors.len(),
                dest_dir.display()
            ))
        }
    }
}
