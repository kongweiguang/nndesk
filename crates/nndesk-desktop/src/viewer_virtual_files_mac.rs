//! 桌面端 macOS `NSPasteboardItemDataProvider` 延迟虚拟文件剪贴板挂载辅助模块（`viewer_virtual_files_sta` 子模块）。
//!
//! 设计约束：
//! - 封装进程级 `MacPasteboardPromiseManager`，将 `VirtualFileDescriptor` 树安全转换为 `MacPasteboardTreeEntry`；
//! - 挂载成功后回调 `SystemClipboardPort::note_external_clipboard_write` 推进防回环 `changeCount` 游标；
//! - 会话断开时由管理器按所有者令牌原子撤回，旧会话不能清除新会话的供给。
//!
//! @author kongweiguang

#[cfg(target_os = "macos")]
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, Ordering},
};

#[cfg(target_os = "macos")]
use nndesk_infrastructure::{
    MacPasteboardPromiseManager, MacPasteboardTreeEntry,
    platform::virtual_file_source::{VirtualFileChunkSource, VirtualFileDescriptor},
};
#[cfg(target_os = "macos")]
use tracing::warn;

#[cfg(target_os = "macos")]
use super::ClipboardPlacedSeqHook;

#[cfg(target_os = "macos")]
static MAC_MANAGER: OnceLock<MacPasteboardPromiseManager> = OnceLock::new();
#[cfg(target_os = "macos")]
static NEXT_MAC_OFFER_ID: AtomicU64 = AtomicU64::new(1);

/// 获取进程级 macOS `NSPasteboard` 延迟虚拟文件承诺管理器。
#[cfg(target_os = "macos")]
fn manager() -> &'static MacPasteboardPromiseManager {
    MAC_MANAGER.get_or_init(|| {
        let root = std::env::temp_dir()
            .join("nndesk-vclip-stage")
            .join(format!("desktop-{}", std::process::id()));
        MacPasteboardPromiseManager::new(root)
    })
}

/// 仅当当前 macOS 粘贴板延迟承诺仍归属 `owner_token` 时才撤回并清理暂存目录，杜绝跨会话误清。
#[cfg(target_os = "macos")]
pub(super) fn clear_mac_clipboard_for_owner(owner_token: u64) {
    if let Some(mgr) = MAC_MANAGER.get() {
        mgr.shutdown_for_owner(owner_token);
    }
}

/// 将描述符与窗口流源以 `owner_token` 归属挂载为 macOS `NSPasteboardItemDataProvider` 延迟承诺并回写防回环序列号。
#[cfg(target_os = "macos")]
pub(super) fn submit_to_mac_clipboard_for_owner(
    owner_token: u64,
    descriptors: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    on_placed: ClipboardPlacedSeqHook,
) {
    let mut top_names = Vec::new();
    let mut entries = Vec::with_capacity(descriptors.len());
    for (idx, desc) in descriptors.iter().enumerate() {
        let rel = desc.name.replace('\\', "/");
        if let Some(top) = rel.split('/').next().filter(|s| !s.is_empty())
            && !top_names.iter().any(|existing: &String| existing == top)
        {
            top_names.push(top.to_owned());
        }
        entries.push(MacPasteboardTreeEntry {
            relative_path: rel,
            is_dir: desc.is_directory(),
            size_bytes: desc.size,
            modified_unix_secs: desc.modified_unix_secs,
            source_file_index: (!desc.is_directory()).then_some(idx),
        });
    }
    let offer_id = NEXT_MAC_OFFER_ID.fetch_add(1, Ordering::Relaxed);
    match manager().offer_for_owner(owner_token, offer_id, top_names, entries, source) {
        Ok(Some(seq)) => on_placed(Some(seq)),
        Ok(None) => {}
        Err(err) => warn!("挂载 macOS NSPasteboard 延迟虚拟文件承诺失败：{err}"),
    }
}
