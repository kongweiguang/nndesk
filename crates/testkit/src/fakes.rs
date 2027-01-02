//! 跨 crate 可复用的轻量确定性媒体与设备测试替身（`Fake*` 构建器）。
//!
//! 设计原因：全仓历史测试中存在 70+ `impl ScreenCapturer`、48+ `impl InputInjector`、
//! 38+ `impl VideoEncoder`、22+ `impl VirtualDisplayPort` 手抄 Mock。
//! `nndesk-testkit` 位于 Layer 0（不依赖 `nndesk-session-core` 或任何平台/媒体运行时），
//! 此处提供零外部依赖的确定性状态录制与剧本回放构建器，供上层集成测试以 3 行薄适配器复用。
//!
//! @author kongweiguang

use std::collections::VecDeque;

use nndesk_proto::{DisplayDescriptor, ReliableInputEvent, VideoCodecKind};

/// 确定性屏幕采集替身：按脚本队列吐出尺寸与帧序号，并记录采集/切屏/重配调用次数。
#[derive(Clone, Debug, Default)]
pub struct FakeCapturer {
    pub width: u32,
    pub height: u32,
    pub display_id: u16,
    pub frames_scripted: VecDeque<Vec<u8>>,
    pub capture_calls: u64,
    pub switch_history: Vec<u16>,
    pub fail_next: Option<String>,
}

impl FakeCapturer {
    /// 创建指定分辨率与屏幕编号的采集替身。
    pub fn new(display_id: u16, width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            display_id,
            frames_scripted: VecDeque::new(),
            capture_calls: 0,
            switch_history: Vec::new(),
            fail_next: None,
        }
    }

    /// 预置一帧待返回的模拟像素载荷。
    pub fn push_frame(mut self, bytes: Vec<u8>) -> Self {
        self.frames_scripted.push_back(bytes);
        self
    }

    /// 注入下一次采集错误，模拟 DXGI/SCK 瞬态失焦或权限丢失。
    pub fn with_next_error(mut self, reason: impl Into<String>) -> Self {
        self.fail_next = Some(reason.into());
        self
    }

    /// 模拟拉取一帧，遵循错误注入与脚本队列。
    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, String> {
        self.capture_calls = self.capture_calls.saturating_add(1);
        if let Some(err) = self.fail_next.take() {
            return Err(err);
        }
        Ok(self.frames_scripted.pop_front())
    }

    /// 记录目标显示器切换历史。
    pub fn switch_display(&mut self, display_id: u16) {
        self.display_id = display_id;
        self.switch_history.push(display_id);
    }
}

/// 确定性视频编码器替身：跟踪关键帧请求、目标码率与输出帧序号。
#[derive(Clone, Debug)]
pub struct FakeEncoder {
    pub codec: VideoCodecKind,
    pub bitrate_kbps: u32,
    pub fps: u16,
    pub keyframe_requests: u64,
    pub encoded_frames: u64,
    pub force_next_idr: bool,
    pub encoded_payload: Vec<u8>,
}

impl Default for FakeEncoder {
    fn default() -> Self {
        Self::new(VideoCodecKind::H264, 6_000, 60)
    }
}

impl FakeEncoder {
    /// 构造指定编解码器与码率/帧率基线的编码器替身。
    pub fn new(codec: VideoCodecKind, bitrate_kbps: u32, fps: u16) -> Self {
        Self {
            codec,
            bitrate_kbps,
            fps,
            keyframe_requests: 0,
            encoded_frames: 0,
            force_next_idr: false,
            encoded_payload: vec![0x00, 0x00, 0x00, 0x01, 0x65],
        }
    }

    /// 请求下一帧强制输出 IDR。
    pub fn request_keyframe(&mut self) {
        self.keyframe_requests = self.keyframe_requests.saturating_add(1);
        self.force_next_idr = true;
    }

    /// 更新编码器目标码率与帧率。
    pub fn reconfigure(&mut self, bitrate_kbps: u32, fps: u16) {
        self.bitrate_kbps = bitrate_kbps;
        self.fps = fps;
    }

    /// 模拟编码一帧并返回 `(is_keyframe, payload)`。
    pub fn encode(&mut self) -> (bool, Vec<u8>) {
        let is_idr = self.force_next_idr || self.encoded_frames == 0;
        self.force_next_idr = false;
        self.encoded_frames = self.encoded_frames.saturating_add(1);
        (is_idr, self.encoded_payload.clone())
    }
}

/// 确定性视频解码器替身：统计送解帧数、关键帧数与重置次数。
#[derive(Clone, Debug, Default)]
pub struct FakeDecoder {
    pub decoded_frames: u64,
    pub keyframes_seen: u64,
    pub resets: u64,
    pub last_payload_len: usize,
    pub fail_non_keyframe: bool,
}

impl FakeDecoder {
    /// 创建默认解码器替身。
    pub fn new() -> Self {
        Self::default()
    }

    /// 配置在非关键帧到达时模拟解码错误，用于测试恢复门禁。
    pub fn with_fail_non_keyframe(mut self, fail: bool) -> Self {
        self.fail_non_keyframe = fail;
        self
    }

    /// 模拟送入一帧码流。
    pub fn decode(&mut self, payload: &[u8], is_keyframe: bool) -> Result<(), &'static str> {
        if self.fail_non_keyframe && !is_keyframe {
            return Err("fake decoder requires keyframe");
        }
        self.decoded_frames = self.decoded_frames.saturating_add(1);
        if is_keyframe {
            self.keyframes_seen = self.keyframes_seen.saturating_add(1);
        }
        self.last_payload_len = payload.len();
        Ok(())
    }

    /// 模拟解码器状态清空。
    pub fn reset(&mut self) {
        self.resets = self.resets.saturating_add(1);
    }
}

/// 确定性输入注入替身：完整记录可靠事件与相对/绝对鼠标移动。
#[derive(Clone, Debug, Default)]
pub struct FakeInputInjector {
    pub reliable_events: Vec<ReliableInputEvent>,
    pub mouse_moves: Vec<(u16, u16, u16)>,
    pub relative_moves: Vec<(i16, i16)>,
    pub released_all_count: u64,
}

impl FakeInputInjector {
    /// 创建空的输入记录替身。
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一条可靠键盘/鼠标事件。
    pub fn inject_reliable(&mut self, event: ReliableInputEvent) {
        self.reliable_events.push(event);
    }

    /// 记录一次绝对坐标鼠标移动。
    pub fn inject_mouse_abs(&mut self, display_id: u16, x_norm: u16, y_norm: u16) {
        self.mouse_moves.push((display_id, x_norm, y_norm));
    }

    /// 记录一次游戏相对位移。
    pub fn inject_mouse_rel(&mut self, dx: i16, dy: i16) {
        self.relative_moves.push((dx, dy));
    }

    /// 模拟失焦/断链时释放全部持键。
    pub fn release_all(&mut self) {
        self.released_all_count = self.released_all_count.saturating_add(1);
    }
}

/// 确定性虚拟显示器替身：支持挂载、改分辨率、拔除与全量拓扑快照查询。
#[derive(Clone, Debug, Default)]
pub struct FakeVirtualDisplay {
    pub attached: Vec<DisplayDescriptor>,
    pub next_id: u16,
    pub detach_count: u64,
}

impl FakeVirtualDisplay {
    /// 创建起点 ID 为 `100` 的虚拟屏替身，避免与物理主屏 `0/1` 冲突。
    pub fn new() -> Self {
        Self {
            attached: Vec::new(),
            next_id: 100,
            detach_count: 0,
        }
    }

    /// 挂载一块模拟虚拟显示器并返回分配的 `DisplayDescriptor`。
    pub fn attach(&mut self, width: u32, height: u32, refresh_hz: u16) -> DisplayDescriptor {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let desc = DisplayDescriptor {
            id,
            name: format!("FakeVDD-{id}"),
            model_name: None,
            width,
            height,
            x: 0,
            y: 0,
            refresh_hz,
            is_primary: false,
            scale_percent: 100,
            dpi_scale_percent: 100,
            is_virtual: true,
        };
        self.attached.push(desc.clone());
        desc
    }

    /// 拔除指定编号的虚拟显示器。
    pub fn detach(&mut self, display_id: u16) -> bool {
        let before = self.attached.len();
        self.attached.retain(|d| d.id != display_id);
        let removed = self.attached.len() != before;
        if removed {
            self.detach_count = self.detach_count.saturating_add(1);
        }
        removed
    }

    /// 清空全部已挂载虚拟显示器。
    pub fn restore_all(&mut self) -> usize {
        let count = self.attached.len();
        self.detach_count = self.detach_count.saturating_add(count as u64);
        self.attached.clear();
        count
    }
}
