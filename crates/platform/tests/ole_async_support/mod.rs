//! `ole_async_and_bidir_clip` 外置集成测试辅助桩（计数内存源与无睡眠条件变量门栓阻塞源）。
//!
//! @author kongweiguang

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
#[cfg(windows)]
use std::sync::{Condvar, Mutex, mpsc};
#[cfg(windows)]
use std::time::Duration;

use nndesk_platform::platform::virtual_file_source::{
    VirtualFileChunkSource, VirtualFileError, promise_cache::PasteboardPromiseTreeEntry,
};

/// 构造包含顶层目录、空子目录、嵌套大文件与顶层文件的标准承诺树测试样本。
pub fn sample_promise_tree_entries(len_a: usize, len_b: usize) -> Vec<PasteboardPromiseTreeEntry> {
    vec![
        PasteboardPromiseTreeEntry {
            relative_path: "bundle".to_owned(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: None,
            source_file_index: None,
        },
        PasteboardPromiseTreeEntry {
            relative_path: "bundle/empty_folder".to_owned(),
            is_dir: true,
            size_bytes: 0,
            modified_unix_secs: None,
            source_file_index: None,
        },
        PasteboardPromiseTreeEntry {
            relative_path: "bundle/sub/asset.bin".to_owned(),
            is_dir: false,
            size_bytes: len_a as u64,
            modified_unix_secs: Some(1_710_000_100),
            source_file_index: Some(0),
        },
        PasteboardPromiseTreeEntry {
            relative_path: "readme.txt".to_owned(),
            is_dir: false,
            size_bytes: len_b as u64,
            modified_unix_secs: None,
            source_file_index: Some(1),
        },
    ]
}

/// 记录调用次数的确定性内存虚拟文件源。
pub struct CountingMemorySource {
    blobs: Vec<Vec<u8>>,
    pub read_calls: AtomicUsize,
    pub cancel_calls: AtomicUsize,
}

impl CountingMemorySource {
    /// 构造基于内存字节块的计数虚拟文件数据源。
    pub fn new(blobs: Vec<Vec<u8>>) -> Arc<Self> {
        Arc::new(Self {
            blobs,
            read_calls: AtomicUsize::new(0),
            cancel_calls: AtomicUsize::new(0),
        })
    }
}

impl VirtualFileChunkSource for CountingMemorySource {
    fn read_chunk(
        &self,
        file_index: usize,
        offset: u64,
        max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError> {
        self.read_calls.fetch_add(1, Ordering::AcqRel);
        let data = self
            .blobs
            .get(file_index)
            .ok_or(VirtualFileError::InvalidFileIndex {
                file_index,
                total_files: self.blobs.len(),
            })?;
        let start = offset as usize;
        if start >= data.len() {
            return Ok(Vec::new());
        }
        let end = start.saturating_add(max_len).min(data.len());
        Ok(data[start..end].to_vec())
    }

    fn cancel(&self, _file_index: usize) {
        self.cancel_calls.fetch_add(1, Ordering::AcqRel);
    }
}

/// 阻塞在 `read_chunk` 内直至 `cancel` 被无锁触发的模拟慢速网络源（零 `sleep`，纯条件变量同步）。
#[cfg(windows)]
pub struct GateBlockedSource {
    entered_tx: Mutex<Option<mpsc::SyncSender<()>>>,
    cancelled_state: (Mutex<bool>, Condvar),
}

#[cfg(windows)]
impl GateBlockedSource {
    /// 构造阻塞测试源与“已进入阻塞 `read_chunk`”同步握手接收端。
    pub fn new() -> (Arc<Self>, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::sync_channel(1);
        (
            Arc::new(Self {
                entered_tx: Mutex::new(Some(tx)),
                cancelled_state: (Mutex::new(false), Condvar::new()),
            }),
            rx,
        )
    }
}

#[cfg(windows)]
impl VirtualFileChunkSource for GateBlockedSource {
    fn read_chunk(
        &self,
        file_index: usize,
        _offset: u64,
        _max_len: usize,
    ) -> Result<Vec<u8>, VirtualFileError> {
        if let Some(tx) = self
            .entered_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        let (lock, cv) = &self.cancelled_state;
        let mut cancelled = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !*cancelled {
            let (next, timeout) = cv
                .wait_timeout(cancelled, Duration::from_secs(10))
                .unwrap_or_else(|p| p.into_inner());
            cancelled = next;
            if timeout.timed_out() {
                return Err(VirtualFileError::TimedOut {
                    file_index,
                    reason: "测试门栓等待取消超时".to_owned(),
                });
            }
        }
        Err(VirtualFileError::Cancelled { file_index })
    }

    fn cancel(&self, _file_index: usize) {
        let (lock, cv) = &self.cancelled_state;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cv.notify_all();
    }
}

/// 跨线程传递预递增引用计数的原始 COM 指针地址包装。
#[cfg(windows)]
#[derive(Clone, Copy)]
pub struct SendComAddr(pub usize);

/// 构造标准 `DVASPECT_CONTENT` 的 Win32 `FORMATETC` 描述符。
#[cfg(windows)]
pub fn fmt_etc(cf: u16, lindex: i32, tymed: i32) -> windows::Win32::System::Com::FORMATETC {
    windows::Win32::System::Com::FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: windows::Win32::System::Com::DVASPECT_CONTENT.0,
        lindex,
        tymed: tymed as u32,
    }
}
