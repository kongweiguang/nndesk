//! PipeWire 流事件 C 回调（状态变化、格式协商、Latest-Frame-Wins 帧提取与安全 MemFd 映射）子模块。
//!
//! 拆离自 `linux_pipewire_dl.rs` 以隔离 `unsafe extern "C"` 回调与 Rust 流句柄管理。
//!
//! @author kongweiguang

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use nndesk_session_core::ports::media::{CapturedFrame, PixelFormat};
use tracing::{debug, warn};

use super::{
    ffi::{
        PW_STREAM_STATE_ERROR, PW_STREAM_STATE_PAUSED, PW_STREAM_STATE_STREAMING,
        PW_STREAM_STATE_UNCONNECTED, PipeWireApi, PwBuffer, PwStream, SPA_CHUNK_FLAG_CORRUPTED,
        SPA_DATA_DMA_BUF, SPA_DATA_MEM_FD, SPA_DATA_MEM_PTR, SPA_PARAM_FORMAT,
        SPA_VIDEO_FORMAT_BGRA, SPA_VIDEO_FORMAT_BGRX, SPA_VIDEO_FORMAT_RGBA, SPA_VIDEO_FORMAT_RGBX,
        SpaPod,
    },
    spa_pod::{build_param_buffers_pod, parse_video_format_pod},
};
use crate::frame_pool::{AtomicLatestFrameSlot, FrameBufferPool};

/// PipeWire 回调线程与采集消费者之间的共享状态。
pub(super) struct PipeWireStreamCallbackState {
    pub(super) api: &'static PipeWireApi,
    pub(super) stream: *mut PwStream,
    pub(super) display_id: u16,
    pub(super) pool: FrameBufferPool,
    pub(super) latest_slot: Arc<AtomicLatestFrameSlot<CapturedFrame>>,
    pub(super) negotiated_width: AtomicU32,
    pub(super) negotiated_height: AtomicU32,
    pub(super) negotiated_format: AtomicU32,
    pub(super) has_streamed: AtomicBool,
    pub(super) stream_dead: AtomicBool,
}

// === PipeWire C 回调 ===

/// PipeWire 流状态变更回调：在进入错误/断开/停止流状态时置位 `stream_dead` 唤醒消费者重建。
pub(super) unsafe extern "C" fn on_stream_state_changed(
    user_data: *mut c_void,
    old: c_int,
    state: c_int,
    error: *const c_char,
) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: `user_data` 由 `PipeWireDlStream::connect` 绑定且在线程停止前始终有效。
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };
    let err_text = if error.is_null() {
        ""
    } else {
        // SAFETY: PipeWire 保证非空错误消息为 NUL 结尾 C 字符串。
        unsafe { CStr::from_ptr(error) }.to_str().unwrap_or("")
    };
    debug!(old, state, err_text, "PipeWire 流状态变化");

    match state {
        PW_STREAM_STATE_STREAMING => {
            st.has_streamed.store(true, Ordering::Release);
        }
        PW_STREAM_STATE_PAUSED if old == PW_STREAM_STATE_STREAMING => {
            st.stream_dead.store(true, Ordering::Release);
            st.latest_slot.close();
        }
        PW_STREAM_STATE_ERROR | PW_STREAM_STATE_UNCONNECTED => {
            if !err_text.is_empty() {
                warn!("PipeWire 采集流异常退出：{err_text}");
            }
            st.stream_dead.store(true, Ordering::Release);
            st.latest_slot.close();
        }
        _ => {}
    }
}

/// PipeWire 格式参数协商回调：解析协商后的像素格式与宽高，并确认 `MemPtr | MemFd` 缓冲类型。
pub(super) unsafe extern "C" fn on_stream_param_changed(
    user_data: *mut c_void,
    id: u32,
    param: *const SpaPod,
) {
    if user_data.is_null() || id != SPA_PARAM_FORMAT || param.is_null() {
        return;
    }
    // SAFETY: `user_data` 指向有效回调状态，`param` 为 PipeWire 线程循环内的有效 SPA POD。
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };
    let Some(parsed) = (unsafe { parse_video_format_pod(param) }) else {
        return;
    };

    st.negotiated_width.store(parsed.width, Ordering::Release);
    st.negotiated_height.store(parsed.height, Ordering::Release);
    st.negotiated_format.store(parsed.format, Ordering::Release);
    debug!(
        width = parsed.width,
        height = parsed.height,
        spa_format = parsed.format,
        "PipeWire 视频格式协商完成"
    );

    let buffer_pod = build_param_buffers_pod((1 << SPA_DATA_MEM_PTR) | (1 << SPA_DATA_MEM_FD));
    let params = [buffer_pod.as_ptr().cast::<SpaPod>()];
    // SAFETY: 在 PipeWire 回调线程内更新本流缓冲参数。
    let _ = unsafe { (st.api.pw_stream_update_params)(st.stream, params.as_ptr(), 1) };
}

/// PipeWire 帧到达回调：排空队列仅保留最新一帧（Latest-Frame-Wins），转码/拷贝为 `BGRA8` 投递槽位。
pub(super) unsafe extern "C" fn on_stream_process(user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    // SAFETY: `user_data` 在流销毁与线程停止前始终有效。
    let st = unsafe { &*user_data.cast::<PipeWireStreamCallbackState>() };

    // 1. 排空队列，只保留最新一帧，立即归还过期缓冲避免 PipeWire 缓冲池耗尽。
    let mut latest_buf: *mut PwBuffer = ptr::null_mut();
    loop {
        // SAFETY: 在 PipeWire process 回调内调用 dequeue/queue。
        let next = unsafe { (st.api.pw_stream_dequeue_buffer)(st.stream) };
        if next.is_null() {
            break;
        }
        if !latest_buf.is_null() {
            unsafe {
                let _ = (st.api.pw_stream_queue_buffer)(st.stream, latest_buf);
            }
        }
        latest_buf = next;
    }

    if latest_buf.is_null() {
        return;
    }

    // 2. 从最新缓冲提取像素数据并归还缓冲给 PipeWire。
    let frame_opt = unsafe { extract_bgra_frame_from_pw_buffer(st, latest_buf) };
    // SAFETY: 完成拷贝后立刻归还缓冲。
    unsafe {
        let _ = (st.api.pw_stream_queue_buffer)(st.stream, latest_buf);
    }

    if let Some(frame) = frame_opt
        && let Some(evicted) = st.latest_slot.push(frame)
    {
        st.pool.recycle(evicted.data);
    }
}

/// `SPA_DATA_MemFd` 临时 `mmap` 映射的 RAII 守卫，确保退出函数时严格配对 `munmap`。
struct MappedFdGuard {
    base: *mut c_void,
    len: usize,
}

impl Drop for MappedFdGuard {
    /// 解除 `mmap` 映射，避免进程虚拟地址空间泄漏。
    fn drop(&mut self) {
        if !self.base.is_null() && self.len > 0 {
            // SAFETY: `self.base` 与 `self.len` 来自上方配对成功的 `libc::mmap`。
            unsafe {
                let _ = libc::munmap(self.base, self.len);
            }
            self.base = ptr::null_mut();
        }
    }
}

/// 将 `PwBuffer` 中的内存帧安全拷贝为紧凑 `BGRA8` `CapturedFrame`（兼容 `BGRA`/`BGRx`/`RGBA`/`RGBx`）。
///
/// B15 与安全约束：
/// - 显式校验 `d0.data_type`，绝不对 `SPA_DATA_DmaBuf` 或未知类型盲目解引用 `d0.data`；
/// - `SPA_DATA_MemFd` 未预映射时按页对齐安全 `mmap` 并由 RAII 守卫 `munmap`，严格遵守 `d0.mapoffset`；
/// - 拒绝负 `chunk.stride < 0`，杜绝把底朝上缓冲误按默认正步长读取导致花屏或越界。
unsafe fn extract_bgra_frame_from_pw_buffer(
    st: &PipeWireStreamCallbackState,
    pw_buf: *mut PwBuffer,
) -> Option<CapturedFrame> {
    // SAFETY: 由调用方保证 `pw_buf` 非空且在 queue_buffer 之前有效。
    let spa_buf = unsafe { (*pw_buf).buffer };
    if spa_buf.is_null() {
        return None;
    }
    let n_datas = unsafe { (*spa_buf).n_datas };
    let datas = unsafe { (*spa_buf).datas };
    if n_datas == 0 || datas.is_null() {
        return None;
    }
    let d0 = unsafe { &*datas };
    if d0.chunk.is_null() {
        return None;
    }
    let chunk = unsafe { &*d0.chunk };
    if (chunk.flags & SPA_CHUNK_FLAG_CORRUPTED) != 0 || chunk.size == 0 || chunk.stride < 0 {
        return None;
    }

    let width = st.negotiated_width.load(Ordering::Acquire);
    let height = st.negotiated_height.load(Ordering::Acquire);
    let format = st.negotiated_format.load(Ordering::Acquire);
    if width == 0 || height == 0 {
        return None;
    }

    let dst_stride = width.checked_mul(4)?;
    let src_stride = if chunk.stride > 0 {
        chunk.stride as usize
    } else {
        dst_stride as usize
    };
    let offset = chunk.offset as usize;
    let total_avail = (d0.maxsize as usize).min(offset.saturating_add(chunk.size as usize));
    let needed_end = offset.checked_add(src_stride.checked_mul(height as usize)?)?;
    if total_avail < needed_end || src_stride < dst_stride as usize {
        return None;
    }

    let _mmap_guard: Option<MappedFdGuard>;
    let data_base: *const u8 = match d0.data_type {
        SPA_DATA_MEM_PTR => {
            if d0.data.is_null() {
                return None;
            }
            _mmap_guard = None;
            d0.data.cast::<u8>()
        }
        SPA_DATA_MEM_FD => {
            if !d0.data.is_null() {
                _mmap_guard = None;
                d0.data.cast::<u8>()
            } else {
                if d0.fd < 0 || d0.fd > i64::from(c_int::MAX) {
                    return None;
                }
                let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
                let raw_off = u64::from(d0.mapoffset);
                let aligned_off = (raw_off / page_size) * page_size;
                let delta = (raw_off - aligned_off) as usize;
                let map_len = delta.checked_add(needed_end)?;
                let mapped = unsafe {
                    libc::mmap(
                        ptr::null_mut(),
                        map_len,
                        libc::PROT_READ,
                        libc::MAP_SHARED,
                        d0.fd as c_int,
                        aligned_off as libc::off_t,
                    )
                };
                if mapped == libc::MAP_FAILED || mapped.is_null() {
                    return None;
                }
                _mmap_guard = Some(MappedFdGuard {
                    base: mapped,
                    len: map_len,
                });
                unsafe { mapped.cast::<u8>().add(delta) }
            }
        }
        SPA_DATA_DMA_BUF => {
            // DMA-BUF 需要 EGL/VAAPI 或 DMA_BUF_IOCTL_SYNC 导入，严禁直接解引用裸指针。
            debug!("PipeWire 交付未映射的 SPA_DATA_DmaBuf 缓冲，安全跳过以避免非法内存解引用");
            return None;
        }
        unknown => {
            debug!(
                data_type = unknown,
                "PipeWire 交付未知 SPA 数据类型，安全跳过"
            );
            return None;
        }
    };

    // SAFETY: 已按 `data_type` 校验指针来源且 `offset + src_stride * height <= d0.maxsize`。
    let src_slice =
        unsafe { std::slice::from_raw_parts(data_base.add(offset), needed_end - offset) };

    let total_bytes = (dst_stride as usize).checked_mul(height as usize)?;
    let mut pooled = st.pool.acquire_sized(total_bytes);
    let dst = pooled.as_vec_mut();
    let row_bytes = dst_stride as usize;

    for row in 0..height as usize {
        let src_row = &src_slice[row * src_stride..row * src_stride + row_bytes];
        let dst_row = &mut dst[row * row_bytes..(row + 1) * row_bytes];
        match format {
            SPA_VIDEO_FORMAT_BGRA => {
                dst_row.copy_from_slice(src_row);
            }
            SPA_VIDEO_FORMAT_BGRX => {
                dst_row.copy_from_slice(src_row);
                for px in dst_row.as_chunks_mut::<4>().0 {
                    px[3] = 0xFF;
                }
            }
            SPA_VIDEO_FORMAT_RGBA | SPA_VIDEO_FORMAT_RGBX => {
                let opaque = format == SPA_VIDEO_FORMAT_RGBX;
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = if opaque { 0xFF } else { s[3] };
                }
            }
            _ => {
                dst_row.copy_from_slice(src_row);
            }
        }
    }

    Some(CapturedFrame {
        display_id: st.display_id,
        width,
        height,
        stride: dst_stride,
        pixel_format: PixelFormat::Bgra8,
        capture_timestamp_us: now_unix_micros(),
        dirty_rects: Vec::new(),
        data: pooled.into_vec(),
        cursor: None,
    })
}

// === 纯 Rust SPA POD 构造与解析（免 libclang / spa C 头文件依赖） ===

/// 返回当前 UNIX 微秒时间戳。
fn now_unix_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}
