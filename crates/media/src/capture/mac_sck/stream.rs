//! macOS ScreenCaptureKit 采集流启停、零拷贝帧拉取、Metal 缩小与退避重建子模块。
//!
//! 拆离自 `mac_sck.rs` 以保持采集器公开配置/光标状态机与底层流生命周期各自清晰且 `<500` 行。
//!
//! @author kongweiguang

use std::{
    ptr,
    time::{Duration, Instant},
};

use nndesk_core::{AppError, ports::media::CursorInfo};
use nndesk_proto::CursorCaptureMode;
use tracing::warn;

use super::{
    MacSckScreenCapturer, SCK_REBUILD_INITIAL_BACKOFF_MS, SCK_REBUILD_MAX_BACKOFF_MS, SckInitSpec,
    ffi::{
        self, MacZeroCopyFrame, MacZeroCopyOutcome, NativeSckFrameResult,
        SCK_CURSOR_CONFIG_INDETERMINATE, apply_handle_excluded_windows,
        collect_mac_display_bindings, map_sck_cursor_error, map_sck_start_error,
        nndesk_sck_copy_latest_frame, nndesk_sck_create, nndesk_sck_cursor_config_epoch,
        nndesk_sck_cursor_config_indeterminate, nndesk_sck_cursor_config_shows_cursor,
        nndesk_sck_destroy, nndesk_sck_start, select_recovery_display,
    },
    size::FrameAction,
};
use crate::{
    capture::sck_cursor_state::SckCursorConfigState,
    codec::{
        mac_vt_ffi::{K_CV_PIXEL_FORMAT_TYPE_420F, K_CV_PIXEL_FORMAT_TYPE_420V, SendCvPixelBuffer},
        mac_vt_policy::{
            FractionalFramePacer, compute_metal_area_grid_taps, scale_cursor_info_for_frame,
        },
    },
};

impl MacSckScreenCapturer {
    /// 抓取下一帧零拷贝 `IOSurface` `CVPixelBuffer`（含 144Hz 相位抽帧、Metal 面积平均缩小与光标等比缩放）。
    pub fn capture_zero_copy(&mut self, timeout_ms: u32) -> Result<MacZeroCopyOutcome, AppError> {
        if self.handle.is_null() {
            if self.try_recover_stream_inner(false)? && self.output.needs_rebuild() {
                self.output.mark_rebuilt();
            }
            return Ok(MacZeroCopyOutcome::AccessLost);
        }
        self.sync_cursor_config_state();
        if !self.cursor_config_state.should_accept_sample() {
            // 用 AccessLost 清空管线静帧与待编槽，避免 Unchanged 分支重编隔离前的缓存。
            self.pending_cursor = None;
            self.request_cursor_recovery();
            return Ok(MacZeroCopyOutcome::AccessLost);
        }

        let start = Instant::now();
        let budget = Duration::from_millis(u64::from(timeout_ms));
        loop {
            let remaining_ms = budget
                .checked_sub(start.elapsed())
                .map_or(0, |d| d.as_millis().min(u128::from(u32::MAX)) as u32);
            let mut res = NativeSckFrameResult::default();
            // SAFETY: `self.handle` 与栈上 `res` 有效。
            let code = unsafe { nndesk_sck_copy_latest_frame(self.handle, remaining_ms, &mut res) };
            match code {
                1 => {
                    let Some(mut pb) = SendCvPixelBuffer::from_owned(res.pixel_buffer) else {
                        return Ok(MacZeroCopyOutcome::Unchanged);
                    };
                    if res.width == 0 || res.height == 0 {
                        return Ok(MacZeroCopyOutcome::Unchanged);
                    }
                    let src_w = res.source_width.max(res.width);
                    let src_h = res.source_height.max(res.height);
                    let raw_cursor = CursorInfo {
                        x: res.cursor_x,
                        y: res.cursor_y,
                        visible: res.cursor_visible != 0,
                        shape_update: None,
                    };

                    let can_metal = (res.pixel_format == K_CV_PIXEL_FORMAT_TYPE_420V
                        || res.pixel_format == K_CV_PIXEL_FORMAT_TYPE_420F)
                        && self.metal_scaler.is_some();
                    let changed = self
                        .output
                        .refresh_source((res.source_width, res.source_height));
                    if changed && !can_metal {
                        self.update_stream_config()?;
                    }
                    let (eff_w, eff_h) = self.output.frame_size((res.width, res.height), can_metal);

                    self.pacer
                        .reconfigure(self.target_fps, res.display_hz.max(1));
                    let mono_us = self.clock_origin.elapsed().as_micros() as u64;
                    if !self.pacer.should_accept(mono_us) {
                        drop(pb);
                        let (out_w, out_h) = self.last_output_size.unwrap_or((eff_w, eff_h));
                        self.pending_cursor = Some(scale_cursor_info_for_frame(
                            raw_cursor, src_w, src_h, out_w, out_h,
                        ));
                        if start.elapsed() >= budget {
                            return Ok(MacZeroCopyOutcome::Unchanged);
                        }
                        continue;
                    }

                    let (mut out_w, mut out_h) = (res.width, res.height);
                    if (eff_w, eff_h) != (res.width, res.height)
                        && let Some(scaler) = &self.metal_scaler
                    {
                        let taps = compute_metal_area_grid_taps(res.width, eff_w);
                        if let Some(scaled_pb) = scaler.scale_420v(&pb, eff_w, eff_h, taps) {
                            pb = scaled_pb;
                            out_w = eff_w;
                            out_h = eff_h;
                        } else if self.output.limit.is_some() {
                            warn!("Metal 缩小失败，改由 ScreenCaptureKit 执行协商缩放");
                            self.metal_scaler = None;
                            self.update_stream_config()?;
                            return Ok(MacZeroCopyOutcome::Unchanged);
                        }
                    }
                    match self.output.check_frame((out_w, out_h)) {
                        FrameAction::Accept => {}
                        FrameAction::Discard => return Ok(MacZeroCopyOutcome::Unchanged),
                        FrameAction::Rebuild => {
                            warn!(out_w, out_h, "SCK 重配后持续超限，绕过退避强制重建采集流");
                            drop(pb);
                            if self.try_recover_stream_inner(true)? && self.output.needs_rebuild() {
                                self.output.mark_rebuilt();
                            }
                            return Ok(MacZeroCopyOutcome::AccessLost);
                        }
                        FrameAction::Fail => {
                            return Err(AppError::Media(format!(
                                "SCK 重建后仍输出超出协商上限的帧：{out_w}×{out_h}"
                            )));
                        }
                    }

                    let aligned_cursor =
                        scale_cursor_info_for_frame(raw_cursor, src_w, src_h, out_w, out_h);
                    self.pending_cursor = None;
                    self.last_output_size = Some((out_w, out_h));

                    return Ok(MacZeroCopyOutcome::Frame(MacZeroCopyFrame {
                        pixel_buffer: pb,
                        display_id: self.selected_display_id,
                        width: out_w,
                        height: out_h,
                        pixel_format_fourcc: res.pixel_format,
                        capture_timestamp_us: res.capture_timestamp_us,
                        filter_epoch: res.filter_epoch,
                        cursor: Some(aligned_cursor),
                    }));
                }
                0 => {
                    // 无新视频样本时仅刷新光标，不制造运动帧或额外 IDR。
                    let raw_cursor = CursorInfo {
                        x: res.cursor_x,
                        y: res.cursor_y,
                        visible: res.cursor_visible != 0,
                        shape_update: None,
                    };
                    let src_w = res.source_width.max(1);
                    let src_h = res.source_height.max(1);
                    let (out_w, out_h) = self.last_output_size.unwrap_or((src_w, src_h));
                    self.pending_cursor = Some(scale_cursor_info_for_frame(
                        raw_cursor, src_w, src_h, out_w, out_h,
                    ));
                    return Ok(MacZeroCopyOutcome::Unchanged);
                }
                SCK_CURSOR_CONFIG_INDETERMINATE => {
                    self.cursor_config_state.mark_indeterminate();
                    self.pending_cursor = None;
                    self.request_cursor_recovery();
                    return Ok(MacZeroCopyOutcome::AccessLost);
                }
                _ => {
                    warn!("ScreenCaptureKit 采集流中断（code={code}），触发退避自动重建");
                    self.try_recover_stream()?;
                    return Ok(MacZeroCopyOutcome::AccessLost);
                }
            }
        }
    }

    /// 构造尚未启动底层 `SCStream` 的 `MacSckScreenCapturer` 初始状态。
    pub(super) fn build_unstarted(spec: SckInitSpec) -> Self {
        let SckInitSpec {
            pool,
            selected_display_id,
            selected_cg_display_id,
            target_fps,
            refresh_hz,
            preferred_fourcc,
            output,
            metal_scaler,
        } = spec;
        Self {
            pool,
            selected_display_id,
            selected_cg_display_id,
            target_fps,
            preferred_fourcc,
            output,
            excluded_windows: None,
            metal_scaler,
            pacer: FractionalFramePacer::new(target_fps, refresh_hz),
            clock_origin: Instant::now(),
            pending_cursor: None,
            last_output_size: None,
            cursor_config_state: SckCursorConfigState::new(CursorCaptureMode::Excluded),
            handle: ptr::null_mut(),
            last_cursor_recovery_attempt: None,
            last_rebuild_attempt: None,
            rebuild_backoff_ms: SCK_REBUILD_INITIAL_BACKOFF_MS,
        }
    }

    /// 计算传给底层 `SCStreamConfiguration` 的请求宽高（启用 Metal 面积平均缩小时传 `0` 采集原生全尺寸）。
    pub(super) fn sck_stream_target_dimensions(&self) -> (u32, u32) {
        if self.preferred_fourcc == K_CV_PIXEL_FORMAT_TYPE_420V && self.metal_scaler.is_some() {
            (0, 0)
        } else {
            self.output.desired.unwrap_or((0, 0))
        }
    }

    /// 销毁既有流并为指定 `CGDirectDisplayID` 启动新 `SCStream`（自动恢复实例级排除窗口列表）。
    pub(super) fn start_stream_for_cg_display(
        &mut self,
        cg_display_id: u32,
    ) -> Result<(), AppError> {
        let committed_mode = self.cursor_capture_mode();
        self.stop_stream();
        let (sck_w, sck_h) = self.sck_stream_target_dimensions();
        // SAFETY: 创建 Objective-C 采集桥接实例，启动失败立即销毁。
        let handle = unsafe {
            nndesk_sck_create(
                cg_display_id,
                sck_w,
                sck_h,
                i32::from(self.target_fps),
                self.preferred_fourcc,
                i32::from(committed_mode == CursorCaptureMode::Embedded),
            )
        };
        if handle.is_null() {
            return Err(AppError::Media(format!(
                "创建 ScreenCaptureKit 采集器失败（cg_display_id={cg_display_id}）"
            )));
        }
        // 每个非空原生句柄都消耗新代次；失败句柄也不得让后续启动回退 epoch 空间。
        let handle_generation = self.cursor_config_state.allocate_handle_generation();
        if let Some(excluded) = &self.excluded_windows {
            let _ = apply_handle_excluded_windows(handle, excluded);
        }
        // SAFETY: `handle` 非空且有效。
        let start_rc = unsafe { nndesk_sck_start(handle) };
        if start_rc != 0 {
            self.cursor_config_state.cancel_handle_allocation();
            // SAFETY: 启动失败立即释放。
            unsafe { nndesk_sck_destroy(handle) };
            return Err(map_sck_start_error(start_rc, cg_display_id));
        }
        self.handle = handle;
        self.selected_cg_display_id = cg_display_id;
        self.pacer.reset_phase();
        self.pending_cursor = None;
        self.last_output_size = None;
        self.last_rebuild_attempt = None;
        self.rebuild_backoff_ms = SCK_REBUILD_INITIAL_BACKOFF_MS;
        if let Err(err) = self.confirm_started_cursor_handle(handle_generation, committed_mode) {
            // 启动成功但光标形态未确认时 fail-closed，销毁半确认句柄并等待更新代次的重建。
            self.stop_stream();
            self.cursor_config_state.cancel_handle_allocation();
            self.cursor_config_state.mark_indeterminate();
            return Err(err);
        }
        Ok(())
    }

    /// 返回当前已选中采集显示器的底层 `CGDirectDisplayID`（未绑定时返回 `0`）。
    pub(crate) fn selected_cg_display_id(&self) -> u32 {
        self.selected_cg_display_id
    }

    /// 判断当前采集会话或全局注册表是否存在防窥排除窗口（如 Privacy Curtain）。
    pub(crate) fn has_excluded_windows(&self) -> bool {
        self.excluded_windows
            .as_ref()
            .is_some_and(|windows| !windows.is_empty())
            || ffi::has_global_excluded_windows()
    }

    /// 核对新句柄的原生光标形态与 epoch，再原子切换 Rust 的句柄代次确认空间。
    fn confirm_started_cursor_handle(
        &mut self,
        handle_generation: u64,
        committed_mode: CursorCaptureMode,
    ) -> Result<(), AppError> {
        // SAFETY: 调用前已完成原生启动，`self.handle` 在当前采集线程独占且有效。
        let (indeterminate, native_epoch, shows_cursor) = unsafe {
            (
                nndesk_sck_cursor_config_indeterminate(self.handle),
                nndesk_sck_cursor_config_epoch(self.handle),
                nndesk_sck_cursor_config_shows_cursor(self.handle),
            )
        };
        let native_mode = if shows_cursor {
            CursorCaptureMode::Embedded
        } else {
            CursorCaptureMode::Excluded
        };
        if indeterminate || native_mode != committed_mode {
            return Err(map_sck_cursor_error(SCK_CURSOR_CONFIG_INDETERMINATE));
        }
        if !self.cursor_config_state.on_handle_replaced(
            handle_generation,
            native_epoch,
            committed_mode,
        ) {
            return Err(AppError::InvalidState(format!(
                "ScreenCaptureKit 句柄代次 {handle_generation} 的启动确认已陈旧"
            )));
        }
        Ok(())
    }

    /// 收到流中断时按指数退避重建采集流；命中 TCC 权限拒绝（`PermissionDenied`）时立即上报不死循环。
    fn try_recover_stream(&mut self) -> Result<(), AppError> {
        self.try_recover_stream_inner(false).map(|_| ())
    }

    /// 执行一次采集流重建，返回 `Ok(true)` 表示已真实启动新的 `SCStream` 句柄。
    /// `bypass_backoff = true` 仅用于 `FrameAction::Rebuild` 超限强重建路径，杜绝命中退避早退误报 `Fail`。
    fn try_recover_stream_inner(&mut self, bypass_backoff: bool) -> Result<bool, AppError> {
        let now = Instant::now();
        if !bypass_backoff
            && let Some(prev) = self.last_rebuild_attempt
            && now.saturating_duration_since(prev) < Duration::from_millis(self.rebuild_backoff_ms)
        {
            return Ok(false);
        }
        self.last_rebuild_attempt = Some(now);
        self.stop_stream();

        let bindings = collect_mac_display_bindings();
        let Some(target) = select_recovery_display(
            &bindings,
            self.selected_cg_display_id,
            self.selected_display_id,
        ) else {
            self.rebuild_backoff_ms = (self.rebuild_backoff_ms * 2).min(SCK_REBUILD_MAX_BACKOFF_MS);
            return Ok(false);
        };

        self.selected_display_id = target.info.id;
        let source = (target.info.width, target.info.height);
        if self.selected_cg_display_id != 0 && self.selected_cg_display_id != target.cg_display_id {
            self.output.select_display(source);
        } else {
            self.output.refresh_source(source);
        }
        match self.start_stream_for_cg_display(target.cg_display_id) {
            Ok(()) => Ok(true),
            Err(err @ AppError::PermissionDenied(_)) => Err(err),
            Err(err) => {
                self.rebuild_backoff_ms =
                    (self.rebuild_backoff_ms * 2).min(SCK_REBUILD_MAX_BACKOFF_MS);
                warn!(
                    backoff_ms = self.rebuild_backoff_ms,
                    "SCK 自动重建失败，稍后重试：{err}"
                );
                Ok(false)
            }
        }
    }

    /// 停止并销毁底层 `SCStream` 桥接句柄。
    pub(super) fn stop_stream(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: `self.handle` 由本实例独占持有。
            unsafe { nndesk_sck_destroy(self.handle) };
            self.handle = ptr::null_mut();
        }
    }
}
