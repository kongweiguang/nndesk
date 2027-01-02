//! Windows DXGI HDR / WCG（`R16G16B16A16_FLOAT` scRGB）→ SDR（`B8G8R8A8_UNORM` sRGB）GPU 归一化转换器。
//!
//! 设计原因、生命周期契约与实现取舍：
//! 1. 开启 Windows HDR 时，DWM 以线性 scRGB（`R16G16B16A16_FLOAT`）合成桌面，SDR 白点位于用户设置的
//!    “SDR 内容亮度”（`DISPLAYCONFIG_SDR_WHITE_LEVEL`，如 200 nits = scRGB 2.5）而非 `1.0`；
//!    旧版仅请求 BGRA8 的 `DuplicateOutput` / `DuplicateOutput1` 会被 DXGI 直接裁切 >1.0 的高亮像素，
//!    导致画面泛白、过曝、发灰。
//! 2. 经统一安全的 `win_d3dcompiler`（仅从 System32 加载 `d3dcompiler_47.dll`）编译轻量级全屏三角形
//!    `vs_4_0` / `ps_4_0` 着色器，按当前输出的 `DISPLAYCONFIG_SDR_WHITE_LEVEL` 归一化、钳位至 `[0, 1]`
//!    并执行精确 IEC 61966-2-1 sRGB OETF（`pow` 输入施加 `0.0031308` 下界保护杜绝 `0.0` 处跨驱动 NaN）；
//!    对 Win11 22H2+ 高级色彩 SDR（WCG）通过 `IDXGIOutput6::GetDesc1()` 精确区分，不额外缩放白点。
//! 3. 严格遵守 DXGI Desktop Duplication 生命周期契约：绝不跨 `ReleaseFrame()` 强持有 `AcquireNextFrame`
//!    返回的桌面表面或其 SRV；每帧按需创建临时 `ID3D11ShaderResourceView`，绘制后立即解绑 SRV/CB/RTV 并释放。
//! 4. 每秒周期性检查 `IDXGIFactory1::IsCurrent()` 与 `DISPLAYCONFIG_SDR_WHITE_LEVEL`，动态跟踪用户拖动
//!    Windows HDR 亮度滑块或切换 HDR / WCG 状态。
//!
//! @author kongweiguang

mod display;

use std::{
    mem::size_of_val,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use nndesk_session_core::AppError;
use tracing::{info, warn};
use windows::{
    Win32::Graphics::{
        Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        Direct3D11::{
            D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
            D3D11_BUFFER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_VIEWPORT, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
            ID3D11RenderTargetView, ID3D11Resource, ID3D11ShaderResourceView, ID3D11Texture2D,
            ID3D11VertexShader,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
            IDXGIFactory1, IDXGIOutput, IDXGIOutput6,
        },
    },
    core::Interface,
};

use crate::{
    capture::hdr_policy::{
        HDR_OUTPUT_STATE_REFRESH_INTERVAL, HdrOutputState, HdrTonemapFailureKind,
        evaluate_hdr_output_state_transition, hdr_tonemap_cbuffer_params,
    },
    win_d3dcompiler::{CompiledShaderPair, compile_hlsl},
};
use display::{enumerate_output6, output_is_hdr, query_sdr_white_level};

/// 进程级不可用标记：一旦确认本机缺少 `d3dcompiler_47.dll` 或 HLSL 编译失败，
/// 后续 DXGI 采集器直接跳过 FP16 请求，退回标准 BGRA8 路径，避免反复重建抖动。
static HDR_TONEMAP_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// 全屏大三角形顶点着色器（`vs_4_0` 兼容 FL 10_0+，零顶点缓冲）。
const HLSL_HDR_FULLSCREEN_VS: &str = r#"
float4 main(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
"#;

/// 线性 scRGB（FP16）→ sRGB（BGRA8）像素归一化着色器（`ps_4_0`）：
/// 1:1 `Load` 采样避免双线性模糊，按 `inv_sdr_white` 归一化并钳位后执行 IEC 61966-2-1 sRGB OETF；
/// `pow` 输入钳位至 `>= 0.0031308`（线性分支已覆盖 `<= 0.0031308`），数学等价且彻底规避 `pow(0, y)` 跨驱动 NaN。
const HLSL_HDR_TO_SDR_PS: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { float inv_sdr_white; float3 pad; };
float4 main(float4 pos : SV_Position) : SV_Target {
    float3 lin = saturate(src.Load(int3(pos.xy, 0)).rgb * inv_sdr_white);
    float3 lo = lin * 12.92;
    float3 hi = 1.055 * pow(max(lin, 0.0031308), 1.0 / 2.4) - 0.055;
    return float4(lerp(hi, lo, step(lin, 0.0031308)), 1.0);
}
"#;

/// 进程级缓存编译好的（VS, PS）DXBC 字节码，重建采集器时零重复编译开销。
static COMPILED_HDR_SHADERS: OnceLock<Result<CompiledShaderPair, String>> = OnceLock::new();

/// 查询进程级 HDR 归一化永久不可用标记。
pub(crate) fn is_hdr_tonemap_unavailable() -> bool {
    HDR_TONEMAP_UNAVAILABLE.load(Ordering::Relaxed)
}

/// 置位进程级 HDR 归一化永久不可用标记（仅在 `Permanent` 故障时调用）。
pub(crate) fn mark_hdr_tonemap_unavailable() {
    HDR_TONEMAP_UNAVAILABLE.store(true, Ordering::Relaxed);
}

/// HDR 归一化管线错误：携带故障范围分类以决定是否永久停用 FP16 采集。
pub(crate) struct HdrTonemapError {
    pub(crate) kind: HdrTonemapFailureKind,
    pub(crate) error: AppError,
}

impl HdrTonemapError {
    /// 构造进程级永久不可恢复错误（如缺少 `d3dcompiler_47.dll` 或 HLSL 编译失败）。
    fn permanent(msg: impl Into<String>) -> Self {
        Self {
            kind: HdrTonemapFailureKind::Permanent,
            error: AppError::Media(msg.into()),
        }
    }

    /// 构造设备级可回退错误（如 D3D11 纹理/视图/常量缓冲创建失败）。
    fn device_scoped(msg: impl Into<String>) -> Self {
        Self {
            kind: HdrTonemapFailureKind::DeviceScoped,
            error: AppError::Media(msg.into()),
        }
    }
}

/// 已分配的输出 BGRA8 渲染目标纹理及对应 RTV。
struct OutputTarget {
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
}

/// Windows DXGI scRGB FP16 → sRGB BGRA8 GPU 归一化转换器。
pub(crate) struct DxgiHdrToSdrConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    params_buffer: ID3D11Buffer,
    target: Option<OutputTarget>,
    device_name: [u16; 32],
    factory: Option<IDXGIFactory1>,
    output6: Option<IDXGIOutput6>,
    state: HdrOutputState,
    queried_at: Instant,
}

impl DxgiHdrToSdrConverter {
    /// 在指定 `ID3D11Device` 与目标输出上初始化 scRGB → sRGB 着色器管线与初始 SDR 白电平状态。
    pub(crate) fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output: &IDXGIOutput,
        device_name: [u16; 32],
    ) -> Result<Self, HdrTonemapError> {
        let (vs_bytes, ps_bytes) = compiled_hdr_shader_bytecode()?;

        let mut vertex_shader = None;
        let mut pixel_shader = None;
        // SAFETY: `vs_bytes` 与 `ps_bytes` 均为 `D3DCompile` 产出的有效 DXBC 字节码。
        unsafe {
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vertex_shader))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreateVertexShader(HDR) 失败：{err}"))
                })?;
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut pixel_shader))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreatePixelShader(HDR) 失败：{err}"))
                })?;
        }
        let vertex_shader = vertex_shader
            .ok_or_else(|| HdrTonemapError::device_scoped("CreateVertexShader(HDR) 返回空句柄"))?;
        let pixel_shader = pixel_shader
            .ok_or_else(|| HdrTonemapError::device_scoped("CreatePixelShader(HDR) 返回空句柄"))?;

        // 优先通过新工厂按 GDI 设备名枚举最新 `IDXGIOutput6`；未命中时退回采集器已有输出（factory 置 None 以便下次刷新重扫）。
        let (factory, output6) = match enumerate_output6(&device_name) {
            Some((f, o6)) => (Some(f), Some(o6)),
            None => (None, output.cast::<IDXGIOutput6>().ok()),
        };

        // 仅在系统具备 `IDXGIOutput6` 时才会请求 FP16，因此若描述暂不可读，保守按 HDR 路径初始化。
        let is_hdr = output6.as_ref().and_then(output_is_hdr).unwrap_or(true);
        let sdr_white_level = if is_hdr {
            query_sdr_white_level(&device_name)
        } else {
            None
        };
        if is_hdr && sdr_white_level.is_none() {
            warn!(
                "检测到 HDR 输出但暂无法读取 DISPLAYCONFIG_SDR_WHITE_LEVEL（需 Windows 10 1709+），暂按 80 nits (1.0) 处理"
            );
        }

        let init_params = hdr_tonemap_cbuffer_params(sdr_white_level);
        let buf_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of_val(&init_params) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: init_params.as_ptr().cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut params_buffer = None;
        // SAFETY: `init_params` 为 16 字节对齐数组且生命周期覆盖 `CreateBuffer` 调用。
        unsafe {
            device
                .CreateBuffer(&buf_desc, Some(&init_data), Some(&mut params_buffer))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!("CreateBuffer(HDR Params) 失败：{err}"))
                })?;
        }
        let params_buffer = params_buffer
            .ok_or_else(|| HdrTonemapError::device_scoped("CreateBuffer(HDR Params) 返回空句柄"))?;

        info!(
            is_hdr,
            sdr_white_level = ?sdr_white_level,
            "DXGI scRGB HDR/WCG → sRGB 归一化着色器已就绪"
        );

        Ok(Self {
            device,
            context,
            vertex_shader,
            pixel_shader,
            params_buffer,
            target: None,
            device_name,
            factory,
            output6,
            state: HdrOutputState {
                is_hdr,
                sdr_white_level,
            },
            queried_at: Instant::now(),
        })
    }

    /// 将输入的 `R16G16B16A16_FLOAT` 桌面纹理归一化渲染至内部持有的 `B8G8R8A8_UNORM` 纹理，
    /// 并返回该输出纹理句柄及其最新 `D3D11_TEXTURE2D_DESC`（在下次 `convert` 调用前保持有效）。
    ///
    /// 约束：输入 SRV 仅在本次 `Draw` 调用期间临时存活并在返回前解绑释放，绝不跨 `ReleaseFrame()` 持有 DWM 表面。
    pub(crate) fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC), HdrTonemapError> {
        self.refresh_output_state();
        self.ensure_target(desc.Width, desc.Height)?;
        let srv = self.create_source_srv(source)?;
        let (target_tex, target_rtv, width, height) = match &self.target {
            Some(t) => (t.texture.clone(), t.rtv.clone(), t.width, t.height),
            None => {
                return Err(HdrTonemapError::device_scoped("HDR 归一化输出目标纹理缺失"));
            }
        };

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width as f32,
            Height: height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: 绑定全屏三角形归一化着色器并绘制 3 顶点，随后立即对称解绑 SRV/CB/RTV，
        // 确保归还 DXGI 帧及后续同上下文 `CopyResource` / 硬件编码器不残留任何绑定引用。
        unsafe {
            let rtvs = [Some(target_rtv)];
            let srvs = [Some(srv)];
            let cbs = [Some(self.params_buffer.clone())];
            let null_rtvs: [Option<ID3D11RenderTargetView>; 1] = [None];
            let null_srvs: [Option<ID3D11ShaderResourceView>; 1] = [None];
            let null_cbs: [Option<ID3D11Buffer>; 1] = [None];

            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.OMSetBlendState(None, None, 0xFFFF_FFFF);
            self.context.OMSetDepthStencilState(None, 0);
            self.context.RSSetState(None);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context.PSSetConstantBuffers(0, Some(&cbs));
            self.context.PSSetShaderResources(0, Some(&srvs));
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&null_srvs));
            self.context.PSSetConstantBuffers(0, Some(&null_cbs));
            self.context.OMSetRenderTargets(Some(&null_rtvs), None);
        }

        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `target_tex` 为本方法刚刚渲染完成的有效 `B8G8R8A8_UNORM` 纹理。
        unsafe { target_tex.GetDesc(&mut out_desc) };
        Ok((target_tex, out_desc))
    }

    /// 确保内部 `B8G8R8A8_UNORM` 渲染目标纹理及 RTV 与源帧分辨率严格一致。
    fn ensure_target(&mut self, width: u32, height: u32) -> Result<(), HdrTonemapError> {
        if let Some(existing) = &self.target
            && existing.width == width
            && existing.height == height
        {
            return Ok(());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        let mut rtv = None;
        // SAFETY: `self.device` 有效，创建标准同设备 BGRA8 渲染目标与 RTV。
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateTexture2D(HDR BGRA8 Target) 失败：{err}"
                    ))
                })?;
            let tex = texture.ok_or_else(|| {
                HdrTonemapError::device_scoped("CreateTexture2D(HDR BGRA8 Target) 返回空句柄")
            })?;
            let res: ID3D11Resource = tex.cast().map_err(|err| {
                HdrTonemapError::device_scoped(format!("HDR 目标纹理转 Resource 失败：{err}"))
            })?;
            self.device
                .CreateRenderTargetView(&res, None, Some(&mut rtv))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateRenderTargetView(HDR Target) 失败：{err}"
                    ))
                })?;
            let rtv = rtv.ok_or_else(|| {
                HdrTonemapError::device_scoped("CreateRenderTargetView(HDR Target) 返回空句柄")
            })?;
            self.target = Some(OutputTarget {
                texture: tex,
                rtv,
                width,
                height,
            });
        }
        Ok(())
    }

    /// 为当帧输入的 `R16G16B16A16_FLOAT` 桌面纹理创建短期 `ID3D11ShaderResourceView`，
    /// 用完即释以避免跨 `IDXGIOutputDuplication::ReleaseFrame()` 强持有 DWM 桌面表面。
    fn create_source_srv(
        &self,
        source: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, HdrTonemapError> {
        let mut srv = None;
        // SAFETY: `source` 为当帧有效 DXGI 桌面纹理，默认描述继承其 `R16G16B16A16_FLOAT` 格式。
        unsafe {
            let res: ID3D11Resource = source.cast().map_err(|err| {
                HdrTonemapError::device_scoped(format!("HDR 源纹理转 Resource 失败：{err}"))
            })?;
            self.device
                .CreateShaderResourceView(&res, None, Some(&mut srv))
                .map_err(|err| {
                    HdrTonemapError::device_scoped(format!(
                        "CreateShaderResourceView(HDR Source) 失败：{err}"
                    ))
                })?;
        }
        srv.ok_or_else(|| {
            HdrTonemapError::device_scoped("CreateShaderResourceView(HDR Source) 返回空句柄")
        })
    }

    /// 每秒刷新一次显示输出的高级色彩状态与 `DISPLAYCONFIG_SDR_WHITE_LEVEL`：
    /// 当 `IDXGIFactory1::IsCurrent()` 失效时重建工厂重新按 GDI 名查找 `IDXGIOutput6`，
    /// 以捕捉动态开关 HDR、WCG ↔ HDR 切换及拖动 Windows SDR 亮度滑块。
    fn refresh_output_state(&mut self) {
        if self.queried_at.elapsed() < HDR_OUTPUT_STATE_REFRESH_INTERVAL {
            return;
        }
        self.queried_at = Instant::now();

        let factory_stale = self
            .factory
            .as_ref()
            .is_none_or(|f| unsafe { !f.IsCurrent().as_bool() });
        if factory_stale {
            if let Some((factory, output6)) = enumerate_output6(&self.device_name) {
                self.factory = Some(factory);
                self.output6 = Some(output6);
            } else {
                self.factory = None;
            }
        }

        let queried_is_hdr = self.output6.as_ref().and_then(output_is_hdr);
        let effective_is_hdr = queried_is_hdr.unwrap_or(self.state.is_hdr);
        let queried_level = if effective_is_hdr {
            query_sdr_white_level(&self.device_name)
        } else {
            None
        };

        let Some(next_state) =
            evaluate_hdr_output_state_transition(self.state, queried_is_hdr, queried_level)
        else {
            return;
        };

        info!(
            prev_hdr = self.state.is_hdr,
            next_hdr = next_state.is_hdr,
            prev_white_level = ?self.state.sdr_white_level,
            next_white_level = ?next_state.sdr_white_level,
            "DXGI 输出 HDR/SDR 白电平状态发生变化，已更新归一化着色器常量"
        );
        if next_state.is_hdr && next_state.sdr_white_level.is_none() {
            warn!("HDR 输出但暂无法读取 SDR 白电平，暂按 80 nits (1.0) 处理直至恢复");
        }
        self.state = next_state;

        let params = hdr_tonemap_cbuffer_params(next_state.sdr_white_level);
        // SAFETY: `self.params_buffer` 为 16 字节 `D3D11_USAGE_DEFAULT` 常量缓冲。
        unsafe {
            if let Ok(res) = self.params_buffer.cast::<ID3D11Resource>() {
                self.context
                    .UpdateSubresource(&res, 0, None, params.as_ptr().cast(), 0, 0);
            }
        }
    }
}

/// 导出已编译的 HDR 归一化（VS, PS）DXBC 字节码，供外置 D3D11/WARP 回归测试端到端验证 HLSL 编译与像素输出。
pub fn hdr_tonemap_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), AppError> {
    compiled_hdr_shader_bytecode().map_err(|err| err.error)
}

/// 获取（并缓存）编译后的 HDR 归一化全屏 VS 与 PS DXBC 字节码。
fn compiled_hdr_shader_bytecode() -> Result<(&'static [u8], &'static [u8]), HdrTonemapError> {
    let cached = COMPILED_HDR_SHADERS.get_or_init(|| {
        let vs = compile_hlsl(HLSL_HDR_FULLSCREEN_VS, c"main", c"vs_4_0")?;
        let ps = compile_hlsl(HLSL_HDR_TO_SDR_PS, c"main", c"ps_4_0")?;
        Ok((vs, ps))
    });
    match cached {
        Ok((vs, ps)) => Ok((vs.as_slice(), ps.as_slice())),
        Err(msg) => Err(HdrTonemapError::permanent(msg.clone())),
    }
}
