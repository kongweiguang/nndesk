//! macOS 访达（Finder）`NSPasteboardItemDataProvider` 延迟虚拟文件承诺管理器与本地文件剪贴板读取器。
//!
//! 设计架构：
//! - 跨平台缓存与防回环核心由 `virtual_file_source::promise_cache::PasteboardPromiseStageCache` 统一实现
//!   （同 `offer_id` 缓存二次秒贴、`org.nspasteboard.TransientType` 瞬态豁免、`changeCount` 自回环抑制、会话结束递归清理）；
//! - 在 `#[cfg(target_os = "macos")]` 下经 C ABI 驱动 `mac_pasteboard_promise.m` 中的 `NNDeskPasteboardPromiseProvider`
//!   向 `NSPasteboard.generalPasteboard` 注册延迟 `public.file-url` 承诺，并在撤回/析构时安全释放；
//! - 在非 macOS 平台上保持完整类型签名可用，非纯状态操作诚实返回 `InfraError::Unsupported`。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub use crate::platform::virtual_file_source::promise_cache::{
    MAC_PASTEBOARD_FILE_URL_UTI, MAC_PASTEBOARD_ORIGIN_UTI, MAC_PASTEBOARD_TRANSIENT_UTI,
    PasteboardPromiseStageCache, PasteboardPromiseTreeEntry as MacPasteboardTreeEntry,
};
use crate::{error::InfraError, platform::virtual_file_source::VirtualFileChunkSource};

/// macOS `NSPasteboard` 延迟虚拟文件承诺会话管理器（线程安全 `Send + Sync`，主控端与被控端对称复用）。
pub struct MacPasteboardPromiseManager {
    cache: Arc<PasteboardPromiseStageCache>,
    provider: Mutex<ProviderSlot>,
}

/// 并发安装与撤回只在 Rust 侧串行切换状态，绝不持锁等待 AppKit 主队列。
#[derive(Default)]
struct ProviderSlot {
    handle: usize,
    owner: Option<u64>,
    #[cfg(target_os = "macos")]
    offer: Option<Arc<Offer>>,
}

/// 交给 Objective-C 的独立供给上下文。即便相邻请求复用了 offer_id，也不能使用旧身份兑现。
#[cfg(target_os = "macos")]
struct Offer {
    cache: Arc<PasteboardPromiseStageCache>,
    active: std::sync::atomic::AtomicBool,
}

impl MacPasteboardPromiseManager {
    /// 在集成测试的独立进程内、创建会话之前调用，防止回环测试覆盖用户剪贴板。
    #[cfg(target_os = "macos")]
    #[doc(hidden)]
    pub fn use_private_pasteboard_for_tests() -> bool {
        // SAFETY: 无外部指针，临时粘贴板仅由桥接层串行创建和使用。
        unsafe { ffi::nndesk_mac_pb_use_private_for_tests() }
    }

    /// 以指定会话暂存根目录构造延迟粘贴板承诺管理器。
    pub fn new(stage_root: PathBuf) -> Self {
        Self {
            cache: Arc::new(PasteboardPromiseStageCache::new(stage_root)),
            provider: Mutex::default(),
        }
    }

    /// 返回底层跨平台暂存缓存协调器引用，便于诊断与单测核验。
    pub fn stage_cache(&self) -> &Arc<PasteboardPromiseStageCache> {
        &self.cache
    }

    /// 判断给定 `NSPasteboard.changeCount` 是否由本管理器自身挂载产生（用于轮询防回环）。
    pub fn should_suppress_change_count(&self, change_count: i64) -> bool {
        self.cache.should_suppress_change_count(change_count)
    }

    /// 向 macOS 系统粘贴板挂载新一轮远端虚拟文件/目录树延迟承诺，返回挂载后的系统剪贴板序列号。
    pub fn offer_virtual_tree(
        &self,
        offer_id: u64,
        top_names: Vec<String>,
        entries: Vec<MacPasteboardTreeEntry>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Result<Option<u64>, InfraError> {
        self.offer_for_owner(offer_id, offer_id, top_names, entries, source)
    }

    /// 多会话主控共用管理器，所有者与供给一起提交。排队中被取代的请求返回空序号。
    pub fn offer_for_owner(
        &self,
        owner: u64,
        offer_id: u64,
        top_names: Vec<String>,
        entries: Vec<MacPasteboardTreeEntry>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Result<Option<u64>, InfraError> {
        let mut slot = self.provider.lock().unwrap_or_else(|p| p.into_inner());
        let (previous, previous_cc) = self.take_provider(&mut slot);
        let installed = self
            .cache
            .install_offer(offer_id, top_names, entries, source);
        #[cfg(target_os = "macos")]
        let offer = Arc::new(Offer {
            cache: Arc::clone(&self.cache),
            active: std::sync::atomic::AtomicBool::new(true),
        });
        if matches!(installed, Ok(n) if n > 0) {
            slot.owner = Some(owner);
            #[cfg(target_os = "macos")]
            {
                slot.offer = Some(Arc::clone(&offer));
            }
        }
        drop(slot);
        Self::release_provider(previous, previous_cc);
        let top_count = installed?;
        if top_count == 0 {
            return Ok(None);
        }

        #[cfg(target_os = "macos")]
        {
            let ctx_ptr = Arc::into_raw(Arc::clone(&offer)) as *mut std::ffi::c_void;
            let mut new_cc: i64 = -1;
            // SAFETY: 桥接接收一份独立 Arc 引用，失败、取消或 provider 析构时只释放这份引用。
            let handle = unsafe {
                ffi::nndesk_mac_pb_promise_mount(
                    offer_id,
                    top_count,
                    ctx_ptr,
                    ffi::is_active_cb,
                    ffi::resolve_item_path_cb,
                    ffi::release_cache_ctx,
                    &mut new_cc,
                )
            };
            let mut slot = self.provider.lock().unwrap_or_else(|p| p.into_inner());
            if !offer.active.load(std::sync::atomic::Ordering::Acquire) {
                // 主队列返回前已被新一轮挂载或撤回取代。仅释放本次句柄，不能清理新缓存。
                drop(slot);
                Self::release_provider(handle as usize, new_cc);
                return Ok(None);
            }
            if handle.is_null() {
                slot.offer = None;
                slot.owner = None;
                self.cache.withdraw_current();
                return Err(InfraError::Clipboard {
                    reason: "挂载 macOS NSPasteboard 延迟文件承诺失败".to_owned(),
                });
            }
            self.cache.record_own_change_count(new_cc);
            slot.handle = handle as usize;
            Ok((new_cc > 0).then_some(new_cc as u64))
        }

        #[cfg(not(target_os = "macos"))]
        {
            Err(InfraError::Unsupported {
                feature: "mac_pasteboard_promise",
                reason: "仅 macOS 平台支持 NSPasteboardItemDataProvider 系统粘贴板挂载".to_owned(),
            })
        }
    }

    /// 撤回当前挂载的延迟文件承诺（若粘贴板尚未被用户新复制覆盖则清空）并清理该批次暂存文件。
    pub fn withdraw(&self) {
        let mut slot = self.provider.lock().unwrap_or_else(|p| p.into_inner());
        let (handle, change_count) = self.take_provider(&mut slot);
        drop(slot);
        Self::release_provider(handle, change_count);
    }

    /// 在同一临界区取走原生句柄及其对应序号，并作废排队中尚未写入 AppKit 的供给。
    fn take_provider(&self, slot: &mut ProviderSlot) -> (usize, i64) {
        slot.owner = None;
        #[cfg(target_os = "macos")]
        if let Some(offer) = slot.offer.take() {
            offer
                .active
                .store(false, std::sync::atomic::Ordering::Release);
        }
        let change_count = self.cache.own_change_count();
        self.cache.withdraw_current();
        (std::mem::take(&mut slot.handle), change_count)
    }

    /// 只在释放 Rust 锁后消费原生引用。变更序号可防止旧请求撤回新剪贴板内容。
    fn release_provider(prev_handle: usize, expected_cc: i64) {
        #[cfg(target_os = "macos")]
        if prev_handle != 0 {
            // SAFETY: `prev_handle` 由 `nndesk_mac_pb_promise_mount` 返回且通过互斥锁保证唯一消费一次。
            let cleared_cc = unsafe {
                ffi::nndesk_mac_pb_promise_withdraw(
                    prev_handle as *mut std::ffi::c_void,
                    expected_cc,
                )
            };
            if cleared_cc > 0 {
                crate::platform::virtual_file_source::record_virtual_clipboard_sequence(
                    cleared_cc as u64,
                );
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (prev_handle, expected_cc);
        }
    }

    /// 会话关闭时撤回系统粘贴板承诺并递归清理全部暂存目录。
    pub fn shutdown_and_cleanup(&self) {
        self.cleanup(None);
    }

    /// 只有当前所有者才能清理暂存目录；延迟的旧会话断开不能撤回后来挂载的文件。
    pub fn shutdown_for_owner(&self, owner: u64) {
        self.cleanup(Some(owner));
    }

    /// 所有权判定和取走句柄在同一个临界区完成，避免检查与清理之间插入新供给。
    fn cleanup(&self, expected_owner: Option<u64>) {
        let mut slot = self.provider.lock().unwrap_or_else(|p| p.into_inner());
        if expected_owner.is_some() && slot.owner != expected_owner {
            return;
        }
        let (handle, change_count) = self.take_provider(&mut slot);
        self.cache.cleanup_session_all();
        drop(slot);
        Self::release_provider(handle, change_count);
    }
}

impl Drop for MacPasteboardPromiseManager {
    /// 析构时自动撤回系统粘贴板延迟承诺并递归清理会话暂存目录。
    fn drop(&mut self) {
        self.shutdown_and_cleanup();
    }
}

/// 读取 macOS `NSPasteboard` 中用户本地复制的真实文件路径列表（自动跳过本机延迟承诺与 `TransientType`）。
pub fn read_mac_pasteboard_local_files(skip_own_change_count: i64) -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; 64 * 1024];
        // SAFETY: `buf` 提供连续可写内存与准确长度上限。
        let len = unsafe {
            ffi::nndesk_mac_pb_read_local_file_paths(
                skip_own_change_count,
                buf.as_mut_ptr().cast::<std::ffi::c_char>(),
                buf.len(),
            )
        };
        if len == 0 || len >= buf.len() {
            return Vec::new();
        }
        let Ok(joined) = std::str::from_utf8(&buf[..len]) else {
            return Vec::new();
        };
        joined
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(PathBuf::from)
            .collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = skip_own_change_count;
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
mod ffi {
    use std::{
        ffi::{c_char, c_void},
        ptr,
        sync::Arc,
    };

    use super::Offer;

    pub(super) type ResolveCb =
        unsafe extern "C" fn(*const c_void, u64, usize, *mut c_char, usize) -> bool;
    pub(super) type ReleaseCtxCb = unsafe extern "C" fn(*mut c_void);

    unsafe extern "C" {
        /// 为测试进程选择临时粘贴板。
        pub(super) fn nndesk_mac_pb_use_private_for_tests() -> bool;

        /// 向 macOS `NSPasteboard.generalPasteboard` 挂载延迟虚拟文件承诺并返回保留句柄与新 `changeCount`。
        pub(super) fn nndesk_mac_pb_promise_mount(
            offer_id: u64,
            top_item_count: usize,
            rust_ctx: *mut c_void,
            is_active_fn: unsafe extern "C" fn(*const c_void) -> bool,
            resolve_fn: ResolveCb,
            release_ctx_fn: ReleaseCtxCb,
            out_change_count: *mut i64,
        ) -> *mut c_void;

        /// 撤回并释放先前挂载的 Objective-C 数据提供者，在 `changeCount` 未变时清空粘贴板。
        pub(super) fn nndesk_mac_pb_promise_withdraw(
            provider_handle: *mut c_void,
            expected_change_count: i64,
        ) -> i64;

        /// 读取宿主机粘贴板中的本地真实文件路径列表（命中本机承诺或 `TransientType` 时跳过）。
        pub(super) fn nndesk_mac_pb_read_local_file_paths(
            skip_own_change_count: i64,
            out_buf: *mut c_char,
            out_cap: usize,
        ) -> usize;
    }

    /// 在真正修改 AppKit 之前再次核对供给身份，不等待 Rust 管理器锁。
    pub(super) unsafe extern "C" fn is_active_cb(rust_ctx: *const c_void) -> bool {
        // SAFETY: 系统写入和延迟回调期间，原生层均持有此上下文的 Arc 强引用。
        let offer = unsafe { &*rust_ctx.cast::<Offer>() };
        offer.active.load(std::sync::atomic::Ordering::Acquire)
    }

    /// 供 Objective-C `provideDataForType:` 在后台线程回调兑现第 `item_index` 个顶层承诺路径。
    pub(super) unsafe extern "C" fn resolve_item_path_cb(
        rust_ctx: *const c_void,
        offer_id: u64,
        item_index: usize,
        out_utf8_path: *mut c_char,
        out_cap: usize,
    ) -> bool {
        if rust_ctx.is_null() || out_utf8_path.is_null() || out_cap < 2 {
            return false;
        }
        let result = std::panic::catch_unwind(|| {
            // SAFETY: 原生 provider 在整个回调期间强持有供给上下文。
            let offer = unsafe { &*rust_ctx.cast::<Offer>() };
            let paths = offer
                .cache
                .fulfill_if_current(offer_id, || {
                    offer.active.load(std::sync::atomic::Ordering::Acquire)
                })
                .ok()?;
            let target = paths.get(item_index)?;
            let utf8 = target.to_str()?.as_bytes();
            if utf8.len() + 1 > out_cap {
                return None;
            }
            // SAFETY: 已校验 `utf8.len() + 1 <= out_cap`，写入 UTF-8 路径及结尾 NUL。
            unsafe {
                ptr::copy_nonoverlapping(utf8.as_ptr(), out_utf8_path.cast::<u8>(), utf8.len());
                ptr::write(out_utf8_path.add(utf8.len()), 0);
            }
            Some(())
        });
        matches!(result, Ok(Some(())))
    }

    /// 供 Objective-C 在挂载失败或提供者析构时唯一回收供给上下文。
    pub(super) unsafe extern "C" fn release_cache_ctx(rust_ctx: *mut c_void) {
        if !rust_ctx.is_null() {
            // SAFETY: 与 `Arc::into_raw` 严格 1:1 配对。
            unsafe {
                drop(Arc::from_raw(rust_ctx.cast::<Offer>()));
            }
        }
    }
}
