//! 剪贴板与按需流式虚拟文件能力域。
//!
//! @author kongweiguang

// 保留 `platform::clipboard` 兼容模块路径，避免破坏既有上游导入。
#[allow(clippy::module_inception)]
pub mod clipboard;
pub mod clipboard_codec;
pub mod clipboard_files;
pub mod clipboard_privacy;
pub mod clipboard_suppressor;
pub mod clipboard_worker;
pub mod mac_file_promise_drop;
pub mod mac_pasteboard_promise;
pub mod virtual_file_source;
pub mod win_drop_target;
pub mod win_virtual_file_drop;

pub use clipboard::*;
pub use clipboard_files::maybe_run_clipboard_files_probe_from_args;
#[cfg(target_os = "macos")]
pub use mac_file_promise_drop::is_ns_file_promise_provider_available;
pub use mac_file_promise_drop::{
    MacFilePromiseSession, MacFilePromiseSpec, PromisedFileWriteReport,
    build_mac_file_promise_specs, infer_macos_uti, write_promised_file,
    write_promised_file_to_path, write_promised_file_with_cancel,
};
pub use mac_pasteboard_promise::{
    MAC_PASTEBOARD_FILE_URL_UTI, MAC_PASTEBOARD_ORIGIN_UTI, MAC_PASTEBOARD_TRANSIENT_UTI,
    MacPasteboardPromiseManager, MacPasteboardTreeEntry, read_mac_pasteboard_local_files,
};
pub use virtual_file_source::{
    DEFAULT_VIRTUAL_FILE_CHUNK_BYTES, MAX_VIRTUAL_FILE_NAME_UTF16_UNITS,
    SequentialVirtualFileStream, VirtualFileChunkSource, VirtualFileDescriptor, VirtualFileError,
    VirtualSeekOrigin, VirtualStreamState, sanitize_virtual_file_name,
    validate_virtual_file_descriptors,
};
pub use win_drop_target::{
    normalized_drop_to_screen_point, resolve_drop_target_dir_at_point,
    resolve_system_default_drop_dir,
};
pub use win_virtual_file_drop::{
    DragOutCompleteCallback, VirtualFileClipboardSession, VirtualFileDragHandle,
    VirtualFileDragOutcome, begin_virtual_file_drag_out, configure_service_worker_com_security,
    current_os_thread_id, encode_file_descriptor_utf16, map_virtual_file_error_to_hresult_code,
    place_virtual_files_on_clipboard, spawn_virtual_file_drag_out,
    spawn_virtual_file_drag_with_runner, unix_secs_to_win32_filetime,
};
#[cfg(windows)]
pub use win_virtual_file_drop::{create_virtual_file_data_object, create_virtual_file_stream};
