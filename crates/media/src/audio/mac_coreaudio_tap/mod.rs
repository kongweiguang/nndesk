//! macOS 14.2+ CoreAudio Process Tap 系统级音频采集器：
//! 通过 `CATapDescription` + `AudioHardwareCreateProcessTap` + 私有聚合设备 + 实时 IOProc 回调
//! 捕获全系统输出音频；IOProc 严格零锁、零堆分配、零 ObjC 调用，经单生产单消费（SPSC）
//! 无锁环形缓冲与 C `dispatch_semaphore` 向采集线程低延迟交付；低于 macOS 14.2 时诚实返回不可用。
//!
//! @author kongweiguang

pub use crate::audio::ring_buffer::{LockFreeAudioRingBuffer, SpscConsumer, SpscProducer};

/// CoreAudio Process Tap 最低系统版本要求（macOS 14.2）。
pub const COREAUDIO_TAP_MIN_VERSION: (u32, u32) = (14, 2);

/// 解析 `kern.osproductversion` 字符串（如 `"14.2.1"`、`"15.3"`）为 `(major, minor)`。
pub fn parse_macos_product_version(version_str: &str) -> Option<(u32, u32)> {
    let trimmed = version_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    Some((major, minor))
}

/// 判断给定 macOS `(major, minor)` 版本是否满足 CoreAudio Process Tap（14.2+）要求。
pub const fn supports_coreaudio_process_tap(major: u32, minor: u32) -> bool {
    major > COREAUDIO_TAP_MIN_VERSION.0
        || (major == COREAUDIO_TAP_MIN_VERSION.0 && minor >= COREAUDIO_TAP_MIN_VERSION.1)
}

/// CoreAudio LinearPCM 格式标识 `'lpcm'`。
pub const MAC_LINEAR_PCM_FORMAT_ID: u32 = u32::from_be_bytes(*b"lpcm");
/// `kAudioFormatFlagIsFloat`。
pub const MAC_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
/// `kAudioFormatFlagIsBigEndian`。
pub const MAC_FORMAT_FLAG_IS_BIG_ENDIAN: u32 = 1 << 1;
/// `kAudioFormatFlagIsNonInterleaved`。
pub const MAC_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;
/// 单个 Process Tap 允许的最大声道数（覆盖 7.1）。
pub const MAC_MAX_TAP_CHANNELS: usize = 8;

/// CoreAudio `AudioStreamBasicDescription` 的跨平台纯数据镜像（用于全平台确定性校验测试）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MacCoreAudioStreamFormat {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
}

/// 严格校验 CoreAudio ASBD：必须为小端 Float32 LinearPCM、采样率与声道数合法、
/// 且每帧字节数与声道布局一致；返回 `(采样率, 声道数)`。
pub fn validate_coreaudio_stream_format(
    fmt: &MacCoreAudioStreamFormat,
) -> Result<(u32, usize), String> {
    if fmt.format_id != MAC_LINEAR_PCM_FORMAT_ID {
        return Err(format!(
            "CoreAudio 流格式非 LinearPCM（format_id=0x{:08x}）",
            fmt.format_id
        ));
    }
    if fmt.format_flags & MAC_FORMAT_FLAG_IS_FLOAT == 0 {
        return Err("CoreAudio 流格式非 Float32（缺少 IsFloat 标志）".to_owned());
    }
    if fmt.format_flags & MAC_FORMAT_FLAG_IS_BIG_ENDIAN != 0 {
        return Err("CoreAudio 流格式为大端浮点，当前采集端仅支持小端 Float32".to_owned());
    }
    if !fmt.sample_rate.is_finite() || !(8_000.0..=384_000.0).contains(&fmt.sample_rate) {
        return Err(format!("CoreAudio 采样率非法：{}", fmt.sample_rate));
    }
    let channels = fmt.channels_per_frame as usize;
    if channels == 0 || channels > MAC_MAX_TAP_CHANNELS {
        return Err(format!("CoreAudio 声道数非法：{channels}"));
    }
    if fmt.bits_per_channel != 32 {
        return Err(format!(
            "CoreAudio 位深必须为 32-bit Float，实际 {} bit",
            fmt.bits_per_channel
        ));
    }
    let non_interleaved = fmt.format_flags & MAC_FORMAT_FLAG_IS_NON_INTERLEAVED != 0;
    let expected_bytes_per_frame = if non_interleaved {
        4u32
    } else {
        (channels * 4) as u32
    };
    if fmt.bytes_per_frame != expected_bytes_per_frame {
        return Err(format!(
            "CoreAudio bytes_per_frame={} 与 {} 声道布局不匹配（期望 {}）",
            fmt.bytes_per_frame, channels, expected_bytes_per_frame
        ));
    }
    if fmt.frames_per_packet > 0
        && fmt.bytes_per_packet > 0
        && fmt.bytes_per_packet != fmt.frames_per_packet * fmt.bytes_per_frame
    {
        return Err(format!(
            "CoreAudio bytes_per_packet={} 与 frames_per_packet={} × bytes_per_frame={} 不一致",
            fmt.bytes_per_packet, fmt.frames_per_packet, fmt.bytes_per_frame
        ));
    }
    Ok((fmt.sample_rate.round() as u32, channels))
}

/// CoreAudio `AudioBuffer` 描述符的纯数据镜像（用于跨平台校验测试与回调期栈上校验）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacAudioBufferDescriptor {
    pub number_channels: u32,
    pub data_byte_size: u32,
    pub is_null: bool,
}

/// 经校验的 `AudioBufferList` 布局：单缓冲交错或多缓冲平面，均携带完整帧数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacAudioBufferLayout {
    Interleaved { frames: usize },
    Planar { frames: usize },
}

/// CoreAudio 缓冲校验错误。所有变体均为紧凑 `Copy`，实时 IOProc 拒绝畸形缓冲时不分配 String。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacAudioBufferError {
    EmptyList,
    InvalidExpectedChannels(usize),
    NullInterleaved,
    InterleavedChannelMismatch {
        actual: u32,
        expected: usize,
    },
    InterleavedPartialFrame {
        bytes: u32,
        frame_bytes: usize,
    },
    EmptyInterleaved,
    PlaneCountMismatch {
        actual: usize,
        expected: usize,
    },
    NullPlane {
        index: usize,
    },
    PlaneChannelMismatch {
        index: usize,
        actual: u32,
    },
    PlanePartialFrame {
        index: usize,
        bytes: u32,
    },
    EmptyPlane {
        index: usize,
    },
    PlaneFrameMismatch {
        index: usize,
        actual: usize,
        expected: usize,
    },
}

impl std::fmt::Display for MacAudioBufferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyList => write!(f, "AudioBufferList 不含任何缓冲"),
            Self::InvalidExpectedChannels(ch) => write!(f, "期望声道数非法：{ch}"),
            Self::NullInterleaved => write!(f, "交错 AudioBuffer 数据指针为空"),
            Self::InterleavedChannelMismatch { actual, expected } => write!(
                f,
                "交错 AudioBuffer 声道数 {actual} 与期望 {expected} 不一致"
            ),
            Self::InterleavedPartialFrame { bytes, frame_bytes } => write!(
                f,
                "交错 AudioBuffer 字节数 {bytes} 不是完整帧（{frame_bytes} B）整数倍"
            ),
            Self::EmptyInterleaved => write!(f, "交错 AudioBuffer 为空缓冲"),
            Self::PlaneCountMismatch { actual, expected } => write!(
                f,
                "平面 AudioBuffer 数量 {actual} 与期望声道数 {expected} 不一致，禁止压缩拼接缺失声道"
            ),
            Self::NullPlane { index } => write!(f, "平面 AudioBuffer[{index}] 数据指针为空"),
            Self::PlaneChannelMismatch { index, actual } => {
                write!(f, "平面 AudioBuffer[{index}] 声道数必须为 1，实际 {actual}")
            }
            Self::PlanePartialFrame { index, bytes } => write!(
                f,
                "平面 AudioBuffer[{index}] 字节数 {bytes} 不是 f32 整数倍"
            ),
            Self::EmptyPlane { index } => write!(f, "平面 AudioBuffer[{index}] 为空缓冲"),
            Self::PlaneFrameMismatch {
                index,
                actual,
                expected,
            } => write!(
                f,
                "平面 AudioBuffer[{index}] 帧数 {actual} 与其它声道帧数 {expected} 不一致"
            ),
        }
    }
}

impl std::error::Error for MacAudioBufferError {}

/// 严格校验 `AudioBufferList` 中每个缓冲的声道数与字节大小：
/// 任何缺声道、空指针、非完整帧字节或平面帧数不一致都直接拒绝，绝不静默压缩掉缺失声道。
/// 错误值不持有堆内存，因此同一校验可安全用于实时 IOProc。
pub fn validate_audio_buffer_list(
    buffers: &[MacAudioBufferDescriptor],
    expected_channels: usize,
) -> Result<MacAudioBufferLayout, MacAudioBufferError> {
    if buffers.is_empty() {
        return Err(MacAudioBufferError::EmptyList);
    }
    if expected_channels == 0 || expected_channels > MAC_MAX_TAP_CHANNELS {
        return Err(MacAudioBufferError::InvalidExpectedChannels(
            expected_channels,
        ));
    }
    if buffers.len() == 1 {
        let buf = buffers[0];
        if buf.is_null {
            return Err(MacAudioBufferError::NullInterleaved);
        }
        if buf.number_channels as usize != expected_channels {
            return Err(MacAudioBufferError::InterleavedChannelMismatch {
                actual: buf.number_channels,
                expected: expected_channels,
            });
        }
        let frame_bytes = expected_channels * std::mem::size_of::<f32>();
        if !(buf.data_byte_size as usize).is_multiple_of(frame_bytes) {
            return Err(MacAudioBufferError::InterleavedPartialFrame {
                bytes: buf.data_byte_size,
                frame_bytes,
            });
        }
        let frames = buf.data_byte_size as usize / frame_bytes;
        if frames == 0 {
            return Err(MacAudioBufferError::EmptyInterleaved);
        }
        return Ok(MacAudioBufferLayout::Interleaved { frames });
    }

    if buffers.len() != expected_channels {
        return Err(MacAudioBufferError::PlaneCountMismatch {
            actual: buffers.len(),
            expected: expected_channels,
        });
    }
    let mut expected_frames: Option<usize> = None;
    for (idx, buf) in buffers.iter().enumerate() {
        if buf.is_null {
            return Err(MacAudioBufferError::NullPlane { index: idx });
        }
        if buf.number_channels != 1 {
            return Err(MacAudioBufferError::PlaneChannelMismatch {
                index: idx,
                actual: buf.number_channels,
            });
        }
        if !(buf.data_byte_size as usize).is_multiple_of(std::mem::size_of::<f32>()) {
            return Err(MacAudioBufferError::PlanePartialFrame {
                index: idx,
                bytes: buf.data_byte_size,
            });
        }
        let frames = buf.data_byte_size as usize / std::mem::size_of::<f32>();
        if frames == 0 {
            return Err(MacAudioBufferError::EmptyPlane { index: idx });
        }
        match expected_frames {
            None => expected_frames = Some(frames),
            Some(prev) if prev != frames => {
                return Err(MacAudioBufferError::PlaneFrameMismatch {
                    index: idx,
                    actual: frames,
                    expected: prev,
                });
            }
            Some(_) => {}
        }
    }
    Ok(MacAudioBufferLayout::Planar {
        frames: expected_frames.unwrap_or(0),
    })
}

/// 单调采样时钟时间戳发生器：按已发射采样帧数线性推进，彻底消除网络/调度唤醒抖动导致的突发墙钟时间戳。
#[derive(Clone, Copy, Debug)]
pub struct SampleClockTimestamp {
    epoch_us: u64,
    emitted_frames: u64,
    sample_rate: u32,
    last_timestamp_us: u64,
}

impl SampleClockTimestamp {
    /// 创建指定起始 epoch 与采样率的单调采样时钟。
    pub fn new(epoch_us: u64, sample_rate: u32) -> Self {
        Self {
            epoch_us,
            emitted_frames: 0,
            sample_rate: sample_rate.max(1),
            last_timestamp_us: epoch_us,
        }
    }

    /// 计算并推进下一段 `frames` 每声道帧对应的时间戳（微秒），保证严格单调不回退。
    pub fn next_timestamp(&mut self, frames: u64) -> u64 {
        let delta_us = self.emitted_frames.saturating_mul(1_000_000) / u64::from(self.sample_rate);
        let timestamp = self
            .epoch_us
            .saturating_add(delta_us)
            .max(self.last_timestamp_us);
        self.last_timestamp_us = timestamp;
        self.emitted_frames = self.emitted_frames.saturating_add(frames);
        timestamp
    }

    /// 不连续/重启后以当前墙钟重新锚定 epoch，同时保证新时间戳严格大于此前最后时间戳。
    pub fn resync(&mut self, now_us: u64) {
        let epoch = now_us.max(self.last_timestamp_us.saturating_add(1));
        self.epoch_us = epoch;
        self.emitted_frames = 0;
        self.last_timestamp_us = epoch;
    }

    /// 返回当前单调时钟 epoch（微秒）。
    pub const fn epoch_us(&self) -> u64 {
        self.epoch_us
    }

    /// 返回已发射的每声道采样帧数。
    pub const fn emitted_frames(&self) -> u64 {
        self.emitted_frames
    }
}

/// 将多路非交错（Planar）浮点声道切片零堆分配地交织写入无锁 SPSC 环形缓冲：
/// 用于 CoreAudio Process Tap 聚合设备返回 `number_buffers >= 2` 平面缓冲时避免丢右声道或变调；
/// 仅按完整帧原子提交，环形缓冲空间不足时立即停止并返回实际写入样本数（调用方据此标记不连续）。
pub fn push_planar_audio_to_ring(ring: &mut SpscProducer, planes: &[&[f32]]) -> usize {
    let channel_count = planes.len();
    if channel_count == 0 {
        return 0;
    }
    if channel_count == 1 {
        return ring.push_slice_frames(planes[0], 1);
    }
    let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
    if frames == 0 {
        return 0;
    }

    const STACK_SAMPLES: usize = 512;
    let frames_per_chunk = (STACK_SAMPLES / channel_count).max(1);
    let mut stack_buf = [0.0f32; STACK_SAMPLES];
    let mut written_total = 0usize;
    let mut frame_offset = 0usize;

    while frame_offset < frames {
        let batch_frames = (frames - frame_offset).min(frames_per_chunk);
        let mut cursor = 0usize;
        for f in 0..batch_frames {
            for plane in planes {
                stack_buf[cursor] = plane[frame_offset + f];
                cursor += 1;
            }
        }
        let written = ring.push_slice_frames(&stack_buf[..cursor], channel_count);
        written_total += written;
        if written < cursor {
            // 环形缓冲已满：保留已提交的完整帧，立即停止避免写入半帧/错位声道。
            break;
        }
        frame_offset += batch_frames;
    }
    written_total
}

#[cfg(target_os = "macos")]
mod platform;

#[cfg(target_os = "macos")]
pub use platform::{MacCoreAudioTapCapturer, is_coreaudio_tap_available};
