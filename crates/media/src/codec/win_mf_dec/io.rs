//! Media Foundation 硬件解码器样本投递、异步输出轮询与 `BGRA8` 帧提取。
//!
//! 设计原因：将热路径 I/O 与 `STREAM_CHANGE` 重协商逻辑从激活及 HEVC 4:4:4 热切路由中拆离，维持清晰模块职责。
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    time::{Duration, Instant},
};

use nndesk_session_core::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat},
};
use tracing::debug;
use windows::{
    Win32::Media::MediaFoundation::{
        IMFDXGIBuffer, IMFMediaBuffer, IMFSample, MF_E_NOTACCEPTING,
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MFT_OUTPUT_DATA_BUFFER,
    },
    core::Interface,
};

use super::MfHardwareDecoder;
use crate::codec::{
    win_mf_common::{
        allocate_output_sample, create_memory_sample, query_output_stream_requirements,
    },
    win_mf_d3d::{DirectBgraOutputSpec, try_convert_dxgi_nv12_direct_to_bgra},
    win_mf_dec_format::{
        SurfaceExtractSpec, convert_scratch_surface_to_bgra, extract_decoder_surface_to_scratch,
        select_decoder_output_type,
    },
};

const ASYNC_DECODE_EVENT_TIMEOUT_MS: u64 = 200;

impl MfHardwareDecoder {
    /// 将单帧压缩包封装为 `IMFSample` 并投递到硬件解码 MFT 输入流 0。
    pub(super) fn feed_packet(&mut self, packet: &EncodedFrame) -> Result<(), AppError> {
        let timestamp_100ns = (packet.header.capture_timestamp_us as i64).saturating_mul(10);
        let sample = create_memory_sample(&packet.payload, timestamp_100ns, 166_667)?;
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_DECODE_EVENT_TIMEOUT_MS);
            while self.events.need_input == 0 {
                if !self.events.wait_for_event_until(deadline)? {
                    return Err(AppError::Media(
                        "MF 异步硬件解码器等待 NEED_INPUT 超时".to_owned(),
                    ));
                }
            }
        }
        // SAFETY: 将样本送入输入流 0；仅在接收成功后扣减异步 `need_input` 计数。
        let res = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        let accepted = match res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                // 暂存已输出样本而非静默丢弃，确保下一轮 `poll_decoded_sample` 完整交付。
                if self.pending_output_sample.is_none()
                    && let Some(drained) = self.poll_decoded_sample_raw()?
                {
                    self.pending_output_sample = Some(drained);
                }
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .map_err(|e| AppError::Media(format!("MF 解码器 ProcessInput 失败：{e}")))
            }
            Err(err) => Err(AppError::Media(format!(
                "MF 解码器 ProcessInput 失败：{err}"
            ))),
        };
        if accepted.is_ok() {
            self.packets_fed_to_mft += 1;
            if self.events.is_async() {
                self.events.need_input = self.events.need_input.saturating_sub(1);
            }
        }
        accepted
    }

    /// 轮询硬件解码 MFT 输出样本，优先吐出 `MF_E_NOTACCEPTING` 期间暂存的样本以免丢帧。
    pub(super) fn poll_decoded_sample(&mut self) -> Result<Option<IMFSample>, AppError> {
        if let Some(stashed) = self.pending_output_sample.take() {
            return Ok(Some(stashed));
        }
        self.poll_decoded_sample_raw()
    }

    /// 直接轮询硬件解码 MFT 输出样本，自动处理异步事件令牌与 `STREAM_CHANGE` 输出重协商。
    fn poll_decoded_sample_raw(&mut self) -> Result<Option<IMFSample>, AppError> {
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_DECODE_EVENT_TIMEOUT_MS);
            while self.events.have_output == 0
                && self.events.need_input == 0
                && self.events.wait_for_event_until(deadline)?
            {}
            if self.events.have_output == 0 {
                return Ok(None);
            }
            self.events.have_output -= 1;
        }

        for _ in 0..4 {
            let preallocated = (!self.provides_output_samples)
                .then(|| allocate_output_sample(self.output_sample_size.max(1920 * 1080 * 4)))
                .transpose()?;
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(preallocated),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            // SAFETY: 立即接管 `ManuallyDrop` 字段释放 COM 引用。
            let res = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) };

            match res {
                Ok(()) => return Ok(sample),
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.output_format =
                        select_decoder_output_type(&self.transform, self.stream_hint)?;
                    debug!(pixel_format = ?self.output_format.pixel_format, width = self.output_format.display_width, height = self.output_format.display_height, "MF 硬件解码器 STREAM_CHANGE 按真实位深重协商完成");
                    (self.provides_output_samples, self.output_sample_size) =
                        query_output_stream_requirements(&self.transform)?;
                }
                Err(err) => {
                    return Err(AppError::Media(format!(
                        "MF 硬件解码器 ProcessOutput 失败：{err}"
                    )));
                }
            }
        }
        Ok(None)
    }

    /// 将解码输出 `IMFSample` 优先经 DXGI NV12 直转或暂存表面转换路径写入目标 `BGRA8` 缓冲。
    pub(super) fn sample_to_bgra_frame(
        &mut self,
        sample: &IMFSample,
        packet: &EncodedFrame,
        started: Instant,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<DecodedFrame, AppError> {
        let fmt = self.output_format;
        let (width, height) = (fmt.display_width & !1, fmt.display_height & !1);
        let coded_h = fmt.coded_height.max(height);
        if width == 0 || height == 0 {
            return Err(AppError::Media(
                "硬件解码器尚未提供有效输出分辨率".to_owned(),
            ));
        }
        // SAFETY: 读取样本首个缓冲。
        let buffer: IMFMediaBuffer = unsafe {
            sample
                .GetBufferByIndex(0)
                .map_err(|err| AppError::Media(format!("获取解码输出缓冲失败：{err}")))?
        };
        let bgra_stride = width * 4;
        let target_len = (bgra_stride as usize) * (height as usize);
        if dst_bgra.capacity() == 0 {
            *dst_bgra = vec![0u8; target_len];
        } else if dst_bgra.len() != target_len {
            dst_bgra.resize(target_len, 0);
        }

        let out_spec = DirectBgraOutputSpec {
            width,
            height,
            bgra_stride,
        };
        let direct_converted = buffer
            .cast::<IMFDXGIBuffer>()
            .ok()
            .zip(self.d3d11.as_ref())
            .is_some_and(|(dxgi_buf, d3d)| {
                try_convert_dxgi_nv12_direct_to_bgra(
                    d3d,
                    &mut self.staging,
                    &dxgi_buf,
                    out_spec,
                    &mut self.scratch.uv,
                    dst_bgra,
                )
                .unwrap_or(false)
            });
        if !direct_converted {
            let layout = extract_decoder_surface_to_scratch(
                &buffer,
                self.d3d11.as_ref(),
                &mut self.staging,
                SurfaceExtractSpec {
                    output_format: self.output_format,
                    width,
                    height,
                    coded_h,
                },
                &mut self.scratch.surface,
            )?;
            convert_scratch_surface_to_bgra(layout, out_spec, &mut self.scratch, dst_bgra)?;
        }
        Ok(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width,
            height,
            stride: bgra_stride,
            pixel_format: PixelFormat::Bgra8,
            data: std::mem::take(dst_bgra),
        })
    }
}
