//! 双向剪贴板同步适配器（持久单线程 `arboard` + `>4MiB` 大图压缩/分块 + 文件列表 `CF_HDROP` + `blake3` 防回环）。
//!
//! 治本设计要点：
//! - **专用长生命周期单线程持有唯一 `arboard::Clipboard` 实例**：根治 Linux X11/Wayland 写入即丢失与跨线程冲突；
//! - **>4MiB 大图自适应高压缩 + 无损分块支持**：4K 截图读取时通过 `encode_rgba_to_png_fitting_budget` 自动压缩至
//!   控制帧安全预算内，同时对外提供 `split_clipboard_image_chunks` / `ClipboardChunkAssembler` 支持 32MiB 无损分块；
//! - **文件列表剪贴板能力**：支持读取/写入系统剪贴板文件列表（Windows `CF_HDROP` 与 URI 列表）并共享 1000ms 防回环保护。
//!
//! @author kongweiguang

use std::{
    borrow::Cow,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::Instant,
};

use nndesk_application::{
    AppError,
    ports::system::{ClipboardPayload, ClipboardPort},
};
use tokio::task;

use crate::error::InfraError;
pub use crate::platform::{
    clipboard_codec::{
        CLIPBOARD_LOOP_SUPPRESSION_WINDOW, CLIPBOARD_LOOP_SUPPRESSION_WINDOW_MS,
        ClipboardChunkAssembler, ClipboardImageChunk, ClipboardLoopSuppressor,
        ClipboardReadDecision, DEFAULT_CLIPBOARD_IMAGE_CHUNK_BYTES,
        MAX_CHUNKED_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_PAYLOAD_BYTES,
        SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES, canonical_clipboard_digest, decode_png_to_rgba,
        encode_rgba_to_png, encode_rgba_to_png_fitting_budget, normalize_clipboard_line_endings,
        normalize_clipboard_payload, split_clipboard_image_chunks,
    },
    clipboard_files::{
        ClipboardBackend, MemoryClipboardBackend, SingleThreadClipboardDriver,
        canonical_file_list_digest, decode_file_uri_list, encode_file_uri_list,
        read_system_clipboard_files, write_system_clipboard_files,
    },
};

enum WorkerCommand {
    Read {
        reply: mpsc::Sender<Result<Option<ClipboardPayload>, InfraError>>,
    },
    Write {
        payload: ClipboardPayload,
        reply: mpsc::Sender<Result<(), InfraError>>,
    },
    Shutdown,
}

struct WorkerHandle {
    tx: Option<mpsc::Sender<WorkerCommand>>,
    thread: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

type DriverFactory<D> = Box<dyn FnMut() -> Result<D, InfraError> + Send + 'static>;

/// 通用长生命周期单线程剪贴板后端。
pub struct PersistentClipboardWorkerBackend {
    state: Mutex<WorkerSlot>,
}

enum WorkerSlot {
    Uninitialized(Option<Box<dyn FnOnce() -> Result<WorkerHandle, InfraError> + Send>>),
    Running(WorkerHandle),
    Stopped,
}

impl PersistentClipboardWorkerBackend {
    /// 使用自定义单线程驱动工厂构造惰性持久后台工作后端。
    pub fn from_factory<D, F>(factory: F) -> Self
    where
        D: SingleThreadClipboardDriver + 'static,
        F: FnMut() -> Result<D, InfraError> + Send + 'static,
    {
        let starter = Box::new(move || {
            let boxed_factory: DriverFactory<D> = Box::new(factory);
            spawn_clipboard_worker_thread(boxed_factory)
        });
        Self {
            state: Mutex::new(WorkerSlot::Uninitialized(Some(starter))),
        }
    }

    fn dispatch<T>(
        &self,
        build_command: impl FnOnce(mpsc::Sender<Result<T, InfraError>>) -> WorkerCommand,
    ) -> Result<T, InfraError> {
        let tx = {
            let mut slot = self.state.lock().map_err(|_| InfraError::Clipboard {
                reason: "剪贴板后台线程状态锁已中毒".to_owned(),
            })?;
            match &mut *slot {
                WorkerSlot::Uninitialized(starter_opt) => {
                    let starter = starter_opt.take().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程初始化工厂已失效".to_owned(),
                    })?;
                    let handle = starter()?;
                    let sender = handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程通道未就绪".to_owned(),
                    })?;
                    *slot = WorkerSlot::Running(handle);
                    sender
                }
                WorkerSlot::Running(handle) => {
                    handle.tx.clone().ok_or_else(|| InfraError::Clipboard {
                        reason: "剪贴板后台线程已关闭".to_owned(),
                    })?
                }
                WorkerSlot::Stopped => {
                    return Err(InfraError::Clipboard {
                        reason: "剪贴板后台线程已停止，拒绝新请求".to_owned(),
                    });
                }
            }
        };

        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(build_command(reply_tx))
            .map_err(|_| InfraError::Clipboard {
                reason: "剪贴板后台工作线程已意外退出".to_owned(),
            })?;
        reply_rx.recv().map_err(|_| InfraError::Clipboard {
            reason: "等待剪贴板后台工作线程响应失败".to_owned(),
        })?
    }
}

impl ClipboardBackend for PersistentClipboardWorkerBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.dispatch(|reply| WorkerCommand::Read { reply })
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let cloned = payload.clone();
        self.dispatch(|reply| WorkerCommand::Write {
            payload: cloned,
            reply,
        })
    }
}

impl Drop for PersistentClipboardWorkerBackend {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.state.lock()
            && let WorkerSlot::Running(mut handle) =
                std::mem::replace(&mut *slot, WorkerSlot::Stopped)
        {
            handle.shutdown();
        }
    }
}

fn spawn_clipboard_worker_thread<D>(
    mut factory: DriverFactory<D>,
) -> Result<WorkerHandle, InfraError>
where
    D: SingleThreadClipboardDriver + 'static,
{
    let (tx, rx) = mpsc::channel::<WorkerCommand>();
    let thread = thread::Builder::new()
        .name("nndesk-clipboard-worker".to_owned())
        .spawn(move || {
            let mut driver: Option<D> = None;
            while let Ok(command) = rx.recv() {
                match command {
                    WorkerCommand::Read { reply } => {
                        let result =
                            ensure_driver(&mut driver, &mut factory).and_then(|d| d.read());
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Write { payload, reply } => {
                        let result = ensure_driver(&mut driver, &mut factory)
                            .and_then(|d| d.write(&payload));
                        let _ = reply.send(result);
                    }
                    WorkerCommand::Shutdown => break,
                }
            }
            drop(driver);
        })
        .map_err(|err| InfraError::Clipboard {
            reason: format!("启动专用剪贴板后台线程失败：{err}"),
        })?;
    Ok(WorkerHandle {
        tx: Some(tx),
        thread: Some(thread),
    })
}

fn ensure_driver<'a, D>(
    slot: &'a mut Option<D>,
    factory: &mut DriverFactory<D>,
) -> Result<&'a mut D, InfraError> {
    if slot.is_none() {
        *slot = Some(factory()?);
    }
    slot.as_mut().ok_or_else(|| InfraError::Clipboard {
        reason: "剪贴板驱动实例不可用".to_owned(),
    })
}

struct ArboardSingleThreadDriver {
    clipboard: arboard::Clipboard,
}

impl ArboardSingleThreadDriver {
    fn open() -> Result<Self, InfraError> {
        let clipboard = arboard::Clipboard::new().map_err(|err| InfraError::Clipboard {
            reason: format!("初始化系统剪贴板失败：{err}"),
        })?;
        Ok(Self { clipboard })
    }
}

impl SingleThreadClipboardDriver for ArboardSingleThreadDriver {
    fn read(&mut self) -> Result<Option<ClipboardPayload>, InfraError> {
        match self.clipboard.get_text() {
            Ok(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: format!(
                            "剪贴板文本超过上限（{} > {MAX_CLIPBOARD_PAYLOAD_BYTES} 字节）",
                            text.len()
                        ),
                    });
                }
                return Ok(Some(ClipboardPayload::Text(text)));
            }
            Err(arboard::Error::ContentNotAvailable) => {}
            Err(err) => {
                return Err(InfraError::Clipboard {
                    reason: format!("读取系统剪贴板文本失败：{err}"),
                });
            }
        }

        match self.clipboard.get_image() {
            Ok(image_data) => {
                let width = u32::try_from(image_data.width).map_err(|_| InfraError::Clipboard {
                    reason: "剪贴板图像宽度超出 u32 范围".to_owned(),
                })?;
                let height =
                    u32::try_from(image_data.height).map_err(|_| InfraError::Clipboard {
                        reason: "剪贴板图像高度超出 u32 范围".to_owned(),
                    })?;
                // 自适应高压缩 >4MiB 大图（如 4K 截图），确保单包控制流稳定送达不报错。
                let png = encode_rgba_to_png_fitting_budget(
                    width,
                    height,
                    image_data.bytes.as_ref(),
                    SAFE_SINGLE_FRAME_PNG_BUDGET_BYTES,
                )?;
                Ok(Some(ClipboardPayload::ImagePng(png)))
            }
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(err) => Err(InfraError::Clipboard {
                reason: format!("读取系统剪贴板图像失败：{err}"),
            }),
        }
    }

    fn write(&mut self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        match payload {
            ClipboardPayload::Text(text) => {
                if text.len() > MAX_CLIPBOARD_PAYLOAD_BYTES {
                    return Err(InfraError::Clipboard {
                        reason: "待写入剪贴板文本超过大小上限".to_owned(),
                    });
                }
                self.clipboard
                    .set_text(text.as_str())
                    .map_err(|err| InfraError::Clipboard {
                        reason: format!("写入系统剪贴板文本失败：{err}"),
                    })
            }
            ClipboardPayload::ImagePng(png) => {
                let (width, height, rgba) = decode_png_to_rgba(png)?;
                let image_data = arboard::ImageData {
                    width: width as usize,
                    height: height as usize,
                    bytes: Cow::Owned(rgba),
                };
                self.clipboard
                    .set_image(image_data)
                    .map_err(|err| InfraError::Clipboard {
                        reason: format!("写入系统剪贴板图像失败：{err}"),
                    })
            }
        }
    }
}

/// 基于 `arboard` 与系统文件剪贴板（`CF_HDROP`）的真实操作系统剪贴板后端。
pub struct ArboardClipboardBackend {
    worker: PersistentClipboardWorkerBackend,
}

impl Default for ArboardClipboardBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ArboardClipboardBackend {
    /// 构造默认操作系统剪贴板后端。
    pub fn new() -> Self {
        Self {
            worker: PersistentClipboardWorkerBackend::from_factory(ArboardSingleThreadDriver::open),
        }
    }
}

impl ClipboardBackend for ArboardClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, InfraError> {
        self.worker.read_raw()
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        self.worker.write_raw(payload)
    }

    fn read_files_raw(&self) -> Result<Vec<PathBuf>, InfraError> {
        read_system_clipboard_files()
    }

    fn write_files_raw(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        write_system_clipboard_files(paths)
    }
}

/// 带 `blake3` 指纹、1000ms 保护窗口、大图压缩与文件列表同步支持的 `ClipboardPort` 实现。
#[derive(Clone)]
pub struct SystemClipboardPort {
    backend: Arc<dyn ClipboardBackend>,
    guard: Arc<Mutex<ClipboardLoopSuppressor>>,
}

impl SystemClipboardPort {
    /// 使用真实操作系统剪贴板后端构造。
    pub fn system() -> Self {
        Self::with_backend(Arc::new(ArboardClipboardBackend::new()))
    }

    /// 使用注入的自定义后端构造。
    pub fn with_backend(backend: Arc<dyn ClipboardBackend>) -> Self {
        Self {
            backend,
            guard: Arc::new(Mutex::new(ClipboardLoopSuppressor::default())),
        }
    }

    /// 面向定时轮询的增量读取。
    pub async fn poll_changed(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(true))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("轮询剪贴板变化：{err}"),
            })?
            .map_err(AppError::from)
    }

    /// 读取剪贴板中的本地文件列表（自动应用 1000ms 防回环抑制与增量去重）。
    pub fn poll_changed_files(&self) -> Result<Option<Vec<PathBuf>>, InfraError> {
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        let now = Instant::now();
        let files = self.backend.read_files_raw()?;
        if files.is_empty() {
            return Ok(None);
        }
        let digest = canonical_file_list_digest(&files)?;
        match state.evaluate_read(digest, true, now) {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => Ok(None),
            ClipboardReadDecision::Emit => Ok(Some(files)),
        }
    }

    /// 将远端同步到本地的剪贴板文件路径列表写入系统剪贴板并登记 1000ms 防回环指纹。
    pub fn write_files(&self, paths: &[PathBuf]) -> Result<(), InfraError> {
        let digest = canonical_file_list_digest(paths)?;
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        self.backend.write_files_raw(paths)?;
        state.record_remote_write(digest, Instant::now());
        Ok(())
    }

    /// 返回当前记录的最近一次远端写入 `blake3` 摘要。
    pub fn last_suppressed_digest(&self) -> Result<Option<blake3::Hash>, InfraError> {
        Ok(self
            .guard
            .lock()
            .map_err(|_| InfraError::Clipboard {
                reason: "剪贴板防回环状态锁已中毒".to_owned(),
            })?
            .last_suppressed_digest())
    }

    fn read_inner(&self, deduplicate_local: bool) -> Result<Option<ClipboardPayload>, InfraError> {
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        let now = Instant::now();
        let Some(raw_payload) = self.backend.read_raw()? else {
            state.on_empty_read(now);
            return Ok(None);
        };
        let payload = normalize_clipboard_payload(raw_payload);
        let digest = canonical_clipboard_digest(&payload)?;
        match state.evaluate_read(digest, deduplicate_local, now) {
            ClipboardReadDecision::SuppressRemoteEcho
            | ClipboardReadDecision::SuppressUnchangedLocal => Ok(None),
            ClipboardReadDecision::Emit => Ok(Some(payload)),
        }
    }

    fn write_inner(&self, payload: &ClipboardPayload) -> Result<(), InfraError> {
        let normalized = normalize_clipboard_payload(payload.clone());
        let digest = canonical_clipboard_digest(&normalized)?;
        let mut state = self.guard.lock().map_err(|_| InfraError::Clipboard {
            reason: "剪贴板防回环状态锁已中毒".to_owned(),
        })?;
        self.backend.write_raw(&normalized)?;
        state.record_remote_write(digest, Instant::now());
        Ok(())
    }
}

#[async_trait::async_trait]
impl ClipboardPort for SystemClipboardPort {
    async fn read(&self) -> Result<Option<ClipboardPayload>, AppError> {
        let port = self.clone();
        task::spawn_blocking(move || port.read_inner(false))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("读取系统剪贴板：{err}"),
            })?
            .map_err(AppError::from)
    }

    async fn write(&self, payload: &ClipboardPayload) -> Result<(), AppError> {
        let port = self.clone();
        let payload = payload.clone();
        task::spawn_blocking(move || port.write_inner(&payload))
            .await
            .map_err(|err| InfraError::TaskJoin {
                reason: format!("写入系统剪贴板：{err}"),
            })?
            .map_err(AppError::from)
    }
}
