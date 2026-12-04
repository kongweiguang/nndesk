//! NNDesk 应用内签名自更新基础设施模块：
//! - Ed25519 签名信封（`SignedEnvelopeV1`）严格验签，始终基于原始解码字节验签而非二次序列化 JSON；
//! - SemVer 版本比较、发布暂停态门控、官方 GitHub Release 下载源前缀校验与 SHA-256/文件大小双校验；
//! - 隔离暂存目录流式下载、可取消、无符号链接解压校验，以及跨平台原子二进制替换与重启。
//!
//! @author kongweiguang

pub mod apply;
pub mod envelope;
pub mod manifest;
pub mod staging;

pub use apply::{
    apply_extracted_update_and_relaunch, cleanup_stale_update_files, is_install_dir_writable,
    open_url_in_browser,
};
pub use envelope::{
    MAX_ENVELOPE_BYTES, MAX_PAYLOAD_BYTES, SignedEnvelopeV1, VerifiedEnvelope,
    parse_and_verify_envelope, verifying_key_from_base64,
};
pub use manifest::{
    ALLOWED_DOWNLOAD_URL_PREFIX, DEFAULT_MANIFEST_URL, MAX_ARCHIVE_BYTES,
    OFFICIAL_RELEASES_PAGE_URL, UpdateArchiveFormat, UpdateManifestV1, UpdatePlatformAsset,
    VerifiedUpdateRelease, current_platform_key, parse_and_validate_manifest,
};
pub use staging::{
    ExtractedUpdatePayload, build_updater_http_client, download_and_verify_archive,
    extract_and_validate_binaries, fetch_signed_manifest,
};
