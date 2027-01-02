//! 纯 Rust SPA POD 8 字节对齐构造与解析子模块（免 `libclang` / SPA C 头文件依赖）。
//!
//! 拆离自 `linux_pipewire_dl.rs` 以独立承载视频格式协商编解码逻辑。
//!
//! @author kongweiguang

use super::ffi::{
    SPA_CHOICE_ENUM, SPA_CHOICE_RANGE, SPA_FORMAT_MEDIA_SUBTYPE, SPA_FORMAT_MEDIA_TYPE,
    SPA_FORMAT_VIDEO_FORMAT, SPA_FORMAT_VIDEO_FRAMERATE, SPA_FORMAT_VIDEO_MAX_FRAMERATE,
    SPA_FORMAT_VIDEO_SIZE, SPA_MEDIA_SUBTYPE_RAW, SPA_MEDIA_TYPE_VIDEO, SPA_PARAM_BUFFERS,
    SPA_PARAM_BUFFERS_DATA_TYPE, SPA_PARAM_ENUM_FORMAT, SPA_TYPE_CHOICE, SPA_TYPE_FRACTION,
    SPA_TYPE_ID, SPA_TYPE_INT, SPA_TYPE_OBJECT, SPA_TYPE_OBJECT_FORMAT,
    SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_TYPE_RECTANGLE, SPA_VIDEO_FORMAT_BGRA,
    SPA_VIDEO_FORMAT_BGRX, SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_RGBX, SpaPod,
};

/// 解析后的 SPA Raw Video 格式摘要。
pub(super) struct ParsedSpaVideoFormat {
    pub(super) format: u32,
    pub(super) width: u32,
    pub(super) height: u32,
}

/// 8 字节对齐的 SPA POD 二进制写入器。
struct SpaPodBuilder {
    buf: Vec<u8>,
}

impl SpaPodBuilder {
    /// 创建预分配容量的 SPA POD 写入器。
    fn new(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// 写入 `u32`（主机端序，与 PipeWire 本地 IPC ABI 一致）。
    fn push_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }

    /// 写入 `i32`。
    fn push_i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_ne_bytes());
    }

    /// 补零填充至 8 字节边界（SPA POD 协议强制要求）。
    fn pad8(&mut self) {
        while !self.buf.len().is_multiple_of(8) {
            self.buf.push(0);
        }
    }

    /// 开启一个 SPA Object 帧并返回头部偏移供 `end_object` 回填尺寸。
    fn begin_object(&mut self, object_type: u32, object_id: u32) -> usize {
        let pos = self.buf.len();
        self.push_u32(0); // size placeholder
        self.push_u32(SPA_TYPE_OBJECT);
        self.push_u32(object_type);
        self.push_u32(object_id);
        pos
    }

    /// 回填 SPA Object 有效载荷字节数并执行 8 字节对齐。
    fn end_object(&mut self, start_pos: usize) {
        let body_size = (self.buf.len() - start_pos - 8) as u32;
        self.buf[start_pos..start_pos + 4].copy_from_slice(&body_size.to_ne_bytes());
        self.pad8();
    }

    /// 追加单个 `Id` 属性。
    fn add_prop_id(&mut self, key: u32, id: u32) {
        self.push_u32(key);
        self.push_u32(0); // flags
        self.push_u32(4); // pod.size
        self.push_u32(SPA_TYPE_ID);
        self.push_u32(id);
        self.pad8();
    }

    /// 追加单个 `Int` 属性。
    fn add_prop_int(&mut self, key: u32, value: i32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(4);
        self.push_u32(SPA_TYPE_INT);
        self.push_i32(value);
        self.pad8();
    }

    /// 追加 `Id` 枚举选择属性（首个元素作为首选默认值）。
    fn add_prop_choice_enum_ids(&mut self, key: u32, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        self.push_u32(key);
        self.push_u32(0);
        // Choice body = type(4) + flags(4) + child_pod(8) + (1 default + ids.len()) * 4
        let count = 1 + ids.len();
        let choice_body_size = 16 + (count * 4) as u32;
        self.push_u32(choice_body_size);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_ENUM);
        self.push_u32(0);
        self.push_u32(4); // child.size
        self.push_u32(SPA_TYPE_ID);
        self.push_u32(ids[0]); // default
        for &id in ids {
            self.push_u32(id);
        }
        self.pad8();
    }

    /// 追加 `Rectangle` 范围选择属性 `[default, min, max]`。
    fn add_prop_choice_range_rect(
        &mut self,
        key: u32,
        default_size: (u32, u32),
        min_size: (u32, u32),
        max_size: (u32, u32),
    ) {
        self.push_u32(key);
        self.push_u32(0);
        // 16 + 3 * 8 = 40
        self.push_u32(40);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8); // child.size
        self.push_u32(SPA_TYPE_RECTANGLE);
        for (w, h) in [default_size, min_size, max_size] {
            self.push_u32(w);
            self.push_u32(h);
        }
        self.pad8();
    }

    /// 追加单个 `Fraction` 属性。
    fn add_prop_fraction(&mut self, key: u32, num: u32, denom: u32) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_FRACTION);
        self.push_u32(num);
        self.push_u32(denom);
        self.pad8();
    }

    /// 追加 `Fraction` 范围选择属性 `[default, min, max]`。
    fn add_prop_choice_range_fraction(
        &mut self,
        key: u32,
        default_fps: (u32, u32),
        min_fps: (u32, u32),
        max_fps: (u32, u32),
    ) {
        self.push_u32(key);
        self.push_u32(0);
        self.push_u32(40);
        self.push_u32(SPA_TYPE_CHOICE);
        self.push_u32(SPA_CHOICE_RANGE);
        self.push_u32(0);
        self.push_u32(8);
        self.push_u32(SPA_TYPE_FRACTION);
        for (n, d) in [default_fps, min_fps, max_fps] {
            self.push_u32(n);
            self.push_u32(d);
        }
        self.pad8();
    }

    /// 返回严格 8 字节对齐的 POD 字数组，避免 `*const u8 -> *const SpaPod` 对齐告警。
    fn finish(mut self) -> Vec<u64> {
        self.pad8();
        let mut words = Vec::with_capacity(self.buf.len() / 8);
        for chunk in self.buf.as_chunks::<8>().0 {
            words.push(u64::from_ne_bytes(*chunk));
        }
        words
    }
}

/// 构造 `SPA_PARAM_EnumFormat` 视频协商 POD，优先请求 `BGRA`/`BGRx` 并兼容 `RGBA`/`RGBx`。
pub(super) fn build_enum_video_format_pod(
    preferred_w: u32,
    preferred_h: u32,
    target_fps: u32,
) -> Vec<u64> {
    let mut b = SpaPodBuilder::new(512);
    let obj = b.begin_object(SPA_TYPE_OBJECT_FORMAT, SPA_PARAM_ENUM_FORMAT);
    b.add_prop_id(SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    b.add_prop_id(SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    b.add_prop_choice_enum_ids(
        SPA_FORMAT_VIDEO_FORMAT,
        &[
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_RGBA,
            SPA_VIDEO_FORMAT_RGBX,
        ],
    );
    b.add_prop_choice_range_rect(
        SPA_FORMAT_VIDEO_SIZE,
        (preferred_w, preferred_h),
        (1, 1),
        (8192, 4320),
    );
    b.add_prop_fraction(SPA_FORMAT_VIDEO_FRAMERATE, 0, 1);
    b.add_prop_choice_range_fraction(
        SPA_FORMAT_VIDEO_MAX_FRAMERATE,
        (target_fps.max(1), 1),
        (0, 1),
        (240, 1),
    );
    b.end_object(obj);
    b.finish()
}

/// 构造 `SPA_PARAM_Buffers` 确认 POD，向 PipeWire 声明接受 `MemPtr | MemFd` 共享内存帧。
pub(super) fn build_param_buffers_pod(data_type_mask: u32) -> Vec<u64> {
    let mut b = SpaPodBuilder::new(128);
    let obj = b.begin_object(SPA_TYPE_OBJECT_PARAM_BUFFERS, SPA_PARAM_BUFFERS);
    b.add_prop_int(SPA_PARAM_BUFFERS_DATA_TYPE, data_type_mask as i32);
    b.end_object(obj);
    b.finish()
}

/// 解析 PipeWire 下发的 `SPA_PARAM_Format` POD，提取 Raw Video 像素格式与分辨率。
pub(super) unsafe fn parse_video_format_pod(pod: *const SpaPod) -> Option<ParsedSpaVideoFormat> {
    // SAFETY: 由调用方保证 `pod` 为 PipeWire 传入的有效 SPA POD 指针。
    let header = unsafe { &*pod };
    if header.pod_type != SPA_TYPE_OBJECT || header.size < 8 {
        return None;
    }
    let total_bytes = 8usize.checked_add(header.size as usize)?;
    let bytes = unsafe { std::slice::from_raw_parts(pod.cast::<u8>(), total_bytes) };

    let mut media_type = 0u32;
    let mut media_subtype = 0u32;
    let mut video_format = 0u32;
    let mut width = 0u32;
    let mut height = 0u32;

    // Object body starts at offset 8: object_type(4) + object_id(4), props start at 16.
    let mut offset = 16usize;
    while offset + 16 <= bytes.len() {
        let key = read_ne_u32(bytes, offset)?;
        let val_size = read_ne_u32(bytes, offset + 8)? as usize;
        let val_type = read_ne_u32(bytes, offset + 12)?;
        let val_start = offset + 16;
        let val_end = val_start.checked_add(val_size)?;
        if val_end > bytes.len() {
            break;
        }
        match (key, val_type) {
            (SPA_FORMAT_MEDIA_TYPE, SPA_TYPE_ID) if val_size >= 4 => {
                media_type = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_MEDIA_SUBTYPE, SPA_TYPE_ID) if val_size >= 4 => {
                media_subtype = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_VIDEO_FORMAT, SPA_TYPE_ID) if val_size >= 4 => {
                video_format = read_ne_u32(bytes, val_start)?;
            }
            (SPA_FORMAT_VIDEO_SIZE, SPA_TYPE_RECTANGLE) if val_size >= 8 => {
                width = read_ne_u32(bytes, val_start)?;
                height = read_ne_u32(bytes, val_start + 4)?;
            }
            _ => {}
        }
        // 属性总长度为 16 + val_size，并按 SPA POD 规则向上对齐至 8 字节边界。
        let step = (16 + val_size + 7) & !7;
        offset = offset.checked_add(step)?;
    }

    if media_type != SPA_MEDIA_TYPE_VIDEO
        || media_subtype != SPA_MEDIA_SUBTYPE_RAW
        || width == 0
        || height == 0
    {
        return None;
    }

    Some(ParsedSpaVideoFormat {
        format: video_format,
        width,
        height,
    })
}

/// 从字节切片按主机端序安全读取 `u32`。
fn read_ne_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]]))
}
