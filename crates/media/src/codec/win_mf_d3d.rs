//! Windows Media Foundation D3D11 设备管理器绑定与 `ICodecAPI` 低延迟标量属性配置辅助模块。
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use nndesk_application::AppError;
use windows::{
    Win32::{
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1},
            Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice,
                ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource,
                ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
                    DXGI_FORMAT_UNKNOWN,
                },
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND,
                IDXGIAdapter1, IDXGIFactory1,
            },
        },
        Media::MediaFoundation::{
            ICodecAPI, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFTransform, MF_SA_D3D11_AWARE,
            MFCreateDXGIDeviceManager, MFT_MESSAGE_SET_D3D_MANAGER,
        },
    },
    core::{GUID, HRESULT, Interface},
};

use crate::codec::probe::CodecBackendKind;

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

    // SAFETY: 枚举 DXGI 硬件适配器并创建支持视频与多线程保护的 D3D11 设备。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
        let mut chosen: Option<IDXGIAdapter1> = None;
        let mut fallback: Option<IDXGIAdapter1> = None;
        let mut idx = 0u32;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            if let Ok(desc) = adapter.GetDesc1()
                && (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0
            {
                if fallback.is_none() {
                    fallback = Some(adapter.clone());
                }
                if preferred_vendor == Some(desc.VendorId) {
                    chosen = Some(adapter);
                    break;
                }
            }
            idx += 1;
        }
        let adapter = chosen.or(fallback).ok_or_else(|| {
            AppError::Media("未找到可用于硬件编解码的 DXGI 硬件适配器".to_owned())
        })?;

        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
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

/// 硬件解码器回读到暂存缓冲后的像素布局元数据（同时支持 NV12、10-bit P010 与 4:4:4 AYUV）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodedSurfaceLayout {
    Nv12 { stride_bytes: u32 },
    P010 { stride_bytes: u32 },
    Ayuv { stride_bytes: u32 },
}

/// 将 D3D11VA 解码输出的 `NV12` / `P010` / `AYUV` `ID3D11Texture2D` 子资源拷贝至缓存 staging 纹理并回读至 `dst_bytes`，
/// 严格校验像素格式、表面尺寸、映射指针与行步长。
pub fn copy_dxgi_surface_to_scratch(
    d3d: &MfD3d11Context,
    cache: &mut StagingTextureCache,
    dxgi_buf: &IMFDXGIBuffer,
    width: u32,
    height: u32,
    dst_bytes: &mut Vec<u8>,
) -> Result<DecodedSurfaceLayout, AppError> {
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
    if width == 0 || height == 0 || src_desc.Width < width || src_desc.Height < height {
        return Err(AppError::Media(format!(
            "D3D11VA 解码纹理尺寸 ({}x{}) 不兼容目标输出 ({width}x{height})",
            src_desc.Width, src_desc.Height
        )));
    }
    let (row_bytes, is_semiplanar, layout_kind) = match src_desc.Format {
        DXGI_FORMAT_NV12 => (
            width as usize,
            true,
            DecodedSurfaceLayout::Nv12 {
                stride_bytes: width,
            },
        ),
        DXGI_FORMAT_P010 => {
            let stride = width
                .checked_mul(2)
                .ok_or_else(|| AppError::Media("P010 行字节宽度溢出".to_owned()))?;
            (
                stride as usize,
                true,
                DecodedSurfaceLayout::P010 {
                    stride_bytes: stride,
                },
            )
        }
        DXGI_FORMAT_AYUV => {
            let stride = width
                .checked_mul(4)
                .ok_or_else(|| AppError::Media("AYUV 行字节宽度溢出".to_owned()))?;
            (
                stride as usize,
                false,
                DecodedSurfaceLayout::Ayuv {
                    stride_bytes: stride,
                },
            )
        }
        other => {
            return Err(AppError::Media(format!(
                "D3D11VA 解码输出格式 {other:?} 非受支持的 NV12 / P010 / AYUV"
            )));
        }
    };

    if cache.texture.is_none()
        || cache.width != src_desc.Width
        || cache.height != src_desc.Height
        || cache.format != src_desc.Format
    {
        let mut stg_desc = src_desc;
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
    let staging = cache
        .texture
        .as_ref()
        .ok_or_else(|| AppError::Media("解码 staging 纹理为空".to_owned()))?;

    // SAFETY: 将指定子资源复制到单层 staging 纹理并映射回读，严格校验指针与行步长后立即解除映射。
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
        if mapped.pData.is_null() || row_pitch < row_bytes {
            d3d.context.Unmap(&dst_res, 0);
            return Err(AppError::Media(format!(
                "D3D11VA 解码 staging 映射无效：null={}, row_pitch={row_pitch}, min={row_bytes}",
                mapped.pData.is_null()
            )));
        }
        if is_semiplanar {
            copy_semiplanar_strided(
                mapped.pData.cast::<u8>(),
                row_pitch,
                src_desc.Height as usize,
                row_bytes,
                height as usize,
                dst_bytes,
            );
        } else {
            copy_packed_rows_strided(
                mapped.pData.cast::<u8>(),
                row_pitch,
                row_bytes,
                height as usize,
                dst_bytes,
            );
        }
        d3d.context.Unmap(&dst_res, 0);
    }
    Ok(layout_kind)
}

/// 将带行步长与编码对齐高度（如 1088 对齐 1080）的半平面 NV12 / P010 紧凑拷贝至目标切片，
/// 彻底消除右侧与底部绿边发虚。
///
/// # Safety
/// 调用方必须确保 `src_base` 非空且可读内存覆盖至少 `src_stride * (src_coded_height + height / 2)` 字节。
pub(crate) unsafe fn copy_semiplanar_strided(
    src_base: *const u8,
    src_stride: usize,
    src_coded_height: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    let y_len = row_bytes * height;
    let uv_rows = height / 2;
    let total = y_len + row_bytes * uv_rows;
    dst_bytes.resize(total, 0);
    let (dst_y, dst_uv) = dst_bytes.split_at_mut(y_len);

    // SAFETY: 调用方已校验 `src_base` 非空且底层平面覆盖 `src_stride * (src_coded_height + uv_rows)`。
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_y.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        let uv_base = src_base.add(src_coded_height * src_stride);
        for row in 0..uv_rows {
            ptr::copy_nonoverlapping(
                uv_base.add(row * src_stride),
                dst_uv.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }
}

/// 将单平面打包像素（如 `AYUV`）按有效行宽紧凑拷贝至目标切片。
///
/// # Safety
/// 调用方必须确保 `src_base` 非空且可读内存覆盖至少 `(height - 1) * src_stride + row_bytes` 字节。
pub(crate) unsafe fn copy_packed_rows_strided(
    src_base: *const u8,
    src_stride: usize,
    row_bytes: usize,
    height: usize,
    dst_bytes: &mut Vec<u8>,
) {
    let total = row_bytes * height;
    dst_bytes.resize(total, 0);
    // SAFETY: 调用方已校验 `src_base` 非空及有效步长与边界。
    unsafe {
        for row in 0..height {
            ptr::copy_nonoverlapping(
                src_base.add(row * src_stride),
                dst_bytes.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
    }
}
