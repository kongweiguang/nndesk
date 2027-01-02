//! Windows 原生零外部扩展依赖 D3D11VA HEVC（4:2:0 Main `NV12` + 4:4:4 RExt `AYUV`）硬件解码器。
//!
//! 设计原因：纯净 Windows 默认未预装 Microsoft Store 付费「HEVC 视频扩展」，且显卡厂商（如 NVIDIA）不提供
//! HEVC 解码 MFT；即便安装系统 HEVC MFT，部分驱动在 `chroma_format_idc == 3`（4:4:4）下也会黑屏或拒收。
//! 本模块直驱 `ID3D11VideoDevice` + `ID3D11VideoContext` Short Slice 硬件解码管线，配合 `D3d11AyuvToBgraConverter`
//! 与 `DXGI_ERROR_DEVICE_REMOVED / RESET` 自动重建及 `take_idr_request()` 实现探测与解码 1:1 闭环。
//!
//! @author kongweiguang

#[path = "win_d3d11va_hevc_pool.rs"]
mod pool;

use std::time::Instant;

use nndesk_application::{
    AppError,
    ports::media::{DecodedFrame, EncodedFrame, PixelFormat, VideoDecoder},
};
use nndesk_domain::VideoCodecKind;
use tracing::warn;
use windows::{
    Win32::Graphics::Direct3D11::{
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, ID3D11Device, ID3D11DeviceContext,
        ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    },
    core::{HRESULT, Interface},
};

pub use crate::codec::win_hevc_dxva::{
    DxvaPicParamsHevc, DxvaPicParamsHevcRext, DxvaQmatrixHevc, DxvaSliceHevcShort,
    build_dxva_pic_params_main, build_dxva_pic_params_rext, build_dxva_qmatrix,
    pack_dxva_hevc_bitstream_and_slices,
};
use crate::{
    codec::{
        win_d3d11_ayuv_shader::D3d11AyuvToBgraConverter,
        win_hevc_dpb::{HevcDpb, HevcParamSetStore, HevcPictureRefs, HevcRefSlot, HevcSliceHeader},
        win_hevc_dxva::dxva_struct_bytes,
        win_hevc_syntax::{
            HevcScalingList, HevcSps, NAL_EOS, NAL_PPS, NAL_SPS, NAL_VPS, hevc_nal_type,
            is_hevc_idr, is_hevc_vcl_slice, split_hevc_annex_b_nals,
        },
    },
    color::{ColorSpace, Nv12Layout, nv12_planes_to_bgra_into_with_scratch},
};
pub use pool::{
    D3d11vaHevcProbe, PROFILE_HEVC_VLD_MAIN_444, check_decoder_profile_and_config,
    is_dxgi_device_lost_hresult, probe_d3d11va_hevc_support,
};
use pool::{
    D3dResult, DecoderSurfacePool, copy_stand_in_texture_slices, create_protected_video_device,
    d3d_err, ensure_nv12_staging, submit_dxva_frame_buffers,
};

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
        Ok(Some(DecodedSurface::GpuWin(D3d11SharedVideoSurface {
            texture: pool.texture.clone(),
            array_slice: surface_idx as u32,
            dxgi_format: if chroma_idc == 3 {
                DXGI_FORMAT_AYUV
            } else {
                DXGI_FORMAT_NV12
            },
            frame_seq: packet.header.frame_seq,
            capture_timestamp_us: packet.header.capture_timestamp_us,
            decode_time_us: started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32,
            width,
            height,
            is_hdr10: false,
            is_chroma_444: chroma_idc == 3,
        })))
    }

    // 零拷贝硬解成功后如需回读 BGRA8 由 `decode_into` 复用 `readback_decoded_surface`。

    /// 对单个已完成分片聚合的 HEVC 图像执行 DPB 参考求解、DXVA 缓冲提交与 DPB 提交。
    fn decode_one_picture(
        &mut self,
        pic: PendingPicture<'_>,
    ) -> D3dResult<Option<(usize, u32, u32, u8)>> {
        let pps = self.params.pps(pic.sh.pps_id).map_err(|e| (e, None))?;
        let sps = self.params.sps(pps.sps_id).map_err(|e| (e, None))?;
        if !matches!(sps.chroma_format_idc, 1 | 3)
            || sps.bit_depth_luma != 8
            || sps.bit_depth_chroma != 8
        {
            let msg = format!(
                "D3D11VA HEVC 仅支持 8-bit 4:2:0 或 4:4:4，实际 chroma={}, depth={}",
                sps.chroma_format_idc, sps.bit_depth_luma
            );
            return Err((AppError::Media(msg), None));
        }
        self.ensure_pool(&sps)?;
        let pool_len = self
            .pool
            .as_ref()
            .ok_or_else(|| (AppError::Media("D3D11VA 表面池未就绪".to_owned()), None))?
            .views
            .len();
        let mut alloc_stand_in = |refs: &[HevcRefSlot]| {
            (0..pool_len).find(|&idx| !refs.iter().any(|r| r.surface_idx == idx))
        };
        let pic_refs = match self.dpb.begin_picture(&pic.sh, &sps, &mut alloc_stand_in) {
            Ok(Some(refs)) => refs,
            Ok(None) => return Ok(None),
            Err(err) => {
                self.pending_idr_request = true;
                return Err((err, None));
            }
        };
        if !pic_refs.stand_in_indices.is_empty() {
            self.populate_stand_in_surfaces(&pic_refs);
        }
        let surface_idx = self.acquire_free_surface().map_err(|e| (e, None))?;
        self.feedback_seq = self.feedback_seq.wrapping_add(1).max(1);
        let base_pp = build_dxva_pic_params_main(
            &sps,
            &pps,
            &pic.sh,
            self.dpb.refs(),
            &pic_refs,
            surface_idx,
            self.feedback_seq,
        );
        let qm = sps.scaling_list_enabled().then(|| {
            let sl = pps.scaling_list.as_ref().or(sps.scaling_list.as_ref());
            build_dxva_qmatrix(&sl.cloned().unwrap_or_else(HevcScalingList::defaults))
        });
        let pool_ref = self
            .pool
            .as_ref()
            .ok_or_else(|| (AppError::Media("D3D11VA 表面池未就绪".to_owned()), None))?;
        let rext_storage;
        let pp_bytes = if sps.chroma_format_idc == 3 {
            rext_storage = build_dxva_pic_params_rext(base_pp, &sps, &pps);
            dxva_struct_bytes(&rext_storage)
        } else {
            dxva_struct_bytes(&base_pp)
        };
        submit_dxva_frame_buffers(
            &self.video_context,
            pool_ref,
            surface_idx,
            pp_bytes,
            qm.as_ref(),
            &pic.slices,
        )?;
        self.dpb
            .commit_decoded_picture(surface_idx, pic_refs.poc)
            .map_err(|e| (e, None))?;
        Ok(pic.sh.pic_output.then_some((
            surface_idx,
            sps.display_width,
            sps.display_height,
            sps.chroma_format_idc,
        )))
    }

    /// 按当前 SPS 分辨率与色度格式懒创建或重建 DXVA 解码器与纹理数组池。
    fn ensure_pool(&mut self, sps: &HevcSps) -> D3dResult<()> {
        let count = usize::from(sps.max_dec_pic_buffering) + 4;
        let key = (
            sps.coded_width,
            sps.coded_height,
            count,
            sps.chroma_format_idc,
        );
        if self.pool.as_ref().is_some_and(|p| p.key == key) {
            return Ok(());
        }
        self.pool = None;
        self.dpb.clear_refs();
        self.pool = Some(DecoderSurfacePool::create(
            &self.device,
            &self.video_device,
            sps,
            count,
            key,
        )?);
        Ok(())
    }

    /// 将最新有效参考帧内容显存拷贝至替身参考槽位，防止未初始化显存引发宏块花屏。
    fn populate_stand_in_surfaces(&mut self, pic_refs: &HevcPictureRefs) {
        if let Some(pool) = self.pool.as_ref()
            && let Some((_, src_slot)) = self
                .dpb
                .refs()
                .iter()
                .enumerate()
                .filter(|(i, _)| !pic_refs.stand_in_indices.contains(i))
                .max_by_key(|(_, r)| r.poc)
        {
            let refs = self.dpb.refs();
            let dst_slices = pic_refs
                .stand_in_indices
                .iter()
                .map(|&idx| refs[idx].surface_idx as u32);
            copy_stand_in_texture_slices(
                &self.context,
                &pool.texture,
                src_slot.surface_idx as u32,
                dst_slices,
            );
        }
        self.stand_in_count += pic_refs.stand_in_indices.len() as u64;
    }

    /// 从解码纹理数组池轮转申请一张当前未被 DPB 引用的空闲表面索引。
    fn acquire_free_surface(&mut self) -> Result<usize, AppError> {
        let pool = self
            .pool
            .as_mut()
            .ok_or_else(|| AppError::Media("解码表面池未就绪".to_owned()))?;
        let n = pool.views.len();
        for offset in 0..n {
            let idx = (pool.next_cursor + offset) % n;
            if !self.dpb.is_surface_referenced(idx) {
                pool.next_cursor = (idx + 1) % n;
                return Ok(idx);
            }
        }
        Err(AppError::Media(format!("D3D11VA 表面池耗尽（{n} 槽）")))
    }

    /// 将刚解码完成的表面切片（4:4:4 走 HLSL GPU 着色器、4:2:0 走 NV12 Staging）回读为 `BGRA8`。
    fn readback_decoded_surface(
        &mut self,
        surface_idx: usize,
        width: u32,
        height: u32,
        chroma_idc: u8,
        dst_bgra: &mut Vec<u8>,
    ) -> D3dResult<()> {
        let (tex, aligned_w, aligned_h) = {
            let p = self
                .pool
                .as_ref()
                .ok_or_else(|| (AppError::Media("D3D11VA 表面池未就绪".to_owned()), None))?;
            (p.texture.clone(), p.aligned_width, p.aligned_height)
        };
        if width < 2 || height < 2 {
            return Err((
                AppError::Media(format!("D3D11VA 输出尺寸非法（须 >= 2）：{width}x{height}")),
                None,
            ));
        }
        if chroma_idc == 3 {
            return self
                .ayuv_converter
                .convert_ayuv_slice_to_bgra_into(&tex, surface_idx as u32, width, height, dst_bgra)
                .map_err(|e| {
                    let hr = self.device_removed_hresult();
                    (e, is_dxgi_device_lost_hresult(hr).then_some(hr))
                });
        }
        let (even_w, even_h, bgra_stride) = (width & !1, height & !1, width * 4);
        dst_bgra.resize((bgra_stride as usize) * (height as usize), 0);
        let staging =
            ensure_nv12_staging(&self.device, &mut self.nv12_staging, aligned_w, aligned_h)?;
        // SAFETY: 拷贝解码数组 Slice 至单层 NV12 Staging，映射后零中转直接 SIMD 转换为 BGRA8 并立即 `Unmap`。
        unsafe {
            let src_res: ID3D11Resource = tex.cast().map_err(|e| d3d_err("tex cast", e))?;
            let dst_res: ID3D11Resource = staging.cast().map_err(|e| d3d_err("stg cast", e))?;
            self.context.CopySubresourceRegion(
                &dst_res,
                0,
                0,
                0,
                0,
                &src_res,
                surface_idx as u32,
                None,
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| d3d_err("Map(NV12 Staging)", e))?;
            let pitch = mapped.RowPitch as usize;
            let res = if mapped.pData.is_null() || pitch < even_w as usize {
                Err(AppError::Media("NV12 Staging 映射无效".to_owned()))
            } else {
                Nv12Layout::with_strides(even_w, even_h, mapped.RowPitch, mapped.RowPitch).and_then(
                    |l| {
                        let base = mapped.pData.cast::<u8>();
                        let y = std::slice::from_raw_parts(base, l.y_len);
                        let uv = std::slice::from_raw_parts(
                            base.add((aligned_h as usize) * pitch),
                            l.uv_len,
                        );
                        nv12_planes_to_bgra_into_with_scratch(
                            y,
                            uv,
                            l,
                            ColorSpace::Bt709Limited,
                            bgra_stride,
                            &mut self.uv_scratch,
                            dst_bgra,
                        )
                    },
                )
            };
            self.context.Unmap(&dst_res, 0);
            res.map_err(|e| (e, None))
        }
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
        self.dpb.clear();
    }

    /// 原子取出并清零待发送给远端的 IDR 关键帧恢复请求标志。
    fn take_idr_request(&mut self) -> bool {
        std::mem::replace(&mut self.pending_idr_request, false)
    }
}
