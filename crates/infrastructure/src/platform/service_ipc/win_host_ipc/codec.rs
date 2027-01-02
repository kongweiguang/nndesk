//! Windows 系统服务控制面 IPC 长度前缀 JSON 帧编解码与敏感载荷辅助函数。
//!
//! 设计约束：
//! - 帧格式为 `[u32_le len][json bytes]`，单帧上限 256 KiB，防止畸形长度前缀触发 OOM；
//! - 编码/解码纯函数与异步流读写分离复用，便于跨平台离线单元测试。
//!
//! @author kongweiguang

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use nndesk_domain::EndpointIdentity;
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::InfraError;

/// 单条控制面 JSON 帧的最大安全字节上限（256 KiB），防止畸形长度前缀触发 OOM。
pub const MAX_HOST_CONTROL_IPC_FRAME_BYTES: usize = 256 * 1024;

/// 将敏感二进制载荷编码为无填充标准 Base64 供控制面 JSON 传输。
pub fn encode_host_secret_b64(bytes: &[u8]) -> String {
    STANDARD_NO_PAD.encode(bytes)
}

/// 解码控制面 JSON 中的无填充标准 Base64 敏感载荷。
pub fn decode_host_secret_b64(encoded: &str) -> Result<Vec<u8>, InfraError> {
    STANDARD_NO_PAD
        .decode(encoded.trim())
        .map_err(|err| InfraError::InvalidInput {
            field: "secret_b64",
            reason: format!("控制面 Base64 载荷解码失败：{err}"),
        })
}

/// 由 32 字节 Ed25519 种子确定性推导其公开 `EndpointIdentity`（与 Iroh `SecretKey::public()` 字节完全一致）。
pub fn endpoint_id_from_ed25519_seed(seed: &[u8; 32]) -> Result<EndpointIdentity, InfraError> {
    let verifying = ed25519_dalek::SigningKey::from_bytes(seed).verifying_key();
    let mut hex = String::with_capacity(64);
    for byte in verifying.to_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    EndpointIdentity::parse(hex).map_err(|err| InfraError::InvalidInput {
        field: "ed25519_seed",
        reason: format!("推导节点 EndpointIdentity 失败：{err}"),
    })
}

/// 将控制面消息编码为 `[u32_le len][json bytes]` 帧并校验安全长度上限。
pub fn encode_host_ipc_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, InfraError> {
    let payload = serde_json::to_vec(msg).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("序列化控制面消息失败：{err}"),
    })?;
    if payload.is_empty() || payload.len() > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "控制面帧长度超出安全范围：{} 字节（上限 {} 字节）",
                payload.len(),
                MAX_HOST_CONTROL_IPC_FRAME_BYTES
            ),
        });
    }
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从带 4 字节长度前缀的字节切片中解码单条控制面消息（供单元测试与校验复用）。
pub fn decode_host_ipc_frame<T: DeserializeOwned>(framed: &[u8]) -> Result<T, InfraError> {
    if framed.len() < 4 {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: "控制面帧长度不足 4 字节帧头".to_owned(),
        });
    }
    let len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("非法控制面帧长度：{len}"),
        });
    }
    if framed.len() != 4 + len {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!(
                "控制面帧载荷长度不匹配：声明 {len} 字节，实际 {} 字节",
                framed.len().saturating_sub(4)
            ),
        });
    }
    serde_json::from_slice(&framed[4..]).map_err(|err| InfraError::InvalidInput {
        field: "ipc_frame",
        reason: format!("反序列化控制面消息失败：{err}"),
    })
}

/// 异步写入一条带 4 字节长度前缀的控制面 JSON 帧并刷新管道缓冲。
pub async fn write_host_ipc_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), InfraError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let framed = encode_host_ipc_frame(msg)?;
    writer
        .write_all(&framed)
        .await
        .map_err(|err| InfraError::storage_io("写入控制面命名管道帧", err))?;
    writer
        .flush()
        .await
        .map_err(|err| InfraError::storage_io("刷新控制面命名管道缓冲", err))
}

/// 异步读取一条带 4 字节长度前缀的控制面 JSON 帧；遇到正常 EOF 时返回 `Ok(None)`。
pub async fn read_host_ipc_frame<R, T>(reader: &mut R) -> Result<Option<T>, InfraError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let len = match reader.read_u32_le().await {
        Ok(n) => n as usize,
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(InfraError::storage_io("读取控制面命名管道帧长", err)),
    };
    if len == 0 || len > MAX_HOST_CONTROL_IPC_FRAME_BYTES {
        return Err(InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("非法控制面帧长度：{len}"),
        });
    }
    let mut buf = vec![0u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .map_err(|err| InfraError::storage_io("读取控制面命名管道载荷", err))?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|err| InfraError::InvalidInput {
            field: "ipc_frame",
            reason: format!("反序列化控制面消息失败：{err}"),
        })
}
