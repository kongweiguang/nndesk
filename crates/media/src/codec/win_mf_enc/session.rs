//! Media Foundation 硬件编码 MFT 会话优雅排空与彻底销毁生命周期辅助模块：
//! 严格按 `NOTIFY_END_OF_STREAM -> COMMAND_DRAIN -> 有界等待排空 -> NOTIFY_END_STREAMING -> IMFShutdown::Shutdown -> ShutdownObject`
//! 顺序释放 RTWorkQ 后台工作线程对 `IMFDXGIDeviceManager` 及输入/输出 D3D11 表面的占用。
//!
//! @author kongweiguang

use std::{
    mem::ManuallyDrop,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use nndesk_session_core::AppError;
use windows::{
    Win32::Media::MediaFoundation::{
        IMFActivate, IMFMediaEventGenerator, IMFSample, IMFShutdown, IMFTransform,
        METransformDrainComplete, METransformHaveOutput, MF_E_NO_EVENTS_AVAILABLE,
        MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
        MF_EVENT_FLAG_NO_WAIT, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_OUTPUT_DATA_BUFFER,
    },
    core::Interface,
};

use crate::codec::{
    win_mf_common::{
        AsyncMftEvents, allocate_output_sample, query_output_stream_requirements,
        read_encoded_sample_into_vec,
    },
    win_mf_tuning::renegotiate_encoder_output_type,
};

const ASYNC_DRAIN_SHUTDOWN_TIMEOUT_MS: u64 = 200;
const ASYNC_ENCODE_EVENT_TIMEOUT_MS: u64 = 400;

static MF_ENC_DRAIN_TEARDOWN_COUNT: AtomicU64 = AtomicU64::new(0);

/// 返回进程启动以来 MF 硬件编码器执行「先排空销毁旧 MFT 会话、后建新会话」的累计完成次数。
pub fn mf_enc_teardown_before_rebuild_count() -> u64 {
    MF_ENC_DRAIN_TEARDOWN_COUNT.load(Ordering::Acquire)
}

/// 递增进程级「重建前已先排空销毁旧 MF 会话」计数器（供外置测试核验生命周期顺序）。
pub(crate) fn record_mf_enc_rebuild_teardown() {
    MF_ENC_DRAIN_TEARDOWN_COUNT.fetch_add(1, Ordering::Release);
}

pub(crate) struct ActiveMftEncoderSession {
    pub(crate) events: AsyncMftEvents,
    pub(crate) transform: IMFTransform,
    pub(crate) activate: IMFActivate,
}

impl ActiveMftEncoderSession {
    /// 严格按异步/同步 MFT 规范排空在途输出并彻底关闭底层 RTWorkQ 与硬件编码会话。
    pub(crate) fn drain_and_shutdown(self, provides_output_samples: bool, output_sample_size: u32) {
        let is_async = self.events.is_async();
        // SAFETY: 依次发送 EOS -> DRAIN -> 有界排空输出 -> END_STREAMING -> Shutdown -> ShutdownObject。
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            if is_async {
                if let Ok(ev_gen) = self.transform.cast::<IMFMediaEventGenerator>() {
                    let deadline =
                        Instant::now() + Duration::from_millis(ASYNC_DRAIN_SHUTDOWN_TIMEOUT_MS);
                    loop {
                        match ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                            Ok(ev) => {
                                let kind = ev.GetType().unwrap_or(0);
                                if kind == METransformHaveOutput.0 as u32 {
                                    discard_one_output(
                                        &self.transform,
                                        provides_output_samples,
                                        output_sample_size,
                                    );
                                } else if kind == METransformDrainComplete.0 as u32 {
                                    break;
                                }
                            }
                            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                                if Instant::now() >= deadline {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(_) => break,
                        }
                    }
                }
            } else {
                for _ in 0..16 {
                    if !discard_one_output(
                        &self.transform,
                        provides_output_samples,
                        output_sample_size,
                    ) {
                        break;
                    }
                }
            }
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }

    /// 等待异步 NeedInput 令牌后推送单帧输入 `IMFSample`（遇到 `NOTACCEPTING` 先排空一帧输出再重试）。
    pub(crate) fn feed_input_sample(
        &mut self,
        sample: &IMFSample,
        provides_output_samples: &mut bool,
        output_sample_size: &mut u32,
    ) -> Result<(), AppError> {
        if self.events.is_async() {
            self.events.drain_nonblocking()?;
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            while self.events.need_input == 0 && self.events.wait_for_event_until(deadline)? {}
            if self.events.need_input == 0 {
                return Err(AppError::Timeout(
                    "异步编码器等待 NeedInput 超时".to_owned(),
                ));
            }
        }
        // SAFETY: `sample` 含完整帧数据，提交到输入流 0。
        let res = unsafe { self.transform.ProcessInput(0, sample, 0) };
        let accepted = match res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                let mut discard = Vec::new();
                if matches!(
                    poll_session_output_once(
                        &self.transform,
                        provides_output_samples,
                        output_sample_size,
                        &mut discard,
                    ),
                    Ok((true, _))
                ) && self.events.is_async()
                {
                    let _ = self.events.drain_nonblocking();
                    self.events.have_output = self.events.have_output.saturating_sub(1);
                }
                unsafe { self.transform.ProcessInput(0, sample, 0) }
                    .map_err(|e| AppError::Media(format!("MF 编码器 ProcessInput 失败：{e}")))
            }
            Err(err) => Err(AppError::Media(format!(
                "MF 编码器 ProcessInput 失败：{err}"
            ))),
        };
        if accepted.is_ok() && self.events.is_async() {
            self.events.need_input = self.events.need_input.saturating_sub(1);
        }
        accepted
    }

    /// 等待异步 HaveOutput 令牌后拉取一帧硬件编码输出比特流。
    pub(crate) fn pull_encoded_output(
        &mut self,
        provides_output_samples: &mut bool,
        output_sample_size: &mut u32,
        out: &mut Vec<u8>,
    ) -> Result<(bool, bool), AppError> {
        out.clear();
        if self.events.is_async() {
            let deadline = Instant::now() + Duration::from_millis(ASYNC_ENCODE_EVENT_TIMEOUT_MS);
            self.events.drain_nonblocking()?;
            while self.events.have_output == 0 && self.events.wait_for_event_until(deadline)? {}
            if self.events.have_output == 0 {
                return Ok((false, false));
            }
            self.events.have_output -= 1;
        }
        poll_session_output_once(
            &self.transform,
            provides_output_samples,
            output_sample_size,
            out,
        )
    }
}

/// 在排空关闭旧 MFT 阶段取出并丢弃一帧残余输出样本，以释放 RTWorkQ 对 D3D11 表面的持有。
unsafe fn discard_one_output(transform: &IMFTransform, provides: bool, sample_size: u32) -> bool {
    let pre = (!provides)
        .then(|| allocate_output_sample(sample_size.max(256 * 1024)).ok())
        .flatten();
    let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(pre),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0u32;
    // SAFETY: 取出并立即丢弃残余输出样本与事件，释放 RTWorkQ 持有的 D3D11 输出表面引用。
    unsafe {
        let res = transform.ProcessOutput(0, &mut bufs, &mut status);
        let _ = ManuallyDrop::take(&mut bufs[0].pSample);
        let _ = ManuallyDrop::take(&mut bufs[0].pEvents);
        res.is_ok()
    }
}

/// 执行单次 `ProcessOutput`，自动处理 `MF_E_TRANSFORM_STREAM_CHANGE` 输出媒体类型刷新。
pub(crate) fn poll_session_output_once(
    transform: &IMFTransform,
    provides_output_samples: &mut bool,
    output_sample_size: &mut u32,
    out: &mut Vec<u8>,
) -> Result<(bool, bool), AppError> {
    for _ in 0..3 {
        let preallocated = (!*provides_output_samples)
            .then(|| allocate_output_sample((*output_sample_size).max(512 * 1024)))
            .transpose()?;
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(preallocated),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: 调用 `ProcessOutput` 后立即移出 `ManuallyDrop` 字段释放 COM 引用。
        let res = unsafe { transform.ProcessOutput(0, &mut buffers, &mut status) };
        let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
        let _events = unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) };
        match res {
            Ok(()) => {
                let Some(out_sample) = sample else {
                    return Ok((false, false));
                };
                return Ok((true, read_encoded_sample_into_vec(&out_sample, out)?));
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok((false, false)),
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                renegotiate_encoder_output_type(transform)?;
                let (provides, size) = query_output_stream_requirements(transform)?;
                (*provides_output_samples, *output_sample_size) = (provides, size);
            }
            Err(err) => {
                return Err(AppError::Media(format!(
                    "MF 硬件编码器 ProcessOutput 失败：{err}"
                )));
            }
        }
    }
    Ok((false, false))
}
