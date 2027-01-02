//! 音视频采集、编解码、输入注入与虚拟显示器出站端口 Trait 契约。
//!
//! @author kongweiguang

use nndesk_proto::{AudioDeviceBrief, CursorCaptureMode, ReliableInputEvent, VideoCodecKind};

use super::{
    AudioFrame, CaptureOutcome, CapturedFrame, CursorInfo, DecodedFrame, DisplayInfo, EncodedFrame,
    EncodedPacketMeta, EncoderConfig, H264ProfileHint, VirtualDisplayHandle, VirtualDisplaySpec,
};
use crate::error::AppError;

/// 屏幕采集端口（DXGI Desktop Duplication / ScreenCaptureKit / PipeWire / X11 等实现）。
pub trait ScreenCapturer: Send {
    /// 枚举当前主机所有物理与虚拟显示器。
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError>;

    /// 切换目标采集显示器，热切换后下一帧应触发 IDR 同步。
    fn select_display(&mut self, display_id: u16) -> Result<(), AppError>;

    /// 按 `(display_id, device_name)` 精确切换显示器；未重写的适配器退化为 `select_display`。
    fn select_display_for_device(
        &mut self,
        display_id: u16,
        _device_name: &str,
    ) -> Result<(), AppError> {
        self.select_display(display_id)
    }

    /// 非阻塞或带短超时抓取下一帧；无画面变化返回 `Ok(CaptureOutcome::Unchanged)`。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<CaptureOutcome, AppError>;

    /// 拉取在 `Unchanged` 仅光标变化周期中缓存的最新光标形状更新。
    fn take_pending_cursor(&mut self) -> Option<CursorInfo> {
        None
    }

    /// 返回当前采集器实际生效的后端短标签（如 `"DXGI"` / `"GDI"` / `"SCK"`），供诊断与遥测诚实上报。
    fn backend_label(&self) -> Option<&'static str> {
        None
    }

    /// 返回当前采集器实际绑定的显示器设备名（如 Windows 的 `\\.\DISPLAY1`），供切屏确认核对真实身份。
    fn active_display_device_name(&self) -> Option<&str> {
        None
    }

    /// 返回当前采集器实际选中的显示器 ID；未重写的适配器返回 `None`，由调用方沿用既有跟踪值。
    fn selected_display_id(&self) -> Option<u16> {
        None
    }

    /// 返回采集器实际光标形态；旧适配器默认保守为无可靠元数据的 `Excluded`。
    fn cursor_capture_mode(&self) -> CursorCaptureMode {
        CursorCaptureMode::Excluded
    }

    /// 尝试热切换光标采集形态并返回真实值；旧适配器默认拒绝改变且不报错。
    fn set_cursor_capture_mode(
        &mut self,
        _mode: CursorCaptureMode,
    ) -> Result<CursorCaptureMode, AppError> {
        Ok(self.cursor_capture_mode())
    }

    /// 临时暂停采集租约（如 Windows DXGI 释放 `IDXGIOutputDuplication`）以便热重建同屏替代管线，不销毁设备上下文。
    fn suspend_capture_lease(&mut self) -> Result<(), AppError> {
        Ok(())
    }

    /// 在热重建回滚或中止后恢复采集租约。
    fn resume_capture_lease(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

/// 视频编码器策略端口（Windows MF MFT / Native NVENC / VideoToolbox / OpenH264 等实现）。
pub trait VideoEncoder: Send {
    /// 返回编码器对应的视频标准类型。
    fn kind(&self) -> VideoCodecKind;

    /// 返回当前编码器是否运行在 GPU 硬件加速路径。
    fn is_hardware(&self) -> bool;

    /// 热更新分辨率、帧率、码率或色度配置，尽可能不中断既有会话。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError>;

    /// 根据对端解码能力动态提示 H.264 档次约束。
    fn set_h264_profile_hint(&mut self, _hint: H264ProfileHint) {}

    /// 返回后端实际协商落地的编码配置；`None` 表示沿用候选规划配置。
    /// 设计原因：硬件编码器可能把 4:4:4/10-bit 静默降级为 NV12，上层必须以真实协商值为准。
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        None
    }

    /// 标记下一帧强制输出带 VPS/SPS/PPS 的 IDR 关键帧，用于丢包恢复或切屏同步。
    fn request_keyframe(&mut self);

    /// 将单帧采集画面编码并写入调用方复用的 `out` 缓冲区，返回耗时与关键帧元数据。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError>;
}

/// 视频解码器策略端口（D3D11VA / VideoToolbox / VA-API / OpenH264 软解兜底）。
pub trait VideoDecoder: Send {
    /// 返回解码器支持的视频标准类型。
    fn kind(&self) -> VideoCodecKind;

    /// 返回当前解码器是否运行在硬件加速路径。
    fn is_hardware(&self) -> bool;

    /// 解码单个视频帧；若当前输入为参考帧尚未齐备可返回 `Ok(None)`。
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError>;

    /// 解码单个视频帧并优先复用调用方传入的 `dst_bgra` 帧缓冲区，避免硬件解码热路径每帧堆分配 8~33 MiB BGRA 缓冲；
    /// 若返回 `Ok(Some(frame))`，实现应将复用的缓冲区所有权移交至 `frame.data`；默认回退调用 `decode`。
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        let _ = dst_bgra;
        self.decode(packet)
    }

    /// 清空解码器内部参考帧缓冲，用于切屏或断线重连后立即接受新 IDR。
    fn flush(&mut self);

    /// 消费一次底层解码器内部上报的急需 IDR 关键帧恢复信号。
    fn take_idr_request(&mut self) -> bool {
        false
    }
}

/// 被控端系统音频采集端口（WASAPI Loopback 等，无输出设备时严禁静默回退采物理麦克风）。
pub trait AudioCapturer: Send {
    /// 返回采样率（典型为 48000 Hz）。
    fn sample_rate(&self) -> u32;

    /// 返回声道数（典型为 2）。
    fn channels(&self) -> u8;

    /// 抓取下一帧音频，超时无数据时返回 `Ok(None)`。
    fn capture_next(&mut self, timeout_ms: u32) -> Result<Option<AudioFrame>, AppError>;

    /// 枚举可选的系统输出环回设备列表（默认返回空列表）。
    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// 热切换目标采集设备（`None` 表示系统默认输出设备）。
    fn select_device(&mut self, _device_id: Option<&str>) -> Result<(), AppError> {
        Ok(())
    }
}

/// 主控端低延迟音频播放端口（真 Opus 解码 + 自适应 JitterBuffer + cpal 播放）。
pub trait AudioPlayer: Send {
    /// 提交一帧待播放音频。
    fn play(&mut self, frame: &AudioFrame) -> Result<(), AppError>;

    /// 开关本地静音而不销毁音频设备。
    fn set_muted(&mut self, muted: bool);

    /// 设置播放音量（`0.0..=1.0`）。
    fn set_volume(&mut self, volume: f32);

    /// 枚举本地可用的音频输出设备列表。
    fn list_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
        Ok(Vec::new())
    }

    /// 热切换本地播放目标输出设备（`None` 表示系统默认输出设备）。
    fn select_device(&mut self, _device_id: Option<&str>) -> Result<(), AppError> {
        Ok(())
    }
}

/// 被控端键鼠事件注入端口（SendInput 扫描码 + Unicode + Raw 相对鼠标）。
pub trait InputInjector: Send {
    /// 注入可靠通道送达的按键、点击、滚轮、Unicode 或修饰键全释放事件。
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError>;

    /// 注入桌面模式下的归一化绝对鼠标移动。
    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError>;

    /// 注入游戏锁鼠模式下的未加速相对位移增量。
    fn inject_mouse_relative(&mut self, dx: i16, dy: i16) -> Result<(), AppError>;

    /// 热更新被控端显示器拓扑（切屏、DPI 变更、虚拟显示器激活或物理恢复后同步坐标映射基准）。
    fn update_displays(&mut self, _displays: Vec<DisplayInfo>) {}

    /// 显式切换虚拟屏/独占超级屏或恢复物理屏后重置拓扑身份映射，允许新屏幕合法接管被重排的 `display_id`。
    fn reset_display_topology(&mut self, displays: Vec<DisplayInfo>) {
        self.update_displays(displays);
    }

    /// 消费并重置输入注入器在定位核验期间发出的「拓扑需要重新同步」标志（默认 `false`）。
    fn take_topology_resync_requested(&mut self) -> bool {
        false
    }

    /// 强制释放所有可能卡住的修饰键（Shift/Ctrl/Alt/Win）。
    fn release_all_modifiers(&mut self) -> Result<(), AppError>;

    /// 消费最近一次注入是否真正完成系统派发与完整性核验的标志，并重置为 `false`。
    ///
    /// 设计约束：用于区分真正下发成功的输入与 `Skip`/空文本/零滚轮/未按住抬起等早退路径，
    /// 防止未发生真实派发的 `Ok(())` 误触发 UIPI 恢复；默认返回 `true` 以兼容其他平台与测试替身。
    fn take_last_input_dispatched(&mut self) -> bool {
        true
    }

    /// 绑定桌面连接的唯一会话归属标识，供共享输入协调器区分并发桌面与单应用连接。
    fn set_input_owner_session(&mut self, _session_id: nndesk_proto::SessionId, _generation: u64) {}
}

/// 多槽位虚拟显示器（扩展虚拟屏与超级屏）生命周期管理端口。
pub trait VirtualDisplayPort: Send + Sync {
    /// 按客户端请求创建或更新虚拟显示器槽位。
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError>;

    /// 按槽位挂载或热更新指定虚拟显示器（默认委托 `create_or_activate`）。
    fn attach_virtual_display(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        self.create_or_activate(spec)
    }

    /// 单独拔除并还原单个虚拟显示器槽位句柄（默认委托 `restore_physical_topology`）。
    fn detach_virtual_display(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.restore_physical_topology(handle)
    }

    /// 对已挂载的虚拟显示器原地切换分辨率与刷新率（不卸载驱动、不动物理屏 CCD 拓扑）。
    ///
    /// 默认返回 `Ok(None)`，表示驱动不支持本次原地切换，调用方回退到“先卸载再挂载”。
    fn resize_virtual_display(
        &self,
        _handle: &VirtualDisplayHandle,
        _width: u32,
        _height: u32,
        _refresh_hz: u16,
    ) -> Result<Option<VirtualDisplayHandle>, AppError> {
        Ok(None)
    }

    /// 兜底拔除尚未登记在当前会话槽位表中的孤儿/预存在虚拟显示器（如驱动默认屏或外部工具遗留屏）。
    ///
    /// 约束：仅在确认目标 `display_id` 不归属其他活跃会话且当前拓扑确实存在对应虚拟屏时调用；
    /// 默认返回 `AppError::NotFound` 以保持轻量测试替身的向后兼容。
    fn detach_untracked_virtual_display(
        &self,
        display_id: u16,
        _device_name: &str,
    ) -> Result<(), AppError> {
        Err(AppError::NotFound(format!(
            "未找到已激活的虚拟显示器 #{display_id}"
        )))
    }

    /// 还原指定虚拟显示器句柄并恢复原物理主屏拓扑。
    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError>;

    /// 紧急全量还原所有由 NNDesk 创建的虚拟显示器，防止异常断开导致用户物理屏黑屏。
    fn restore_all(&self) -> Result<(), AppError>;

    /// 取出自上次调用以来底层 PnP 重启产生的旧设备名到新设备名映射（默认为空，兼容轻量替身）。
    ///
    /// 设计原因：真实虚拟屏驱动重启后 `\\.\DISPLAY#` 会整体重排，编排器必须在下一次拓扑对齐前
    /// 先同步已存句柄令牌，否则旧名称会误匹配新拓扑或导致句柄长期停留在失效名称。
    fn take_device_rebindings(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}
