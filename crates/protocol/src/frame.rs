//! 热路径定长二进制帧头与 QUIC Datagram 紧凑编解码（零 serde 开销，零堆分配解析视频头）。
//!
//! @author kongweiguang

use nndesk_domain::VideoCodecKind;

use crate::error::ProtocolError;

/// NNDesk QUIC TLS 1.3 ALPN 标识。
pub const PROTOCOL_ALPN: &[u8] = b"nndesk/1";
/// 当前协议主版本（v2 纳入 `HostInfo`、`SystemControlAck` 与跨平台编解码约束协商字段）。
pub const PROTOCOL_VERSION: u16 = 2;
/// 视频 Uni-Stream 固定帧头字节数（大端编码）。
pub const VIDEO_FRAME_HEADER_SIZE: usize = 24;
/// 单帧视频编码载荷上限（32 MiB），防止恶意长度字段导致接收端无界分配。
pub const MAX_VIDEO_PAYLOAD_BYTES: u32 = 32 * 1024 * 1024;
/// 单条 QUIC Datagram 安全载荷上限（1200 字节），兼容常规网络 Path MTU。
pub const MAX_DATAGRAM_BYTES: usize = 1200;

const VALID_FRAME_FLAGS_MASK: u8 = FrameFlags::KEY_FRAME
    | FrameFlags::HDR10
    | FrameFlags::CHROMA_444
    | FrameFlags::END_OF_ACCESS_UNIT;

const TAG_MOUSE_MOVE: u8 = 0x01;
const TAG_MOUSE_RELATIVE: u8 = 0x02;
const TAG_OPUS_AUDIO: u8 = 0x03;
const TAG_TELEMETRY_PING: u8 = 0x04;
const TAG_TELEMETRY_PONG: u8 = 0x05;
const TAG_MIC_AUDIO: u8 = 0x06;

/// 视频帧标志位位掩码，支持组合关键帧、HDR10、4:4:4 与访问单元结束标记。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct FrameFlags(u8);

impl FrameFlags {
    pub const NONE: u8 = 0;
    pub const KEY_FRAME: u8 = 1 << 0;
    pub const HDR10: u8 = 1 << 1;
    pub const CHROMA_444: u8 = 1 << 2;
    pub const END_OF_ACCESS_UNIT: u8 = 1 << 3;

    /// 从原始字节构造标志位集合，严格拒绝包含未定义保留位的坏包。
    pub fn from_bits(bits: u8) -> Result<Self, ProtocolError> {
        if bits & !VALID_FRAME_FLAGS_MASK != 0 {
            return Err(ProtocolError::InvalidFlags { bits });
        }
        Ok(Self(bits))
    }

    /// 返回空标志集合。
    pub const fn empty() -> Self {
        Self(Self::NONE)
    }

    /// 返回原始字节位图。
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// 合并单个或多个已定义标志位。
    pub const fn with(self, flag: u8) -> Self {
        Self(self.0 | (flag & VALID_FRAME_FLAGS_MASK))
    }

    /// 判断当前帧是否为 IDR 关键帧。
    pub const fn is_key_frame(self) -> bool {
        (self.0 & Self::KEY_FRAME) != 0
    }

    /// 判断当前帧是否携带 10-bit HDR10 色彩。
    pub const fn is_hdr10(self) -> bool {
        (self.0 & Self::HDR10) != 0
    }

    /// 判断当前帧是否采用 YUV 4:4:4 真彩编码。
    pub const fn is_chroma_444(self) -> bool {
        (self.0 & Self::CHROMA_444) != 0
    }

    /// 判断当前包是否为完整访问单元结尾。
    pub const fn is_end_of_access_unit(self) -> bool {
        (self.0 & Self::END_OF_ACCESS_UNIT) != 0
    }
}

/// 线缆视频编解码器单字节标识，隔离外部线缆编号与领域枚举定义顺序。
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WireVideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

impl WireVideoCodec {
    /// 将单字节线缆编码解析为强类型编解码器，拒绝未知值。
    pub fn from_byte(byte: u8) -> Result<Self, ProtocolError> {
        match byte {
            1 => Ok(Self::H264),
            2 => Ok(Self::Hevc),
            3 => Ok(Self::Av1),
            other => Err(ProtocolError::InvalidTag {
                kind: "video_codec",
                tag: other,
            }),
        }
    }

    /// 转换为领域层 `VideoCodecKind`。
    pub const fn into_domain(self) -> VideoCodecKind {
        match self {
            Self::H264 => VideoCodecKind::H264,
            Self::Hevc => VideoCodecKind::Hevc,
            Self::Av1 => VideoCodecKind::Av1,
        }
    }

    /// 从领域层 `VideoCodecKind` 映射为稳定线缆字节。
    pub const fn from_domain(kind: VideoCodecKind) -> Self {
        match kind {
            VideoCodecKind::H264 => Self::H264,
            VideoCodecKind::Hevc => Self::Hevc,
            VideoCodecKind::Av1 => Self::Av1,
        }
    }
}

/// 视频 Uni-Stream 固定 24 字节大端首部，热路径零堆分配编解码。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VideoFrameHeader {
    pub frame_seq: u64,
    pub capture_timestamp_us: u64,
    pub display_id: u16,
    pub codec: u8,
    pub flags: u8,
    pub payload_len: u32,
}

impl VideoFrameHeader {
    /// 基于强类型字段构造视频帧头，避免调用方手填魔数。
    pub const fn new(
        frame_seq: u64,
        capture_timestamp_us: u64,
        display_id: u16,
        codec: WireVideoCodec,
        flags: FrameFlags,
        payload_len: u32,
    ) -> Self {
        Self {
            frame_seq,
            capture_timestamp_us,
            display_id,
            codec: codec as u8,
            flags: flags.bits(),
            payload_len,
        }
    }

    /// 校验帧头内部编码类型、标志位与载荷长度上限，发送与接收两侧共享同一不变量。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        WireVideoCodec::from_byte(self.codec)?;
        FrameFlags::from_bits(self.flags)?;
        if self.payload_len > MAX_VIDEO_PAYLOAD_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_VIDEO_PAYLOAD_BYTES as usize,
                actual: self.payload_len as usize,
            });
        }
        Ok(())
    }

    /// 返回强类型视频编解码器。
    pub fn codec_kind(&self) -> Result<VideoCodecKind, ProtocolError> {
        Ok(WireVideoCodec::from_byte(self.codec)?.into_domain())
    }

    /// 返回强类型帧标志位。
    pub fn frame_flags(&self) -> Result<FrameFlags, ProtocolError> {
        FrameFlags::from_bits(self.flags)
    }

    /// 将 24 字节帧头以大端序写入调用方提供的定长数组，避免任何堆分配。
    pub fn encode_into(
        &self,
        dst: &mut [u8; VIDEO_FRAME_HEADER_SIZE],
    ) -> Result<(), ProtocolError> {
        self.validate()?;
        dst[0..8].copy_from_slice(&self.frame_seq.to_be_bytes());
        dst[8..16].copy_from_slice(&self.capture_timestamp_us.to_be_bytes());
        dst[16..18].copy_from_slice(&self.display_id.to_be_bytes());
        dst[18] = self.codec;
        dst[19] = self.flags;
        dst[20..24].copy_from_slice(&self.payload_len.to_be_bytes());
        Ok(())
    }

    /// 编码为栈上 24 字节数组，便于直接提交 QUIC `write_all`。
    pub fn to_bytes(&self) -> Result<[u8; VIDEO_FRAME_HEADER_SIZE], ProtocolError> {
        let mut buf = [0u8; VIDEO_FRAME_HEADER_SIZE];
        self.encode_into(&mut buf)?;
        Ok(buf)
    }

    /// 从任意字节切片前 24 字节零分配解析视频帧头并校验所有约束。
    pub fn decode(src: &[u8]) -> Result<Self, ProtocolError> {
        if src.len() < VIDEO_FRAME_HEADER_SIZE {
            return Err(ProtocolError::BufferTooShort {
                expected: VIDEO_FRAME_HEADER_SIZE,
                actual: src.len(),
            });
        }
        let header = Self {
            frame_seq: u64::from_be_bytes(src[0..8].try_into().expect("8-byte slice")),
            capture_timestamp_us: u64::from_be_bytes(src[8..16].try_into().expect("8-byte slice")),
            display_id: u16::from_be_bytes(src[16..18].try_into().expect("2-byte slice")),
            codec: src[18],
            flags: src[19],
            payload_len: u32::from_be_bytes(src[20..24].try_into().expect("4-byte slice")),
        };
        header.validate()?;
        Ok(header)
    }
}

/// Plane 1 超低延迟 QUIC Datagram 线缆包：承载合并鼠标移动、相对游戏位移、Opus 音频与 RTT 探测。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DatagramPacket {
    MouseMove {
        seq: u32,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    },
    MouseRelative {
        seq: u32,
        dx: i16,
        dy: i16,
    },
    OpusAudio {
        seq: u32,
        timestamp_us: u64,
        channels: u8,
        frame_ms: u8,
        payload: Vec<u8>,
    },
    TelemetryPing {
        seq: u64,
        client_ts_us: u64,
    },
    TelemetryPong {
        seq: u64,
        client_ts_us: u64,
        host_rx_us: u64,
    },
    /// 控制端采集并推送至被控端的低延迟麦克风音频包（与 `OpusAudio` 共享紧凑帧头布局）。
    MicAudio {
        seq: u32,
        timestamp_us: u64,
        channels: u8,
        frame_ms: u8,
        payload: Vec<u8>,
    },
}

impl DatagramPacket {
    /// 将 Datagram 以定长紧凑大端二进制格式写入复用缓冲区，避免高频音频与鼠标移动产生额外分配。
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), ProtocolError> {
        out.clear();
        match self {
            Self::MouseMove {
                seq,
                display_id,
                x_norm,
                y_norm,
            } => {
                out.reserve(11);
                out.push(TAG_MOUSE_MOVE);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&display_id.to_be_bytes());
                out.extend_from_slice(&x_norm.to_be_bytes());
                out.extend_from_slice(&y_norm.to_be_bytes());
            }
            Self::MouseRelative { seq, dx, dy } => {
                out.reserve(9);
                out.push(TAG_MOUSE_RELATIVE);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&dx.to_be_bytes());
                out.extend_from_slice(&dy.to_be_bytes());
            }
            Self::OpusAudio {
                seq,
                timestamp_us,
                channels,
                frame_ms,
                payload,
            } => {
                if *channels == 0 || *channels > 8 {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "Opus 声道数必须在 1 到 8 之间".to_owned(),
                    });
                }
                if !matches!(*frame_ms, 5 | 10 | 20 | 40 | 60) {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "Opus 帧长仅支持 5/10/20/40/60ms".to_owned(),
                    });
                }
                let total_len = 17 + payload.len();
                if total_len > MAX_DATAGRAM_BYTES {
                    return Err(ProtocolError::PayloadTooLarge {
                        max: MAX_DATAGRAM_BYTES,
                        actual: total_len,
                    });
                }
                let payload_len =
                    u16::try_from(payload.len()).map_err(|_| ProtocolError::PayloadTooLarge {
                        max: MAX_DATAGRAM_BYTES,
                        actual: total_len,
                    })?;
                out.reserve(total_len);
                out.push(TAG_OPUS_AUDIO);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&timestamp_us.to_be_bytes());
                out.push(*channels);
                out.push(*frame_ms);
                out.extend_from_slice(&payload_len.to_be_bytes());
                out.extend_from_slice(payload);
            }
            Self::TelemetryPing { seq, client_ts_us } => {
                out.reserve(17);
                out.push(TAG_TELEMETRY_PING);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&client_ts_us.to_be_bytes());
            }
            Self::TelemetryPong {
                seq,
                client_ts_us,
                host_rx_us,
            } => {
                out.reserve(25);
                out.push(TAG_TELEMETRY_PONG);
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&client_ts_us.to_be_bytes());
                out.extend_from_slice(&host_rx_us.to_be_bytes());
            }
            Self::MicAudio {
                seq,
                timestamp_us,
                channels,
                frame_ms,
                payload,
            } => {
                encode_audio_datagram(
                    out,
                    TAG_MIC_AUDIO,
                    *seq,
                    *timestamp_us,
                    *channels,
                    *frame_ms,
                    payload,
                )?;
            }
        }
        Ok(())
    }

    /// 便捷编码为新字节向量，适用于测试与非极端热路径。
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut out = Vec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// 解析单个 QUIC Datagram 字节切片，严格校验包长、标签与音频负载边界。
    pub fn decode(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.is_empty() {
            return Err(ProtocolError::BufferTooShort {
                expected: 1,
                actual: 0,
            });
        }
        if bytes.len() > MAX_DATAGRAM_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                max: MAX_DATAGRAM_BYTES,
                actual: bytes.len(),
            });
        }
        match bytes[0] {
            TAG_MOUSE_MOVE => {
                require_exact_len(bytes, 11)?;
                Ok(Self::MouseMove {
                    seq: u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes")),
                    display_id: u16::from_be_bytes(bytes[5..7].try_into().expect("2 bytes")),
                    x_norm: u16::from_be_bytes(bytes[7..9].try_into().expect("2 bytes")),
                    y_norm: u16::from_be_bytes(bytes[9..11].try_into().expect("2 bytes")),
                })
            }
            TAG_MOUSE_RELATIVE => {
                require_exact_len(bytes, 9)?;
                Ok(Self::MouseRelative {
                    seq: u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes")),
                    dx: i16::from_be_bytes(bytes[5..7].try_into().expect("2 bytes")),
                    dy: i16::from_be_bytes(bytes[7..9].try_into().expect("2 bytes")),
                })
            }
            TAG_OPUS_AUDIO => {
                if bytes.len() < 17 {
                    return Err(ProtocolError::BufferTooShort {
                        expected: 17,
                        actual: bytes.len(),
                    });
                }
                let seq = u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes"));
                let timestamp_us = u64::from_be_bytes(bytes[5..13].try_into().expect("8 bytes"));
                let channels = bytes[13];
                let frame_ms = bytes[14];
                let payload_len =
                    u16::from_be_bytes(bytes[15..17].try_into().expect("2 bytes")) as usize;
                if channels == 0 || channels > 8 {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "Opus 声道数必须在 1 到 8 之间".to_owned(),
                    });
                }
                if !matches!(frame_ms, 5 | 10 | 20 | 40 | 60) {
                    return Err(ProtocolError::InvalidPayload {
                        reason: "Opus 帧长仅支持 5/10/20/40/60ms".to_owned(),
                    });
                }
                require_exact_len(bytes, 17 + payload_len)?;
                Ok(Self::OpusAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload: bytes[17..].to_vec(),
                })
            }
            TAG_TELEMETRY_PING => {
                require_exact_len(bytes, 17)?;
                Ok(Self::TelemetryPing {
                    seq: u64::from_be_bytes(bytes[1..9].try_into().expect("8 bytes")),
                    client_ts_us: u64::from_be_bytes(bytes[9..17].try_into().expect("8 bytes")),
                })
            }
            TAG_TELEMETRY_PONG => {
                require_exact_len(bytes, 25)?;
                Ok(Self::TelemetryPong {
                    seq: u64::from_be_bytes(bytes[1..9].try_into().expect("8 bytes")),
                    client_ts_us: u64::from_be_bytes(bytes[9..17].try_into().expect("8 bytes")),
                    host_rx_us: u64::from_be_bytes(bytes[17..25].try_into().expect("8 bytes")),
                })
            }
            TAG_MIC_AUDIO => {
                let (seq, timestamp_us, channels, frame_ms, payload) =
                    decode_audio_datagram(bytes)?;
                Ok(Self::MicAudio {
                    seq,
                    timestamp_us,
                    channels,
                    frame_ms,
                    payload,
                })
            }
            unknown => Err(ProtocolError::InvalidTag {
                kind: "datagram",
                tag: unknown,
            }),
        }
    }
}

/// 将系统音频或麦克风音频 Datagram 编码至复用缓冲，共享声道与帧长上限校验。
fn encode_audio_datagram(
    out: &mut Vec<u8>,
    tag: u8,
    seq: u32,
    timestamp_us: u64,
    channels: u8,
    frame_ms: u8,
    payload: &[u8],
) -> Result<(), ProtocolError> {
    if channels == 0 || channels > 8 {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频声道数必须在 1 到 8 之间".to_owned(),
        });
    }
    if !matches!(frame_ms, 5 | 10 | 20 | 40 | 60) {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频帧长仅支持 5/10/20/40/60ms".to_owned(),
        });
    }
    let total_len = 17 + payload.len();
    if total_len > MAX_DATAGRAM_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            max: MAX_DATAGRAM_BYTES,
            actual: total_len,
        });
    }
    let payload_len = u16::try_from(payload.len()).map_err(|_| ProtocolError::PayloadTooLarge {
        max: MAX_DATAGRAM_BYTES,
        actual: total_len,
    })?;
    out.reserve(total_len);
    out.push(tag);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&timestamp_us.to_be_bytes());
    out.push(channels);
    out.push(frame_ms);
    out.extend_from_slice(&payload_len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// 解码系统音频或麦克风音频 Datagram，严格校验头长、声道、帧长与载荷精确边界。
fn decode_audio_datagram(bytes: &[u8]) -> Result<(u32, u64, u8, u8, Vec<u8>), ProtocolError> {
    if bytes.len() < 17 {
        return Err(ProtocolError::BufferTooShort {
            expected: 17,
            actual: bytes.len(),
        });
    }
    let seq = u32::from_be_bytes(bytes[1..5].try_into().expect("4 bytes"));
    let timestamp_us = u64::from_be_bytes(bytes[5..13].try_into().expect("8 bytes"));
    let channels = bytes[13];
    let frame_ms = bytes[14];
    let payload_len = u16::from_be_bytes(bytes[15..17].try_into().expect("2 bytes")) as usize;
    if channels == 0 || channels > 8 {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频声道数必须在 1 到 8 之间".to_owned(),
        });
    }
    if !matches!(frame_ms, 5 | 10 | 20 | 40 | 60) {
        return Err(ProtocolError::InvalidPayload {
            reason: "音频帧长仅支持 5/10/20/40/60ms".to_owned(),
        });
    }
    require_exact_len(bytes, 17 + payload_len)?;
    Ok((seq, timestamp_us, channels, frame_ms, bytes[17..].to_vec()))
}

/// 强制校验定长 Datagram 精确长度，防止尾随垃圾字节隐藏协议错误。
fn require_exact_len(bytes: &[u8], expected: usize) -> Result<(), ProtocolError> {
    if bytes.len() < expected {
        return Err(ProtocolError::BufferTooShort {
            expected,
            actual: bytes.len(),
        });
    }
    if bytes.len() > expected {
        return Err(ProtocolError::InvalidPayload {
            reason: format!(
                "Datagram 包含多余尾随字节：期望 {expected}，实际 {}",
                bytes.len()
            ),
        });
    }
    Ok(())
}
