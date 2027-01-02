//! Windows 专用单线程套件（STA）OLE 虚拟文件剪贴板守护线程与独立 STA 非阻塞拖出桥接。
//!
//! 根因设计约束（#86 P0-5 / P1-3）：
//! - `place_virtual_files_on_clipboard` 在常驻后台 STA 线程（`nndesk-vfile-ole-sta`）执行，挂载成功后通过
//!   `clipboard_sequence_after_place()` + `SystemClipboardPort::note_external_clipboard_write` 推进轮询游标，
//!   **绝不清空容量 32 的防回环指纹池**；
//! - 会话顶缘胶囊点击 `[按住拖出]` 时调用 `spawn_virtual_file_drag_out` 在独立 STA 线程执行 `DoDragDrop`，
//!   GPUI 主线程 0ms 返回；命令通道采用显式有界队列（P3-8），消除无界内存增长风险。
//!
//! @author kongweiguang

mod bridge;

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use nndesk_platform::platform::virtual_file_source::{
    VirtualFileChunkSource, VirtualFileDescriptor,
};
use nndesk_proto::OfferedRemoteFile;

pub(crate) type ClipboardPlacedSeqHook = Box<dyn FnOnce(Option<u64>) + Send + 'static>;

static NEXT_CLIPBOARD_OWNER_TOKEN: AtomicU64 = AtomicU64::new(1);

/// 分配进程内全局唯一且单调递增的系统虚拟文件剪贴板归属令牌，防止多会话退出时误清他会话剪贴板。
pub(crate) fn alloc_virtual_clipboard_owner_token() -> u64 {
    NEXT_CLIPBOARD_OWNER_TOKEN.fetch_add(1, Ordering::Relaxed)
}

#[cfg(windows)]
mod imp {
    use std::{
        ptr::null_mut,
        sync::{Arc, OnceLock, mpsc as std_mpsc},
    };

    use crossbeam_channel::{Sender, bounded};
    use nndesk_platform::platform::{
        virtual_file_source::{VirtualFileChunkSource, VirtualFileDescriptor},
        win_virtual_file_drop::{VirtualFileClipboardSession, place_virtual_files_on_clipboard},
    };
    use tracing::warn;
    use windows_sys::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
            TranslateMessage, WM_USER,
        },
    };

    use super::ClipboardPlacedSeqHook;

    const WM_VFILE_CLIPBOARD_CMD: u32 = WM_USER + 0x4E;
    /// 常驻 STA 剪贴板命令通道显式有界容量（P3-8）。
    const STA_CLIPBOARD_CMD_CAPACITY: usize = 64;

    enum StaClipboardCmd {
        Place {
            owner_token: u64,
            descriptors: Vec<VirtualFileDescriptor>,
            source: Arc<dyn VirtualFileChunkSource>,
            on_placed: ClipboardPlacedSeqHook,
        },
        Clear {
            owner_token: u64,
        },
    }

    struct StaWorkerHandle {
        tx: Sender<StaClipboardCmd>,
        thread_id: u32,
    }

    static STA_WORKER: OnceLock<Option<StaWorkerHandle>> = OnceLock::new();

    fn ensure_sta_worker() -> Option<&'static StaWorkerHandle> {
        STA_WORKER
            .get_or_init(|| {
                let (cmd_tx, cmd_rx) = bounded::<StaClipboardCmd>(STA_CLIPBOARD_CMD_CAPACITY);
                let (tid_tx, tid_rx) = std_mpsc::sync_channel::<u32>(1);
                let spawned = std::thread::Builder::new()
                    .name("nndesk-vfile-ole-sta".to_owned())
                    .spawn(move || {
                        // SAFETY: 首次调用 `PeekMessageW` 为当前线程建立 Win32 消息队列，确保后续 `PostThreadMessageW` 100% 投递成功。
                        unsafe {
                            let mut init_msg: MSG = std::mem::zeroed();
                            PeekMessageW(&mut init_msg, null_mut(), 0, 0, PM_NOREMOVE);
                            let _ = tid_tx.send(GetCurrentThreadId());
                        }
                        run_sta_message_loop(cmd_rx);
                    });
                match spawned {
                    Ok(_) => tid_rx.recv().ok().map(|thread_id| StaWorkerHandle {
                        tx: cmd_tx,
                        thread_id,
                    }),
                    Err(err) => {
                        warn!("启动虚拟文件 OLE STA 剪贴板工作线程失败：{err}");
                        None
                    }
                }
            })
            .as_ref()
    }

    fn run_sta_message_loop(cmd_rx: crossbeam_channel::Receiver<StaClipboardCmd>) {
        let mut active_session: Option<(u64, VirtualFileClipboardSession)> = None;
        loop {
            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    StaClipboardCmd::Place {
                        owner_token,
                        descriptors,
                        source,
                        on_placed,
                    } => {
                        if let Some((_, mut prev)) = active_session.take() {
                            let _ = prev.clear();
                        }
                        match place_virtual_files_on_clipboard(descriptors, source) {
                            Ok(session) => {
                                let seq = session.clipboard_sequence_after_place();
                                on_placed(seq);
                                active_session = Some((owner_token, session));
                            }
                            Err(err) => warn!("挂载远端虚拟文件至 Windows OLE 剪贴板失败：{err}"),
                        }
                    }
                    StaClipboardCmd::Clear { owner_token } => {
                        if active_session
                            .as_ref()
                            .is_some_and(|(tok, _)| *tok == owner_token)
                            && let Some((_, mut prev)) = active_session.take()
                        {
                            let _ = prev.clear();
                        }
                    }
                }
            }

            // SAFETY: 当前线程为独立 Win32 STA 消息泵线程，`msg` 在栈上零初始化后供 `GetMessageW` 填充。
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                let ret = GetMessageW(&mut msg, null_mut(), 0, 0);
                if ret <= 0 {
                    break;
                }
                if msg.message == WM_VFILE_CLIPBOARD_CMD {
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        drop(active_session);
    }

    /// 按归属令牌向常驻 STA 线程发送条件撤回指令：仅当剪贴板仍归属 `owner_token` 时才清空，绝不误清他会话。
    pub(super) fn clear_sta_clipboard_for_owner(owner_token: u64) {
        let Some(worker) = STA_WORKER.get().and_then(|slot| slot.as_ref()) else {
            return;
        };
        if worker
            .tx
            .try_send(StaClipboardCmd::Clear { owner_token })
            .is_ok()
        {
            // SAFETY: `worker.thread_id` 已在启动阶段建立 Win32 消息队列。
            unsafe {
                PostThreadMessageW(worker.thread_id, WM_VFILE_CLIPBOARD_CMD, 0, 0);
            }
        }
    }

    pub(super) fn submit_to_sta_clipboard_for_owner(
        owner_token: u64,
        descriptors: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
        on_placed: ClipboardPlacedSeqHook,
    ) {
        if !crate::virtual_clip_bridge::is_interactive_desktop_session() {
            return;
        }
        let Some(worker) = ensure_sta_worker() else {
            return;
        };
        if worker
            .tx
            .try_send(StaClipboardCmd::Place {
                owner_token,
                descriptors,
                source,
                on_placed,
            })
            .is_ok()
        {
            // SAFETY: `worker.thread_id` 已在线程启动握手阶段建立 Win32 消息队列，唤醒 `GetMessageW` 处理命令。
            unsafe {
                PostThreadMessageW(worker.thread_id, WM_VFILE_CLIPBOARD_CMD, 0, 0);
            }
        } else {
            warn!("虚拟文件 OLE STA 剪贴板命令队列繁忙，跳过本次重复挂载");
        }
    }
}

#[cfg(target_os = "macos")]
#[path = "../viewer_virtual_files_mac.rs"]
mod mac_promise;

/// 按归属令牌条件撤回系统剪贴板虚拟文件对象（Windows STA / macOS `NSPasteboard` 承诺，幂等防跨会话误清）。
pub(crate) fn clear_virtual_clipboard_files_for_owner(owner_token: u64) {
    #[cfg(windows)]
    {
        imp::clear_sta_clipboard_for_owner(owner_token);
    }
    #[cfg(target_os = "macos")]
    {
        mac_promise::clear_mac_clipboard_for_owner(owner_token);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = owner_token;
    }
}

/// 将一批远端虚拟文件按 `owner_token` 归属非阻塞提交给系统剪贴板（Windows STA / macOS 延迟承诺），成功后推进防回环游标。
pub(crate) fn submit_virtual_clipboard_files_for_owner(
    owner_token: u64,
    descriptors: Vec<VirtualFileDescriptor>,
    source: Arc<dyn VirtualFileChunkSource>,
    on_placed: ClipboardPlacedSeqHook,
) {
    #[cfg(windows)]
    {
        imp::submit_to_sta_clipboard_for_owner(owner_token, descriptors, source, on_placed);
    }
    #[cfg(target_os = "macos")]
    {
        mac_promise::submit_to_mac_clipboard_for_owner(owner_token, descriptors, source, on_placed);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (owner_token, descriptors, source, on_placed);
    }
}

/// 净化并对齐远端供给文件元数据：剔除非法文件名条目，保持 `VirtualFileDescriptor` 与 `OfferedRemoteFile` 索引严格 1:1。
pub fn build_virtual_descriptors(
    files: Vec<OfferedRemoteFile>,
) -> (Vec<VirtualFileDescriptor>, Vec<OfferedRemoteFile>) {
    let mut descriptors = Vec::with_capacity(files.len());
    let mut valid_offers = Vec::with_capacity(files.len());
    for item in files {
        if let Ok(desc) = VirtualFileDescriptor::new(&item.file_name, item.size_bytes) {
            descriptors.push(desc);
            valid_offers.push(item);
        }
    }
    (descriptors, valid_offers)
}
