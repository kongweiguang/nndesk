//! 流式 BLAKE3 完整性校验器（`StreamingBlake3`）。
//!
//! 设计原因：大文件传输与按需虚拟文件流分块写入时，一次性把整文件读入内存计算哈希会击穿内存预算；
//! 此处提供零额外依赖、跨桌面/移动/Web WASM 一致的增量哈希封装，并内建字节数累计与常量时间比对。
//!
//! @author kongweiguang

/// 增量式 BLAKE3 32 字节摘要计算器。
#[derive(Clone)]
pub struct StreamingBlake3 {
    hasher: blake3::Hasher,
    bytes_hashed: u64,
}

impl Default for StreamingBlake3 {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingBlake3 {
    /// 创建全新的空增量哈希上下文。
    pub fn new() -> Self {
        Self {
            hasher: blake3::Hasher::new(),
            bytes_hashed: 0,
        }
    }

    /// 喂入下一块字节切片并累计已校验字节数。
    pub fn update(&mut self, chunk: &[u8]) {
        self.hasher.update(chunk);
        self.bytes_hashed = self.bytes_hashed.saturating_add(chunk.len() as u64);
    }

    /// 返回当前累计喂入的字节总数。
    pub const fn bytes_hashed(&self) -> u64 {
        self.bytes_hashed
    }

    /// 计算当前 32 字节 BLAKE3 摘要（非破坏性，调用后仍可继续 `update`）。
    pub fn finalize(&self) -> [u8; 32] {
        *self.hasher.finalize().as_bytes()
    }

    /// 与期望摘要执行比对（借助 `blake3::Hash::eq` 的常量时间语义）。
    pub fn matches(&self, expected: &[u8; 32]) -> bool {
        self.hasher.finalize() == blake3::Hash::from_bytes(*expected)
    }

    /// 复位哈希器以便复用同一实例处理下一份文件。
    pub fn reset(&mut self) {
        self.hasher.reset();
        self.bytes_hashed = 0;
    }
}

/// 单次计算字节切片的 32 字节 BLAKE3 摘要。
pub fn blake3_hash(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_hash_matches_oneshot_and_resets_cleanly() {
        let mut s = StreamingBlake3::new();
        s.update(b"nndesk-");
        s.update(b"stream-");
        s.update(b"digest");
        let expected = blake3_hash(b"nndesk-stream-digest");
        assert_eq!(s.bytes_hashed(), 20);
        assert_eq!(s.finalize(), expected);
        assert!(s.matches(&expected));
        assert!(!s.matches(&[0u8; 32]));

        s.reset();
        assert_eq!(s.bytes_hashed(), 0);
        assert_eq!(s.finalize(), blake3_hash(b""));
    }
}
