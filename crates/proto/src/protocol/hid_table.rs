//! 全量跨平台 USB HID Usage Page 0x07 静态按键映射表聚合入口。
//!
//! 设计原因：将 126 个键位拆分为主区（`hid_table_primary`）与扩展区（`hid_table_extended`），
//! 在保留 `rustfmt` 可读格式与零宏的前提下使每文件严格低于 500 行，并在编译期合并为单一 `HID_KEY_TABLE`。
//!
//! @author kongweiguang

use crate::protocol::{
    hid::HidKeyEntry, hid_table_extended::EXTENDED_KEYS, hid_table_primary::PRIMARY_KEYS,
};

const TOTAL_KEYS: usize = PRIMARY_KEYS.len() + EXTENDED_KEYS.len();

const fn concat_key_tables() -> [HidKeyEntry; TOTAL_KEYS] {
    let placeholder = PRIMARY_KEYS[0];
    let mut out = [placeholder; TOTAL_KEYS];
    let mut i = 0;
    while i < PRIMARY_KEYS.len() {
        out[i] = PRIMARY_KEYS[i];
        i += 1;
    }
    let mut j = 0;
    while j < EXTENDED_KEYS.len() {
        out[PRIMARY_KEYS.len() + j] = EXTENDED_KEYS[j];
        j += 1;
    }
    out
}

const HID_KEY_TABLE_STORAGE: [HidKeyEntry; TOTAL_KEYS] = concat_key_tables();

/// 全量跨平台 USB HID Usage Page 0x07 常量映射表（顺序与拆分前完全一致）。
pub const HID_KEY_TABLE: &[HidKeyEntry] = &HID_KEY_TABLE_STORAGE;
