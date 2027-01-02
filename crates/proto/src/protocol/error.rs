//! 线缆协议编解码错误类型，覆盖截断包、非法标签、未知标志位与超限载荷防护。
//!
//! @author kongweiguang

use thiserror::Error;

/// NNDesk 线缆协议编解码错误。
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum ProtocolError {
    /// 输入缓冲区长度不足以解析固定头或负载。
    #[error("协议缓冲区长度不足：需要至少 {expected} 字节，实际 {actual} 字节")]
    BufferTooShort { expected: usize, actual: usize },

    /// 帧头部携带了超出安全上限的声明长度，拒绝分配内存以防 OOM DoS。
    #[error("协议载荷超限：上限 {max} 字节，收到 {actual} 字节")]
    PayloadTooLarge { max: usize, actual: usize },

    /// 遇到未知数据包类型标签或未知编解码器枚举值。
    #[error("未知协议标签：{kind}={tag:#04x}")]
    InvalidTag { kind: &'static str, tag: u8 },

    /// 帧头包含当前协议版本未定义的保留标志位。
    #[error("包含未定义的保留标志位：{bits:#04x}")]
    InvalidFlags { bits: u8 },

    /// 协议主版本号不兼容。
    #[error("不兼容的协议版本：期望 {expected}，收到 {actual}")]
    UnsupportedVersion { expected: u16, actual: u16 },

    /// 载荷内部字段不满足一致性约束（例如光标像素字节数与宽高不匹配）。
    #[error("协议载荷字段不合法：{reason}")]
    InvalidPayload { reason: String },

    /// `postcard` 序列化或反序列化失败。
    #[error("结构化协议编解码失败：{0}")]
    Codec(String),
}
