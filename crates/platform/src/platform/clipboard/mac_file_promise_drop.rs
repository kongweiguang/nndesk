//! macOS 文件承诺（`NSFilePromiseProvider`）对等按需流式落盘桥接模块。
//!
//! 设计架构：
//! - 跨平台核心：`write_promised_file` / `write_promised_file_to_path` 通过 `SequentialVirtualFileStream`
//!   按 64 KiB 循环拉流写入同目录隐藏 `.part` 临时文件，完整落盘后原子 `rename` 为最终文件；
//!   任意取消、超时、断链、长度异常或本地 I/O 故障都会在关闭句柄后自动删除 `.part` 残留并通知上游 `cancel`；
//! - 上层 AppKit 接入点：`MacFilePromiseSession` 为 `NSFilePromiseProviderDelegate` 的
//!   `-filePromiseProvider:fileNameForType:` 与 `-filePromiseProvider:writePromiseToURL:completionHandler:`
//!   提供线程安全、无额外 crate 依赖的桥接会话与 UTI 推导；
//! - `#[cfg(target_os = "macos")]` 仅依赖系统 `libobjc` 提供 `NSFilePromiseProvider` 运行时探测。
//!
//! @author kongweiguang

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use uuid::Uuid;

use crate::platform::virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, SequentialVirtualFileStream, VirtualFileChunkSource,
    VirtualFileDescriptor, VirtualFileError, sanitize_virtual_file_name,
    validate_virtual_file_descriptors,
};

/// 单次文件承诺流式落盘完成后的结构化结果报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromisedFileWriteReport {
    /// 原子重命名后的最终目标文件路径。
    pub final_path: PathBuf,
    /// 实际写入并校验通过的字节总数（恒等于描述符声明的 `size`）。
    pub bytes_written: u64,
    /// 流式写入过程中执行的 64 KiB 分块写入次数。
    pub chunk_count: usize,
}

/// 面向 macOS `NSFilePromiseProvider` 的单个虚拟文件承诺规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacFilePromiseSpec {
    /// 在当前批次中的 0 基文件索引，用于回传给 `MacFilePromiseSession::fulfill_*`。
    pub file_index: usize,
    /// 经过防路径穿越净化后的安全单级文件名。
    pub file_name: String,
    /// 供 `NSFilePromiseProvider(fileType:delegate:)` 使用的 Uniform Type Identifier（UTI）。
    pub uti: &'static str,
    /// 元数据声明的精确文件大小（字节）。
    pub size: u64,
}

/// 根据虚拟文件的 MIME 提示或扩展名推导 macOS Uniform Type Identifier（UTI），兜底为 `public.data`。
pub fn infer_macos_uti(descriptor: &VirtualFileDescriptor) -> &'static str {
    if let Some(mime) = descriptor.mime_type.as_deref() {
        let lower = mime.trim().to_ascii_lowercase();
        if let Some(uti) = uti_from_mime(&lower) {
            return uti;
        }
    }

    if let Some(ext) = Path::new(&descriptor.name)
        .extension()
        .and_then(|e| e.to_str())
    {
        let lower = ext.to_ascii_lowercase();
        if let Some(uti) = uti_from_extension(&lower) {
            return uti;
        }
    }

    "public.data"
}

/// 校验并构造一批虚拟文件对应的 macOS `NSFilePromiseProvider` 承诺规格清单。
pub fn build_mac_file_promise_specs(
    files: &[VirtualFileDescriptor],
) -> Result<Vec<MacFilePromiseSpec>, VirtualFileError> {
    let validated = validate_virtual_file_descriptors(files)?;
    Ok(validated
        .into_iter()
        .enumerate()
        .map(|(file_index, desc)| {
            let uti = infer_macos_uti(&desc);
            MacFilePromiseSpec {
                file_index,
                file_name: desc.name,
                uti,
                size: desc.size,
            }
        })
        .collect())
}

/// 按 64 KiB 分块将远端虚拟文件流式写入 `dest_dir` 下的隐藏 `.part` 文件并原子重命名为目标文件名。
///
/// 约束与安全保证：
/// - 再次对 `descriptor.name` 执行 `sanitize_virtual_file_name` 防路径穿越，纵深防御绕过构造器的结构体；
/// - 中途出错或被取消时自动关闭文件并删除 `.part` 残留，同时通过状态机向 `source` 发送 `cancel(file_index)`；
/// - `.part` 与目标文件位于同一目录 `dest_dir`，保证 `fs::rename` 处于同一文件系统实现原子落盘。
pub fn write_promised_file(
    dest_dir: &Path,
    file_index: usize,
    descriptor: &VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    write_promised_file_with_cancel(dest_dir, file_index, descriptor, source, None)
}

/// 与 `write_promised_file` 相同，额外支持外部取消信号（例如 macOS `NSOperation` 取消或会话断开）。
pub fn write_promised_file_with_cancel(
    dest_dir: &Path,
    file_index: usize,
    descriptor: &VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    let safe_name = sanitize_virtual_file_name(&descriptor.name)?;
    ensure_existing_dir(dest_dir)?;

    let final_path = dest_dir.join(&safe_name);
    if final_path.parent() != Some(dest_dir) {
        return Err(VirtualFileError::InvalidFileName {
            raw: descriptor.name.clone(),
            reason: "拼接目标路径后脱离落盘目录".to_string(),
        });
    }

    let safe_descriptor = VirtualFileDescriptor {
        name: safe_name,
        size: descriptor.size,
        modified_unix_secs: descriptor.modified_unix_secs,
        mime_type: descriptor.mime_type.clone(),
    };
    stream_to_part_and_rename(
        dest_dir,
        &final_path,
        file_index,
        safe_descriptor,
        source,
        cancel_flag,
    )
}

/// 直接向 Finder / AppKit `writePromiseToURL` 指定的目标文件路径流式落盘（同目录 `.part` -> 原子 `rename`）。
///
/// 约束：`dest_path` 必须携带合法父目录和合法最终文件名，父目录必须已存在。
pub fn write_promised_file_to_path(
    dest_path: &Path,
    file_index: usize,
    descriptor: &VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    let parent_dir = dest_path
        .parent()
        .ok_or_else(|| VirtualFileError::LocalIo {
            context: "validate_promise_dest_parent",
            reason: format!("目标路径缺少父目录：{}", dest_path.display()),
        })?;
    ensure_existing_dir(parent_dir)?;

    let file_name = dest_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| VirtualFileError::InvalidFileName {
            raw: dest_path.display().to_string(),
            reason: "目标文件路径缺少合法 UTF-8 文件名".to_string(),
        })?;
    let safe_name = sanitize_virtual_file_name(file_name)?;
    let safe_descriptor = VirtualFileDescriptor {
        name: safe_name,
        size: descriptor.size,
        modified_unix_secs: descriptor.modified_unix_secs,
        mime_type: descriptor.mime_type.clone(),
    };

    stream_to_part_and_rename(
        parent_dir,
        dest_path,
        file_index,
        safe_descriptor,
        source,
        cancel_flag,
    )
}

/// 面向 macOS `NSFilePromiseProviderDelegate` 的有状态桥接会话。
///
/// 上层（GPUI / AppKit 窗口委托）典型接入顺序：
/// 1. 构造 `MacFilePromiseSession::new(files, source)`；
/// 2. 遍历 `session.specs()`，按每项的 `uti` 与 `file_name` 创建 `NSFilePromiseProvider` 并绑定 `file_index`；
/// 3. 在 `NSOperationQueue` 后台线程执行 `writePromiseToURL` 时调用 `session.fulfill_to_url(file_index, url_path)`；
/// 4. 若用户取消拖拽或远控会话中断，调用 `session.cancel_all()` 立即中止进行中的 64 KiB 落盘循环并清理 `.part`。
pub struct MacFilePromiseSession {
    files: Vec<VirtualFileDescriptor>,
    specs: Vec<MacFilePromiseSpec>,
    source: Arc<dyn VirtualFileChunkSource>,
    cancelled: Arc<AtomicBool>,
}

impl MacFilePromiseSession {
    /// 校验文件清单并创建新的 macOS 文件承诺会话。
    pub fn new(
        files: Vec<VirtualFileDescriptor>,
        source: Arc<dyn VirtualFileChunkSource>,
    ) -> Result<Self, VirtualFileError> {
        let validated = validate_virtual_file_descriptors(&files)?;
        let specs = build_mac_file_promise_specs(&validated)?;
        Ok(Self {
            files: validated,
            specs,
            source,
            cancelled: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 返回当前会话中每个虚拟文件对应的承诺规格（索引、净化文件名、UTI 与大小）。
    pub fn specs(&self) -> &[MacFilePromiseSpec] {
        &self.specs
    }

    /// 返回共享取消标记，便于上层与 `NSOperation` 或窗口生命周期联动。
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    /// 取消当前会话的全部虚拟文件承诺并幂等通知上游数据源停止拉流。
    pub fn cancel_all(&self) {
        self.cancelled.store(true, Ordering::Release);
        for idx in 0..self.files.len() {
            self.source.cancel(idx);
        }
    }

    /// 将指定索引的虚拟文件流式落盘至目录 `dest_dir`（适用于粘贴目录或测试环境）。
    pub fn fulfill_into_dir(
        &self,
        file_index: usize,
        dest_dir: &Path,
    ) -> Result<PromisedFileWriteReport, VirtualFileError> {
        let descriptor = self.descriptor_at(file_index)?;
        write_promised_file_with_cancel(
            dest_dir,
            file_index,
            descriptor,
            Arc::clone(&self.source),
            Some(self.cancelled.as_ref()),
        )
    }

    /// 将指定索引的虚拟文件流式落盘至 Finder 传入的目标文件 URL 路径（`writePromiseToURL` 回调入口）。
    pub fn fulfill_to_url(
        &self,
        file_index: usize,
        dest_path: &Path,
    ) -> Result<PromisedFileWriteReport, VirtualFileError> {
        let descriptor = self.descriptor_at(file_index)?;
        write_promised_file_to_path(
            dest_path,
            file_index,
            descriptor,
            Arc::clone(&self.source),
            Some(self.cancelled.as_ref()),
        )
    }

    /// 按索引查找虚拟文件描述符，越界时返回 `InvalidFileIndex`。
    fn descriptor_at(&self, file_index: usize) -> Result<&VirtualFileDescriptor, VirtualFileError> {
        self.files
            .get(file_index)
            .ok_or(VirtualFileError::InvalidFileIndex {
                file_index,
                total_files: self.files.len(),
            })
    }
}

/// 探测当前 macOS 运行时中 AppKit `NSFilePromiseProvider` 类是否可用（macOS 10.12+ 恒为 `true`）。
#[cfg(target_os = "macos")]
pub fn is_ns_file_promise_provider_available() -> bool {
    use std::ffi::{CStr, c_char, c_void};

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *const c_void;
    }

    let class_name: &CStr = c"NSFilePromiseProvider";
    // SAFETY: `class_name` 为合法静态 NUL 结尾 C 字符串，`objc_getClass` 仅只读查询类注册表。
    let cls = unsafe { objc_getClass(class_name.as_ptr()) };
    !cls.is_null()
}

/// RAII `.part` 残留清理守卫：只要未显式 `disarm`，释放时一律尝试删除未完成的临时文件。
struct PartFileCleanupGuard {
    path: Option<PathBuf>,
}

impl PartFileCleanupGuard {
    /// 登记新建的 `.part` 临时文件路径。
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// 在原子重命名成功后解除守卫，保留最终目标文件。
    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for PartFileCleanupGuard {
    /// 若写入中途取消、报错或重命名失败，静默清理残留 `.part` 文件避免污染用户目录。
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// 校验落盘目标目录已存在且为真实目录。
fn ensure_existing_dir(dir: &Path) -> Result<(), VirtualFileError> {
    let meta = fs::metadata(dir).map_err(|err| VirtualFileError::LocalIo {
        context: "stat_promise_dest_dir",
        reason: format!("无法访问目标目录 {}：{err}", dir.display()),
    })?;
    if !meta.is_dir() {
        return Err(VirtualFileError::LocalIo {
            context: "validate_promise_dest_dir",
            reason: format!("目标路径不是目录：{}", dir.display()),
        });
    }
    Ok(())
}

/// 核心 64 KiB 流式写 `.part` -> 关闭句柄 -> 原子 `rename` 执行器。
fn stream_to_part_and_rename(
    parent_dir: &Path,
    final_path: &Path,
    file_index: usize,
    descriptor: VirtualFileDescriptor,
    source: Arc<dyn VirtualFileChunkSource>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<PromisedFileWriteReport, VirtualFileError> {
    let mut stream = SequentialVirtualFileStream::new(file_index, descriptor, source);

    if is_cancelled(cancel_flag) {
        stream.cancel();
        return Err(VirtualFileError::Cancelled { file_index });
    }

    let part_name = format!(".nndesk-promise-{}.part", Uuid::new_v4().simple());
    let part_path = parent_dir.join(part_name);

    let mut cleanup = PartFileCleanupGuard::new(part_path.clone());
    let mut part_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .map_err(|err| VirtualFileError::LocalIo {
            context: "create_promise_part_file",
            reason: format!("创建临时文件 {} 失败：{err}", part_path.display()),
        })?;

    let mut buf = vec![0u8; DEFAULT_VIRTUAL_FILE_CHUNK_BYTES];
    let mut bytes_written = 0u64;
    let mut chunk_count = 0usize;

    loop {
        if is_cancelled(cancel_flag) {
            stream.cancel();
            drop(part_file);
            return Err(VirtualFileError::Cancelled { file_index });
        }

        let read_len = match stream.read_into(&mut buf) {
            Ok(n) => n,
            Err(err) => {
                drop(part_file);
                return Err(err);
            }
        };

        if read_len == 0 {
            break;
        }

        if let Err(err) = part_file.write_all(&buf[..read_len]) {
            stream.cancel();
            drop(part_file);
            return Err(VirtualFileError::LocalIo {
                context: "write_promise_part_chunk",
                reason: format!("写入临时文件分块失败：{err}"),
            });
        }
        bytes_written = bytes_written.saturating_add(read_len as u64);
        chunk_count = chunk_count.saturating_add(1);
    }

    if let Err(err) = part_file.flush() {
        drop(part_file);
        return Err(VirtualFileError::LocalIo {
            context: "flush_promise_part_file",
            reason: format!("刷新临时文件缓冲区失败：{err}"),
        });
    }

    // 必须先关闭 `.part` 句柄再执行重命名，确保 Windows 跨平台测试与文件系统语义一致。
    drop(part_file);

    if is_cancelled(cancel_flag) {
        return Err(VirtualFileError::Cancelled { file_index });
    }

    fs::rename(&part_path, final_path).map_err(|err| VirtualFileError::LocalIo {
        context: "rename_promise_part_file",
        reason: format!(
            "将临时文件 {} 原子重命名为 {} 失败：{err}",
            part_path.display(),
            final_path.display()
        ),
    })?;
    cleanup.disarm();

    Ok(PromisedFileWriteReport {
        final_path: final_path.to_path_buf(),
        bytes_written,
        chunk_count,
    })
}

/// 检查可选外部原子取消标记是否已置位。
fn is_cancelled(cancel_flag: Option<&AtomicBool>) -> bool {
    cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// 将常见 MIME 类型映射为标准 macOS UTI。
fn uti_from_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("public.png"),
        "image/jpeg" | "image/jpg" => Some("public.jpeg"),
        "image/gif" => Some("com.compuserve.gif"),
        "image/webp" => Some("org.webmproject.webp"),
        "application/pdf" => Some("com.adobe.pdf"),
        "text/plain" => Some("public.plain-text"),
        "text/markdown" => Some("net.daringfireball.markdown"),
        "application/json" => Some("public.json"),
        "application/zip" => Some("public.zip-archive"),
        "video/mp4" => Some("public.mpeg-4"),
        "audio/mpeg" => Some("public.mp3"),
        _ => None,
    }
}

/// 将常见文件扩展名映射为标准 macOS UTI。
fn uti_from_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "png" => Some("public.png"),
        "jpg" | "jpeg" => Some("public.jpeg"),
        "gif" => Some("com.compuserve.gif"),
        "webp" => Some("org.webmproject.webp"),
        "pdf" => Some("com.adobe.pdf"),
        "txt" | "log" => Some("public.plain-text"),
        "md" | "markdown" => Some("net.daringfireball.markdown"),
        "json" => Some("public.json"),
        "zip" => Some("public.zip-archive"),
        "mp4" => Some("public.mpeg-4"),
        "mp3" => Some("public.mp3"),
        _ => None,
    }
}
