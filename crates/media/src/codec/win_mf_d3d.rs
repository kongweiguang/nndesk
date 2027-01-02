//! Windows Media Foundation D3D11 设备管理器绑定与 `ICodecAPI` 低延迟标量属性配置辅助模块。
//!
//! @author kongweiguang

#[path = "win_mf_d3d_copy.rs"]
mod copy;

pub use copy::copy_dxgi_surface_to_scratch;
pub(crate) use copy::{
    copy_i420_planar_strided, copy_packed_rows_strided, copy_semiplanar_strided,
    try_extract_dxgi_texture,
};

use std::{ffi::c_void, ptr};

use nndesk_application::AppError;
use windows::{
    Win32::{
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
            },
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_UNKNOWN},
                CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1,
            },
        },
        Media::MediaFoundation::{
            ICodecAPI, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFTransform, MF_SA_D3D11_AWARE,
            MFCreateDXGIDeviceManager, MFT_MESSAGE_SET_D3D_MANAGER,
        },
    },
    core::{GUID, HRESULT, Interface},
};

use crate::codec::{hw_guard::score_dxgi_hardware_adapter_candidate, probe::CodecBackendKind};

/// Win32 `VT_BOOL` 类型常量（用于标量 `VARIANT`，无需 `VariantClear`）。
const VT_BOOL: u16 = 11;
/// Win32 `VT_UI4` 类型常量（用于标量 `VARIANT`，无需 `VariantClear`）。
const VT_UI4: u16 = 19;
/// `VARIANT_TRUE`（-1）。
const VARIANT_TRUE: i16 = -1;
/// `VARIANT_FALSE`（0）。
const VARIANT_FALSE: i16 = 0;

/// 精确对齐 Windows `oaidl.h` 的 `VARIANT` 标量 ABI 结构（64 位 24 字节，32 位 16 字节），
/// 专供 `ICodecAPI::SetValue` 写入无堆所有权的 `VT_BOOL` / `VT_UI4` 参数。
#[repr(C)]
#[derive(Clone, Copy)]
struct RawScalarVariant {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    #[cfg(target_pointer_width = "64")]
    data: [u64; 2],
    #[cfg(target_pointer_width = "32")]
    data: [u32; 2],
}

impl RawScalarVariant {
    /// 构造 `VT_BOOL` 标量变体。
    fn from_bool(value: bool) -> Self {
        let mut raw = Self::zeroed(VT_BOOL);
        let bool_val: i16 = if value { VARIANT_TRUE } else { VARIANT_FALSE };
        // SAFETY: `data` 起始偏移即 Win32 `VARIANT` 联合体首字节，写入 2 字节 `i16` 完全在界内。
        unsafe {
            ptr::write_unaligned(raw.data.as_mut_ptr().cast::<i16>(), bool_val);
        }
        raw
    }

    /// 构造 `VT_UI4` 标量变体。
    fn from_u32(value: u32) -> Self {
        let mut raw = Self::zeroed(VT_UI4);
        // SAFETY: `data` 起始偏移即 Win32 `VARIANT` 联合体首字节，写入 4 字节 `u32` 完全在界内。
        unsafe {
            ptr::write_unaligned(raw.data.as_mut_ptr().cast::<u32>(), value);
        }
        raw
    }

    /// 初始化全零标量变体头。
    fn zeroed(vt: u16) -> Self {
        Self {
            vt,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            #[cfg(target_pointer_width = "64")]
            data: [0; 2],
            #[cfg(target_pointer_width = "32")]
            data: [0; 2],
        }
    }
}

/// 通过 COM 虚表第 9 槽直接调用 `ICodecAPI::SetValue`，避免修改锁定依赖特性集。
pub fn codec_api_set_bool(codec_api: &ICodecAPI, key: &GUID, value: bool) -> Result<(), AppError> {
    let variant = RawScalarVariant::from_bool(value);
    codec_api_set_raw(codec_api, key, &variant)
}

/// 通过 `ICodecAPI::SetValue` 设置 `u32`（`VT_UI4`）编码参数（码率、B 帧数、强制 IDR 等）。
pub fn codec_api_set_u32(codec_api: &ICodecAPI, key: &GUID, value: u32) -> Result<(), AppError> {
    let variant = RawScalarVariant::from_u32(value);
    codec_api_set_raw(codec_api, key, &variant)
}

/// 调用 `ICodecAPI::SetValue` 虚表槽位（槽 9：IUnknown 0..2, IsSupported 3, IsModifiable 4,
/// GetParameterRange 5, GetParameterValues 6, GetDefaultValue 7, GetValue 8, SetValue 9）。
fn codec_api_set_raw(
    codec_api: &ICodecAPI,
    key: &GUID,
    variant: &RawScalarVariant,
) -> Result<(), AppError> {
    type SetValueFn =
        unsafe extern "system" fn(*mut c_void, *const GUID, *const RawScalarVariant) -> HRESULT;
    // SAFETY: `ICodecAPI` 继承自 `IUnknown`，其 COM ABI 虚表第 9 槽固定为 `SetValue`，
    // `RawScalarVariant` 仅承载标量类型且内存布局严格匹配 Win32 `VARIANT`。
    let hr = unsafe {
        let raw = codec_api.as_raw();
        let vtbl_ptr = *(raw.cast::<*const usize>());
        let fn_addr = *vtbl_ptr.add(9);
        let set_value: SetValueFn = std::mem::transmute(fn_addr);
        set_value(raw, key, variant)
    };
    hr.ok()
        .map_err(|err| AppError::Media(format!("ICodecAPI::SetValue 失败：{err}")))
}

/// D3D11 设备、上下文及 MF DXGI 设备管理器组合体，用于驱动支持 D3D11 加速的硬件 MFT。
#[derive(Clone)]
pub struct MfD3d11Context {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub manager: IMFDXGIDeviceManager,
}

/// 枚举本机全部 DXGI 适配器并按「剔除软件/Basic Render/虚拟显示适配器 > 命中目标厂商 > 真实 GPU 厂商 > 专用显存」
/// 择优返回最适合创建硬件视频编解码设备的 `IDXGIAdapter1`。
pub(crate) fn select_best_hardware_dxgi_adapter(
    preferred_vendor: Option<u32>,
) -> Result<IDXGIAdapter1, AppError> {
    // SAFETY: 只读枚举本机 DXGI 适配器并按描述符字段打分排序。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
        let mut best: Option<(u64, IDXGIAdapter1)> = None;
        let mut idx = 0u32;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            if let Ok(desc) = adapter.GetDesc1() {
                let end = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let desc_text = String::from_utf16_lossy(&desc.Description[..end]);
                if let Some(score) = score_dxgi_hardware_adapter_candidate(
                    desc.VendorId,
                    desc.DeviceId,
                    desc.Flags,
                    desc.DedicatedVideoMemory,
                    &desc_text,
                    preferred_vendor,
                ) && best
                    .as_ref()
                    .is_none_or(|(best_score, _)| score > *best_score)
                {
                    best = Some((score, adapter));
                }
            }
            idx += 1;
        }
        best.map(|(_, adapter)| adapter).ok_or_else(|| {
            AppError::Media("未找到可用于硬件编解码的真实 DXGI 硬件 GPU 适配器".to_owned())
        })
    }
}

/// 为指定硬件后端（优先匹配对应厂商 PCI VendorId）创建 D3D11 设备并绑定 `IMFDXGIDeviceManager`。
pub fn create_d3d11_context_for_backend(
    backend: CodecBackendKind,
) -> Result<MfD3d11Context, AppError> {
    let preferred_vendor = match backend {
        CodecBackendKind::NvencNative | CodecBackendKind::MfNvenc => Some(0x10DEu32),
        CodecBackendKind::MfAmf => Some(0x1002u32),
        CodecBackendKind::MfQsv => Some(0x8086u32),
        _ => None,
    };
    let adapter = select_best_hardware_dxgi_adapter(preferred_vendor)?;

    // SAFETY: 在已过滤虚拟/软件适配器的真实 GPU 上创建支持视频与多线程保护的 D3D11 设备。
    unsafe {
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|err| AppError::Media(format!("为硬件 MFT 创建 D3D11 设备失败：{err}")))?;

        let device =
            device.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回设备".to_owned()))?;
        let context =
            context.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回上下文".to_owned()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }

        let mut reset_token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)
            .map_err(|err| AppError::Media(format!("MFCreateDXGIDeviceManager 失败：{err}")))?;
        let manager = manager
            .ok_or_else(|| AppError::Media("MFCreateDXGIDeviceManager 返回空".to_owned()))?;
        manager.ResetDevice(&device, reset_token).map_err(|err| {
            AppError::Media(format!("IMFDXGIDeviceManager::ResetDevice 失败：{err}"))
        })?;

        Ok(MfD3d11Context {
            device,
            context,
            manager,
        })
    }
}

/// 若硬件 MFT 声明 `MF_SA_D3D11_AWARE`，优先复用已存在的 `MfD3d11Context` 绑定设备管理器，
/// 确保分辨率热重建时底层 `ID3D11Device` 保持不变，避免打断共享设备的 DXGI 采集会话。
pub fn try_attach_or_reuse_d3d11_manager(
    transform: &IMFTransform,
    backend: CodecBackendKind,
    existing: Option<MfD3d11Context>,
) -> Option<MfD3d11Context> {
    // SAFETY: 查询 `MF_SA_D3D11_AWARE` 后下发 `MFT_MESSAGE_SET_D3D_MANAGER`。
    unsafe {
        let aware = transform
            .GetAttributes()
            .ok()
            .and_then(|attrs| attrs.GetUINT32(&MF_SA_D3D11_AWARE).ok())
            .unwrap_or(0)
            != 0;
        if !aware {
            return None;
        }
        if let Some(ctx) = existing {
            let raw_mgr = ctx.manager.as_raw() as usize;
            if transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
                .is_ok()
            {
                return Some(ctx);
            }
        }
        let ctx = create_d3d11_context_for_backend(backend).ok()?;
        let raw_mgr = ctx.manager.as_raw() as usize;
        if transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw_mgr)
            .is_ok()
        {
            Some(ctx)
        } else {
            None
        }
    }
}

/// 若硬件 MFT 声明 `MF_SA_D3D11_AWARE`，尝试为其绑定新创建的 D3D11 设备管理器以启用显存路径加速。
pub fn try_attach_d3d11_manager(
    transform: &IMFTransform,
    backend: CodecBackendKind,
) -> Option<MfD3d11Context> {
    try_attach_or_reuse_d3d11_manager(transform, backend, None)
}

/// 解码器 D3D11 NV12 staging 纹理缓存（同时校验宽、高与像素格式变化）。
pub struct StagingTextureCache {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl StagingTextureCache {
    /// 创建空 staging 缓存。
    pub fn new() -> Self {
        Self {
            texture: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
        }
    }
}

impl Default for StagingTextureCache {
    fn default() -> Self {
        Self::new()
    }
}

/// 硬件解码器回读到暂存缓冲后的像素布局元数据（同时支持 NV12、10-bit P010、4:4:4 AYUV 与兼容回退 I420）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodedSurfaceLayout {
    Nv12 { stride_bytes: u32 },
    P010 { stride_bytes: u32 },
    Ayuv { stride_bytes: u32 },
    I420 { stride_bytes: u32 },
}

/// 按源纹理描述按需懒创建/重建单层 CPU 可读 `D3D11_USAGE_STAGING` 纹理，供回读路径复用。
fn ensure_staging_texture<'a>(
    d3d: &MfD3d11Context,
    cache: &'a mut StagingTextureCache,
    src_desc: &D3D11_TEXTURE2D_DESC,
) -> Result<&'a ID3D11Texture2D, AppError> {
    if cache.texture.is_none()
        || cache.width != src_desc.Width
        || cache.height != src_desc.Height
        || cache.format != src_desc.Format
    {
        let mut stg_desc = *src_desc;
        stg_desc.ArraySize = 1;
        stg_desc.MipLevels = 1;
        stg_desc.Usage = D3D11_USAGE_STAGING;
        stg_desc.BindFlags = 0;
        stg_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        stg_desc.MiscFlags = 0;
        let mut created = None;
        unsafe {
            d3d.device
                .CreateTexture2D(&stg_desc, None, Some(&mut created))
                .map_err(|err| AppError::Media(format!("创建解码 staging 纹理失败：{err}")))?;
        }
        cache.texture = created;
        cache.width = src_desc.Width;
        cache.height = src_desc.Height;
        cache.format = src_desc.Format;
    }
    cache
        .texture
        .as_ref()
        .ok_or_else(|| AppError::Media("解码 staging 纹理为空".to_owned()))
}

/// DXGI NV12 零中转直出 BGRA8 的目标画幅参数（聚合宽高与行步长，保持接口清晰）。
#[derive(Clone, Copy, Debug)]
pub struct DirectBgraOutputSpec {
    pub width: u32,
    pub height: u32,
    pub bgra_stride: u32,
}

/// 零中转快路径：当 D3D11VA 解码输出为 `DXGI_FORMAT_NV12` 时，直接在 `Map` 窗口内将 Y/UV 一步 SIMD 转为 BGRA8，
/// 彻底省掉整帧 5.5~12.4 MiB `surface_scratch` 读写中转拷贝；同时支持 `RowPitch == width` 与带行对齐填充的步长，
/// 仅在非 NV12（如 P010 / AYUV）或非常规奇数尺寸时在拷贝前即返回 `Ok(false)`，绝不触发二次 `CopySubresourceRegion`。
pub fn try_convert_dxgi_nv12_direct_to_bgra(
    d3d: &MfD3d11Context,
    cache: &mut StagingTextureCache,
    dxgi_buf: &IMFDXGIBuffer,
    output: DirectBgraOutputSpec,
    uv_scratch: &mut Vec<u8>,
    dst_bgra: &mut Vec<u8>,
) -> Result<bool, AppError> {
    let DirectBgraOutputSpec {
        width,
        height,
        bgra_stride,
    } = output;
    let mut raw_tex: *mut c_void = ptr::null_mut();
    // SAFETY: 按 `ID3D11Texture2D::IID` 查询底层纹理并构造所有权句柄。
    let (src_tex, subresource) = unsafe {
        dxgi_buf
            .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
            .map_err(|err| AppError::Media(format!("IMFDXGIBuffer::GetResource 失败：{err}")))?;
        let tex = ID3D11Texture2D::from_raw(raw_tex);
        let sub = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
        (tex, sub)
    };

    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `src_tex` 为有效 COM 纹理。
    unsafe { src_tex.GetDesc(&mut src_desc) };
    if src_desc.Format != DXGI_FORMAT_NV12
        || width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || src_desc.Width < width
        || src_desc.Height < height
    {
        return Ok(false);
    }

    let staging = ensure_staging_texture(d3d, cache, &src_desc)?;

    // SAFETY: 映射单层 staging 纹理，校验指针与 `RowPitch >= width` 后按对齐步长直接读取 Y/UV 切片并立即 Unmap。
    unsafe {
        let dst_res: ID3D11Resource = staging
            .cast()
            .map_err(|err| AppError::Media(format!("staging 转 ID3D11Resource 失败：{err}")))?;
        let src_res: ID3D11Resource = src_tex
            .cast()
            .map_err(|err| AppError::Media(format!("src_tex 转 ID3D11Resource 失败：{err}")))?;
        d3d.context
            .CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src_res, subresource, None);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        d3d.context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| AppError::Media(format!("映射解码 staging 纹理失败：{err}")))?;
        let row_pitch = mapped.RowPitch as usize;
        let width_usize = width as usize;
        if mapped.pData.is_null() || row_pitch < width_usize {
            d3d.context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "D3D11VA 解码 staging 映射无效：null={}, row_pitch={row_pitch}, min={width_usize}",
                mapped.pData.is_null()
            )));
        }

        let nv12_layout =
            crate::color::Nv12Layout::with_strides(width, height, mapped.RowPitch, mapped.RowPitch);
        let convert_res = match nv12_layout {
            Ok(layout) => {
                let base = mapped.pData.cast::<u8>();
                let y_plane = std::slice::from_raw_parts(base, layout.y_len);
                let uv_base = base.add((src_desc.Height as usize) * row_pitch);
                let uv_plane = std::slice::from_raw_parts(uv_base, layout.uv_len);
                crate::color::nv12_planes_to_bgra_into_with_scratch(
                    y_plane,
                    uv_plane,
                    layout,
                    crate::color::ColorSpace::Bt709Limited,
                    bgra_stride,
                    uv_scratch,
                    dst_bgra,
                )
            }
            Err(err) => Err(err),
        };
        d3d.context.Unmap(&dst_res, 0);
        convert_res?;
    }
    Ok(true)
}

