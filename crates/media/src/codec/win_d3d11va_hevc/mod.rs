//! Windows 原生零外部扩展依赖 D3D11VA HEVC（4:2:0 Main `NV12` + 4:4:4 RExt `AYUV`）硬件解码器。
//!
//! 设计原因：纯净 Windows 默认未预装 Microsoft Store 付费「HEVC 视频扩展」，且显卡厂商（如 NVIDIA）不提供
//! HEVC 解码 MFT；即便安装系统 HEVC MFT，部分驱动在 `chroma_format_idc == 3`（4:4:4）下也会黑屏或拒收。
//! 本模块直驱 `ID3D11VideoDevice` + `ID3D11VideoContext` Short Slice 硬件解码管线，配合 `D3d11AyuvToBgraConverter`
//! 与 `DXGI_ERROR_DEVICE_REMOVED / RESET` 自动重建及 `take_idr_request()` 实现探测与解码 1:1 闭环。
//!
//! @author kongweiguang

mod pool;
mod surface;

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::warn;
use windows::{
    Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    },
    core::{HRESULT, Interface},
};

pub use crate::codec::win_hevc_dxva::{
    DxvaPicParamsHevc, DxvaPicParamsHevcRext, DxvaQmatrixHevc, DxvaSliceHevcShort,
    build_dxva_pic_params_main, build_dxva_pic_params_rext, build_dxva_qmatrix,
    pack_dxva_hevc_bitstream_and_slices,
};
use crate::codec::{
    win_d3d11_ayuv_shader::D3d11AyuvToBgraConverter,
    win_hevc_dpb::{HevcDpb, HevcParamSetStore, HevcSliceHeader},
    win_hevc_syntax::{
        NAL_EOS, NAL_PPS, NAL_SPS, NAL_VPS, hevc_nal_type, is_hevc_idr, is_hevc_vcl_slice,
        split_hevc_annex_b_nals,
    },
    win_shared_surface::SharedD3d11SurfaceExporter,
};
pub use pool::{
    D3d11vaHevcProbe, PROFILE_HEVC_VLD_MAIN_444, check_decoder_profile_and_config,
    is_dxgi_device_lost_hresult, probe_d3d11va_hevc_support,
};
use pool::{D3dResult, DecoderSurfacePool, create_protected_video_device};

struct PendingPicture<'a> {
    sh: HevcSliceHeader,
    slices: Vec<&'a [u8]>,
}

/// 原生 D3D11VA HEVC（4:2:0 `NV12` + 4:4:4 `AYUV`）硬件视频解码器。
pub struct WinD3d11vaHevcDecoder {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    ayuv_converter: D3d11AyuvToBgraConverter,
    nv12_staging: Option<(u32, u32, ID3D11Texture2D)>,
    shared_exporter: SharedD3d11SurfaceExporter,
    uv_scratch: Vec<u8>,
    params: HevcParamSetStore,
    dpb: HevcDpb,
    pool: Option<DecoderSurfacePool>,
    feedback_seq: u32,
    stand_in_count: u64,
    pending_idr_request: bool,
}

// SAFETY: 解码器由单一查看端解码线程串行驱动，且创建时已对 `ID3D11Device` 开启 `ID3D11Multithread` 保护。
unsafe impl Send for WinD3d11vaHevcDecoder {}

impl WinD3d11vaHevcDecoder {
    /// 创建原生 D3D11VA HEVC 硬件解码器（要求显卡支持 HEVC Main 4:2:0 或 Main 4:4:4）。
    pub fn new() -> Result<Self, AppError> {
        let probe = probe_d3d11va_hevc_support();
        if !probe.main_nv12 && !probe.main_444_ayuv {
            return Err(AppError::Media(
                "当前显卡不支持 D3D11VA HEVC 硬件解码".to_owned(),
            ));
        }
        Self::build_fresh(HevcParamSetStore::default())
    }

    /// 创建显式校验过 `DXVA_ModeHEVC_VLD_Main_444` 能力的 D3D11VA HEVC 4:4:4 解码器。
    pub fn new_444() -> Result<Self, AppError> {
        if !probe_d3d11va_hevc_support().main_444_ayuv {
            return Err(AppError::Media(
                "当前显卡不支持 DXVA_ModeHEVC_VLD_Main_444 (AYUV) 硬件解码".to_owned(),
            ));
        }
        Self::build_fresh(HevcParamSetStore::default())
    }

    /// 创建全新多线程保护的 D3D11 视频设备与 `AYUV -> BGRA8` GPU 转换器并继承参数集仓库。
    fn build_fresh(params: HevcParamSetStore) -> Result<Self, AppError> {
        let (device, context, video_device, video_context) = create_protected_video_device()?;
        let ayuv_converter = D3d11AyuvToBgraConverter::new(device.clone(), context.clone())?;
        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            ayuv_converter,
            nv12_staging: None,
            shared_exporter: SharedD3d11SurfaceExporter::default(),
            uv_scratch: Vec::new(),
            params,
            dpb: HevcDpb::new(),
            pool: None,
            feedback_seq: 0,
            stand_in_count: 0,
            pending_idr_request: false,
        })
    }

    /// 预注入缓存的 `VPS / SPS / PPS` NAL 单元（供 `MfHardwareDecoder` 遇到 4:4:4 SPS 热切时无缝继承参数集）。
    pub fn ingest_parameter_set_nal(&mut self, nal: &[u8]) -> Result<(), AppError> {
        self.params.insert_nal(nal)
    }

    /// 返回当前绑定的底层 `ID3D11Device` 原始 COM 指针地址（供设备丢失自动重建测试核验）。
    pub fn device_raw_ptr(&self) -> usize {
        self.device.as_raw() as usize
    }

    /// 查询底层 `ID3D11Device` 当前移除原因 `HRESULT`（设备健康时返回 `S_OK`）。
    fn device_removed_hresult(&self) -> HRESULT {
        // SAFETY: 只读查询 D3D11 设备当前移除原因。
        unsafe { self.device.GetDeviceRemovedReason() }
            .err()
            .map_or(HRESULT(0), |e| e.code())
    }

    /// 校验给定的 D3D11/DXGI `HRESULT`：若属于设备丢失/重置，立即重建 D3D11 设备并置位 `pending_idr_request`。
    pub fn handle_device_lost_hresult(&mut self, hr: HRESULT) -> Result<bool, AppError> {
        if !is_dxgi_device_lost_hresult(hr) {
            return Ok(false);
        }
        let reason = self.device_removed_hresult();
        warn!(
            "D3D11VA HEVC 检测到显卡设备重置/移除（hr={hr:?}, reason={reason:?}），自动重建设备并请求 IDR"
        );
        self.pool = None;
        self.nv12_staging = None;
        self.shared_exporter.clear();
        self.dpb.clear();
        self.pending_idr_request = true;
        let (device, context, video_device, video_context) = create_protected_video_device()?;
        self.ayuv_converter = D3d11AyuvToBgraConverter::new(device.clone(), context.clone())?;
        (
            self.device,
            self.context,
            self.video_device,
            self.video_context,
        ) = (device, context, video_device, video_context);
        Ok(true)
    }

    /// 解析整包 Annex-B HEVC 接入单元并解码至 DXVA 显存表面切片（供零拷贝直出与 CPU 回读共用）。
    fn decode_access_unit_surface(
        &mut self,
        packet: &EncodedFrame,
    ) -> D3dResult<Option<(usize, u32, u32, u8)>> {
        let mut last_surface: Option<(usize, u32, u32, u8)> = None;
        let mut pending: Option<PendingPicture<'_>> = None;
        for nal in split_hevc_annex_b_nals(&packet.payload) {
            let Some(t) = hevc_nal_type(nal) else {
                continue;
            };
            if is_hevc_vcl_slice(t) {
                if nal.len() < 3 {
                    continue;
                }
                if (nal[2] & 0x80) != 0 {
                    if let Some(pic) = pending.take() {
                        last_surface = self.decode_one_picture(pic)?.or(last_surface);
                    }
                    let sh = HevcSliceHeader::parse(nal, &self.params).map_err(|e| (e, None))?;
                    pending = Some(PendingPicture {
                        sh,
                        slices: vec![nal],
                    });
                } else if let Some(pic) = pending.as_mut() {
                    pic.slices.push(nal);
                } else {
                    self.pending_idr_request = true;
                    return Err((
                        AppError::Media("收到缺少首分段标志的 HEVC Slice".to_owned()),
                        None,
                    ));
                }
            } else if matches!(t, NAL_VPS | NAL_SPS | NAL_PPS) {
                self.params.insert_nal(nal).map_err(|e| (e, None))?;
            } else if t == NAL_EOS {
                if let Some(pic) = pending.take() {
                    last_surface = self.decode_one_picture(pic)?.or(last_surface);
                }
                self.dpb.mark_end_of_sequence();
            }
        }
        if let Some(pic) = pending.take() {
            last_surface = self.decode_one_picture(pic)?.or(last_surface);
        }
        Ok(last_surface)
    }

    /// 统一驱动 HEVC 解码与设备丢失自动重建 + IDR 原地恢复（消除零拷贝与回读路径重复状态机）。
    fn decode_surface_with_recovery(
        &mut self,
        packet: &EncodedFrame,
    ) -> Result<Option<(usize, u32, u32, u8)>, AppError> {
        match self.decode_access_unit_surface(packet) {
            Ok(info) => Ok(info),
            Err((err, maybe_hr)) => {
                let dev_hr = maybe_hr.unwrap_or_else(|| self.device_removed_hresult());
                if self.handle_device_lost_hresult(dev_hr)? {
                    let has_idr = split_hevc_annex_b_nals(&packet.payload)
                        .into_iter()
                        .filter_map(hevc_nal_type)
                        .any(is_hevc_idr);
                    if has_idr && let Ok(info) = self.decode_access_unit_surface(packet) {
                        self.pending_idr_request = false;
                        return Ok(info);
                    }
                    return Ok(None);
                }
                Err(err)
            }
        }
    }

    /// 零拷贝硬件解码 HEVC（4:2:0 `NV12` / 4:4:4 `AYUV`），直接返回 DXVA `ID3D11Texture2D` 数组切片。
    pub fn decode_surface(
        &mut self,
        packet: &EncodedFrame,
    ) -> Result<Option<crate::frame_pool::DecodedSurface>, AppError> {
        use crate::frame_pool::{D3d11SharedVideoSurface, DecodedSurface};
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12};

        if packet.payload.is_empty() {
            return Ok(None);
        }
        let started = Instant::now();
        let Some((surface_idx, width, height, chroma_idc)) =
            self.decode_surface_with_recovery(packet)?
        else {
            return Ok(None);
        };
        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| AppError::Media("D3D11VA 表面池未就绪".to_owned()))?;
        let dxgi_format = if chroma_idc == 3 {
            DXGI_FORMAT_AYUV
        } else {
            DXGI_FORMAT_NV12
        };
        let exported = self.shared_exporter.export_slice(
            &self.context,
            &pool.texture,
            surface_idx as u32,
            width,
            height,
            dxgi_format,
        );
        let (out_tex, out_slice, shared_handle, adapter_luid, acquire_key, release_key) =
            match exported {
                Some(exp) => (
                    exp.texture,
                    0,
                    Some(exp.shared_handle),
                    Some(exp.adapter_luid),
                    Some(exp.acquire_key),
                    Some(exp.release_key),
                ),
                None => (
                    pool.texture.clone(),
                    surface_idx as u32,
                    None,
                    crate::codec::win_shared_surface::query_device_adapter_luid(&self.device),
                    None,
                    None,
                ),
            };
        Ok(Some(DecodedSurface::GpuWin(D3d11SharedVideoSurface {
            texture: out_tex,
            array_slice: out_slice,
            dxgi_format,
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width,
            height,
            is_hdr10: false,
            is_chroma_444: chroma_idc == 3,
            shared_handle,
            adapter_luid,
            keyed_mutex_acquire_key: acquire_key,
            keyed_mutex_release_key: release_key,
        })))
    }

    // 零拷贝硬解成功后如需回读 BGRA8 由 `decode_into` 复用 `readback_decoded_surface`。
}

impl crate::codec::SurfaceVideoDecoder for WinD3d11vaHevcDecoder {
    /// 原生 D3D11VA HEVC 解码器始终直出 GPU 纹理表面。
    fn supports_zero_copy_surface(&self) -> bool {
        true
    }

    /// 零拷贝解码单帧 HEVC 并导出带 `SHARED_KEYEDMUTEX` 句柄的 `DecodedSurface::GpuWin`。
    fn decode_surface(
        &mut self,
        packet: &EncodedFrame,
        _dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<crate::frame_pool::DecodedSurface>, AppError> {
        Self::decode_surface(self, packet)
    }
}

impl VideoDecoder for WinD3d11vaHevcDecoder {
    /// 返回固定协议类型 `VideoCodecKind::Hevc`。
    fn kind(&self) -> VideoCodecKind {
        VideoCodecKind::Hevc
    }

    /// 标识原生 D3D11VA HEVC 解码器为硬件加速实现。
    fn is_hardware(&self) -> bool {
        true
    }

    /// 解码单帧 HEVC 压缩包并返回新分配的 `BGRA8` 帧。
    fn decode(&mut self, packet: &EncodedFrame) -> Result<Option<DecodedFrame>, AppError> {
        let mut bgra = Vec::new();
        self.decode_into(packet, &mut bgra)
    }

    /// 解码单帧 HEVC 压缩包并复用 `dst_bgra` 输出缓冲；遇设备丢失自动重建并尝试原地恢复 IDR。
    fn decode_into(
        &mut self,
        packet: &EncodedFrame,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<Option<DecodedFrame>, AppError> {
        if packet.payload.is_empty() {
            return Ok(None);
        }
        let started = Instant::now();
        let Some((surface_idx, width, height, chroma_idc)) =
            self.decode_surface_with_recovery(packet)?
        else {
            return Ok(None);
        };
        if let Err((err, maybe_hr)) =
            self.readback_decoded_surface(surface_idx, width, height, chroma_idc, dst_bgra)
        {
            let dev_hr = maybe_hr.unwrap_or_else(|| self.device_removed_hresult());
            let _ = self.handle_device_lost_hresult(dev_hr)?;
            return Err(err);
        }
        Ok(Some(DecodedFrame {
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra8,
            data: std::mem::take(dst_bgra),
        }))
    }

    /// 清空 HEVC DPB 参考帧表并等待下一个 IRAP 关键帧重新锚定。
    fn flush(&mut self) {
        self.shared_exporter.clear();
        self.dpb.clear();
    }

    /// 原子取出并清零待发送给远端的 IDR 关键帧恢复请求标志。
    fn take_idr_request(&mut self) -> bool {
        std::mem::replace(&mut self.pending_idr_request, false)
    }
}
