//! D3D11VA HEVC 单帧 DXVA 缓冲提交、表面池轮转与 `AYUV`/`NV12` 回读逻辑。
//!
//! 设计原因：与顶层设备生命周期及 `VideoDecoder` trait 实现解耦，避免单文件膨胀并保持零拷贝与回读共用同一表面池。
//!
//! @author kongweiguang

use nndesk_session_core::AppError;
use windows::{
    Win32::Graphics::Direct3D11::{D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, ID3D11Resource},
    core::Interface,
};

use super::{
    PendingPicture, WinD3d11vaHevcDecoder,
    pool::{
        D3dResult, DecoderSurfacePool, copy_stand_in_texture_slices, d3d_err, ensure_nv12_staging,
        is_dxgi_device_lost_hresult, submit_dxva_frame_buffers,
    },
};
use crate::{
    codec::{
        win_hevc_dpb::{HevcPictureRefs, HevcRefSlot},
        win_hevc_dxva::{
            build_dxva_pic_params_main, build_dxva_pic_params_rext, build_dxva_qmatrix,
            dxva_struct_bytes,
        },
        win_hevc_syntax::{HevcScalingList, HevcSps},
    },
    color::{ColorSpace, Nv12Layout, nv12_planes_to_bgra_into_with_scratch},
};

impl WinD3d11vaHevcDecoder {
    /// 对单个已完成分片聚合的 HEVC 图像执行 DPB 参考求解、DXVA 缓冲提交与 DPB 提交。
    pub(super) fn decode_one_picture(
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
    pub(super) fn readback_decoded_surface(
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
