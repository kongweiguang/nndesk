//! 原 `nndesk-protocol` 全量线缆契约回归集（已收口至单一 `nndesk-proto` 测试二进制，剔除已由黄金向量覆盖的 `video_epoch.rs`）。
//!
//! @author kongweiguang

mod bidir_virtual_files;
mod cursor_protocol;
mod hid_mapping;
mod p2p_upgrade_protocol;
mod protocol_v3_extensions;
mod same_account_takeover;
mod standalone_app;
mod still_refinement_wire;
mod transfer_resolved_path;
mod wire_roundtrip;
