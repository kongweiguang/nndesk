//! WebRTC DataChannel 安全分片与重组纯函数：9 字节分片头 + 每片总长 ≤15 KiB。
//!
//! 设计原因：浏览器 SCTP 单条消息超过约 16 KiB 时跨实现兼容性差（Chromium/Firefox/str0m 上限不一），
//! 统一切成 15 KiB 内的分片；视频走 `ordered:false, maxRetransmits:0` 通道时分片可能乱序或丢失，
//! 重组器按 `(kind, message_id)` 独立拼装，新消息完成后淘汰同类更旧的残缺消息，丢片计数供上层请求 IDR 自愈。
//!
//! 分片头（大端）：`kind:u8 | message_id:u32 | index:u16 | total:u16`。
//!
//! @author kongweiguang

use std::collections::BTreeMap;

use crate::protocol::{
    bulk::{BulkChannelKind, BulkFrame, decode_bulk_frame, encode_bulk_frame},
    error::ProtocolError,
    frame::{MAX_VIDEO_PAYLOAD_BYTES, VIDEO_FRAME_HEADER_SIZE},
};

/// WebRTC 可靠有序控制 DataChannel 固定标签（承载 `encode_control_frame`）。
pub const WEBRTC_DC_CTRL: &str = "nndesk-ctrl";
/// WebRTC 可靠有序批量流 DataChannel 固定标签（承载 5B 子流前缀 + `encode_bulk_frame`）。
pub const WEBRTC_DC_BULK: &str = "nndesk-bulk";
/// WebRTC 低延迟部分可靠媒体 DataChannel 固定标签（`ordered:false, maxRetransmits:0`）。
pub const WEBRTC_DC_MEDIA: &str = "nndesk-media";
/// `nndesk-bulk` 多路子流复用前缀固定字节数（`1B BulkChannelKind + 4B BE stream_id`）。
pub const WEBRTC_BULK_MUX_PREFIX_SIZE: usize = 5;

/// 分片头固定长度（9 字节）。
pub const WEBRTC_CHUNK_HEADER_SIZE: usize = 9;
/// 单个 DataChannel 消息（含分片头）最大字节数（15 KiB）。
pub const WEBRTC_MAX_CHUNK_BYTES: usize = 15 * 1024;
/// 单个分片可承载的最大载荷字节数。
pub const WEBRTC_MAX_CHUNK_PAYLOAD: usize = WEBRTC_MAX_CHUNK_BYTES - WEBRTC_CHUNK_HEADER_SIZE;
/// 单条逻辑消息最大字节数（覆盖 32 MiB 视频帧 + 28 字节帧头）。
pub const WEBRTC_MAX_MESSAGE_BYTES: usize =
    MAX_VIDEO_PAYLOAD_BYTES as usize + VIDEO_FRAME_HEADER_SIZE;
/// 单条逻辑消息允许切分的最大分片总数（`ceil(WEBRTC_MAX_MESSAGE_BYTES / WEBRTC_MAX_CHUNK_PAYLOAD) = 2186`），
/// 防止伪造 `total = 65535` 触发每条消息 65535 个空槽预分配放大攻击。
pub const WEBRTC_MAX_CHUNKS_PER_MESSAGE: u16 =
    WEBRTC_MAX_MESSAGE_BYTES.div_ceil(WEBRTC_MAX_CHUNK_PAYLOAD) as u16;
/// 重组器默认同时挂起的残缺消息上限。
pub const WEBRTC_DEFAULT_MAX_PENDING_MESSAGES: usize = 64;
/// 重组器默认挂起字节总上限（64 MiB），防恶意对端只发首片耗尽内存。
pub const WEBRTC_DEFAULT_MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;

/// DataChannel 承载的逻辑消息类型（分片头首字节）。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum WebRtcChannelKind {
    /// `nndesk-ctrl`：`encode_control_frame` 原样字节。
    Control = 0x00,
    /// `nndesk-media`：28 字节 `VideoFrameHeader` + 视频载荷。
    Video = 0x01,
    /// `nndesk-media`：`DatagramPacket` 原样字节（音频等）。
    AudioDatagram = 0x02,
    /// `nndesk-bulk`：批量流帧。
    Bulk = 0x03,
}

impl WebRtcChannelKind {
    /// 从分片头首字节解析消息类型，未知值返回 `InvalidTag`。
    pub fn from_u8(tag: u8) -> Result<Self, ProtocolError> {
        match tag {
            0x00 => Ok(Self::Control),
            0x01 => Ok(Self::Video),
            0x02 => Ok(Self::AudioDatagram),
            0x03 => Ok(Self::Bulk),
            other => Err(ProtocolError::InvalidTag {
                kind: "webrtc_chunk_kind",
                tag: other,
            }),
        }
    }
}

/// 解析后的 9 字节分片头。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct WebRtcChunkHeader {
    pub kind: WebRtcChannelKind,
    pub message_id: u32,
    pub index: u16,
    pub total: u16,
}

impl WebRtcChunkHeader {
    /// 编码为 9 字节大端分片头。
    pub fn encode(&self) -> [u8; WEBRTC_CHUNK_HEADER_SIZE] {
        let mut out = [0_u8; WEBRTC_CHUNK_HEADER_SIZE];
        out[0] = self.kind as u8;
        out[1..5].copy_from_slice(&self.message_id.to_be_bytes());
        out[5..7].copy_from_slice(&self.index.to_be_bytes());
        out[7..9].copy_from_slice(&self.total.to_be_bytes());
        out
    }

    /// 从分片字节解析分片头并校验 `total >= 1` 与 `index < total`。
    pub fn decode(chunk: &[u8]) -> Result<Self, ProtocolError> {
        if chunk.len() < WEBRTC_CHUNK_HEADER_SIZE {
            return Err(ProtocolError::BufferTooShort {
                expected: WEBRTC_CHUNK_HEADER_SIZE,
                actual: chunk.len(),
            });
        }
        let header = Self {
            kind: WebRtcChannelKind::from_u8(chunk[0])?,
            message_id: u32::from_be_bytes([chunk[1], chunk[2], chunk[3], chunk[4]]),
            index: u16::from_be_bytes([chunk[5], chunk[6]]),
            total: u16::from_be_bytes([chunk[7], chunk[8]]),
        };
        if header.total == 0
            || header.total > WEBRTC_MAX_CHUNKS_PER_MESSAGE
            || header.index >= header.total
        {
            return Err(ProtocolError::InvalidPayload {
                reason: format!(
                    "WebRTC 分片序号或总数非法：index={} total={}（上限 {}）",
                    header.index, header.total, WEBRTC_MAX_CHUNKS_PER_MESSAGE
                ),
            });
        }
        Ok(header)
    }
}

/// 将一条逻辑消息切成若干 ≤15 KiB 的 DataChannel 分片（空消息也产出 1 个仅含头的分片）。
///
/// 约束：消息超过 `WEBRTC_MAX_MESSAGE_BYTES` 直接拒绝，绝不产出无法重组的分片序列。
pub fn split_webrtc_message(
    kind: WebRtcChannelKind,
    message_id: u32,
    payload: &[u8],
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    if payload.len() > WEBRTC_MAX_MESSAGE_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: WEBRTC_MAX_MESSAGE_BYTES,
            actual: payload.len(),
        });
    }
    let total_chunks = payload.len().div_ceil(WEBRTC_MAX_CHUNK_PAYLOAD).max(1);
    let total = u16::try_from(total_chunks).map_err(|_| ProtocolError::PayloadTooLarge {
        max: usize::from(u16::MAX) * WEBRTC_MAX_CHUNK_PAYLOAD,
        actual: payload.len(),
    })?;
    let mut chunks = Vec::with_capacity(total_chunks);
    for index in 0..total {
        let start = usize::from(index) * WEBRTC_MAX_CHUNK_PAYLOAD;
        let end = (start + WEBRTC_MAX_CHUNK_PAYLOAD).min(payload.len());
        let header = WebRtcChunkHeader {
            kind,
            message_id,
            index,
            total,
        };
        let mut chunk = Vec::with_capacity(WEBRTC_CHUNK_HEADER_SIZE + end - start);
        chunk.extend_from_slice(&header.encode());
        chunk.extend_from_slice(&payload[start..end]);
        chunks.push(chunk);
    }
    Ok(chunks)
}

/// 单条残缺消息的拼装状态。
struct PartialMessage {
    parts: Vec<Option<Vec<u8>>>,
    received: u16,
    bytes: usize,
    arrival_seq: u64,
}

/// 有界 DataChannel 分片重组器（每条 DataChannel 或每个会话持有一个实例）。
pub struct WebRtcReassembler {
    pending: BTreeMap<(WebRtcChannelKind, u32), PartialMessage>,
    pending_bytes: usize,
    max_pending_messages: usize,
    max_pending_bytes: usize,
    arrival_counter: u64,
    dropped_messages: u64,
    dropped_by_kind: [u64; 4],
}

impl Default for WebRtcReassembler {
    fn default() -> Self {
        Self::new(
            WEBRTC_DEFAULT_MAX_PENDING_MESSAGES,
            WEBRTC_DEFAULT_MAX_PENDING_BYTES,
        )
    }
}

impl WebRtcReassembler {
    /// 以自定义挂起消息数与字节上限创建重组器（上限至少为 1）。
    pub fn new(max_pending_messages: usize, max_pending_bytes: usize) -> Self {
        Self {
            pending: BTreeMap::new(),
            pending_bytes: 0,
            max_pending_messages: max_pending_messages.max(1),
            max_pending_bytes: max_pending_bytes.max(WEBRTC_MAX_CHUNK_BYTES),
            arrival_counter: 0,
            dropped_messages: 0,
            dropped_by_kind: [0; 4],
        }
    }

    /// 累计因丢片、超限或被更新消息淘汰而丢弃的残缺消息总数。
    pub fn dropped_messages(&self) -> u64 {
        self.dropped_messages
    }

    /// 查询指定通道类型（如 `WebRtcChannelKind::Video`）累计丢弃的残缺消息数。
    pub fn dropped_for(&self, kind: WebRtcChannelKind) -> u64 {
        self.dropped_by_kind[kind as usize]
    }

    /// 原子读取并清零指定通道类型的丢弃消息增量（视频通道据此检测缺片以锁死 P 帧并发送 `RequestIdr`）。
    pub fn take_dropped_for(&mut self, kind: WebRtcChannelKind) -> u64 {
        std::mem::take(&mut self.dropped_by_kind[kind as usize])
    }

    /// 当前挂起的残缺消息数。
    pub fn pending_messages(&self) -> usize {
        self.pending.len()
    }

    /// 当前挂起残缺消息占用的载荷总字节数（恒满足 `<= max_pending_bytes`）。
    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    /// 喂入一个 DataChannel 分片；拼齐时返回 `Some((kind, 完整消息))`，否则 `None`。
    ///
    /// 约束：重复分片幂等忽略；同一消息 `total` 前后不一致、单片超长或累计超过消息/挂起总字节上限时返回错误并丢弃该消息；
    /// 每次写入新分片（含已有 `key` 的后续分片）前均淘汰其他最旧残缺消息以严守 `max_pending_bytes`；
    /// 某消息完成后淘汰同类 `message_id` 更旧（按 u32 回绕比较）的残缺消息，防止乱序通道无限挂起。
    pub fn push(
        &mut self,
        chunk: &[u8],
    ) -> Result<Option<(WebRtcChannelKind, Vec<u8>)>, ProtocolError> {
        if chunk.len() > WEBRTC_MAX_CHUNK_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: WEBRTC_MAX_CHUNK_BYTES,
                actual: chunk.len(),
            });
        }
        let header = WebRtcChunkHeader::decode(chunk)?;
        let body = &chunk[WEBRTC_CHUNK_HEADER_SIZE..];
        if header.total == 1 {
            self.evict_older_than(header.kind, header.message_id);
            return Ok(Some((header.kind, body.to_vec())));
        }
        // 安全加固（预审计 #17）：多片消息（total > 1）严禁携带空载荷分片，
        // 避免攻击者发送 64 × 2186 个空片绕过 `pending_bytes` 放大元数据结构内存。
        if body.is_empty() {
            return Err(ProtocolError::InvalidPayload {
                reason: "WebRTC 多分片消息不允许携带空载荷分片".to_owned(),
            });
        }
        let key = (header.kind, header.message_id);
        let is_new = !self.pending.contains_key(&key);
        if is_new {
            if body.len() > self.max_pending_bytes {
                return Err(ProtocolError::PayloadTooLarge {
                    max: self.max_pending_bytes,
                    actual: body.len(),
                });
            }
            self.make_room(body.len(), true, None);
            self.arrival_counter = self.arrival_counter.saturating_add(1);
            self.pending.insert(
                key,
                PartialMessage {
                    parts: vec![None; usize::from(header.total)],
                    received: 0,
                    bytes: 0,
                    arrival_seq: self.arrival_counter,
                },
            );
        } else {
            let current_bytes = if let Some(entry) = self.pending.get(&key) {
                if entry.parts.len() != usize::from(header.total) {
                    self.discard(key);
                    return Err(ProtocolError::InvalidPayload {
                        reason: "WebRTC 同一消息的分片总数前后不一致".to_owned(),
                    });
                }
                if entry
                    .parts
                    .get(usize::from(header.index))
                    .is_some_and(Option::is_some)
                {
                    return Ok(None);
                }
                entry.bytes
            } else {
                return Ok(None);
            };
            let next_bytes = current_bytes.saturating_add(body.len());
            let single_cap = WEBRTC_MAX_MESSAGE_BYTES.min(self.max_pending_bytes);
            if next_bytes > single_cap {
                self.discard(key);
                return Err(ProtocolError::PayloadTooLarge {
                    max: single_cap,
                    actual: next_bytes,
                });
            }
            self.make_room(body.len(), false, Some(key));
        }

        let completed = {
            let Some(entry) = self.pending.get_mut(&key) else {
                return Ok(None);
            };
            if let Some(slot) = entry.parts.get_mut(usize::from(header.index)) {
                *slot = Some(body.to_vec());
            } else {
                return Err(ProtocolError::InvalidPayload {
                    reason: "WebRTC 分片序号越界".to_owned(),
                });
            }
            entry.received = entry.received.saturating_add(1);
            entry.bytes = entry.bytes.saturating_add(body.len());
            self.pending_bytes = self.pending_bytes.saturating_add(body.len());
            entry.received >= header.total
        };
        if !completed {
            return Ok(None);
        }
        let Some(done) = self.pending.remove(&key) else {
            return Ok(None);
        };
        self.pending_bytes = self.pending_bytes.saturating_sub(done.bytes);
        let mut message = Vec::with_capacity(done.bytes);
        for part in done.parts.into_iter().flatten() {
            message.extend_from_slice(&part);
        }
        self.evict_older_than(header.kind, header.message_id);
        Ok(Some((header.kind, message)))
    }

    /// 清空全部挂起消息（ICE 断开回退中继时调用），并计入丢弃数。
    pub fn reset(&mut self) {
        for (kind, _) in self.pending.keys() {
            self.dropped_messages += 1;
            self.dropped_by_kind[*kind as usize] += 1;
        }
        self.pending.clear();
        self.pending_bytes = 0;
    }

    /// 为即将写入的分片腾出空间：超出消息数或字节上限时按到达顺序淘汰最旧的其他残缺消息。
    fn make_room(
        &mut self,
        incoming: usize,
        need_message_slot: bool,
        exclude: Option<(WebRtcChannelKind, u32)>,
    ) {
        while (need_message_slot && self.pending.len() >= self.max_pending_messages)
            || self.pending_bytes.saturating_add(incoming) > self.max_pending_bytes
        {
            let oldest = self
                .pending
                .iter()
                .filter(|(k, _)| Some(**k) != exclude)
                .min_by_key(|(_, partial)| partial.arrival_seq)
                .map(|(key, _)| *key);
            match oldest {
                Some(key) => self.discard(key),
                None => break,
            }
        }
    }

    /// 淘汰同类且 `message_id` 比 `completed_id` 更旧的残缺消息（u32 回绕安全比较）。
    fn evict_older_than(&mut self, kind: WebRtcChannelKind, completed_id: u32) {
        let stale: Vec<(WebRtcChannelKind, u32)> = self
            .pending
            .keys()
            .filter(|(k, id)| {
                *k == kind && *id != completed_id && completed_id.wrapping_sub(*id) < (1 << 31)
            })
            .copied()
            .collect();
        for key in stale {
            self.discard(key);
        }
    }

    /// 丢弃单条残缺消息并维护字节计数与按类型丢弃统计。
    fn discard(&mut self, key: (WebRtcChannelKind, u32)) {
        if let Some(partial) = self.pending.remove(&key) {
            self.pending_bytes = self.pending_bytes.saturating_sub(partial.bytes);
            self.dropped_messages += 1;
            self.dropped_by_kind[key.0 as usize] += 1;
        }
    }
}

/// 编码 `nndesk-bulk` 多子流复用帧：`[1B BulkChannelKind][4B BE stream_id]` + `encode_bulk_frame`。
///
/// 设计原因：WebRTC DataChannel 不具备 QUIC 任意开 Bi-Stream 的原生子流语义，统一以 5 字节头复用多条文件/终端流；
/// 约定：浏览器（offerer）分配奇数 `stream_id`，被控端（answerer）分配偶数 `stream_id`，避免双端开流编号碰撞。
pub fn encode_webrtc_bulk_mux(
    kind: BulkChannelKind,
    stream_id: u32,
    frame: &BulkFrame,
) -> Result<Vec<u8>, ProtocolError> {
    let encoded = encode_bulk_frame(frame)?;
    let mut out = Vec::with_capacity(WEBRTC_BULK_MUX_PREFIX_SIZE + encoded.len());
    out.push(kind as u8);
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&encoded);
    Ok(out)
}

/// 解码 `nndesk-bulk` 多子流复用帧，返回 `(BulkChannelKind, stream_id, BulkFrame)`。
pub fn decode_webrtc_bulk_mux(
    bytes: &[u8],
) -> Result<(BulkChannelKind, u32, BulkFrame), ProtocolError> {
    if bytes.len() < WEBRTC_BULK_MUX_PREFIX_SIZE {
        return Err(ProtocolError::BufferTooShort {
            expected: WEBRTC_BULK_MUX_PREFIX_SIZE,
            actual: bytes.len(),
        });
    }
    let kind = BulkChannelKind::from_byte(bytes[0])?;
    let stream_id = u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
    let frame = decode_bulk_frame(&bytes[WEBRTC_BULK_MUX_PREFIX_SIZE..])?;
    Ok((kind, stream_id, frame))
}
