//! 测试桥接器将合成 BGRA 转为 IOSurface，再调用正式零拷贝编码器。全程无需屏幕录制权限。
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{CapturedFrame, EncodedPacketMeta, EncoderConfig, VideoEncoder},
};
use nndesk_domain::VideoCodecKind;
use nndesk_media::{
    CodecBackendKind, EncoderCandidate, MacVtZeroCopyEncoder,
    codec::mac_vt_ffi::create_pixel_buffer_from_frame,
};
use std::{sync::Arc, time::Duration};

/// 合成源是 CPU 数据，用单个在途帧适配同步媒体端口，不把这段转换计作真实 SCK 采集。
struct LabVtEncoder {
    encoder: MacVtZeroCopyEncoder,
    wake: crossbeam_channel::Receiver<()>,
    scratch: Vec<u8>,
}

/// 用真实候选参数构建硬编实例，拒绝回退至软编或更改测试图的 SDR 4:2:0 语义。
pub(super) fn create(
    candidate: &EncoderCandidate,
) -> Result<(CodecBackendKind, Box<dyn VideoEncoder>), AppError> {
    let (tx, wake) = crossbeam_channel::bounded(1);
    let encoder = MacVtZeroCopyEncoder::new(
        candidate.codec,
        candidate.config.clone(),
        candidate.profile_hint,
        Some(Arc::new(move || {
            // 非阻塞唤醒，一个在途帧只需一个令牌。销毁时接收端可能已退出。
            let _ = tx.try_send(());
        })),
    )?;
    if !encoder.is_hardware() {
        return Err(AppError::Media("实验仅支持零拷贝硬编".to_owned()));
    }
    eprintln!("LAB_VT {:?} hardware=true", encoder.kind());
    Ok((
        CodecBackendKind::VideoToolbox,
        Box::new(LabVtEncoder {
            encoder,
            wake,
            scratch: Vec::new(),
        }),
    ))
}

impl VideoEncoder for LabVtEncoder {
    /// 透传硬编后端正在使用的视频编码。
    fn kind(&self) -> VideoCodecKind {
        self.encoder.kind()
    }

    /// 每次查询底层编码会话的硬件状态。
    fn is_hardware(&self) -> bool {
        self.encoder.is_hardware()
    }

    /// 使用正式的重配置策略并复查硬编限制。
    fn reconfigure(&mut self, cfg: &EncoderConfig) -> Result<(), AppError> {
        self.encoder.reconfigure(cfg)?;
        if !self.encoder.is_hardware() {
            return Err(AppError::Media("实验硬编会话已失效".to_owned()));
        }
        Ok(())
    }

    /// 权威格式由底层视频会话提供。
    fn negotiated_config(&self) -> Option<EncoderConfig> {
        Some(self.encoder.negotiated_config())
    }

    /// 保留正式的 IDR 代次和确认机制。
    fn request_keyframe(&mut self) {
        self.encoder.request_keyframe();
    }

    /// 最长等待一秒。零输出仍由统一的媒体管线追踪，回调错误原样上报。
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<u8>,
    ) -> Result<EncodedPacketMeta, AppError> {
        out.clear();
        let config = self.encoder.negotiated_config();
        if !self.encoder.is_hardware()
            || config.chroma != nndesk_domain::ChromaSubsampling::Yuv420
            || config.color_depth != nndesk_domain::ColorDepth::Bit8
            || self.encoder.dimensions() != (frame.width, frame.height)
            || self.encoder.in_flight_count() != 0
        {
            return Err(AppError::Media("测试图与当前零拷贝会话不匹配".to_owned()));
        }
        let surface = create_pixel_buffer_from_frame(frame, false, false, &mut self.scratch)?;
        // SAFETY: 上一步返回持有引用的 IOSurface。在本次回调完成之前不释放该表面。
        unsafe {
            self.encoder.submit_pixel_buffer(
                surface.as_mut_ptr(),
                frame.display_id,
                frame.capture_timestamp_us,
                false,
            )?;
        }
        self.wake
            .recv_timeout(Duration::from_secs(1))
            .map_err(|e| AppError::Media(e.to_string()))?;
        let mut packets = self.encoder.drain_completed_outputs();
        if packets.len() > 1 {
            return Err(AppError::Media("单帧提交出现多份输出".to_owned()));
        }
        if let Some(packet) = packets.pop() {
            let packet = packet?;
            if packet.capture_timestamp_us != frame.capture_timestamp_us {
                return Err(AppError::Media("过期零拷贝帧".to_owned()));
            }
            *out = packet.payload;
            return Ok(packet.meta);
        }
        Ok(EncodedPacketMeta {
            is_keyframe: false,
            encode_time_us: 0,
            is_hdr10: false,
            is_chroma_444: false,
        })
    }
}
