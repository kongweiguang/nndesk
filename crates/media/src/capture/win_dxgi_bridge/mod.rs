//! Windows DXGI 跨 GPU LUID 纹理桥接与 `IDXGIOutput5::DuplicateOutput1` 优先握手入口。
//!
//! @author kongweiguang

mod shared_nt;
mod snapshot;

use nndesk_application::AppError;
use tracing::{debug, info, warn};
use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_MAP_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
            ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{
                DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
                DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
            },
            IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutput6, IDXGIOutputDuplication,
        },
    },
    core::Interface,
};

use self::shared_nt::CrossAdapterSharedNt;
pub(crate) use self::snapshot::{
    StagingTextureCache, capture_gdi_desktop_snapshot_bgra, readback_desktop_via_staging,
    upload_bgra_frame_to_d3d11_texture,
};
use crate::capture::win_dxgi_hdr::is_hdr_tonemap_unavailable;

const PREFERRED_HDR_DUPLICATION_FORMATS: [DXGI_FORMAT; 2] =
    [DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM];
const PREFERRED_BGRA_DUPLICATION_FORMATS: [DXGI_FORMAT; 2] =
    [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB];

/// 桌面复制握手失败详情：保留底层 `HRESULT` 以便区分瞬态息屏与不可恢复错误。
pub(crate) struct DxgiDuplicateFailure {
    pub(crate) error: AppError,
    pub(crate) hresult: Option<i32>,
}

/// 优先通过 `IDXGIOutput5::DuplicateOutput1` 请求 FP16/BGRA8，失败回退纯 BGRA8。
pub(crate) unsafe fn duplicate_output_prefer_v5(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, DxgiDuplicateFailure> {
    if !is_hdr_tonemap_unavailable()
        && output.cast::<IDXGIOutput6>().is_ok()
        && let Ok(output5) = output.cast::<IDXGIOutput5>()
    {
        match unsafe { output5.DuplicateOutput1(device, 0, &PREFERRED_HDR_DUPLICATION_FORMATS) } {
            Ok(dup) => {
                info!("已通过 IDXGIOutput5::DuplicateOutput1(FP16/BGRA8) 建立桌面复制会话");
                return Ok(dup);
            }
            Err(err) => warn!(error = %err, "HDR DuplicateOutput1 握手失败，回退纯 BGRA8"),
        }
    }
    unsafe { duplicate_output_bgra_only(output, device) }
}

/// 仅请求 BGRA8 格式建立桌面复制会话。
pub(crate) unsafe fn duplicate_output_bgra_only(
    output: &IDXGIOutput,
    device: &ID3D11Device,
) -> Result<IDXGIOutputDuplication, DxgiDuplicateFailure> {
    if let Ok(output5) = output.cast::<IDXGIOutput5>()
        && let Ok(dup) =
            unsafe { output5.DuplicateOutput1(device, 0, &PREFERRED_BGRA_DUPLICATION_FORMATS) }
    {
        debug!("已通过 IDXGIOutput5::DuplicateOutput1(BGRA8) 建立桌面复制会话");
        return Ok(dup);
    }
    let output1: IDXGIOutput1 = output.cast().map_err(|err| DxgiDuplicateFailure {
        hresult: Some(err.code().0),
        error: AppError::Media(format!("查询 IDXGIOutput1 失败：{err}")),
    })?;
    unsafe {
        output1
            .DuplicateOutput(device)
            .map_err(|err| DxgiDuplicateFailure {
                hresult: Some(err.code().0),
                error: AppError::Media(format!("DuplicateOutput 失败：{err}")),
            })
    }
}

/// 跨物理 GPU 适配器显存桥接缓存（优先 `SHARED_NTHANDLE` DMA，老驱动回退 Staging）。
pub(crate) struct CrossAdapterTextureBridge {
    textures: super::win_dxgi_gpu::GpuCopyTextureCache,
    shared_nt: CrossAdapterSharedNt,
}

#[cfg(test)]
#[path = "../../../tests/unit/bridge_ring.rs"]
mod bridge_tests;

impl CrossAdapterTextureBridge {
    /// 与同卡路径共用四槽缓存，并惰性探测 WDDM `SHARED_NTHANDLE` 跨卡直通能力。
    pub(crate) fn new() -> Self {
        Self {
            textures: super::win_dxgi_gpu::GpuCopyTextureCache::new(),
            shared_nt: CrossAdapterSharedNt::new(),
        }
    }

    /// 设备解绑时同步清空所有槽位、共享 NT 句柄与游标。
    pub(crate) fn reset(&mut self) {
        self.textures.reset();
        self.shared_nt.reset();
    }

    /// 跨物理 GPU 适配器纹理传输：优先 `SHARED_NTHANDLE` DMA 直通，不支持时回退 Staging。
    pub(crate) fn transfer_via_staging(
        &mut self,
        capture_ctx: &ID3D11DeviceContext,
        desktop_tex: &ID3D11Texture2D,
        staging_tex: &ID3D11Texture2D,
        src_desc: &D3D11_TEXTURE2D_DESC,
        encoder_device: &ID3D11Device,
    ) -> Result<ID3D11Texture2D, AppError> {
        let textures = &mut self.textures;
        if let Some(tex) =
            self.shared_nt
                .try_copy(capture_ctx, desktop_tex, src_desc, encoder_device, || {
                    let dst_desc = encoder_ring_desc(src_desc);
                    textures.ensure(encoder_device, &dst_desc).ok()
                })
        {
            return Ok(tex);
        }
        let enc_tex = self.ensure_encoder_texture(encoder_device, src_desc)?;
        let min_row_bytes = (src_desc.Width as usize) * 4;
        unsafe {
            let staging_res: ID3D11Resource = staging_tex.cast().map_err(|err| {
                AppError::Media(format!("staging 转换 ID3D11Resource 失败：{err}"))
            })?;
            let desktop_res: ID3D11Resource = desktop_tex.cast().map_err(|err| {
                AppError::Media(format!("desktop_tex 转换 ID3D11Resource 失败：{err}"))
            })?;
            let enc_dst_res: ID3D11Resource = enc_tex.cast().map_err(|err| {
                AppError::Media(format!("跨适配器目标纹理转换 ID3D11Resource 失败：{err}"))
            })?;
            capture_ctx.CopyResource(&staging_res, &desktop_res);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            capture_ctx
                .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|err| {
                    AppError::Media(format!("跨适配器映射采集 staging 纹理失败：{err}"))
                })?;
            if mapped.pData.is_null() || (mapped.RowPitch as usize) < min_row_bytes {
                capture_ctx.Unmap(&staging_res, 0);
                return Err(AppError::Media(format!(
                    "跨适配器 staging 映射步长异常：null={}, pitch={}, min={min_row_bytes}",
                    mapped.pData.is_null(),
                    mapped.RowPitch
                )));
            }
            let enc_ctx = match encoder_device.GetImmediateContext() {
                Ok(ctx) => ctx,
                Err(err) => {
                    capture_ctx.Unmap(&staging_res, 0);
                    return Err(AppError::Media(format!(
                        "获取编码设备 ImmediateContext 失败：{err}"
                    )));
                }
            };
            enc_ctx.UpdateSubresource(&enc_dst_res, 0, None, mapped.pData, mapped.RowPitch, 0);
            capture_ctx.Unmap(&staging_res, 0);
        }
        Ok(enc_tex)
    }

    /// 将已旋转的 CPU BGRA 字节上传至编码侧四槽环。
    pub(crate) fn upload_rotated_bgra(
        &mut self,
        encoder_device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
        data: &[u8],
        src_stride: u32,
    ) -> Result<ID3D11Texture2D, AppError> {
        let encoder_context = unsafe { encoder_device.GetImmediateContext() }
            .map_err(|err| AppError::Media(format!("获取编码设备 CPU 上传上下文失败：{err}")))?;
        self.textures
            .upload_bgra(encoder_device, &encoder_context, desc, data, src_stride)
    }

    fn ensure_encoder_texture(
        &mut self,
        encoder_device: &ID3D11Device,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, AppError> {
        let dst_desc = encoder_ring_desc(src_desc);
        self.textures.ensure(encoder_device, &dst_desc)
    }
}

/// 构造编码侧单层默认显存纹理描述。
const fn encoder_ring_desc(src_desc: &D3D11_TEXTURE2D_DESC) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: src_desc.Width,
        Height: src_desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: src_desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}
