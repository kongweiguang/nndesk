//! 零拷贝解码表面帧槽注册表、动态降级回调与按需截屏保留表面存储（P1-D/E/F/G）。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

use nndesk_media::{AtomicLatestFrameSlot, frame_pool::DecodedSurface};
use nndesk_proto::SessionId;
use nndesk_session_core::ports::media::DecodedFrame;

use super::super::LiveViewerSession;

type SurfaceDisableCallback = Arc<dyn Fn() + Send + Sync>;

struct SurfaceSlotEntry {
    slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
    disable_cb: Option<SurfaceDisableCallback>,
}

type SurfaceSlotMap = HashMap<(SessionId, Option<u16>), SurfaceSlotEntry>;

/// 保留最近一次原生 GPU 呈现表面及其帧号，供 `capture_screenshot_impl` 按需 BGRA 回读（P1-F）。
#[derive(Default)]
pub(crate) struct RetainedSurfaceStore {
    entries: HashMap<Option<u16>, RetainedSurfaceEntry>,
    rendered_image_seqs: HashMap<Option<u16>, u64>,
}

struct RetainedSurfaceEntry {
    frame_seq: u64,
    #[cfg(target_os = "macos")]
    mac: Option<nndesk_media::frame_pool::MacPixelBufferSurface>,
    #[cfg(target_os = "windows")]
    win: Option<nndesk_media::frame_pool::D3d11SharedVideoSurface>,
}

impl RetainedSurfaceStore {
    /// 记录一次成功提交的 CPU `RenderImage` 对应帧号。
    pub(crate) fn record_rendered_image_seq(
        &mut self,
        secondary_display_id: Option<u16>,
        seq: u64,
    ) {
        self.rendered_image_seqs.insert(secondary_display_id, seq);
    }

    /// 清除指定窗口的保留表面与帧号（切屏或关窗时调用，P1-G）。
    pub(crate) fn clear_display(&mut self, secondary_display_id: Option<u16>) {
        self.entries.remove(&secondary_display_id);
        self.rendered_image_seqs.remove(&secondary_display_id);
    }

    /// 清除本会话全部保留表面与帧号。
    pub(crate) fn clear_all(&mut self) {
        self.entries.clear();
        self.rendered_image_seqs.clear();
    }

    /// 保留 macOS 最新呈现的 `MacPixelBufferSurface` 引用供截屏按需锁页回读。
    #[cfg(target_os = "macos")]
    pub(crate) fn record_mac_surface(
        &mut self,
        secondary_display_id: Option<u16>,
        surface: nndesk_media::frame_pool::MacPixelBufferSurface,
    ) {
        self.entries.insert(
            secondary_display_id,
            RetainedSurfaceEntry {
                frame_seq: surface.frame_seq,
                mac: Some(surface),
                #[cfg(target_os = "windows")]
                win: None,
            },
        );
    }

    /// 保留 Windows 最新呈现的 `D3d11SharedVideoSurface` 引用供截屏按需 staging 回读。
    #[cfg(target_os = "windows")]
    pub(crate) fn record_win_surface(
        &mut self,
        secondary_display_id: Option<u16>,
        surface: nndesk_media::frame_pool::D3d11SharedVideoSurface,
    ) {
        self.entries.insert(
            secondary_display_id,
            RetainedSurfaceEntry {
                frame_seq: surface.frame_seq,
                #[cfg(target_os = "macos")]
                mac: None,
                win: Some(surface),
            },
        );
    }

    /// 若保留的 GPU 表面比最近一次 CPU `RenderImage` 更新（或尚无 `RenderImage`），则返回克隆句柄供按需回读。
    pub(crate) fn newer_surface_for_screenshot(
        &self,
        secondary_display_id: Option<u16>,
        has_rendered_image: bool,
    ) -> Option<ScreenshotSurfaceSnapshot> {
        let entry = self.entries.get(&secondary_display_id)?;
        let image_seq = self
            .rendered_image_seqs
            .get(&secondary_display_id)
            .copied()
            .unwrap_or(0);
        if has_rendered_image && image_seq >= entry.frame_seq {
            return None;
        }
        #[cfg(target_os = "macos")]
        if let Some(ref mac) = entry.mac {
            return Some(ScreenshotSurfaceSnapshot::Mac(mac.clone()));
        }
        #[cfg(target_os = "windows")]
        if let Some(ref win) = entry.win {
            return Some(ScreenshotSurfaceSnapshot::Win(win.clone()));
        }
        let _ = entry.frame_seq;
        None
    }
}

pub(crate) enum ScreenshotSurfaceSnapshot {
    #[cfg(target_os = "macos")]
    Mac(nndesk_media::frame_pool::MacPixelBufferSurface),
    #[cfg(target_os = "windows")]
    Win(nndesk_media::frame_pool::D3d11SharedVideoSurface),
}

impl ScreenshotSurfaceSnapshot {
    /// 执行按需同步 BGRA8 回读；正常渲染热路径绝不调用。
    pub(crate) fn readback_bgra(&self) -> Option<DecodedFrame> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Mac(mac) => readback_mac_pixel_buffer_bgra(mac),
            #[cfg(target_os = "windows")]
            Self::Win(win) => crate::win_video_surface::readback_d3d11_surface_bgra(win).ok(),
        }
    }
}

#[cfg(target_os = "macos")]
fn readback_mac_pixel_buffer_bgra(
    surface: &nndesk_media::frame_pool::MacPixelBufferSurface,
) -> Option<DecodedFrame> {
    use core::ffi::c_void;
    const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    const K_CV_PIXEL_FORMAT_TYPE_32_BGRA: u32 = 0x4247_5241;
    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferLockBaseAddress(pb: *const c_void, lock_flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(pb: *const c_void, unlock_flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddress(pb: *const c_void) -> *const u8;
        fn CVPixelBufferGetBytesPerRow(pb: *const c_void) -> usize;
        fn CVPixelBufferGetWidth(pb: *const c_void) -> usize;
        fn CVPixelBufferGetHeight(pb: *const c_void) -> usize;
        fn CVPixelBufferGetPixelFormatType(pb: *const c_void) -> u32;
    }
    struct UnlockGuard(*const c_void);
    impl Drop for UnlockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CVPixelBufferUnlockBaseAddress(self.0, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
            }
        }
    }
    // SAFETY: `objc2_core_foundation::CFRetained<T>` 为 `NonNull<T>` 的透明包装。
    let pb_ptr = unsafe { *(&raw const surface.pixel_buffer).cast::<*const c_void>() };
    if pb_ptr.is_null() {
        return None;
    }
    let fmt = unsafe { CVPixelBufferGetPixelFormatType(pb_ptr) };
    if fmt != K_CV_PIXEL_FORMAT_TYPE_32_BGRA {
        return None;
    }
    let rc = unsafe { CVPixelBufferLockBaseAddress(pb_ptr, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) };
    if rc != 0 {
        return None;
    }
    let _guard = UnlockGuard(pb_ptr);
    let base = unsafe { CVPixelBufferGetBaseAddress(pb_ptr) };
    let bpr = unsafe { CVPixelBufferGetBytesPerRow(pb_ptr) };
    let width = unsafe { CVPixelBufferGetWidth(pb_ptr) };
    let height = unsafe { CVPixelBufferGetHeight(pb_ptr) };
    let row_bytes = width.checked_mul(4)?;
    if base.is_null() || width == 0 || height == 0 || bpr < row_bytes {
        return None;
    }
    let mut data = vec![0u8; row_bytes.checked_mul(height)?];
    for row in 0..height {
        unsafe {
            std::ptr::copy_nonoverlapping(
                base.add(row * bpr),
                data.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }
    Some(DecodedFrame {
        frame_seq: surface.frame_seq,
        capture_timestamp_us: surface.capture_timestamp_us,
        decode_time_us: surface.decode_time_us,
        width: u32::try_from(width).ok()?,
        height: u32::try_from(height).ok()?,
        stride: u32::try_from(row_bytes).ok()?,
        pixel_format: nndesk_session_core::ports::media::PixelFormat::Bgra8,
        data,
    })
}

impl LiveViewerSession {
    /// 判定当前平台是否应默认启用零拷贝 `latest_surface_slot` 直通呈现路径（P1-E 四层 DirectComposition 证明）。
    ///
    /// 保持 `cfg!(target_os = "macos")` 的 4 层硬约束（均基于锁定依赖 `gpui = "=0.3.0"`）：
    /// 1. **目标所有权冲突**：`gpui_renderer_d3d11-0.3.0` 已独占宿主 `HWND` 的 `CreateTargetForHwnd(hwnd, false)`，
    ///    二次挂载 `IDCompositionTarget` 会产生层级冲突或黑屏；
    /// 2. **`draw_surfaces` 为空实现**：锁定版 GPUI Windows 后端未接入外部视频表面绘制钩子（不同于 macOS Metal `CVMetalTextureCache`）；
    /// 3. **缺少视口裁剪与遮挡契约**：`RemoteSessionView` 未导出 `canvas_bounds` 与浮层弹窗遮挡裁剪矩形，
    ///    原生视觉层会穿透覆盖工具栏、菜单与弹窗；
    /// 4. **跨设备合成边界**：虽然本仓已补齐 `IDXGIFactory4::EnumAdapterByLuid`、`OpenSharedResource` 与 `SetClip` 基元，
    ///    在升级 GPUI 提供合成器夹层或独立子 HWND 宿主前，Windows 必须安全保持池化 BGRA8 `RenderImage` 路径。
    pub(crate) const fn should_enable_zero_copy_surface_slot() -> bool {
        cfg!(target_os = "macos")
    }

    fn surface_slot_registry() -> &'static Mutex<SurfaceSlotMap> {
        static REGISTRY: OnceLock<Mutex<SurfaceSlotMap>> = OnceLock::new();
        REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// 登记零拷贝表面槽（兼容测试入口，无动态降级回调）。
    pub(crate) fn bind_surface_slot(
        session_id: SessionId,
        secondary_display_id: Option<u16>,
        slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
    ) {
        Self::bind_surface_slot_with_fallback(session_id, secondary_display_id, slot, None);
    }

    /// 登记零拷贝表面槽及可选 `ViewerMediaRunner::disable_surface_slot` 降级回调（P1-D）。
    pub(crate) fn bind_surface_slot_with_fallback(
        session_id: SessionId,
        secondary_display_id: Option<u16>,
        slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
        disable_cb: Option<SurfaceDisableCallback>,
    ) {
        Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                (session_id, secondary_display_id),
                SurfaceSlotEntry { slot, disable_cb },
            );
    }

    /// 非阻塞拉取指定 `(session_id, secondary_display_id)` 最新一帧零拷贝解码表面。
    pub(crate) fn take_latest_surface(
        session_id: SessionId,
        secondary_display_id: Option<u16>,
    ) -> Option<DecodedSurface> {
        let slot = Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(session_id, secondary_display_id))
            .map(|e| Arc::clone(&e.slot))?;
        slot.take_latest()
    }

    /// 连续原生呈现失败达阈值时注销表面槽并触发解码器动态切回 `CpuBgra`（P1-D）。
    pub(crate) fn disable_surface_slot(session_id: SessionId, secondary_display_id: Option<u16>) {
        let removed = Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(session_id, secondary_display_id));
        if let Some(entry) = removed
            && let Some(cb) = entry.disable_cb
        {
            cb();
        }
    }

    /// 注销对应零拷贝解码表面帧槽。
    pub(crate) fn remove_surface_slot(session_id: SessionId, secondary_display_id: Option<u16>) {
        Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&(session_id, secondary_display_id));
    }

    /// 清理指定会话下的全部零拷贝解码表面帧槽。
    pub(crate) fn remove_all_surface_slots_for_session(session_id: SessionId) {
        Self::surface_slot_registry()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(sid, _), _| *sid != session_id);
    }

    /// 绑定主会话窗口的零拷贝表面槽并接入 `ui_wakeup`（兼容无降级回调调用方）。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn bind_latest_surface_slot(
        &self,
        slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
    ) {
        self.bind_latest_surface_slot_with_fallback(slot, None);
    }

    /// 绑定主会话窗口的零拷贝表面槽并接入 `ui_wakeup` 与动态降级回调。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn bind_latest_surface_slot_with_fallback(
        &self,
        slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
        disable_cb: Option<SurfaceDisableCallback>,
    ) {
        let wakeup = Arc::clone(&self.ui_wakeup);
        slot.set_wakeup_callback(Some(Arc::new(move || {
            wakeup.notify_one();
        })));
        Self::bind_surface_slot_with_fallback(self.session_id(), None, slot, disable_cb);
        self.ui_wakeup.notify_one();
    }

    /// 绑定独立副屏窗口的零拷贝表面槽并接入专属唤醒源。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn bind_display_surface_slot(
        &self,
        display_id: u16,
        slot: Arc<AtomicLatestFrameSlot<DecodedSurface>>,
    ) {
        let wakeup = self.ensure_display_slot(display_id).1;
        let wakeup_cb = Arc::clone(&wakeup);
        slot.set_wakeup_callback(Some(Arc::new(move || {
            wakeup_cb.notify_one();
        })));
        Self::bind_surface_slot(self.session_id(), Some(display_id), slot);
        wakeup.notify_one();
    }

    /// 记录指定主/副屏最近一次渲染的 `Arc<RenderImage>` 及其帧号，供截屏新鲜度比较（P1-F）。
    pub(crate) fn record_rendered_image_with_seq(
        &self,
        secondary_display_id: Option<u16>,
        frame_seq: u64,
        image: Arc<gpui::RenderImage>,
    ) {
        match secondary_display_id {
            Some(display_id) => {
                self.per_display_rendered_images
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(display_id, image);
            }
            None => {
                *self
                    .last_rendered_image
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(image);
            }
        }
        if frame_seq > 0 {
            self.surface_capture
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_rendered_image_seq(secondary_display_id, frame_seq);
        }
    }

    /// 清除指定窗口保留的原生 GPU 表面（切屏或关窗时调用，P1-G）。
    pub(crate) fn clear_retained_surface(&self, secondary_display_id: Option<u16>) {
        self.surface_capture
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_display(secondary_display_id);
    }

    /// 保留 macOS 最新呈现的 `MacPixelBufferSurface` 供按需截屏回读（P1-F）。
    #[cfg(target_os = "macos")]
    pub(crate) fn record_presented_mac_surface(
        &self,
        secondary_display_id: Option<u16>,
        surface: nndesk_media::frame_pool::MacPixelBufferSurface,
    ) {
        self.surface_capture
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_mac_surface(secondary_display_id, surface);
    }

    /// 保留 Windows 最新呈现的 `D3d11SharedVideoSurface` 供按需截屏回读（P1-F）。
    #[cfg(target_os = "windows")]
    pub(crate) fn record_presented_win_surface(
        &self,
        secondary_display_id: Option<u16>,
        surface: nndesk_media::frame_pool::D3d11SharedVideoSurface,
    ) {
        self.surface_capture
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_win_surface(secondary_display_id, surface);
    }

    /// 返回主窗口或指定副屏最近一帧画面快照（用于控制中心“截屏”导出真实 PNG）。
    ///
    /// P1-F：若最近呈现的 GPU 零拷贝表面比 `last_rendered_image` 更新（或尚未产生 `RenderImage`），
    /// 优先执行一次性按需 BGRA 回读，杜绝截屏空白或滞后于当前画面。
    pub fn last_frame_snapshot_for(
        &self,
        secondary_display_id: Option<u16>,
    ) -> Option<DecodedFrame> {
        let has_image = match secondary_display_id {
            Some(display_id) => self
                .per_display_rendered_images
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&display_id),
            None => self
                .last_rendered_image
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some(),
        };
        let newer_surface = self
            .surface_capture
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .newer_surface_for_screenshot(secondary_display_id, has_image);
        if let Some(frame) = newer_surface.and_then(|s| s.readback_bgra()) {
            return Some(frame);
        }
        if let Some(display_id) = secondary_display_id {
            let image_opt = self
                .per_display_rendered_images
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&display_id)
                .cloned();
            if let Some(frame) = image_opt.and_then(|img| super::decode_render_image_to_frame(&img))
            {
                return Some(frame);
            }
        }
        self.last_frame_snapshot()
    }
}
