//! 桌面内嵌被控端单会话虚拟文件剪贴板归属挂载控制器（`virtual_clip_bridge` 子模块）。
//!
//! 设计原因与约束：
//! - 每条桌面入站被控会话分配全局唯一单调 `owner_token: u64`，与主控端及其他并发入站会话严格隔离；
//! - 新 Offer 替换、收到非文件剪贴板覆盖或会话退出/析构时，先 `cancel_all()` 中止本会话全部在途窗口流，
//!   再按 `owner_token` 条件撤回系统虚拟剪贴板，绝不误清其他活跃会话正在使用的虚拟剪贴板。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_proto::VirtualClipboardTreeEntry;

use super::{TransportProviderFn, WindowedVirtualFileChunkSource, submit_virtual_tree_for_owner};

/// 单个桌面内嵌被控会话持有的系统级虚拟文件剪贴板挂载控制器（绑定唯一 `owner_token` 防跨会话误撤回，并在替换/退出时 `cancel_all`）。
pub struct DesktopVirtualClipboardMount {
    owner_token: u64,
    active_source: Mutex<Option<Arc<WindowedVirtualFileChunkSource>>>,
}

impl Default for DesktopVirtualClipboardMount {
    /// 构造带独立单调归属令牌的桌面虚拟文件剪贴板挂载控制器。
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopVirtualClipboardMount {
    /// 为当前会话分配独立 `owner_token` 并构造虚拟文件剪贴板挂载控制器。
    pub fn new() -> Self {
        Self {
            owner_token: crate::viewer_virtual_files::alloc_virtual_clipboard_owner_token(),
            active_source: Mutex::new(None),
        }
    }

    /// 返回本会话持有的系统剪贴板唯一归属令牌。
    pub fn owner_token(&self) -> u64 {
        self.owner_token
    }

    /// 挂载主控端下发的新一轮目录树：先按归属令牌提交新挂载并替换，再在锁外 `cancel_all()` 中止旧在途窗口流。
    pub fn mount_tree(
        &self,
        runtime: tokio::runtime::Handle,
        transport_provider: TransportProviderFn,
        entries: &[VirtualClipboardTreeEntry],
        system_clipboard: Option<Arc<nndesk_platform::SystemClipboardPort>>,
    ) -> bool {
        if entries.is_empty() {
            self.withdraw();
            return false;
        }
        let Some(next) = submit_virtual_tree_for_owner(
            self.owner_token,
            runtime,
            transport_provider,
            entries,
            system_clipboard,
        ) else {
            self.withdraw();
            return false;
        };
        let prev = self
            .active_source
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(next);
        if let Some(old_src) = prev {
            old_src.cancel_all();
        }
        true
    }

    /// 仅注册已构造数据源以便测试验证 `owner_token` 隔离与 `cancel_all()` 行为，不触碰真实系统剪贴板。
    pub fn attach_source_for_test(&self, source: Arc<WindowedVirtualFileChunkSource>) {
        let prev = self
            .active_source
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(source);
        if let Some(old_src) = prev {
            old_src.cancel_all();
        }
    }

    /// 幂等撤回本会话挂载的虚拟文件剪贴板：中止本会话全部在途窗口流，并仅在剪贴板仍归属本会话时才清空系统剪贴板。
    pub fn withdraw(&self) {
        let prev = self
            .active_source
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(old_src) = prev {
            old_src.cancel_all();
        }
        crate::viewer_virtual_files::clear_virtual_clipboard_files_for_owner(self.owner_token);
    }
}

impl Drop for DesktopVirtualClipboardMount {
    /// 会话控制器释放时自动撤回剪贴板并中止全部在途窗口流。
    fn drop(&mut self) {
        self.withdraw();
    }
}
