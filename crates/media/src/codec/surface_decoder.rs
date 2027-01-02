//! 零拷贝视频表面解码器抽象（`SurfaceVideoDecoder`）与通用 CPU 解码适配器。
//!
//! 设计原因与取舍：
//! - 保持 `nndesk_application::ports::media::VideoDecoder` 领域端口零平台依赖；
//! - 在媒体实现层引入 `SurfaceVideoDecoder` 扩展 trait，使 `ViewerMediaRunner` 在绑定
//!   `latest_surface_slot` 时直接走 `decode_surface()`，硬解路径完全跳过 NV12 -> BGRA8 CPU 回读；
//! - 软解（OpenH264）或任意传统 `Box<dyn VideoDecoder>` 通过 `CpuSurfaceDecoderAdapter` 自动
//!   封装为 `DecodedSurface::CpuBgra`，零额外分支且保持 100% 既有 API 兼容。
//!
//! @author kongweiguang

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;

use crate::frame_pool::DecodedSurface;

/// 扩展 `VideoDecoder` 以支持零拷贝 GPU 表面输出（Windows `ID3D11Texture2D` / macOS `CVPixelBuffer`）。
pub trait SurfaceVideoDecoder: VideoDecoder + Send {
    /// 标识当前解码器是否具备原生零拷贝 GPU 表面输出能力。
    ///
    /// 设计约束：仅用于避免在纯 GPU 热路径上无意义地从 `FrameBufferPool` 申请空缓冲；
    /// 实际单帧仍允许按需返回 `DecodedSurface::CpuBgra` 回退（如驱动不支持 DXGI 纹理导出）。
    fn supports_zero_copy_surface(&self) -> bool {
        false
    }

    /// 零拷贝解码单帧压缩包；默认回退调用 `decode_into` 并封装为 `DecodedSurface::CpuBgra`。
    fn decode_surface(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedSurface>, AppError> {
        self.decode_into(packet, dst_bgra)
            .map(|opt| opt.map(DecodedSurface::CpuBgra))
    }
}

/// 将任意传统 `Box<dyn VideoDecoder>` 适配为 `SurfaceVideoDecoder`（始终产出 `DecodedSurface::CpuBgra`）。
pub struct CpuSurfaceDecoderAdapter(pub Box<dyn VideoDecoder>);

impl VideoDecoder for CpuSurfaceDecoderAdapter {
    /// 透传底层解码器编码标准标识。
    fn kind(&self) -> VideoCodecKind {
        self.0.kind()
    }

    /// 透传底层解码器硬件加速标识。
    fn is_hardware(&self) -> bool {
        self.0.is_hardware()
    }

    /// 透传单帧 BGRA8 解码入口。
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        self.0.decode(packet)
    }

    /// 透传带缓冲复用的单帧 BGRA8 解码入口。
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        self.0.decode_into(packet, dst_bgra)
    }

    /// 透传底层解码器 DPB 冲刷。
    fn flush(&mut self) {
        self.0.flush();
    }

    /// 透传底层解码器 IDR 请求标志消费。
    fn take_idr_request(&mut self) -> bool {
        self.0.take_idr_request()
    }
}

impl SurfaceVideoDecoder for CpuSurfaceDecoderAdapter {
    /// 通用适配器不提供原生 GPU 零拷贝表面，固定走池化 CPU `BGRA8` 分支。
    fn supports_zero_copy_surface(&self) -> bool {
        false
    }
}

/// 按硬件优先策略构造支持零拷贝 GPU 表面输出的解码器实例；失败时对 H.264 透明封装 OpenH264 软解。
pub(crate) fn create_surface_decoder(
    codec: VideoCodecKind,
    prefer_hardware: bool,
) -> Result<(super::probe::CodecBackendKind, Box<dyn SurfaceVideoDecoder>), AppError> {
    use super::{hw_guard, probe::CodecBackendKind, sw_openh264};
    let prefer_hardware = prefer_hardware
        && hw_guard::platform_supports_hardware_codecs()
        && hw_guard::is_hardware_codec_allowed();
    #[cfg(windows)]
    if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
        match super::win_mf_dec::MfHardwareDecoder::new(codec) {
            Ok(hw) => {
                let backend = hw.backend();
                tracing::info!(
                    ?codec,
                    ?backend,
                    name = hw.friendly_name(),
                    "已启用 MF 零拷贝表面硬件解码器"
                );
                return Ok((backend, Box::new(hw)));
            }
            Err(err) => {
                tracing::warn!(
                    ?codec,
                    "MF 零拷贝硬件解码器初始化未命中，尝试 D3D11VA / 降级：{err}"
                );
            }
        }
        if codec == VideoCodecKind::Hevc {
            match super::win_d3d11va_hevc::WinD3d11vaHevcDecoder::new() {
                Ok(va) => {
                    tracing::info!(?codec, backend = ?CodecBackendKind::D3d11vaNative, "已启用原生 D3D11VA HEVC 零拷贝表面硬件解码器");
                    return Ok((CodecBackendKind::D3d11vaNative, Box::new(va)));
                }
                Err(err) => {
                    tracing::warn!(?codec, "原生 D3D11VA HEVC 零拷贝解码器初始化失败：{err}");
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if prefer_hardware && matches!(codec, VideoCodecKind::H264 | VideoCodecKind::Hevc) {
        match super::mac_vt_dec::MacVtDecoder::new(codec) {
            Ok(vt) => {
                let backend = CodecBackendKind::VideoToolbox;
                tracing::info!(
                    ?codec,
                    ?backend,
                    name = vt.friendly_name(),
                    "已启用 VideoToolbox 零拷贝表面硬件解码器"
                );
                return Ok((backend, Box::new(vt)));
            }
            Err(err) => {
                tracing::warn!(
                    ?codec,
                    "macOS VideoToolbox 零拷贝解码器初始化失败，尝试降级：{err}"
                );
            }
        }
    }
    let _ = prefer_hardware;
    match codec {
        VideoCodecKind::H264 => {
            let sw = sw_openh264::OpenH264Decoder::new()?;
            Ok((
                CodecBackendKind::OpenH264Software,
                Box::new(CpuSurfaceDecoderAdapter(Box::new(sw))),
            ))
        }
        other => Err(AppError::Media(format!(
            "当前环境无可用的 {other:?} 硬件解码器，且仅 H.264 提供软件兜底"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nndesk_application::ports::media::PixelFormat;
    use nndesk_protocol::{FrameFlags, VideoFrameHeader, WireVideoCodec};

    struct DummyCpuDecoder;

    impl VideoDecoder for DummyCpuDecoder {
        fn kind(&self) -> VideoCodecKind {
            VideoCodecKind::H264
        }

        fn is_hardware(&self) -> bool {
            false
        }

        fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
            let mut buf = Vec::new();
            self.decode_into(packet, &mut buf)
        }

        fn decode_into(
            &mut self,
            packet: &EncodedFrame,
            dst_bgra: &mut Vec<u8>,
        ) -> Result<Option<DecodedFrame>, AppError> {
            dst_bgra.resize(16, 7);
            Ok(Some(DecodedFrame {
                frame_seq: packet.header.frame_seq,
                capture_timestamp_us: packet.header.capture_timestamp_us,
                decode_time_us: 12,
                width: 2,
                height: 2,
                stride: 8,
                pixel_format: PixelFormat::Bgra8,
                data: std::mem::take(dst_bgra),
            }))
        }

        fn flush(&mut self) {}
    }

    #[test]
    fn cpu_adapter_wraps_decoded_frame_as_cpu_bgra() {
        let mut adapter = CpuSurfaceDecoderAdapter(Box::new(DummyCpuDecoder));
        assert!(!adapter.supports_zero_copy_surface());
        let pkt = EncodedFrame {
            header: VideoFrameHeader::new(
                9,
                100,
                0,
                WireVideoCodec::H264,
                FrameFlags::empty().with(FrameFlags::KEY_FRAME),
                4,
            ),
            payload: vec![0, 0, 0, 1],
        };
        let mut scratch = Vec::new();
        let out = adapter
            .decode_surface(&pkt, &mut scratch)
            .expect("decode_surface ok")
            .expect("frame produced");
        assert!(!out.is_gpu_surface());
        assert_eq!(out.frame_seq(), 9);
        assert_eq!((out.width(), out.height()), (2, 2));
        let buf = out.into_recyclable_cpu_buf().expect("cpu buf");
        assert_eq!(buf.len(), 16);
    }
}
