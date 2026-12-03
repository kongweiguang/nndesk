//! Plane 3 低优先级批量流协议：文件分块续传与 BLAKE3 校验、端口映射隧道与远端终端帧。
//!
//! @author kongweiguang

use nndesk_domain::{PortProtocol, TransferId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ProtocolError;

/// Plane 3 单条批量流帧上限（8 MiB），覆盖最大 4 MiB 文件分块与结构化开销。
pub const MAX_BULK_FRAME_BYTES: usize = 8 * 1024 * 1024;
const LENGTH_PREFIX_BYTES: usize = 4;

/// Plane 3 独立 Bi-Stream 的业务子通道标识，写入流首字节以便接收端路由分发。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum BulkChannelKind {
    FileTransfer = 1,
    PortForward = 2,
    RemoteTerminal = 3,
    FileBrowser = 4,
}

impl BulkChannelKind {
    /// 从单字节首部解析批量流类型，拒绝未知子通道。
    pub fn from_byte(byte: u8) -> Result<Self, ProtocolError> {
        match byte {
            1 => Ok(Self::FileTransfer),
            2 => Ok(Self::PortForward),
            3 => Ok(Self::RemoteTerminal),
            4 => Ok(Self::FileBrowser),
            other => Err(ProtocolError::InvalidTag {
                kind: "bulk_channel",
                tag: other,
            }),
        }
    }
}

/// 远端文件浏览器条目类型，区分盘符/根目录、文件夹与普通文件。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum RemoteFsEntryKind {
    Drive,
    Directory,
    File,
}

/// 远端文件浏览器单条目录项元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteFsEntry {
    pub name: String,
    pub path: String,
    pub kind: RemoteFsEntryKind,
    pub size_bytes: u64,
    pub modified_unix_secs: i64,
}

/// 远端文件浏览器请求/响应帧：列盘符与快捷目录、列目录内容、新建文件夹。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileBrowserFrame {
    /// 请求被控端“此电脑”盘符与常用快捷目录（桌面、文档、下载等）。
    ListRoots,
    /// 请求列出指定目录的直接子条目。
    ListDir { path: String },
    /// 请求在指定父目录下新建子文件夹。
    CreateDir { parent_path: String, name: String },
    /// 返回目录或根目录列表结果。
    DirListing {
        path: String,
        parent: Option<String>,
        entries: Vec<RemoteFsEntry>,
        error: Option<String>,
    },
    /// 返回新建目录等变更操作的执行结果。
    OpResult {
        ok: bool,
        path: String,
        error: Option<String>,
    },
}

/// 文件传输分块、断点续传与 BLAKE3 完整性校验帧。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FileTransferFrame {
    Offer {
        transfer_id: TransferId,
        file_name: String,
        remote_path: String,
        total_bytes: u64,
        chunk_size: u32,
        blake3_hash: [u8; 32],
    },
    Accept {
        transfer_id: TransferId,
        resume_offset: u64,
    },
    Reject {
        transfer_id: TransferId,
        reason: String,
    },
    Chunk {
        transfer_id: TransferId,
        offset: u64,
        data: Vec<u8>,
    },
    Ack {
        transfer_id: TransferId,
        next_offset: u64,
    },
    Complete {
        transfer_id: TransferId,
        blake3_hash: [u8; 32],
    },
    Cancel {
        transfer_id: TransferId,
        reason: String,
    },
    /// 主控端向被控端发起的拉取下载请求，被控端验证权限后复用 `Offer -> Accept -> Chunk -> Complete -> Ack` 回传文件。
    DownloadRequest {
        transfer_id: TransferId,
        remote_path: String,
        resume_offset: u64,
    },
}

/// 端口映射隧道多路复用帧。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum PortForwardFrame {
    Open {
        stream_id: u64,
        rule_id: Uuid,
        protocol: PortProtocol,
        target_host: String,
        target_port: u16,
    },
    OpenAck {
        stream_id: u64,
        accepted: bool,
        reason: Option<String>,
    },
    Data {
        stream_id: u64,
        payload: Vec<u8>,
    },
    Close {
        stream_id: u64,
        reason: Option<String>,
    },
}

/// 远端终端会话交互帧（对应主控制台 5 格动作条中的“终端”入口）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemoteTerminalFrame {
    Open {
        terminal_id: u64,
        cols: u16,
        rows: u16,
        shell: Option<String>,
    },
    Resize {
        terminal_id: u64,
        cols: u16,
        rows: u16,
    },
    Stdin {
        terminal_id: u64,
        data: Vec<u8>,
    },
    Stdout {
        terminal_id: u64,
        data: Vec<u8>,
    },
    Exit {
        terminal_id: u64,
        exit_code: i32,
    },
}

/// Plane 3 统一批量流消息封包。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum BulkFrame {
    FileTransfer(FileTransferFrame),
    PortForward(PortForwardFrame),
    RemoteTerminal(RemoteTerminalFrame),
    FileBrowser(FileBrowserFrame),
}

/// 计算任意字节片段的 BLAKE3 32 字节摘要，供文件传输 Offer 与接收端校验共用。
pub fn compute_blake3(data: &[u8]) -> [u8; 32] {
    *blake3::hash(data).as_bytes()
}

/// 将 `BulkFrame` 编码为 4 字节大端长度前缀 + `postcard` 负载。
pub fn encode_bulk_frame(frame: &BulkFrame) -> Result<Vec<u8>, ProtocolError> {
    let payload =
        postcard::to_allocvec(frame).map_err(|err| ProtocolError::Codec(err.to_string()))?;
    if payload.len() > MAX_BULK_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_BULK_FRAME_BYTES,
            actual: payload.len(),
        });
    }
    let mut framed = Vec::with_capacity(LENGTH_PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// 从完整单帧字节切片解码 `BulkFrame`。
pub fn decode_bulk_frame(bytes: &[u8]) -> Result<BulkFrame, ProtocolError> {
    match try_decode_bulk_frame(bytes)? {
        Some((frame, consumed)) if consumed == bytes.len() => Ok(frame),
        Some((_, consumed)) => Err(ProtocolError::InvalidPayload {
            reason: format!(
                "批量流帧存在多余尾随字节：已消费 {consumed}，总长 {}",
                bytes.len()
            ),
        }),
        None => Err(ProtocolError::BufferTooShort {
            expected: if bytes.len() < LENGTH_PREFIX_BYTES {
                LENGTH_PREFIX_BYTES
            } else {
                LENGTH_PREFIX_BYTES.saturating_add(u32::from_be_bytes(
                    bytes[0..4].try_into().expect("4 bytes"),
                ) as usize)
            },
            actual: bytes.len(),
        }),
    }
}

/// 流式尝试解码单条 `BulkFrame`，半包返回 `Ok(None)`，超限长度立刻拒绝。
pub fn try_decode_bulk_frame(bytes: &[u8]) -> Result<Option<(BulkFrame, usize)>, ProtocolError> {
    if bytes.len() < LENGTH_PREFIX_BYTES {
        return Ok(None);
    }
    let payload_len = u32::from_be_bytes(bytes[0..4].try_into().expect("4 bytes")) as usize;
    if payload_len > MAX_BULK_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_BULK_FRAME_BYTES,
            actual: payload_len,
        });
    }
    let total = LENGTH_PREFIX_BYTES + payload_len;
    if bytes.len() < total {
        return Ok(None);
    }
    let frame: BulkFrame = postcard::from_bytes(&bytes[LENGTH_PREFIX_BYTES..total])
        .map_err(|err| ProtocolError::Codec(err.to_string()))?;
    Ok(Some((frame, total)))
}
