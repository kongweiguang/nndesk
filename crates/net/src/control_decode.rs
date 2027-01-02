//! Plane 0 控制帧前向兼容容错解码：复用 `nndesk-proto::try_decode_control_frame_tolerant`
//! 识别对端新版本末尾追加的未知 `ControlMessage` 变体并安全跳过，同时保留帧长上限与已知变体损坏报错。
//!
//! @author kongweiguang

use nndesk_proto::{
    ControlMessage, MAX_CONTROL_MESSAGE_DISCRIMINANT, ProtocolError,
    try_decode_control_frame_tolerant,
};
use nndesk_session_core::AppError;

const LENGTH_PREFIX_BYTES: usize = 4;

/// 控制帧容错解码结果。
#[derive(Debug)]
pub enum ControlFrameDecode {
    /// 成功解码出本地已知的控制消息。
    Known(ControlMessage),
    /// 对端发送了本地版本未知的扩展变体（携带其判别值），调用方应记录 `warn!` 并跳过继续读下一帧。
    UnknownVariant(u32),
}

/// 以 `postcard` 规则编码无符号 varint（LEB128），供测试构造未知高判别值扩展帧。
pub fn encode_varint_u32(mut value: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

/// 解码 `postcard` varint `u32`；输入不完整或超过 5 字节时返回 `None`。
pub fn decode_varint_u32(bytes: &[u8]) -> Option<u32> {
    let mut value: u64 = 0;
    for (index, byte) in bytes.iter().take(5).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return u32::try_from(value).ok();
        }
    }
    None
}

/// 返回本地协议版本已知的 `ControlMessage` 变体总数（`0..=MAX_CONTROL_MESSAGE_DISCRIMINANT`）。
pub const fn known_control_variant_count() -> u32 {
    MAX_CONTROL_MESSAGE_DISCRIMINANT + 1
}

/// 容错解码一条完整的 `[4B 长度前缀][postcard 载荷]` 控制帧：
/// - 已知变体正常返回 `Known(msg)`；
/// - 判别值 `> MAX_CONTROL_MESSAGE_DISCRIMINANT` 的新版扩展变体返回 `UnknownVariant(tag)`；
/// - 已知变体字段畸形、尾随垃圾或长度不足保持原有协议错误断开语义。
pub fn decode_control_frame_tolerant(framed: &[u8]) -> Result<ControlFrameDecode, AppError> {
    match try_decode_control_frame_tolerant(framed)? {
        Some((Some(message), consumed)) if consumed == framed.len() => {
            Ok(ControlFrameDecode::Known(message))
        }
        Some((None, consumed)) if consumed == framed.len() => {
            let tag = framed
                .get(LENGTH_PREFIX_BYTES..)
                .and_then(decode_varint_u32)
                .unwrap_or(known_control_variant_count());
            Ok(ControlFrameDecode::UnknownVariant(tag))
        }
        Some((_, consumed)) => Err(AppError::Protocol(ProtocolError::InvalidPayload {
            reason: format!(
                "控制帧存在多余尾随字节：已消费 {consumed}，总长 {}",
                framed.len()
            ),
        })),
        None => Err(AppError::Protocol(ProtocolError::BufferTooShort {
            expected: LENGTH_PREFIX_BYTES,
            actual: framed.len(),
        })),
    }
}
