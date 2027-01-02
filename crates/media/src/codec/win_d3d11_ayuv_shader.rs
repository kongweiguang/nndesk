//! 基于 D3D11 HLSL 着色器的 `DXGI_FORMAT_AYUV`（HEVC 4:4:4 RExt 硬解输出）→ `BGRA8` 色彩转换与复用回读器。
//!
//! 设计原因：部分显卡驱动的 `ID3D11VideoProcessor` 不接受 `DXGI_FORMAT_AYUV` 作为输入或会暗中先降采样至
//! 4:2:0 再升采样导致 1px 彩字边缘发糊，且 `D3D11_BIND_DECODER` 解码纹理数组无法直接附着 `SHADER_RESOURCE`。
//! 本模块在 VRAM 内通过 `CopySubresourceRegion` 裁剪拷贝目标 Slice 至单张 `AYUV` SRV 纹理，再用 `Texture2D.Load`
//! 精确 BT.709 逆矩阵着色器渲染至 `BGRA8` 并经复用 Staging 缓冲回读到调用方帧池 `Vec<u8>`。
//!
//! @author kongweiguang

use std::sync::OnceLock;

use nndesk_session_core::AppError;
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D},
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
            D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SHADER_RESOURCE_VIEW_DESC,
            D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11Device,
            ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Resource,
            ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::Common::{
            DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UINT,
            DXGI_SAMPLE_DESC,
        },
    },
    core::Interface,
};

use crate::{
    codec::win_d3d11_vp::texture_belongs_to_device,
    win_d3dcompiler::{CompiledShaderPair, compile_hlsl},
};

const HLSL_FULLSCREEN_VS: &str = r#"
float4 main_vs(uint id : SV_VertexID) : SV_Position {
    float x = float((id << 1) & 2) * 2.0 - 1.0;
    float y = 1.0 - float(id & 2) * 2.0;
    return float4(x, y, 0.0, 1.0);
}
"#;

/// 1:1 像素级 BT.709 有限范围（Y: 16..235, Cb/Cr: 16..240）AYUV (`[V, U, Y, A]`) → BGRA8 逆矩阵着色器。
const HLSL_AYUV_TO_BGRA_BT709_PS: &str = r#"
Texture2D<uint4> src_ayuv : register(t0);

float4 main_ps(float4 pos : SV_Position) : SV_Target {
    uint4 ayuv = src_ayuv.Load(int3(pos.xy, 0));
    float y = (float(ayuv.z) - 16.0) * (1.0 / 219.0);
    float u = (float(ayuv.y) - 128.0) * (1.0 / 224.0);
    float v = (float(ayuv.x) - 128.0) * (1.0 / 224.0);
    float r = saturate(y + 1.57480000 * v);
    float g = saturate(y - 0.18732427 * u - 0.46812427 * v);
    float b = saturate(y + 1.85560000 * u);
    return float4(r, g, b, 1.0);
}
"#;

/// 进程级缓存全屏顶点着色器与 `AYUV -> BGRA8` 像素着色器 DXBC 字节码对。
static COMPILED_AYUV_TO_BGRA: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

struct AyuvReadbackSurfaces {
    width: u32,
    height: u32,
    ayuv_srv_tex: ID3D11Texture2D,
    ayuv_srv: ID3D11ShaderResourceView,
    bgra_rtv_tex: ID3D11Texture2D,
    bgra_rtv: ID3D11RenderTargetView,
    bgra_staging_tex: ID3D11Texture2D,
}

/// D3D11 HLSL `AYUV -> BGRA8` GPU 转换与 Staging 回读复用缓冲池。
pub struct D3d11AyuvToBgraConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    surfaces: Option<AyuvReadbackSurfaces>,
}

// SAFETY: 仅由所属解码线程串行调用，且关联 `ID3D11Device` 已开启 `ID3D11Multithread` 保护。
unsafe impl Send for D3d11AyuvToBgraConverter {}

impl D3d11AyuvToBgraConverter {
    /// 在指定 D3D11 设备上编译/加载缓存的 `AYUV -> BGRA8` 着色器对象（中间纹理按实际帧尺寸惰性分配复用）。
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, AppError> {
        let (vs_bytes, ps_bytes) = compiled_shader_bytecode()?;
        let (mut vs, mut ps) = (None, None);
        // SAFETY: `vs_bytes` 与 `ps_bytes` 均为 `D3DCompile` 产出的有效 DXBC 字节码。
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .map_err(|e| {
                    AppError::Media(format!("CreateVertexShader(AYUV->BGRA) 失败：{e}"))
                })?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .map_err(|e| AppError::Media(format!("CreatePixelShader(AYUV->BGRA) 失败：{e}")))?;
        }
        Ok(Self {
            device,
            context,
            vertex_shader: vs.ok_or_else(|| AppError::Media("VS 返回空句柄".to_owned()))?,
            pixel_shader: ps.ok_or_else(|| AppError::Media("PS 返回空句柄".to_owned()))?,
            surfaces: None,
        })
    }

    /// 将 `DXGI_FORMAT_AYUV` 纹理（或解码纹理数组指定 `array_slice`）的左上 `width x height` 区域渲染为 BGRA8 GPU 纹理。
    pub fn render_ayuv_slice_to_bgra_texture(
        &mut self,
        src_ayuv: &ID3D11Texture2D,
        array_slice: u32,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, AppError> {
        if width == 0 || height == 0 {
            return Err(AppError::Media("AYUV->BGRA 目标尺寸不能为 0".to_owned()));
        }
        if !texture_belongs_to_device(src_ayuv, &self.device) {
            return Err(AppError::Media(
                "输入 AYUV 纹理不属于当前 D3D11 设备".to_owned(),
            ));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_ayuv` 为有效 COM 纹理句柄。
        unsafe { src_ayuv.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_AYUV {
            return Err(AppError::Media(format!(
                "输入纹理格式 {:?} 非 DXGI_FORMAT_AYUV",
                desc.Format
            )));
        }
        if array_slice >= desc.ArraySize || width > desc.Width || height > desc.Height {
            return Err(AppError::Media(format!(
                "AYUV Slice 裁剪越界：slice={array_slice}/{} box={width}x{height}/{}x{}",
                desc.ArraySize, desc.Width, desc.Height
            )));
        }
        self.ensure_surfaces(width, height)?;
        let s = self
            .surfaces
            .as_ref()
            .ok_or_else(|| AppError::Media("AYUV 着色器表面池未就绪".to_owned()))?;
        let subresource = array_slice.saturating_mul(desc.MipLevels.max(1));
        let crop_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: 同设备 VRAM 裁剪拷贝解码数组切片后绘制全屏三角形，并立即解绑 SRV/RTV 避免资源冲突。
        unsafe {
            let src_res: ID3D11Resource = src_ayuv
                .cast()
                .map_err(|e| AppError::Media(format!("AYUV 源转 Resource 失败：{e}")))?;
            let dst_srv_res: ID3D11Resource = s
                .ayuv_srv_tex
                .cast()
                .map_err(|e| AppError::Media(format!("AYUV SRV 纹理转 Resource 失败：{e}")))?;
            self.context.CopySubresourceRegion(
                &dst_srv_res,
                0,
                0,
                0,
                0,
                &src_res,
                subresource,
                Some(&crop_box),
            );

            let rtvs = [Some(s.bgra_rtv.clone())];
            let srvs = [Some(s.ayuv_srv.clone())];
            let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.RSSetState(None);
            self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.context.OMSetDepthStencilState(None, 0);
            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            self.context.OMSetRenderTargets(Some(&null_rtvs), None);
        }
        Ok(s.bgra_rtv_tex.clone())
    }

    /// 将 `DXGI_FORMAT_AYUV` 解码表面转换并经复用 Staging 缓冲回读写入 `dst_bgra`（保留调用方池化容量）。
    pub fn convert_ayuv_slice_to_bgra_into(
        &mut self,
        src_ayuv: &ID3D11Texture2D,
        array_slice: u32,
        width: u32,
        height: u32,
        dst_bgra: &mut Vec<u8>,
    ) -> Result<(), AppError> {
        let bgra_gpu =
            self.render_ayuv_slice_to_bgra_texture(src_ayuv, array_slice, width, height)?;
        let staging = self
            .surfaces
            .as_ref()
            .ok_or_else(|| AppError::Media("AYUV 着色器 Staging 缓冲未就绪".to_owned()))?
            .bgra_staging_tex
            .clone();
        let row_bytes = (width as usize) * 4;
        let total_bytes = row_bytes * (height as usize);
        dst_bgra.resize(total_bytes, 0);

        // SAFETY: 同设备将渲染完成的 `BGRA8` 纹理复制到 Staging 缓冲并同步 `Map` 按行步幅拷入 `dst_bgra`。
        unsafe {
            let src_res: ID3D11Resource = bgra_gpu
                .cast()
                .map_err(|e| AppError::Media(format!("BGRA RTV 转 Resource 失败：{e}")))?;
            let stg_res: ID3D11Resource = staging
                .cast()
                .map_err(|e| AppError::Media(format!("BGRA Staging 转 Resource 失败：{e}")))?;
            self.context.CopyResource(&stg_res, &src_res);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&stg_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| AppError::Media(format!("Map(AYUV->BGRA Staging) 失败：{e}")))?;
            let base = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;
            let copy_res = if base.is_null() || pitch < row_bytes {
                Err(AppError::Media(format!(
                    "非法 Staging 映射 pitch={pitch} < {row_bytes}"
                )))
            } else {
                for y in 0..height as usize {
                    let src_row = std::slice::from_raw_parts(base.add(y * pitch), row_bytes);
                    dst_bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
                }
                Ok(())
            };
            self.context.Unmap(&stg_res, 0);
            copy_res
        }
    }

    /// 按目标帧分辨率懒分配或复用中间 AYUV SRV、BGRA RTV 与 CPU 可读 Staging 纹理。
    fn ensure_surfaces(&mut self, width: u32, height: u32) -> Result<(), AppError> {
        if self
            .surfaces
            .as_ref()
            .is_some_and(|s| s.width == width && s.height == height)
        {
            return Ok(());
        }
        let sample = DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        };
        let ayuv_srv_tex = create_tex2d(
            &self.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_AYUV,
                SampleDesc: sample,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )?;
        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UINT,
            ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut ayuv_srv = None;
        // SAFETY: `DXGI_FORMAT_AYUV` 支持以 `DXGI_FORMAT_R8G8B8A8_UINT` 兼容视图读取原始 `[V, U, Y, A]` 字节。
        unsafe {
            let res: ID3D11Resource = ayuv_srv_tex
                .cast()
                .map_err(|e| AppError::Media(format!("AYUV SRV 转 Resource 失败：{e}")))?;
            self.device
                .CreateShaderResourceView(&res, Some(&srv_desc), Some(&mut ayuv_srv))
                .map_err(|e| {
                    AppError::Media(format!("CreateShaderResourceView(AYUV) 失败：{e}"))
                })?;
        }
        let bgra_rtv_tex = create_tex2d(
            &self.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: sample,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )?;
        let mut bgra_rtv = None;
        // SAFETY: 为 `DXGI_FORMAT_B8G8R8A8_UNORM` 纹理创建默认 2D RTV。
        unsafe {
            let res: ID3D11Resource = bgra_rtv_tex
                .cast()
                .map_err(|e| AppError::Media(format!("BGRA RTV 转 Resource 失败：{e}")))?;
            self.device
                .CreateRenderTargetView(&res, None, Some(&mut bgra_rtv))
                .map_err(|e| AppError::Media(format!("CreateRenderTargetView(BGRA) 失败：{e}")))?;
        }
        let bgra_staging_tex = create_tex2d(
            &self.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: sample,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
        )?;
        self.surfaces = Some(AyuvReadbackSurfaces {
            width,
            height,
            ayuv_srv_tex,
            ayuv_srv: ayuv_srv.ok_or_else(|| AppError::Media("AYUV SRV 为空".to_owned()))?,
            bgra_rtv_tex,
            bgra_rtv: bgra_rtv.ok_or_else(|| AppError::Media("BGRA RTV 为空".to_owned()))?,
            bgra_staging_tex,
        });
        Ok(())
    }
}

/// 使用给定描述符在 D3D11 设备上创建单张 2D 纹理并返回统一错误封装。
fn create_tex2d(
    device: &ID3D11Device,
    desc: D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, AppError> {
    let mut out = None;
    // SAFETY: 传入有效 `D3D11_TEXTURE2D_DESC` 创建 2D 纹理。
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut out))
            .map_err(|e| {
                AppError::Media(format!("CreateTexture2D({:?}) 失败：{e}", desc.Format))
            })?;
    }
    out.ok_or_else(|| AppError::Media("CreateTexture2D 返回空句柄".to_owned()))
}

/// 进程内经统一安全 `win_d3dcompiler` 单次编译并缓存全屏 VS 与 BT.709 `AYUV -> BGRA8` PS 字节码。
fn compiled_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), AppError> {
    let cached = COMPILED_AYUV_TO_BGRA.get_or_init(|| {
        Ok((
            compile_hlsl(HLSL_FULLSCREEN_VS, c"main_vs", c"vs_5_0")?,
            compile_hlsl(HLSL_AYUV_TO_BGRA_BT709_PS, c"main_ps", c"ps_5_0")?,
        ))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(msg) => Err(AppError::Media(msg.clone())),
    }
}
