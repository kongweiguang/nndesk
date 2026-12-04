//! 剪贴板后端契约、进程内确定性内存剪贴板模拟与系统文件列表（Windows `CF_HDROP` / RFC 8089 `text/uri-list`）实现。
//!
//! 设计说明：
//! - Windows 资源管理器复制文件（`Ctrl+C`）时写入 `CF_HDROP (15)` 格式（`DROPFILES` 20 字节头 + UTF-16 双 NUL 结尾路径列表），
//!   `arboard` 的纯文本/图像接口不会读取该格式；本模块补齐原生 `CF_HDROP` 双向读写能力；
//! - 同时提供 `ClipboardBackend` 统一抽象、`MemoryClipboardBackend` 无副作用内存模拟以及 `file://` URI 编解码。
//!
//! @author kongweiguang

use std::{path::PathBuf, sync::Mutex};

use nndesk_application::ports::system::ClipboardPayload;

use crate::{
    error::InfraError,
    platform::clipboard_codec::{decode_png_to_rgba, encode_rgba_to_png},
};

const FILES_DIGEST_DOMAIN: &[u8] = b"nndesk:clipboard:files:v1:";
const MAX_CLIPBOARD_FILES_COUNT: usize = 4096;

/// 剪贴板底层平台读写抽象（支持文本、PNG 图像与可选的文件路径列表）。
pub trait ClipboardBackend: Send + Sync {
    /// 读取底层剪贴板原始内容（文本或 PNG 图像）；为空时返回 `Ok(None)`。
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError>;

    /// 将文本或 PNG 图像写入底层剪贴板。
    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError>;

    /// 读取底层剪贴板中的文件路径列表（默认返回空列表）。
    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        Ok(Vec::new())
    }

    /// 将文件路径列表写入底层剪贴板。
    fn write_files_raw(&self, _paths: &[PathBuf]) -> Result<(), InfraError> {
        Err(InfraError::Unsupported {
            feature: "clipboard_file_list",
            reason: "当前剪贴板后端未启用文件列表写入".to_owned(),
        })
    }
}

/// 专用剪贴板后台单线程内持有的单实例驱动抽象。
pub trait SingleThreadClipboardDriver {
    /// 读取当前底层剪贴板内容。
    fn read(&mut self) -> Result<Option<ClipboardPayload>, InfraError>;

    /// 将载荷写入当前底层剪贴板。
    fn write(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError>;
}

/// 进程内确定性内存剪贴板后端（支持文本、图像与文件列表模拟），不触碰宿主真实剪贴板。
#[derive(Default)]
pub struct MemoryClipboardBackend {
    slot: Mutex<Option<ClipboardPayload>>,
    files_slot: Mutex<Vec<PathBuf>>,
    reencode_png_on_write: bool,
}

impl MemoryClipboardBackend {
    /// 构造空白内存剪贴板后端。
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造开启 PNG 解码再重编码模拟的内存后端。
    pub fn with_png_reencode_simulation() -> Self {
        Self {
            slot: Mutex::new(None),
            files_slot: Mutex::new(Vec::new()),
            reencode_png_on_write: true,
        }
    }

    /// 模拟本地用户在宿主机复制文本或图像。
    pub fn simulate_local_copy(&self, payload: Option<ClipboardPayload>) -> Result<(), InfraError> {
        let mut guard = self.slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板锁已中毒".to_owned(),
        })?;
        *guard = payload;
        Ok(())
    }

    /// 模拟本地用户在资源管理器复制文件列表。
    pub fn simulate_local_file_copy(&self, files: Vec<PathBuf>) -> Result<(), InfraError> {
        let mut guard = self.files_slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板文件锁已中毒".to_owned(),
        })?;
        *guard = files;
        Ok(())
    }
}

impl ClipboardBackend for MemoryClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        Ok(self
            .slot
            .lock()
            .map_err(|_| InfraError::Clipboard {
                reason: "内存剪贴板锁已中毒".to_owned(),
            })?
            .clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let stored = match payload {
            ClipboardPayload::Text(text) => ClipboardPayload::Text(text.clone()),
            ClipboardPayload::ImagePng(png) => {
                let (w, h, rgba) = decode_png_to_rgba(png)?;
                if self.reencode_png_on_write {
                    ClipboardPayload::ImagePng(encode_rgba_to_png(w, h, &rgba)?)
                } else {
                    ClipboardPayload::ImagePng(png.clone())
                }
            }
        };
        *self.slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板锁已中毒".to_owned(),
        })? = Some(stored);
        Ok(())
    }

    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        Ok(self
            .files_slot
            .lock()
            .map_err(|_| InfraError::Clipboard {
                reason: "内存剪贴板文件锁已中毒".to_owned(),
            })?
            .clone())
    }

    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        *self.files_slot.lock().map_err(|_| InfraError::Clipboard {
            reason: "内存剪贴板文件锁已中毒".to_owned(),
        })? = paths.to_vec();
        Ok(())
    }
}

/// 计算文件列表的规范 `blake3` 摘要（统一正斜杠路径分隔符后参与哈希，防止跨平台斜杠差异破坏防回环）。
pub fn canonical_file_list_digest(paths: &[PathBuf]) -> Result<blake3::Hash, InfraError> {
    if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES_COUNT {
        return Err(InfraError::Clipboard {
            reason: format!(
                "剪贴板文件列表数量非法（{} 项，允许 1..={MAX_CLIPBOARD_FILES_COUNT}）",
                paths.len()
            ),
        });
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(FILES_DIGEST_DOMAIN);
    hasher.update(&(paths.len() as u32).to_le_bytes());
    for p in paths {
        let normalized = p.to_string_lossy().replace('\\', "/");
        hasher.update(&(normalized.len() as u32).to_le_bytes());
        hasher.update(normalized.as_bytes());
    }
    Ok(hasher.finalize())
}

/// 将本地文件路径列表编码为符合 RFC 8089 / `text/uri-list` 规范的 `file://` 行列表文本。
pub fn encode_file_uri_list(paths: &[PathBuf]) -> Result<String, InfraError> {
    if paths.is_empty() || paths.len() > MAX_CLIPBOARD_FILES_COUNT {
        return Err(InfraError::Clipboard {
            reason: "待编码剪贴板文件列表为空或超出数量上限".to_owned(),
        });
    }
    let mut out = String::new();
    for path in paths {
        let raw = path.to_string_lossy().replace('\\', "/");
        if raw.trim().is_empty() {
            continue;
        }
        out.push_str("file://");
        if !raw.starts_with('/') {
            out.push('/');
        }
        for byte in raw.as_bytes() {
            match *byte {
                b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'~'
                | b'/'
                | b':' => out.push(*byte as char),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// 将 `text/uri-list` 文本解析还原为本地 `PathBuf` 列表（忽略 `#` 注释行与空行）。
pub fn decode_file_uri_list(uri_list: &str) -> Result<Vec<PathBuf>, InfraError> {
    let mut result = Vec::new();
    for line in uri_list.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("file://") else {
            continue;
        };
        let decoded = percent_decode_utf8(rest)?;
        // Windows 盘符 URI 形如 `/C:/Users/...`，剥离前导 `/` 还原为 `C:/Users/...`。
        let normalized = if decoded.len() >= 3
            && decoded.as_bytes()[0] == b'/'
            && decoded.as_bytes()[1].is_ascii_alphabetic()
            && decoded.as_bytes()[2] == b':'
        {
            &decoded[1..]
        } else {
            decoded.as_str()
        };
        result.push(PathBuf::from(normalized));
        if result.len() > MAX_CLIPBOARD_FILES_COUNT {
            return Err(InfraError::Clipboard {
                reason: "剪贴板文件列表超出最大条目限制".to_owned(),
            });
        }
    }
    Ok(result)
}

fn percent_decode_utf8(input: &str) -> Result<String, InfraError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|err| InfraError::Clipboard {
        reason: format!("剪贴板文件 URI 含非法 UTF-8 序列：{err}"),
    })
}

/// 读取当前宿主系统剪贴板中的文件列表（Windows 读取原生 `CF_HDROP`；非 Windows 无原生文件项时返回空列表）。
pub fn read_system_clipboard_files() -> Result<Vec<PathBuf>, InfraError> {
    #[cfg(windows)]
    {
        win_hdrop::read_cf_hdrop()
    }
    #[cfg(not(windows))]
    {
        Ok(Vec::new())
    }
}

/// 将本地文件路径列表写入宿主系统剪贴板（Windows 写入原生 `CF_HDROP` 供资源管理器直接 `Ctrl+V` 粘贴）。
pub fn write_system_clipboard_files(paths: &[PathBuf]) -> Result<(), InfraError> {
    if paths.is_empty() {
        return Err(InfraError::Clipboard {
            reason: "写入系统剪贴板的文件列表不能为空".to_owned(),
        });
    }
    #[cfg(windows)]
    {
        win_hdrop::write_cf_hdrop(paths)
    }
    #[cfg(not(windows))]
    {
        let _ = paths;
        Err(InfraError::Unsupported {
            feature: "clipboard_file_list",
            reason: "当前平台暂未绑定原生桌面文件剪贴板格式".to_owned(),
        })
    }
}

#[cfg(windows)]
mod win_hdrop {
    use std::{ffi::c_void, mem::size_of, path::PathBuf, ptr};

    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    use super::MAX_CLIPBOARD_FILES_COUNT;
    use crate::error::InfraError;

    const CF_HDROP_FORMAT: u32 = 15;
    const GMEM_MOVEABLE_ZERO: u32 = 0x0002 | 0x0040;

    /// Win32 `DROPFILES` 20 字节标准头部（`f_wide = 1` 表示紧随其后为 UTF-16LE 双 NUL 列表）。
    #[repr(C)]
    struct RawDropFilesHeader {
        p_files: u32,
        pt_x: i32,
        pt_y: i32,
        f_nc: i32,
        f_wide: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: isize) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn GetClipboardData(format: u32) -> isize;
        fn SetClipboardData(format: u32, mem: isize) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
        fn GlobalLock(mem: isize) -> *mut u8;
        fn GlobalUnlock(mem: isize) -> i32;
        fn GlobalFree(mem: isize) -> isize;
    }

    struct ClipboardOpenGuard;
    impl Drop for ClipboardOpenGuard {
        fn drop(&mut self) {
            // SAFETY: 与成功的 `OpenClipboard` 配对关闭。
            let _ = unsafe { CloseClipboard() };
        }
    }

    pub(super) fn read_cf_hdrop() -> Result<Vec<PathBuf>, InfraError> {
        // SAFETY: 先非阻塞检测是否存在 `CF_HDROP` 格式，避免无谓抢占剪贴板锁。
        if unsafe { IsClipboardFormatAvailable(CF_HDROP_FORMAT) } == 0 {
            return Ok(Vec::new());
        }
        if unsafe { OpenClipboard(0) } == 0 {
            return Err(InfraError::Clipboard {
                reason: "打开 Windows 剪贴板读取 CF_HDROP 失败".to_owned(),
            });
        }
        let _guard = ClipboardOpenGuard;

        let raw_handle = unsafe { GetClipboardData(CF_HDROP_FORMAT) };
        if raw_handle == 0 {
            return Ok(Vec::new());
        }
        let hdrop = HDROP(raw_handle as *mut c_void);
        // SAFETY: `0xFFFF_FFFF` 查询 `HDROP` 中包含的文件数量。
        let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) } as usize;
        let capped = count.min(MAX_CLIPBOARD_FILES_COUNT);
        let mut files = Vec::with_capacity(capped);
        for idx in 0..capped {
            let char_len = unsafe { DragQueryFileW(hdrop, idx as u32, None) } as usize;
            if char_len == 0 {
                continue;
            }
            let mut buf = vec![0u16; char_len + 1];
            let copied = unsafe { DragQueryFileW(hdrop, idx as u32, Some(&mut buf)) } as usize;
            if copied > 0 {
                files.push(PathBuf::from(String::from_utf16_lossy(&buf[..copied])));
            }
        }
        Ok(files)
    }

    pub(super) fn write_cf_hdrop(paths: &[PathBuf]) -> Result<(), InfraError> {
        let mut wide_list: Vec<u16> = Vec::new();
        for p in paths {
            let s = p.to_string_lossy();
            if s.contains('\0') {
                return Err(InfraError::Clipboard {
                    reason: "剪贴板文件路径不能包含内嵌 NUL 字符".to_owned(),
                });
            }
            wide_list.extend(s.encode_utf16());
            wide_list.push(0);
        }
        wide_list.push(0);

        let header_size = size_of::<RawDropFilesHeader>();
        let payload_bytes = wide_list.len() * size_of::<u16>();
        let total_bytes = header_size + payload_bytes;

        // SAFETY: 分配可移动全局内存供 `SetClipboardData` 移交系统托管。
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE_ZERO, total_bytes) };
        if hmem == 0 {
            return Err(InfraError::Clipboard {
                reason: "分配 CF_HDROP 全局内存失败".to_owned(),
            });
        }
        let ptr_mem = unsafe { GlobalLock(hmem) };
        if ptr_mem.is_null() {
            let _ = unsafe { GlobalFree(hmem) };
            return Err(InfraError::Clipboard {
                reason: "锁定 CF_HDROP 全局内存失败".to_owned(),
            });
        }

        // SAFETY: `total_bytes` 精确容纳 20 字节 `RawDropFilesHeader` 与双 NUL 宽字符数组。
        unsafe {
            let header = RawDropFilesHeader {
                p_files: header_size as u32,
                pt_x: 0,
                pt_y: 0,
                f_nc: 0,
                f_wide: 1,
            };
            ptr::write_unaligned(ptr_mem.cast::<RawDropFilesHeader>(), header);
            ptr::copy_nonoverlapping(
                wide_list.as_ptr().cast::<u8>(),
                ptr_mem.add(header_size),
                payload_bytes,
            );
            let _ = GlobalUnlock(hmem);
        }

        if unsafe { OpenClipboard(0) } == 0 {
            let _ = unsafe { GlobalFree(hmem) };
            return Err(InfraError::Clipboard {
                reason: "打开 Windows 剪贴板写入 CF_HDROP 失败".to_owned(),
            });
        }
        let _guard = ClipboardOpenGuard;
        let _ = unsafe { EmptyClipboard() };
        // SAFETY: `SetClipboardData` 成功后 `hmem` 所有权归 Windows 剪贴板，失败时由本函数 `GlobalFree`。
        if unsafe { SetClipboardData(CF_HDROP_FORMAT, hmem) } == 0 {
            let _ = unsafe { GlobalFree(hmem) };
            return Err(InfraError::Clipboard {
                reason: "SetClipboardData(CF_HDROP) 写入失败".to_owned(),
            });
        }
        Ok(())
    }
}
