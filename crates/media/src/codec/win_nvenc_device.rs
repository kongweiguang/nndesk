//! Windows 原生 NVENC 设备创建、会话打开与能力查询辅助（拆离自 `win_nvenc_config.rs`）。
//!
//! @author kongweiguang

use std::{
    ffi::{c_int, c_void},
    ptr,
};

use nndesk_application::AppError;
use windows::{
    Win32::Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        },
        Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
            ID3D11Multithread,
        },
        Dxgi::{
            CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1,
            IDXGIFactory1,
        },
    },
    core::{GUID, Interface},
};

use crate::codec::win_nvenc_ffi::{
    NV_ENC_CAPS_PARAM_VER, NV_ENC_DEVICE_TYPE_DIRECTX, NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
    NV_ENC_SUCCESS, NVENCAPI_VERSION, NvEncBuf, NvEncodeApi, nvenc_err,
};

/// NVIDIA PCI VendorId（仅在真实 NVIDIA GPU 上激活原生 NVENC）。
const PCI_VENDOR_NVIDIA: u32 = 0x10DE;

/// 在 NVIDIA 硬件适配器（PCI VendorId `0x10DE`）上创建开启视频与多线程保护的 D3D11 设备。
pub(crate) fn create_nvidia_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext), AppError>
{
    // SAFETY: 仅枚举 DXGI 硬件适配器并精准匹配 NVIDIA VendorId。
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|err| AppError::Media(format!("CreateDXGIFactory1 失败：{err}")))?;
        let mut idx = 0u32;
        let mut nvidia_adapter: Option<IDXGIAdapter1> = None;
        loop {
            let adapter = match factory.EnumAdapters1(idx) {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            if let Ok(desc) = adapter.GetDesc1()
                && (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) == 0
                && desc.VendorId == PCI_VENDOR_NVIDIA
            {
                nvidia_adapter = Some(adapter);
                break;
            }
            idx += 1;
        }
        let adapter = nvidia_adapter
            .ok_or_else(|| AppError::Media("未检测到 NVIDIA 硬件 DXGI 适配器".to_owned()))?;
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
        .map_err(|err| {
            AppError::Media(format!("为原生 NVENC 创建 NVIDIA D3D11 设备失败：{err}"))
        })?;
        let device =
            device.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回设备".to_owned()))?;
        let context =
            context.ok_or_else(|| AppError::Media("D3D11CreateDevice 未返回上下文".to_owned()))?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok((device, context))
    }
}

/// 打开绑定至 NVIDIA `ID3D11Device` 的原生 NVENC 编码会话。
pub(crate) fn open_nvenc_session(
    api: &NvEncodeApi,
    device: &ID3D11Device,
) -> Result<*mut c_void, AppError> {
    let mut open = NvEncBuf::<1552>::with_version(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER);
    open.write_u32(4, NV_ENC_DEVICE_TYPE_DIRECTX);
    open.write_ptr(8, device.as_raw());
    open.write_u32(24, NVENCAPI_VERSION);
    let mut session = ptr::null_mut();
    // SAFETY: 传入有效 NVIDIA `ID3D11Device` 与精确 ABI 尺寸/版本；版本不匹配时重刷 v12.0 重试。
    let mut status = unsafe { (api.open_encode_session_ex)(open.as_mut_ptr(), &mut session) };
    if status == 15 {
        api.refresh_v12_instance();
        session = ptr::null_mut();
        status = unsafe { (api.open_encode_session_ex)(open.as_mut_ptr(), &mut session) };
    }
    if status != NV_ENC_SUCCESS || session.is_null() {
        return Err(nvenc_err(
            api,
            ptr::null_mut(),
            "nvEncOpenEncodeSessionEx",
            status,
        ));
    }
    Ok(session)
}

/// 检查当前 NVENC 会话是否支持给定编码标准 GUID。
pub(crate) fn session_supports_codec_guid(
    api: &NvEncodeApi,
    session: *mut c_void,
    target: GUID,
) -> Result<bool, AppError> {
    let mut count = 0u32;
    // SAFETY: 查询编码 GUID 数量并读取列表。
    let s1 = unsafe { (api.get_encode_guid_count)(session, &mut count) };
    if s1 != NV_ENC_SUCCESS || count == 0 {
        return Ok(false);
    }
    let mut guids = vec![GUID::zeroed(); count as usize];
    let mut returned = 0u32;
    let s2 = unsafe { (api.get_encode_guids)(session, guids.as_mut_ptr(), count, &mut returned) };
    if s2 != NV_ENC_SUCCESS {
        return Err(nvenc_err(api, session, "nvEncGetEncodeGUIDs", s2));
    }
    Ok(guids[..returned as usize].contains(&target))
}

/// 查询指定编码标准与能力键的整型返回值。
pub(crate) fn query_encode_cap(
    api: &NvEncodeApi,
    session: *mut c_void,
    codec_guid: GUID,
    cap: u32,
) -> i32 {
    let mut param = NvEncBuf::<256>::with_version(NV_ENC_CAPS_PARAM_VER);
    param.write_u32(4, cap);
    let mut val: c_int = 0;
    // SAFETY: 只读查询编码器能力。
    let status =
        unsafe { (api.get_encode_caps)(session, codec_guid, param.as_mut_ptr(), &mut val) };
    if status == NV_ENC_SUCCESS { val } else { 0 }
}
