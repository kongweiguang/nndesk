//! 挑战响应鉴权证明摘要纯函数（自 `nndesk-session-core` 下沉，供桌面、移动端与浏览器 WASM 主控端共享）。
//!
//! @author kongweiguang

/// 计算挑战响应 BLAKE3 证明摘要，确保 PIN 或无人值守凭据不以明文形式在线缆上传输。
///
/// 设计原因：下沉到协议层后，不依赖 `tokio` 的浏览器/移动端也能复用同一算法，杜绝多端各写一份导致鉴权漂移；
/// 约束：域分隔前缀 `nndesk-auth-v1:` 与字段顺序属于线缆契约，严禁修改。
pub fn compute_auth_proof_digest(
    server_nonce: &[u8; 32],
    client_nonce: &[u8; 16],
    credential: &[u8],
) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nndesk-auth-v1:");
    hasher.update(server_nonce);
    hasher.update(client_nonce);
    hasher.update(credential);
    hasher.finalize().as_bytes().to_vec()
}
