//! `IPolicyConfig` / `IPropertyStore` / `IMMDevice` 原始 COM 虚表布局与 RAII 守卫。
//!
//! 拆分自 `power/win_policy_config_com.rs`，确保所有未公开 CLSID/IID 与裸指针释放集中在单一模块。
//!
//! @author kongweiguang

use std::{ffi::c_void, ptr};

use windows::{
    Win32::{
        Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE},
        Media::Audio::{ERole, IMMDevice},
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                STGM_READ,
                StructuredStorage::{PROPVARIANT, PropVariantClear},
            },
            Variant::VT_LPWSTR,
        },
    },
    core::{GUID, HRESULT, Interface, PWSTR},
};

use crate::error::InfraError;

/// `CPolicyConfigClient` 标准 CoClass CLSID：`{870af99c-171d-4f9e-af0d-e63df40c2bc9}`。
const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// `CPolicyConfigVistaClient` 回退 CoClass CLSID：`{294935ce-f637-4e7c-a41b-ab255460b862}`。
const CLSID_POLICY_CONFIG_VISTA_CLIENT: GUID =
    GUID::from_u128(0x294935ce_f637_4e7c_a41b_ab255460b862);

/// Windows 10/11 主 `IPolicyConfig` IID：`{f8679f50-850a-41cf-9c72-430f290290c8}`。
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

/// Windows 10 RS3+ 备选 `IPolicyConfig` IID：`{ca286fc3-91fd-42c3-8e9b-caafa66242e3}`。
const IID_IPOLICY_CONFIG_WIN10: GUID = GUID::from_u128(0xca286fc3_91fd_42c3_8e9b_caafa66242e3);

/// Windows 7 备选 `IPolicyConfig` IID：`{6be54be8-a068-4875-a49d-0c2966473b11}`。
const IID_IPOLICY_CONFIG_WIN7: GUID = GUID::from_u128(0x6be54be8_a068_4875_a49d_0c2966473b11);

/// `IPolicyConfigVista` 回退 IID：`{568b9108-44bf-40b4-9006-86afe5b5a620}`。
const IID_IPOLICY_CONFIG_VISTA: GUID = GUID::from_u128(0x568b9108_44bf_40b4_9006_86afe5b5a620);

/// `PKEY_Device_FriendlyName`：`{a45c254e-df1c-4efd-8020-67d146a850e0}, pid = 14`。
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

#[link(name = "ole32")]
unsafe extern "system" {
    #[link_name = "CoCreateInstance"]
    fn raw_co_create_instance(
        rclsid: *const GUID,
        p_unk_outer: *mut c_void,
        dw_cls_context: u32,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT;
}

/// `IPolicyConfig` / `IPolicyConfigVista` 15 槽位 COM 虚函数表布局（索引 13 为 `SetDefaultEndpoint`）。
#[repr(C)]
struct RawPolicyConfigVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_mix_format: usize,
    get_device_format: usize,
    reset_device_format: usize,
    set_device_format: usize,
    get_processing_period: usize,
    set_processing_period: usize,
    get_share_mode: usize,
    set_share_mode: usize,
    get_property_value: usize,
    set_property_value: usize,
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> HRESULT,
    set_endpoint_visibility: usize,
}

#[repr(C)]
struct RawPolicyConfigObject {
    vtbl: *const RawPolicyConfigVtbl,
}

/// `IPropertyStore` 前 6 个虚表槽位（用于无需额外 feature 直接读取 `PKEY_Device_FriendlyName`）。
#[repr(C)]
struct RawPropertyStoreVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    get_count: usize,
    get_at: usize,
    get_value:
        unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut PROPVARIANT) -> HRESULT,
}

#[repr(C)]
struct RawPropertyStoreObject {
    vtbl: *const RawPropertyStoreVtbl,
}

/// `IMMDevice` 前 5 个虚表槽位（索引 4 为 `OpenPropertyStore`）。
#[repr(C)]
struct RawImmDeviceVtbl {
    query_interface: usize,
    add_ref: usize,
    release: usize,
    activate: usize,
    open_property_store:
        unsafe extern "system" fn(*mut c_void, u32, *mut *mut RawPropertyStoreObject) -> HRESULT,
}

#[repr(C)]
struct RawImmDeviceObject {
    vtbl: *const RawImmDeviceVtbl,
}

pub(super) struct ComInitGuard {
    should_uninit: bool,
}

impl ComInitGuard {
    pub(super) fn init_mta() -> Result<Self, InfraError> {
        // SAFETY: 线程级 MTA COM 套间初始化；若已在 STA 则复用且不执行 `CoUninitialize`。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(InfraError::SystemControl {
                action: "audio_endpoint_policy",
                reason: format!("初始化 COM 套间失败：{hr:?}"),
            })
        }
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: 与成功初始化配对释放。
            unsafe { CoUninitialize() };
        }
    }
}

pub(super) struct OwnedCoTaskMem(pub(super) PWSTR);
impl Drop for OwnedCoTaskMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 释放 COM 任务内存宽字符串。
            unsafe { CoTaskMemFree(Some(self.0.0.cast::<c_void>())) };
        }
    }
}

pub(super) struct OwnedPolicyConfig(*mut RawPolicyConfigObject);
impl Drop for OwnedPolicyConfig {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 调用 `IUnknown::Release` 释放 COM 对象。
            unsafe {
                let vtbl = &*(*self.0).vtbl;
                let _ = (vtbl.release)(self.0.cast::<c_void>());
            }
        }
    }
}

struct OwnedPropertyStore(*mut RawPropertyStoreObject);
impl Drop for OwnedPropertyStore {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 调用 `IPropertyStore::Release`。
            unsafe {
                let vtbl = &*(*self.0).vtbl;
                let _ = (vtbl.release)(self.0.cast::<c_void>());
            }
        }
    }
}

impl OwnedPolicyConfig {
    /// 按主 CLSID 与 `IPolicyConfigVista` 回退 CLSID 依次实例化音频策略客户端。
    pub(super) fn instantiate() -> Result<Self, InfraError> {
        let candidates = [
            (CLSID_POLICY_CONFIG_CLIENT, IID_IPOLICY_CONFIG),
            (CLSID_POLICY_CONFIG_CLIENT, IID_IPOLICY_CONFIG_WIN10),
            (CLSID_POLICY_CONFIG_CLIENT, IID_IPOLICY_CONFIG_WIN7),
            (CLSID_POLICY_CONFIG_CLIENT, IID_IPOLICY_CONFIG_VISTA),
            (CLSID_POLICY_CONFIG_VISTA_CLIENT, IID_IPOLICY_CONFIG_VISTA),
        ];
        let mut last_hr = HRESULT(0);
        for (clsid, iid) in candidates {
            let mut raw_ptr: *mut c_void = ptr::null_mut();
            // SAFETY: 标准 `CoCreateInstance` 调用，成功后立即交由 `OwnedPolicyConfig` 托管 `Release`。
            let hr = unsafe {
                raw_co_create_instance(&clsid, ptr::null_mut(), CLSCTX_ALL.0, &iid, &mut raw_ptr)
            };
            if hr.is_ok() && !raw_ptr.is_null() {
                return Ok(Self(raw_ptr.cast::<RawPolicyConfigObject>()));
            }
            last_hr = hr;
        }
        Err(InfraError::SystemControl {
            action: "audio_endpoint_policy",
            reason: format!(
                "创建 Windows IPolicyConfig / IPolicyConfigVista 实例全部失败（最后 HRESULT={last_hr:?}）"
            ),
        })
    }

    /// 调用 vtable 索引 13 `SetDefaultEndpoint(wszDeviceId, role)`。
    pub(super) fn set_default(
        &self,
        wide_device_id: &[u16],
        role: ERole,
    ) -> Result<(), InfraError> {
        // SAFETY: `self.0` 非空且由 `CoCreateInstance` 按精确 IID 返回，`wide_device_id` 以 NUL 结尾。
        let hr = unsafe {
            let vtbl = &*(*self.0).vtbl;
            (vtbl.set_default_endpoint)(self.0.cast::<c_void>(), wide_device_id.as_ptr(), role.0)
        };
        if hr.is_err() {
            return Err(InfraError::SystemControl {
                action: "set_default_audio_endpoint",
                reason: format!(
                    "IPolicyConfig::SetDefaultEndpoint(role={}) 失败：{hr:?}",
                    role.0
                ),
            });
        }
        Ok(())
    }
}

/// 读取单个 `IMMDevice` 的唯一 Endpoint ID 与人类可读友好名称。
pub(super) fn read_device_id_and_name(device: &IMMDevice) -> Result<(String, String), InfraError> {
    // SAFETY: `GetId()` 返回由 `CoTaskMemAlloc` 分配的宽字符串。
    let id_ptr = unsafe { device.GetId() }.map_err(|err| InfraError::SystemControl {
        action: "enum_capture_endpoints",
        reason: format!("IMMDevice::GetId 失败：{err}"),
    })?;
    let id_guard = OwnedCoTaskMem(id_ptr);
    let endpoint_id = unsafe { id_guard.0.to_string() }.unwrap_or_default();

    let friendly_name =
        read_friendly_name_from_device(device).unwrap_or_else(|| endpoint_id.clone());
    Ok((endpoint_id, friendly_name))
}

/// 通过 `IMMDevice::OpenPropertyStore(STGM_READ)` 读取 `PKEY_Device_FriendlyName`。
fn read_friendly_name_from_device(device: &IMMDevice) -> Option<String> {
    let raw_dev = device.as_raw().cast::<RawImmDeviceObject>();
    if raw_dev.is_null() {
        return None;
    }
    let mut store_ptr: *mut RawPropertyStoreObject = ptr::null_mut();
    // SAFETY: 调用 `IMMDevice` 虚表槽位 4 `OpenPropertyStore(STGM_READ)`。
    let open_hr = unsafe {
        let vtbl = &*(*raw_dev).vtbl;
        (vtbl.open_property_store)(raw_dev.cast::<c_void>(), STGM_READ.0, &mut store_ptr)
    };
    if open_hr.is_err() || store_ptr.is_null() {
        return None;
    }
    let _store_guard = OwnedPropertyStore(store_ptr);

    let mut propvar = PROPVARIANT::default();
    // SAFETY: 调用 `IPropertyStore` 虚表槽位 5 `GetValue(&PKEY_Device_FriendlyName, &mut propvar)`。
    let val_hr = unsafe {
        let vtbl = &*(*store_ptr).vtbl;
        (vtbl.get_value)(
            store_ptr.cast::<c_void>(),
            &PKEY_DEVICE_FRIENDLY_NAME,
            &mut propvar,
        )
    };
    if val_hr.is_err() {
        return None;
    }
    // SAFETY: 读取 `VT_LPWSTR` 后无条件调用 `PropVariantClear` 释放内部宽字符串缓冲。
    let extracted = unsafe {
        let vt = propvar.Anonymous.Anonymous.vt;
        let text = if vt == VT_LPWSTR {
            let pwsz = propvar.Anonymous.Anonymous.Anonymous.pwszVal;
            (!pwsz.is_null()).then(|| pwsz.to_string().ok()).flatten()
        } else {
            None
        };
        let _ = PropVariantClear(&mut propvar);
        text
    };
    extracted
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}
