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

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use nndesk_domain::SessionId;
use nndesk_media::{AtomicLatestFrameSlot, frame_pool::DecodedSurface};

/// 全局按 `(SessionId, display_id)` 隔离的零拷贝解码表面帧槽注册表。
fn surface_slot_registry()
-> &'static Mutex<HashMap<(SessionId, u16), Arc<AtomicLatestFrameSlot<DecodedSurface>>>> {
    static REGISTRY: OnceLock<
        Mutex<HashMap<(SessionId, u16), Arc<AtomicLatestFrameSlot<DecodedSurface>>>>,
    > = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 为指定 `(session_id, display_id)` 绑定零拷贝 `DecodedSurface` 最新帧槽。
#[allow(dead_code)]
pub(crate) fn bind_surface_slot(
    session_id: SessionId,
    display_id: u16,
    slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
) {
    surface_slot_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((session_id, display_id), slot);
}

/// 非阻塞拉取指定 `(session_id, display_id)` 最新一帧零拷贝解码表面。
pub(crate) fn take_latest_surface(
    session_id: SessionId,
    display_id: u16,
) -> Option<DecodedSurface> {
    let slot = surface_slot_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&(session_id, display_id))
        .cloned()?;
    slot.take_latest()
}

/// 在窗口关闭或流退订时注销对应帧槽，防止跨会话句柄或显存表面泄漏。
pub(crate) fn remove_surface_slot(session_id: SessionId, display_id: u16) {
    surface_slot_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&(session_id, display_id));
}

/// 窗口关闭主会话时清理该会话下的全部零拷贝解码表面帧槽。
pub(crate) fn remove_all_surface_slots_for_session(session_id: SessionId) {
    surface_slot_registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retain(|(sid, _), _| *sid != session_id);
}

/// 单个远程会话窗口持有的原生零拷贝视频表面呈现器状态。
#[derive(Default)]
pub(crate) struct WindowNativeSurfaceState {
    #[cfg(target_os = "windows")]
    win_presenter: Option<crate::win_video_surface::WinVideoSurfacePresenter>,
    native_active: bool,
    last_resolution: (u32, u32),
}

/// 单帧 `DecodedSurface` 分发后的高层结果，供窗口泵决定是否回退 BGRA 渲染或切换镂空态。
pub(crate) enum SurfaceDispatchOutcome {
    /// 已通过原生 GPU 零拷贝表面完成上屏，UI 仅需在镂空态或分辨率变化时刷新外壳。
    PresentedNative {
        frame_seq: u64,
        #[allow(dead_code)]
        resolution: (u32, u32),
        #[allow(dead_code)]
        state_changed: bool,
    },
    /// 需回退至既有 `DecodedFrame` BGRA8 `RenderImage` 路径（OpenH264 / 跨设备纹理 / 无头 / 截屏）。
    FallbackCpu(nndesk_application::ports::media::DecodedFrame),
    /// 原生表面拒绝当前帧且未携带 CPU 像素缓冲（如跨设备 GPU 纹理），等待下一帧或软解降级。
    SkippedNative {
        #[allow(dead_code)]
        state_changed: bool,
    },
}

impl WindowNativeSurfaceState {
    /// 查询当前窗口原生 GPU 硬件视频层是否处于活跃上屏态。
    #[allow(dead_code)]
    pub(crate) const fn is_native_active(&self) -> bool {
        self.native_active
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

    /// 消费一帧 `DecodedSurface`：GPU 表面优先零拷贝直出，失败或 `CpuBgra` 时无缝隐藏硬件层并回退。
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
                let _ = self.hide_native();
                SurfaceDispatchOutcome::FallbackCpu(frame)
            }
            #[cfg(target_os = "macos")]
            DecodedSurface::GpuMac(mac) => {
                let res = (mac.width, mac.height);
                let state_changed = !self.native_active || self.last_resolution != res;
                self.native_active = true;
                self.last_resolution = res;
                // 待 `RemoteSessionView::push_mac_pixel_buffer` 转发方法合入后直接送入 Metal `paint_surface`。
                SurfaceDispatchOutcome::PresentedNative {
                    frame_seq: mac.frame_seq,
                    resolution: res,
                    state_changed,
                }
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
                        match crate::win_video_surface::WinVideoSurfacePresenter::new(
                            hwnd_win,
                            vp,
                            win.is_hdr10,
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
                    match presenter.present_d3d11_texture(
                        &win.texture,
                        win.array_slice,
                        win.width,
                        win.height,
                        win.is_hdr10,
                    ) {
                        Ok(true) => {
                            let _ = presenter.set_visible(true);
                            let res = (win.width, win.height);
                            let state_changed = !self.native_active || self.last_resolution != res;
                            self.native_active = true;
                            self.last_resolution = res;
                            SurfaceDispatchOutcome::PresentedNative {
                                frame_seq: win.frame_seq,
                                resolution: res,
                                state_changed,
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
    use nndesk_application::ports::media::{DecodedFrame, PixelFormat};

    /// 校验 `CpuBgra` 回退、帧槽注册/清理以及 `WindowNativeSurfaceState` 状态转换不变量。
    #[test]
    fn surface_slot_lifecycle_and_cpu_fallback() {
        let sid = SessionId::new();
        let slot = Arc::new(AtomicLatestFrameSlot::new());
        bind_surface_slot(sid, 0, Arc::clone(&slot));
        let frame = DecodedFrame {
            frame_seq: 42,
            capture_timestamp_us: 1,
            decode_time_us: 1,
            width: 2,
            height: 2,
            stride: 8,
            pixel_format: PixelFormat::Bgra8,
            data: vec![0; 16],
        };
        let _ = slot.push(DecodedSurface::CpuBgra(frame));
        let taken = take_latest_surface(sid, 0).expect("take surface");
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
        remove_all_surface_slots_for_session(sid);
        assert!(take_latest_surface(sid, 0).is_none());
    }
}
