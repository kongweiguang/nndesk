//! macOS VideoToolbox 零拷贝异步输出回调与 `JitEncodeScheduler` 引擎耗时采样状态槽（`mac_vt_zero_copy` 私有子模块）。
//!
//! @author kongweiguang

use std::{
    collections::VecDeque,
    ffi::c_void,
    sync::{Arc, Mutex},
    time::Instant,
};

use nndesk_session_core::{AppError, ports::media::EncodedPacketMeta};

use crate::codec::{
    mac_vt_ffi::{
        CmSampleBufferRef, K_VT_ENCODE_INFO_FRAME_DROPPED, OsStatus,
        mac_vt_sample::decode_vt_encoded_sample_to_annex_b,
    },
    mac_vt_policy::{JitEncodeScheduler, VT_INVALID_SESSION_ERR},
};

/// 零拷贝编码完成回调唤醒钩子（供 `mac_vram_host` 编码线程在 `in_flight` 释放瞬间 0us 唤醒）。
pub type ZeroCopyEncoderWakeFn = Arc<dyn Fn() + Send + Sync>;

/// 单帧零拷贝异步编码完成的产物数据包。
pub struct ZeroCopyEncodedOutput {
    pub display_id: u16,
    pub capture_timestamp_us: u64,
    pub is_keepalive: bool,
    pub meta: EncodedPacketMeta,
    pub payload: Vec<u8>,
}

/// 在途帧上下文：通过 `session_epoch` 严格隔离旧销毁会话的残余回调。
#[derive(Clone, Copy)]
pub(super) struct InFlightFrameRecord {
    pub token: usize,
    pub session_epoch: u64,
    pub display_id: u16,
    pub capture_timestamp_us: u64,
    pub is_keepalive: bool,
    pub submit_mono_us: u64,
    pub req_key_gen: u64,
    pub requested_key: bool,
}

/// 编码线程与 VideoToolbox 后台回调线程共享的异步流水与 JIT 估算状态。
pub(super) struct AsyncZeroCopyInner {
    pub session_epoch: u64,
    pub next_token: usize,
    pub in_flight_records: VecDeque<InFlightFrameRecord>,
    pub completed_outputs: VecDeque<Result<ZeroCopyEncodedOutput, OsStatus>>,
    pub jit: JitEncodeScheduler,
    pub force_key_gen: u64,
    pub in_flight_key_gen: u64,
    pub satisfied_key_gen: u64,
    pub last_format_ptr: usize,
    pub invalid_session_flagged: bool,
}

impl AsyncZeroCopyInner {
    /// 构造初始化异步共享状态。
    pub(super) fn new() -> Self {
        Self {
            session_epoch: 0,
            next_token: 0,
            in_flight_records: VecDeque::with_capacity(4),
            completed_outputs: VecDeque::with_capacity(4),
            jit: JitEncodeScheduler::new(),
            force_key_gen: 1,
            in_flight_key_gen: 0,
            satisfied_key_gen: 0,
            last_format_ptr: 0,
            invalid_session_flagged: false,
        }
    }

    /// 消费匹配的在途帧记录并立即更新 `JitEncodeScheduler` 引擎耗时 EWMA。
    pub(super) fn take_matching_record(
        &mut self,
        token: usize,
        vt_done_us: u64,
        valid_out: bool,
        status: OsStatus,
    ) -> Option<InFlightFrameRecord> {
        let pos = self
            .in_flight_records
            .iter()
            .position(|r| r.token == token)?;
        let rec = self.in_flight_records.remove(pos)?;
        if rec.session_epoch != self.session_epoch {
            return None;
        }
        self.jit
            .on_completed(rec.submit_mono_us, vt_done_us, valid_out, rec.requested_key);
        if !valid_out && rec.requested_key && self.in_flight_key_gen == rec.req_key_gen {
            self.in_flight_key_gen = 0;
        }
        if status == VT_INVALID_SESSION_ERR {
            self.invalid_session_flagged = true;
        }
        Some(rec)
    }

    /// 将提取完成的 Annex-B 帧推入完成队列并更新关键帧世代状态。
    pub(super) fn commit_extracted_sample(
        &mut self,
        rec: InFlightFrameRecord,
        vt_done_us: u64,
        payload: Vec<u8>,
        extract_res: Result<(bool, usize), AppError>,
    ) {
        if rec.session_epoch != self.session_epoch {
            return;
        }
        match extract_res {
            Ok((is_sync, fmt_addr)) => {
                if !is_sync && self.last_format_ptr != 0 && fmt_addr != self.last_format_ptr {
                    self.force_key_gen = self.force_key_gen.wrapping_add(1).max(1);
                }
                self.last_format_ptr = fmt_addr;
                if is_sync {
                    if rec.req_key_gen > self.satisfied_key_gen {
                        self.satisfied_key_gen = rec.req_key_gen;
                    }
                    if self.in_flight_key_gen == rec.req_key_gen {
                        self.in_flight_key_gen = 0;
                    }
                } else if rec.requested_key && self.in_flight_key_gen == rec.req_key_gen {
                    self.in_flight_key_gen = 0;
                }
                let enc_us = vt_done_us
                    .saturating_sub(rec.submit_mono_us)
                    .min(u64::from(u32::MAX)) as u32;
                self.completed_outputs.push_back(Ok(ZeroCopyEncodedOutput {
                    display_id: rec.display_id,
                    capture_timestamp_us: rec.capture_timestamp_us,
                    is_keepalive: rec.is_keepalive,
                    meta: EncodedPacketMeta {
                        is_keyframe: is_sync,
                        encode_time_us: enc_us,
                        is_hdr10: false,
                        is_chroma_444: false,
                    },
                    payload,
                }));
            }
            Err(_) => {
                if rec.requested_key && self.in_flight_key_gen == rec.req_key_gen {
                    self.in_flight_key_gen = 0;
                }
            }
        }
    }
}

/// 跨回调线程共享的时钟基准、互斥状态与唤醒器容器。
pub(super) struct AsyncZeroCopyShared {
    pub clock_origin: Instant,
    pub mutex: Mutex<AsyncZeroCopyInner>,
    /// 回调复用字节缓冲池（避免每帧在 VideoToolbox 回调线程分配 `Vec::with_capacity(64 KiB)`）。
    pub payload_pool: Mutex<Vec<Vec<u8>>>,
    pub waker: Option<ZeroCopyEncoderWakeFn>,
}

impl AsyncZeroCopyShared {
    /// 从回调复用池取回一块预清空缓冲，池空时才按 64 KiB 初始容量分配。
    pub(super) fn take_payload_buf(&self) -> Vec<u8> {
        let mut guard = self.payload_pool.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .pop()
            .map(|mut b| {
                b.clear();
                b
            })
            .unwrap_or_else(|| Vec::with_capacity(64 * 1024))
    }

    /// 将已消费完或提取失败的缓冲归还复用池（限制最大保留 4 块防极端突发常驻内存膨胀）。
    pub(super) fn recycle_payload_buf(&self, mut buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > 4 * 1024 * 1024 {
            return;
        }
        buf.clear();
        let mut guard = self.payload_pool.lock().unwrap_or_else(|p| p.into_inner());
        if guard.len() < 4 {
            guard.push(buf);
        }
    }

    /// 返回相对编码器启动基准的单调递增微秒时间戳。
    pub(super) fn now_mono_us(&self) -> u64 {
        self.clock_origin.elapsed().as_micros() as u64
    }
}

/// VideoToolbox 零拷贝异步输出回调：第一时间采样引擎完成时刻更新 `JitEncodeScheduler`，提取 Annex-B 并唤醒编码线程。
pub(super) unsafe extern "C" fn vt_zero_copy_output_callback(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    sample_buffer: CmSampleBufferRef,
) {
    if output_callback_ref_con.is_null() {
        return;
    }
    // SAFETY: `output_callback_ref_con` 指向 `MacVtZeroCopyEncoder::shared` 堆稳定地址。
    let shared = unsafe { &*output_callback_ref_con.cast::<AsyncZeroCopyShared>() };
    let vt_done_us = shared.now_mono_us();
    let valid_out = status == 0
        && (info_flags & K_VT_ENCODE_INFO_FRAME_DROPPED) == 0
        && !sample_buffer.is_null();

    let Some(record) = shared
        .mutex
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take_matching_record(source_frame_ref_con as usize, vt_done_us, valid_out, status)
    else {
        return;
    };

    if !valid_out {
        if status != 0 {
            shared
                .mutex
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .completed_outputs
                .push_back(Err(status));
        }
        if let Some(waker) = &shared.waker {
            waker();
        }
        return;
    }

    let mut payload = shared.take_payload_buf();
    let extract_res =
        decode_vt_encoded_sample_to_annex_b(status, info_flags, sample_buffer, &mut payload);
    if extract_res.is_err() {
        shared.recycle_payload_buf(payload);
        shared
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commit_extracted_sample(record, vt_done_us, Vec::new(), extract_res);
    } else {
        shared
            .mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .commit_extracted_sample(record, vt_done_us, payload, extract_res);
    }

    if let Some(waker) = &shared.waker {
        waker();
    }
}
