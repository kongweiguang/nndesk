//! P1 零拷贝 GPU 解码表面呈现适配器（Windows DirectComposition / macOS Metal `CVPixelBuffer` / `CpuBgra` 无缝回退）。
//!
//! 设计原因与约束：
//! - 统一接管 `nndesk_media::frame_pool::DecodedSurface`：
//!   - **Windows**：维护每窗 `Option<WinVideoSurfacePresenter>`，按物理像素对齐的视口矩形更新 DirectComposition
//!     底部 `FLIP_DISCARD` 硬件翻转层；遇到设备丢失自动重建；遇到跨设备纹理（`E_INVALIDARG`）或 `CpuBgra`
//!     （OpenH264 / 截屏 / 无头测试 / `LOSSLESS_STILL`）自动隐藏硬件层并无缝回退池化 `RenderImage`；
//!   - **macOS**：将 `CFRetained<CVPixelBuffer>` 零拷贝交由 `VideoFrameStore::push_mac_pixel_buffer` 路径直通
//!     GPUI `0.3.0` 原生 `window.paint_surface(...)`（待 `RemoteSessionView` 转发入口就绪后直接激活）；
//! - 以会话 ID + 显示器编号为键维护可选 `AtomicLatestFrameSlot<DecodedSurface>` 注册表，
//!   使 `ViewerMediaRunner` 上线 `latest_surface_slot()` 后仅需单行登记即可端到端零拷贝直通上屏。
//!
//! @author kongweiguang

use nndesk_media::frame_pool::DecodedSurface;

pub(crate) use crate::viewer_session::LiveViewerSession;

/// 非阻塞拉取指定 `(session_id, secondary_display_id)` 最新一帧零拷贝解码表面。
pub(crate) fn take_latest_surface(
    session_id: nndesk_proto::SessionId,
    secondary_display_id: Option<u16>,
) -> Option<DecodedSurface> {
    LiveViewerSession::take_latest_surface(session_id, secondary_display_id)
}

/// 清空指定 `(session_id, secondary_display_id)` 表面槽内的旧帧但保留槽位注册（主窗切屏防断流）。
pub(crate) fn clear_surface_slot(
    session_id: nndesk_proto::SessionId,
    secondary_display_id: Option<u16>,
) {
    LiveViewerSession::clear_surface_slot(session_id, secondary_display_id);
}

/// 在窗口关闭或流退订时注销对应帧槽，防止跨会话句柄或显存表面泄漏。
pub(crate) fn remove_surface_slot(
    session_id: nndesk_proto::SessionId,
    secondary_display_id: Option<u16>,
) {
    LiveViewerSession::remove_surface_slot(session_id, secondary_display_id);
}

/// 窗口关闭主会话时清理该会话下的全部零拷贝解码表面帧槽。
pub(crate) fn remove_all_surface_slots_for_session(session_id: nndesk_proto::SessionId) {
    LiveViewerSession::remove_all_surface_slots_for_session(session_id);
}

/// 连续 `SkippedNative` 失败触发动态停用零拷贝表面槽并切回 `CpuBgra` 的阈值（P1-D）。
pub(crate) const MAX_SKIPPED_NATIVE_BEFORE_FALLBACK: u32 = 3;

/// 停用指定 `(session_id, secondary_display_id)` 零拷贝表面槽并通知解码器切回 `latest_frame_slot()`。
pub(crate) fn disable_surface_slot(
    session_id: nndesk_proto::SessionId,
    secondary_display_id: Option<u16>,
) {
    LiveViewerSession::disable_surface_slot(session_id, secondary_display_id);
}

/// 单个远程会话窗口持有的原生零拷贝视频表面呈现器状态。
#[derive(Default)]
pub(crate) struct WindowNativeSurfaceState {
    #[cfg(target_os = "windows")]
    win_presenter: Option<crate::win_video_surface::WinVideoSurfacePresenter>,
    native_active: bool,
    last_resolution: (u32, u32),
    consecutive_skipped_native: u32,
}

/// 单帧 `DecodedSurface` 分发后的高层结果，供窗口泵决定是否回退 BGRA 渲染或切换镂空态。
pub(crate) enum SurfaceDispatchOutcome {
    /// 已通过原生 GPU 零拷贝表面完成上屏，UI 仅需在镂空态或分辨率变化时刷新外壳。
    PresentedNative {
        frame_seq: u64,
        resolution: (u32, u32),
        state_changed: bool,
        #[cfg(target_os = "windows")]
        surface: nndesk_media::frame_pool::D3d11SharedVideoSurface,
    },
    /// macOS 零拷贝 `CVPixelBuffer` 交由 `RemoteSessionView::push_mac_pixel_buffer` 直通 Metal。
    #[cfg(target_os = "macos")]
    PresentedMac(nndesk_media::frame_pool::MacPixelBufferSurface),
    /// 需回退至既有 `DecodedFrame` BGRA8 `RenderImage` 路径（OpenH264 / 跨设备纹理 / 无头 / 截屏）。
    FallbackCpu(nndesk_session_core::ports::media::DecodedFrame),
    /// 原生表面拒绝当前帧且未携带 CPU 像素缓冲（如跨设备 GPU 纹理），等待下一帧或软解降级。
    SkippedNative { state_changed: bool },
}

impl WindowNativeSurfaceState {
    /// 查询当前窗口原生 GPU 硬件视频层是否处于活跃上屏态。
    #[allow(dead_code)]
    pub(crate) const fn is_native_active(&self) -> bool {
        self.native_active
    }

    /// 累计一次 `SkippedNative` 失败并在连续达到阈值（3 次）时返回 `true` 以触发动态回退 `CpuBgra`（P1-D）。
    pub(crate) fn record_skipped_native(&mut self) -> bool {
        self.consecutive_skipped_native = self.consecutive_skipped_native.saturating_add(1);
        self.consecutive_skipped_native >= MAX_SKIPPED_NATIVE_BEFORE_FALLBACK
    }

    /// 隐藏原生硬件视频层并重置活跃标记（切换回 CPU `RenderImage` 或关闭会话时调用）。
    pub(crate) fn hide_native(&mut self) -> bool {
        let was_active = self.native_active;
        self.native_active = false;
        #[cfg(target_os = "windows")]
        if let Some(presenter) = self.win_presenter.as_mut() {
            let _ = presenter.set_visible(false);
        }
        was_active
    }

    /// 在 Windows 平台上同步 DirectComposition 硬件翻转层到物理像素对齐的画布视口。
    #[cfg(target_os = "windows")]
    #[allow(dead_code)]
    pub(crate) fn sync_win_viewport(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        scale_factor: f32,
    ) {
        if let Some(presenter) = self.win_presenter.as_mut() {
            let vp = crate::win_video_surface::PhysicalVideoViewport::from_logical(
                x,
                y,
                width,
                height,
                scale_factor,
            );
            let _ = presenter.sync_viewport(vp);
        }
    }

    /// 消费一帧 `DecodedSurface`：
    /// - GPU 表面优先零拷贝直出并清零连续跳过计数；
    /// - `CpuBgra`（含 `LOSSLESS_STILL`）**不在本方法内提前隐藏原生硬件层**（P1-G），
    ///   由窗口泵在 `RenderImage` 提交回调完成后再调用 `hide_native()`，避免切帧闪烁黑屏。
    pub(crate) fn dispatch_surface(
        &mut self,
        surface: DecodedSurface,
        #[cfg(target_os = "windows")] hwnd: Option<isize>,
        #[cfg(target_os = "windows")] viewport: Option<
            crate::win_video_surface::PhysicalVideoViewport,
        >,
    ) -> SurfaceDispatchOutcome {
        match surface {
            DecodedSurface::CpuBgra(frame) => {
                self.consecutive_skipped_native = 0;
                SurfaceDispatchOutcome::FallbackCpu(frame)
            }
            #[cfg(target_os = "macos")]
            DecodedSurface::GpuMac(mac) => {
                self.consecutive_skipped_native = 0;
                self.native_active = true;
                self.last_resolution = (mac.width, mac.height);
                SurfaceDispatchOutcome::PresentedMac(mac)
            }
            #[cfg(windows)]
            DecodedSurface::GpuWin(win) => {
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = win;
                    let state_changed = self.hide_native();
                    SurfaceDispatchOutcome::SkippedNative { state_changed }
                }
                #[cfg(target_os = "windows")]
                {
                    let (Some(hwnd_raw), Some(vp)) = (hwnd, viewport) else {
                        let state_changed = self.hide_native();
                        return SurfaceDispatchOutcome::SkippedNative { state_changed };
                    };
                    if self.win_presenter.is_none() {
                        let hwnd_win =
                            windows::Win32::Foundation::HWND(hwnd_raw as *mut core::ffi::c_void);
                        match crate::win_video_surface::WinVideoSurfacePresenter::new_for_luid(
                            hwnd_win,
                            vp,
                            win.is_hdr10,
                            win.adapter_luid,
                        ) {
                            Ok(p) => self.win_presenter = Some(p),
                            Err(err) => {
                                tracing::debug!("初始化 DirectComposition 视频表面失败：{err}");
                                let state_changed = self.hide_native();
                                return SurfaceDispatchOutcome::SkippedNative { state_changed };
                            }
                        }
                    }
                    let Some(presenter) = self.win_presenter.as_mut() else {
                        let state_changed = self.hide_native();
                        return SurfaceDispatchOutcome::SkippedNative { state_changed };
                    };
                    let _ = presenter.sync_viewport(vp);
                    match presenter.present_shared_surface(&win) {
                        Ok(true) => {
                            self.consecutive_skipped_native = 0;
                            let _ = presenter.set_visible(true);
                            let res = (win.width, win.height);
                            let state_changed = !self.native_active || self.last_resolution != res;
                            self.native_active = true;
                            self.last_resolution = res;
                            SurfaceDispatchOutcome::PresentedNative {
                                frame_seq: win.frame_seq,
                                resolution: res,
                                state_changed,
                                surface: win,
                            }
                        }
                        Ok(false) => {
                            // `Ok(false)` 表示 D3D11 设备丢失，立即重建并暂退回 CPU/等待下一帧。
                            let _ = presenter.recreate_on_device_lost();
                            let state_changed = self.hide_native();
                            SurfaceDispatchOutcome::SkippedNative { state_changed }
                        }
                        Err(err) => {
                            // 跨设备纹理或暂态失败：隐藏硬件层等待下一帧或软解回退，绝不黑屏卡死。
                            tracing::debug!("零拷贝 D3D11 视频帧上屏回退：{err}");
                            let state_changed = self.hide_native();
                            SurfaceDispatchOutcome::SkippedNative { state_changed }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nndesk_media::AtomicLatestFrameSlot;
    use nndesk_proto::SessionId;
    use nndesk_session_core::ports::media::{DecodedFrame, PixelFormat};
    use std::sync::Arc;

    /// 校验 `CpuBgra` 回退、主/副屏帧槽隔离、清理以及 `WindowNativeSurfaceState` 状态转换不变量。
    #[test]
    fn surface_slot_lifecycle_and_cpu_fallback() {
        let sid = SessionId::new();
        let primary_slot = Arc::new(AtomicLatestFrameSlot::new());
        let secondary_slot = Arc::new(AtomicLatestFrameSlot::new());
        LiveViewerSession::bind_surface_slot(sid, None, Arc::clone(&primary_slot));
        LiveViewerSession::bind_surface_slot(sid, Some(1), Arc::clone(&secondary_slot));
        let make_frame = |seq| DecodedFrame {
            frame_seq: seq,
            capture_timestamp_us: 1,
            decode_time_us: 1,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 16],
        };
        let _ = primary_slot.push(DecodedSurface::CpuBgra(make_frame(42)));
        let _ = secondary_slot.push(DecodedSurface::CpuBgra(make_frame(99)));
        assert_eq!(
            take_latest_surface(sid, Some(1)).expect("sec").frame_seq(),
            99
        );
        let taken = take_latest_surface(sid, None).expect("take primary surface");
        let mut state = WindowNativeSurfaceState::default();
        match state.dispatch_surface(
            taken,
            #[cfg(target_os = "windows")]
            None,
            #[cfg(target_os = "windows")]
            None,
        ) {
            SurfaceDispatchOutcome::FallbackCpu(f) => assert_eq!(f.frame_seq, 42),
            _ => panic!("expected CpuBgra fallback"),
        }
        assert!(!state.is_native_active());
        remove_surface_slot(sid, Some(1));
        assert!(take_latest_surface(sid, Some(1)).is_none());
        let _ = primary_slot.push(DecodedSurface::CpuBgra(make_frame(43)));
        remove_all_surface_slots_for_session(sid);
        assert!(take_latest_surface(sid, None).is_none());
    }

    #[test]
    fn zero_copy_surface_slot_gate_matches_platform_capability() {
        assert_eq!(
            LiveViewerSession::should_enable_zero_copy_surface_slot(),
            cfg!(target_os = "macos")
        );
    }

    /// P1-D & P1-G：连续 3 次 `SkippedNative` 触发降级；`CpuBgra` 不提前隐藏原生层（延后至上传回调）。
    #[test]
    fn skipped_native_threshold_and_deferred_hide_on_cpu_bgra() {
        let mut state = WindowNativeSurfaceState::default();
        assert!(!state.record_skipped_native());
        assert!(!state.record_skipped_native());
        assert!(state.record_skipped_native());

        state.native_active = true;
        let frame = DecodedFrame {
            frame_seq: 7,
            capture_timestamp_us: 1,
            decode_time_us: 1,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 16],
        };
        let outcome = state.dispatch_surface(
            DecodedSurface::CpuBgra(frame),
            #[cfg(target_os = "windows")]
            None,
            #[cfg(target_os = "windows")]
            None,
        );
        assert!(matches!(outcome, SurfaceDispatchOutcome::FallbackCpu(_)));
        assert!(state.is_native_active());
        assert_eq!(state.consecutive_skipped_native, 0);
        assert!(state.hide_native());
        assert!(!state.is_native_active());
        // 主窗切屏调用 `clear_surface_slot` 仅清旧帧但保留槽位注册，确保后续帧仍可正常拉取。
        let sid = SessionId::new();
        let slot = Arc::new(AtomicLatestFrameSlot::new());
        LiveViewerSession::bind_surface_slot(sid, None, Arc::clone(&slot));
        let _ = slot.push(DecodedSurface::CpuBgra(DecodedFrame {
            frame_seq: 11,
            capture_timestamp_us: 1,
            decode_time_us: 1,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 16],
        }));
        clear_surface_slot(sid, None);
        assert!(take_latest_surface(sid, None).is_none());
        let _ = slot.push(DecodedSurface::CpuBgra(DecodedFrame {
            frame_seq: 12,
            capture_timestamp_us: 1,
            decode_time_us: 1,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 16],
        }));
        assert_eq!(
            take_latest_surface(sid, None)
                .expect("still registered")
                .frame_seq(),
            12
        );
        remove_surface_slot(sid, None);
    }
}
