//! 零 panic 大端定长整型切片读取辅助函数。
//!
//! 设计原因：在 `#![deny(clippy::unwrap_used, clippy::expect_used)]` 下替代
//! `u32::from_be_bytes(bytes[a..b].try_into().expect(...))`；固定长度数组切片
//! 经 `split_first_chunk` / `get(..)` 检查后由 LLVM 优化为单条加载+字节序反转指令。
//!
//! @author kongweiguang

/// 从 `slice[offset..offset + 2]` 零 panic 读取大端 `u16`。
#[inline]
pub(crate) fn read_u16_be(slice: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes = slice.get(offset..end)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

/// 从 `slice[offset..offset + 2]` 零 panic 读取大端 `i16`。
#[inline]
pub(crate) fn read_i16_be(slice: &[u8], offset: usize) -> Option<i16> {
    read_u16_be(slice, offset).map(|raw| raw as i16)
}

/// 从 `slice[offset..offset + 4]` 零 panic 读取大端 `u32`。
#[inline]
pub(crate) fn read_u32_be(slice: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes = slice.get(offset..end)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// 从 `slice[offset..offset + 8]` 零 panic 读取大端 `u64`。
#[inline]
pub(crate) fn read_u64_be(slice: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let bytes = slice.get(offset..end)?;
    Some(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}
