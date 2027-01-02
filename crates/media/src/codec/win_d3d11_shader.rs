//! 基于 D3D11 HLSL 着色器的纯显存（VRAM）BGRA8 → AYUV（YUV 4:4:4）色彩空间转换器。
//!
//! 弥补 `ID3D11VideoProcessor` 不支持输出 YUV 4:4:4 的硬件缺口：通过系统内置 `d3dcompiler_47.dll`
//! 编译无滤波 1:1 采样（`Texture2D.Load`）与精确 BT.709 矩阵着色器，直接输出至 `DXGI_FORMAT_AYUV`
//! （`R8G8B8A8_UINT` RTV），配合原生 NVENC 实现真 4:4:4 锐利文字显存零拷贝编码。
//!
//! @author kongweiguang

use std::sync::OnceLock;

use nndesk_session_core::AppError;
use windows::{
    Win32::Graphics::{
        Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D},
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RENDER_TARGET_VIEW_DESC,
            D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_TEX2D_SRV,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Device,
            ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11Resource,
            ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
        },
        Dxgi::Common::{
            DXGI_FORMAT_AYUV, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
            DXGI_FORMAT_R8G8B8A8_UINT, DXGI_SAMPLE_DESC,
        },
    },
    core::Interface,
};

use crate::{
    codec::win_d3d11_vp::texture_belongs_to_device,
    win_d3dcompiler::{CompiledShaderPair, compile_hlsl},
};

/// 轮转输出纹理槽位深度（与 `D3d11VideoColorConverter` 一致，防止异步读取竞争）。
const OUTPUT_AYUV_RING_LEN: usize = 3;

/// 全屏三角形顶点着色器（利用 `SV_VertexID` 直接生成覆盖裁剪空间的顺时针大三角形，零顶点缓冲开销）。
const HLSL_FULLSCREEN_VS: &str = r#"
float4 main_vs(uint id : SV_VertexID) : SV_Position {
    float x = float((id << 1) & 2) * 2.0 - 1.0;
    float y = 1.0 - float(id & 2) * 2.0;
    return float4(x, y, 0.0, 1.0);
}
"#;

/// 1:1 像素级精确 BT.709（有限范围 16..235 / 16..240）BGRA8 → AYUV (`[V, U, Y, 255]`) 像素着色器。
/// 刻意使用 `Load` 替代双线性 `Sample`，保证 1px 红蓝细线与小字边缘绝不产生色度发糊。
const HLSL_BGRA_TO_AYUV_BT709_LIMITED_PS: &str = r#"
Texture2D<float4> src_bgra : register(t0);

uint4 main_ps(float4 pos : SV_Position) : SV_Target {
    float3 rgb = src_bgra.Load(int3(pos.xy, 0)).rgb;
    float y_f = (0.18258588 * rgb.r + 0.61423059 * rgb.g + 0.06200706 * rgb.b) * 255.0 + 16.0;
    float u_f = (-0.10064373 * rgb.r - 0.33857195 * rgb.g + 0.43921569 * rgb.b) * 255.0 + 128.0;
    float v_f = (0.43921569 * rgb.r - 0.39894216 * rgb.g - 0.04027352 * rgb.b) * 255.0 + 128.0;
    uint y = (uint)clamp(floor(y_f + 0.5), 16.0, 235.0);
    uint u = (uint)clamp(floor(u_f + 0.5), 16.0, 240.0);
    uint v = (uint)clamp(floor(v_f + 0.5), 16.0, 240.0);
    return uint4(v, u, y, 255u);
}
"#;

/// 进程级缓存编译好的 VS/PS DXBC 字节码，避免重建转换器时重复调用 `D3DCompile`。
static COMPILED_SHADERS: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

/// 单个池化 AYUV 输出纹理槽位及其 `R8G8B8A8_UINT` 渲染目标视图。
struct AyuvOutputSlot {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
}

/// 缓存的上一次输入 SRV（同时强持有源纹理，彻底杜绝 COM 指针复用的 ABA 问题）。
struct CachedInputSrv {
    source_raw: usize,
    _source_texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

/// D3D11 HLSL GPU 色彩转换器：在 VRAM 显存内零 CPU 拷贝完成 BGRA8 → AYUV（4:4:4）转换。
pub struct D3d11Yuv444ShaderConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    width: u32,
    height: u32,
    ring: Vec<AyuvOutputSlot>,
    ring_cursor: usize,
    cached_srv: Option<CachedInputSrv>,
    srv_fallback_copy: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
}

// SAFETY: 仅由单一编码线程独占访问，所属 `ID3D11Device` 已启用多线程保护。
unsafe impl Send for D3d11Yuv444ShaderConverter {}

impl D3d11Yuv444ShaderConverter {
    /// 在指定 `ID3D11Device` 上编译并创建 BGRA8 → AYUV（BT.709 有限范围）GPU 着色器转换器。
    pub fn new(
        device: ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self, AppError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(AppError::Media(format!(
                "D3D11 YUV444 着色器要求正偶数分辨率，实际 {width}x{height}"
            )));
        }
        let (vs_bytes, ps_bytes) = compiled_ayuv_shader_bytecode()?;

        let mut vertex_shader = None;
        let mut pixel_shader = None;
        // SAFETY: `vs_bytes` 与 `ps_bytes` 均为 `D3DCompile` 产出的有效 DXBC 字节码。
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader))
                .map_err(|err| AppError::Media(format!("CreateVertexShader(AYUV) 失败：{err}")))?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader))
                .map_err(|err| AppError::Media(format!("CreatePixelShader(AYUV) 失败：{err}")))?;
        }
        let vertex_shader = vertex_shader
            .ok_or_else(|| AppError::Media("CreateVertexShader 返回空句柄".to_owned()))?;
        let pixel_shader = pixel_shader
            .ok_or_else(|| AppError::Media("CreatePixelShader 返回空句柄".to_owned()))?;

        let mut ring = Vec::with_capacity(OUTPUT_AYUV_RING_LEN);
        for _ in 0..OUTPUT_AYUV_RING_LEN {
            let texture = create_ayuv_render_target_texture(&device, width, height)?;
            let rtv = create_ayuv_rtv(&device, &texture)?;
            ring.push(AyuvOutputSlot { texture, rtv });
        }

        Ok(Self {
            device,
            context: context.clone(),
            vertex_shader,
            pixel_shader,
            width,
            height,
            ring,
            ring_cursor: 0,
            cached_srv: None,
            srv_fallback_copy: None,
        })
    }

    /// 核验转换器尺寸是否与目标分辨率匹配。
    pub fn matches(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }

    /// 将同设备 BGRA8 纹理在 VRAM 内转换为 `DXGI_FORMAT_AYUV` 纹理并返回轮转环中的 GPU 纹理句柄。
    pub fn convert_bgra_to_ayuv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, AppError> {
        let slot_idx = self.ring_cursor;
        self.ring_cursor = (self.ring_cursor + 1) % self.ring.len();
        let target_rtv = self.ring[slot_idx].rtv.clone();
        let target_tex = self.ring[slot_idx].texture.clone();
        self.convert_bgra_into_rtv(src_bgra, &target_rtv)?;
        Ok(target_tex)
    }

    /// 将同设备 BGRA8 纹理直接渲染写入外部已预注册的 `DXGI_FORMAT_AYUV` 目标 RTV（零额外 `CopyResource`）。
    pub fn convert_bgra_into_rtv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        target_rtv: &ID3D11RenderTargetView,
    ) -> Result<(), AppError> {
        if !texture_belongs_to_device(src_bgra, &self.device) {
            return Err(AppError::Media(
                "输入纹理不属于当前 YUV444 着色器所在 D3D11 设备".to_owned(),
            ));
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_bgra` 为有效 COM 纹理。
        unsafe { src_bgra.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(AppError::Media(format!(
                "YUV444 着色器输入格式 {:?} 非 BGRA8",
                desc.Format
            )));
        }
        if desc.Width != self.width || desc.Height != self.height {
            return Err(AppError::Media(format!(
                "YUV444 着色器输入尺寸 ({}x{}) 与配置 ({}x{}) 不一致",
                desc.Width, desc.Height, self.width, self.height
            )));
        }

        let srv = self.resolve_input_srv(src_bgra, &desc)?;
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.width as f32,
            Height: self.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: 在所属即时上下文绑定全屏三角形管线并绘制 3 顶点，随后立即解绑 SRV/RTV 防止资源别名冲突。
        unsafe {
            let rtvs = [Some(target_rtv.clone())];
            let srvs = [Some(srv)];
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
            self.context.Flush();
        }
        Ok(())
    }

    /// 为输入 BGRA8 纹理获取 `ID3D11ShaderResourceView`；若源纹理未带 `SHADER_RESOURCE` 绑定标志则在显存内透明镜像拷贝。
    fn resolve_input_srv(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11ShaderResourceView, AppError> {
        let has_srv_bind = (desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32)) != 0;
        if !has_srv_bind {
            if self.srv_fallback_copy.is_none() {
                let copy_desc = D3D11_TEXTURE2D_DESC {
                    Width: self.width,
                    Height: self.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                // SAFETY: 创建同尺寸带 SRV 绑定的内部显存纹理。
                unsafe {
                    self.device
                        .CreateTexture2D(&copy_desc, None, Some(&mut tex))
                        .map_err(|err| AppError::Media(format!("创建 SRV 辅助纹理失败：{err}")))?;
                }
                let tex =
                    tex.ok_or_else(|| AppError::Media("SRV 辅助纹理返回空句柄".to_owned()))?;
                let srv = create_bgra_srv(&self.device, &tex)?;
                self.srv_fallback_copy = Some((tex, srv));
            }
            if let Some((copy_tex, srv)) = &self.srv_fallback_copy {
                // SAFETY: 同设备 VRAM `CopyResource`。
                unsafe {
                    let dst: ID3D11Resource = copy_tex.cast().map_err(|err| {
                        AppError::Media(format!("copy_tex 转 Resource 失败：{err}"))
                    })?;
                    let src: ID3D11Resource = src_bgra.cast().map_err(|err| {
                        AppError::Media(format!("src_bgra 转 Resource 失败：{err}"))
                    })?;
                    self.context.CopyResource(&dst, &src);
                }
                return Ok(srv.clone());
            }
        }

        let raw_ptr = src_bgra.as_raw() as usize;
        if let Some(cached) = &self.cached_srv
            && cached.source_raw == raw_ptr
        {
            return Ok(cached.srv.clone());
        }
        let srv = create_bgra_srv(&self.device, src_bgra)?;
        self.cached_srv = Some(CachedInputSrv {
            source_raw: raw_ptr,
            _source_texture: src_bgra.clone(),
            srv: srv.clone(),
        });
        Ok(srv)
    }
}

/// 创建可用于原生 NVENC 注册与着色器渲染输出的 `DXGI_FORMAT_AYUV` 默认显存纹理。
pub fn create_ayuv_render_target_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, AppError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_AYUV,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut created = None;
    // SAFETY: 标准 `DXGI_FORMAT_AYUV` 显存纹理创建。
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut created))
            .map_err(|err| AppError::Media(format!("创建 DXGI_FORMAT_AYUV 纹理失败：{err}")))?;
    }
    created.ok_or_else(|| AppError::Media("CreateTexture2D(AYUV) 返回空句柄".to_owned()))
}

/// 为 `DXGI_FORMAT_AYUV` 纹理创建 `DXGI_FORMAT_R8G8B8A8_UINT` 视图（供像素着色器输出 `uint4(v,u,y,255)`）。
pub fn create_ayuv_rtv(
    device: &ID3D11Device,
    ayuv_texture: &ID3D11Texture2D,
) -> Result<ID3D11RenderTargetView, AppError> {
    let rtv_desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UINT,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    let mut rtv = None;
    // SAFETY: `DXGI_FORMAT_AYUV` 允许以兼容 32-bit 视图 `DXGI_FORMAT_R8G8B8A8_UINT` 创建 RTV。
    unsafe {
        let res: ID3D11Resource = ayuv_texture
            .cast()
            .map_err(|err| AppError::Media(format!("AYUV 纹理转 Resource 失败：{err}")))?;
        device
            .CreateRenderTargetView(&res, Some(&rtv_desc), Some(&mut rtv))
            .map_err(|err| AppError::Media(format!("创建 AYUV R8G8B8A8_UINT RTV 失败：{err}")))?;
    }
    rtv.ok_or_else(|| AppError::Media("CreateRenderTargetView(AYUV) 返回空句柄".to_owned()))
}

/// 为 BGRA8 纹理创建 2D `ID3D11ShaderResourceView`。
fn create_bgra_srv(
    device: &ID3D11Device,
    bgra_texture: &ID3D11Texture2D,
) -> Result<ID3D11ShaderResourceView, AppError> {
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    // SAFETY: 为有效 BGRA8 纹理创建非 sRGB 线性数值 SRV（保留原始 0..255 sRGB 字节值供 BT.709 矩阵转换）。
    unsafe {
        let res: ID3D11Resource = bgra_texture
            .cast()
            .map_err(|err| AppError::Media(format!("BGRA 纹理转 Resource 失败：{err}")))?;
        device
            .CreateShaderResourceView(&res, Some(&srv_desc), Some(&mut srv))
            .map_err(|err| AppError::Media(format!("CreateShaderResourceView 失败：{err}")))?;
    }
    srv.ok_or_else(|| AppError::Media("CreateShaderResourceView 返回空句柄".to_owned()))
}

/// 获取（并缓存）编译后的全屏 VS 与 BT.709 BGRA→AYUV PS DXBC 字节码。
fn compiled_ayuv_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), AppError> {
    let cached = COMPILED_SHADERS.get_or_init(|| {
        let vs = compile_hlsl(HLSL_FULLSCREEN_VS, c"main_vs", c"vs_5_0")?;
        let ps = compile_hlsl(HLSL_BGRA_TO_AYUV_BT709_LIMITED_PS, c"main_ps", c"ps_5_0")?;
        Ok((vs, ps))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(msg) => Err(AppError::Media(msg.clone())),
    }
}
