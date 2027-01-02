//! macOS CoreAudio Process Tap 与私有聚合设备创建、配置及输入 ASBD 校验逻辑。
//!
//! 设计原因：隔离 ObjC `CATapDescription` 构造与 CoreFoundation 字典装配细节，
//! 确保所有 `CFRelease` 与 `autoreleasepool` 成对释放，不泄漏后台线程对象。
//!
//! @author kongweiguang

use std::{
    ffi::{CString, c_void},
    mem, ptr,
    sync::atomic::Ordering,
};

use nndesk_application::AppError;
use tracing::warn;

use super::ffi::{
    AudioObjectId, AudioObjectPropertyAddress, AudioStreamBasicDescription, CfDictionaryRef,
    CfStringRef, CfTypeRef, K_AUDIO_DEVICE_PROPERTY_BUFFER_FRAME_SIZE,
    K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE, K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT,
    K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT, K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL, K_AUDIO_OBJECT_UNKNOWN, K_CF_ALLOCATOR_DEFAULT,
    K_CF_BOOLEAN_TRUE, K_CF_STRING_ENCODING_UTF8, K_CF_TYPE_ARRAY_CALL_BACKS,
    K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS, K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS,
    ProcessTapApi, TAP_INSTANCE_SEQ, audio_hardware_create_aggregate_device,
    audio_object_get_property_data, audio_object_set_property_data, cf_array_create,
    cf_dictionary_create_mutable, cf_dictionary_set_value, cf_release,
    cf_string_create_with_c_string, lookup_current_process_audio_object,
    objc_autorelease_pool_pop, objc_autorelease_pool_push, objc_get_class, objc_msg_send,
    sel_register_name,
};
use crate::audio::{
    STREAM_AUDIO_SAMPLE_RATE,
    mac_coreaudio_tap::{MacCoreAudioStreamFormat, validate_coreaudio_stream_format},
};

/// 通过 ObjC 运行时 FFI 创建全局立体声 `CATapDescription`（自动排除自身进程防回声）并调用 `AudioHardwareCreateProcessTap`，
/// 返回 `(tap_object_id, owned_tap_uid_cfstring)`；外层包裹显式 autorelease pool 防止后台线程对象泄漏。
pub(super) fn create_global_stereo_process_tap(
    api: &ProcessTapApi,
) -> Result<(AudioObjectId, CfStringRef), AppError> {
    // SAFETY: 所有 selector 签名均仅涉及指针与标量整数参数/返回值，在 arm64 与 x86_64 上均统一走 `objc_msgSend`。
    unsafe {
        let pool = objc_autorelease_pool_push();
        let result = create_global_stereo_process_tap_inner(api);
        objc_autorelease_pool_pop(pool);
        result
    }
}

/// 在已建立的 autorelease pool 内装配 `CATapDescription` 并创建 Process Tap。
unsafe fn create_global_stereo_process_tap_inner(
    api: &ProcessTapApi,
) -> Result<(AudioObjectId, CfStringRef), AppError> {
    // SAFETY: 所有 selector 签名均仅涉及指针与标量整数参数/返回值，在 arm64 与 x86_64 上均统一走 `objc_msgSend`。
    unsafe {
        type Msg0 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
        type Msg1Ptr =
            unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void;
        type Msg1U32 = unsafe extern "C" fn(*mut c_void, *mut c_void, u32) -> *mut c_void;
        type Msg1VoidPtr = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void);
        type Msg1Bool = unsafe extern "C" fn(*mut c_void, *mut c_void, u8);
        type Msg1Isize = unsafe extern "C" fn(*mut c_void, *mut c_void, isize);
        type MsgRelease = unsafe extern "C" fn(*mut c_void, *mut c_void);

        let send_ptr = objc_msg_send as *const ();
        let msg_0 = mem::transmute::<*const (), Msg0>(send_ptr);
        let msg_1_ptr = mem::transmute::<*const (), Msg1Ptr>(send_ptr);
        let msg_1_u32 = mem::transmute::<*const (), Msg1U32>(send_ptr);
        let msg_1_void_ptr = mem::transmute::<*const (), Msg1VoidPtr>(send_ptr);
        let msg_1_bool = mem::transmute::<*const (), Msg1Bool>(send_ptr);
        let msg_1_isize = mem::transmute::<*const (), Msg1Isize>(send_ptr);
        let msg_release = mem::transmute::<*const (), MsgRelease>(send_ptr);

        let cls_ns_array = objc_get_class(c"NSArray".as_ptr());
        let cls_ns_number = objc_get_class(c"NSNumber".as_ptr());
        let cls_ns_uuid = objc_get_class(c"NSUUID".as_ptr());
        let cls_tap_desc = objc_get_class(c"CATapDescription".as_ptr());
        if cls_ns_array.is_null() || cls_ns_uuid.is_null() || cls_tap_desc.is_null() {
            return Err(AppError::Media(
                "未找到 CoreAudio CATapDescription ObjC 类（需 macOS 14.2+）".to_owned(),
            ));
        }

        let sel_alloc = sel_register_name(c"alloc".as_ptr());
        let sel_init = sel_register_name(c"init".as_ptr());
        let sel_release = sel_register_name(c"release".as_ptr());
        let sel_retain = sel_register_name(c"retain".as_ptr());
        let sel_array = sel_register_name(c"array".as_ptr());
        let sel_array_with_object = sel_register_name(c"arrayWithObject:".as_ptr());
        let sel_number_with_u32 = sel_register_name(c"numberWithUnsignedInt:".as_ptr());
        let sel_init_global =
            sel_register_name(c"initStereoGlobalTapButExcludeProcesses:".as_ptr());
        let sel_set_uuid = sel_register_name(c"setUUID:".as_ptr());
        let sel_set_private = sel_register_name(c"setPrivate:".as_ptr());
        let sel_set_mute = sel_register_name(c"setMuteBehavior:".as_ptr());
        let sel_uuid_string = sel_register_name(c"UUIDString".as_ptr());

        let exclude_array = if !cls_ns_number.is_null()
            && let Some(self_obj) = lookup_current_process_audio_object()
        {
            let num = msg_1_u32(cls_ns_number, sel_number_with_u32, self_obj);
            if !num.is_null() {
                msg_1_ptr(cls_ns_array, sel_array_with_object, num)
            } else {
                msg_0(cls_ns_array, sel_array)
            }
        } else {
            msg_0(cls_ns_array, sel_array)
        };
        let tap_alloc = msg_0(cls_tap_desc, sel_alloc);
        let tap_desc = msg_1_ptr(tap_alloc, sel_init_global, exclude_array);
        if tap_desc.is_null() {
            return Err(AppError::Media("初始化 CATapDescription 失败".to_owned()));
        }

        let uuid_alloc = msg_0(cls_ns_uuid, sel_alloc);
        let uuid = msg_0(uuid_alloc, sel_init);
        if uuid.is_null() {
            msg_release(tap_desc, sel_release);
            return Err(AppError::Media("创建 NSUUID 失败".to_owned()));
        }

        msg_1_void_ptr(tap_desc, sel_set_uuid, uuid);
        msg_1_bool(tap_desc, sel_set_private, 1);
        // `CATapUnmuted = 0`：保持本机扬声器正常发声同时镜像采集系统音频。
        msg_1_isize(tap_desc, sel_set_mute, 0);

        let uid_ns = msg_0(uuid, sel_uuid_string);
        let owned_uid = if uid_ns.is_null() {
            ptr::null()
        } else {
            msg_0(uid_ns, sel_retain) as CfStringRef
        };

        let mut tap_id: AudioObjectId = K_AUDIO_OBJECT_UNKNOWN;
        let status = (api.create)(tap_desc, &mut tap_id);

        msg_release(uuid, sel_release);
        msg_release(tap_desc, sel_release);

        if status != 0 || tap_id == K_AUDIO_OBJECT_UNKNOWN || owned_uid.is_null() {
            if !owned_uid.is_null() {
                cf_release(owned_uid);
            }
            return Err(AppError::PermissionDenied(format!(
                "AudioHardwareCreateProcessTap 失败（OSStatus={status}），请检查系统音频录制权限"
            )));
        }
        Ok((tap_id, owned_uid))
    }
}

/// 将 Process Tap 挂载至私有 CoreAudio 聚合设备并开启时钟漂移补偿。
pub(super) fn create_tap_aggregate_device(tap_uid: CfStringRef) -> Result<AudioObjectId, AppError> {
    let seq = TAP_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let agg_name = make_cf_string(&format!("NNDesk Audio Tap {pid}-{seq}"))?;
    let agg_uid = make_cf_string(&format!("com.nndesk.coreaudio.tap.{pid}.{seq}"))?;

    let k_uid = make_cf_string("uid")?;
    let k_name = make_cf_string("name")?;
    let k_drift = make_cf_string("drift")?;
    let k_taps = make_cf_string("taps")?;
    let k_tap_autostart = make_cf_string("tapautostart")?;
    let k_private = make_cf_string("private")?;

    // SAFETY: 所有 CoreFoundation 字典/数组/字符串在返回前严格配对 `CFRelease`。
    unsafe {
        let sub_tap = cf_dictionary_create_mutable(
            K_CF_ALLOCATOR_DEFAULT,
            2,
            (&raw const K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS).cast::<c_void>(),
            (&raw const K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS).cast::<c_void>(),
        );
        let agg_props = cf_dictionary_create_mutable(
            K_CF_ALLOCATOR_DEFAULT,
            5,
            (&raw const K_CF_TYPE_DICTIONARY_KEY_CALL_BACKS).cast::<c_void>(),
            (&raw const K_CF_TYPE_DICTIONARY_VALUE_CALL_BACKS).cast::<c_void>(),
        );
        if sub_tap.is_null() || agg_props.is_null() {
            if !sub_tap.is_null() {
                cf_release(sub_tap as CfTypeRef);
            }
            if !agg_props.is_null() {
                cf_release(agg_props as CfTypeRef);
            }
            release_cf_strings(&[
                agg_name,
                agg_uid,
                k_uid,
                k_name,
                k_drift,
                k_taps,
                k_tap_autostart,
                k_private,
            ]);
            return Err(AppError::Media("创建聚合设备属性字典失败".to_owned()));
        }

        cf_dictionary_set_value(sub_tap, k_uid, tap_uid);
        cf_dictionary_set_value(sub_tap, k_drift, K_CF_BOOLEAN_TRUE);

        let tap_elem: CfTypeRef = sub_tap as CfTypeRef;
        let tap_list = cf_array_create(
            K_CF_ALLOCATOR_DEFAULT,
            &tap_elem,
            1,
            (&raw const K_CF_TYPE_ARRAY_CALL_BACKS).cast::<c_void>(),
        );
        if tap_list.is_null() {
            cf_release(sub_tap as CfTypeRef);
            cf_release(agg_props as CfTypeRef);
            release_cf_strings(&[
                agg_name,
                agg_uid,
                k_uid,
                k_name,
                k_drift,
                k_taps,
                k_tap_autostart,
                k_private,
            ]);
            return Err(AppError::Media("创建聚合设备 tap 列表失败".to_owned()));
        }

        cf_dictionary_set_value(agg_props, k_name, agg_name);
        cf_dictionary_set_value(agg_props, k_uid, agg_uid);
        cf_dictionary_set_value(agg_props, k_taps, tap_list);
        // `kAudioAggregateDeviceTapAutoStartKey = true`：确保 `AudioDeviceStart` 自动拉起关联 Process Tap，避免静默全零帧。
        cf_dictionary_set_value(agg_props, k_tap_autostart, K_CF_BOOLEAN_TRUE);
        cf_dictionary_set_value(agg_props, k_private, K_CF_BOOLEAN_TRUE);

        let mut device_id: AudioObjectId = K_AUDIO_OBJECT_UNKNOWN;
        let status = audio_hardware_create_aggregate_device(
            agg_props as CfDictionaryRef,
            &mut device_id,
        );

        cf_release(tap_list);
        cf_release(sub_tap as CfTypeRef);
        cf_release(agg_props as CfTypeRef);
        release_cf_strings(&[
            agg_name,
            agg_uid,
            k_uid,
            k_name,
            k_drift,
            k_taps,
            k_tap_autostart,
            k_private,
        ]);

        if status != 0 || device_id == K_AUDIO_OBJECT_UNKNOWN {
            return Err(AppError::Media(format!(
                "AudioHardwareCreateAggregateDevice 失败：OSStatus={status}"
            )));
        }
        Ok(device_id)
    }
}

/// 尝试将聚合设备采样率配置为 48kHz、缓冲帧长配置为 240 帧（5ms），不强求失败即中止。
pub(super) fn configure_aggregate_device(device_id: AudioObjectId) {
    // SAFETY: 标准 CoreAudio 属性写入调用。
    unsafe {
        let sr_addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_DEVICE_PROPERTY_NOMINAL_SAMPLE_RATE,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let target_sr = f64::from(STREAM_AUDIO_SAMPLE_RATE);
        let sr_st = audio_object_set_property_data(
            device_id,
            &sr_addr,
            0,
            ptr::null(),
            mem::size_of::<f64>() as u32,
            (&raw const target_sr).cast::<c_void>(),
        );
        if sr_st != 0 {
            warn!(
                status = sr_st,
                "配置聚合设备采样率 48kHz 未被接受，将使用重采样适配"
            );
        }

        let bs_addr = AudioObjectPropertyAddress {
            selector: K_AUDIO_DEVICE_PROPERTY_BUFFER_FRAME_SIZE,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let target_frames: u32 = 240;
        let bs_st = audio_object_set_property_data(
            device_id,
            &bs_addr,
            0,
            ptr::null(),
            mem::size_of::<u32>() as u32,
            (&raw const target_frames).cast::<c_void>(),
        );
        if bs_st != 0 {
            warn!(
                status = bs_st,
                "配置聚合设备 240 帧缓冲大小未被接受，沿用默认值"
            );
        }
    }
}

/// 读取并严格校验聚合设备输入 `AudioStreamBasicDescription`（`'sfmt'`）：
/// 必须为小端 Float32 LinearPCM、采样率与声道数合法且帧布局一致，非法格式直接报错拒绝启用。
pub(super) fn query_aggregate_device_format(device_id: AudioObjectId) -> Result<(u32, usize), AppError> {
    let fmt_addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
        scope: K_AUDIO_DEVICE_PROPERTY_SCOPE_INPUT,
        element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut asbd: AudioStreamBasicDescription = unsafe { mem::zeroed() };
    let mut size = mem::size_of::<AudioStreamBasicDescription>() as u32;
    // SAFETY: `asbd` 为栈上定长 ASBD，`size` 精确给出输出缓冲字节数。
    let status = unsafe {
        audio_object_get_property_data(
            device_id,
            &fmt_addr,
            0,
            ptr::null(),
            &mut size,
            (&raw mut asbd).cast::<c_void>(),
        )
    };
    if status != 0 || (size as usize) < mem::size_of::<AudioStreamBasicDescription>() {
        return Err(AppError::Media(format!(
            "读取聚合设备输入 AudioStreamBasicDescription 失败：OSStatus={status}, size={size}"
        )));
    }
    let fmt = MacCoreAudioStreamFormat {
        sample_rate: asbd.sample_rate,
        format_id: asbd.format_id,
        format_flags: asbd.format_flags,
        bytes_per_packet: asbd.bytes_per_packet,
        frames_per_packet: asbd.frames_per_packet,
        bytes_per_frame: asbd.bytes_per_frame,
        channels_per_frame: asbd.channels_per_frame,
        bits_per_channel: asbd.bits_per_channel,
    };
    validate_coreaudio_stream_format(&fmt)
        .map_err(|msg| AppError::Media(format!("聚合设备输入音频格式非法：{msg}")))
}

/// 由 Rust 字符串创建托管 `CFStringRef`（调用方需配对 `cf_release`）。
fn make_cf_string(text: &str) -> Result<CfStringRef, AppError> {
    let cstr = CString::new(text)
        .map_err(|_| AppError::Media("CFString 文本包含非法 NUL 字节".to_owned()))?;
    // SAFETY: `cstr` 以 NUL 结尾且为合法 UTF-8。
    let cf = unsafe {
        cf_string_create_with_c_string(
            K_CF_ALLOCATOR_DEFAULT,
            cstr.as_ptr(),
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if cf.is_null() {
        return Err(AppError::Media("CFStringCreateWithCString 失败".to_owned()));
    }
    Ok(cf)
}

/// 批量释放一组非空 `CFStringRef`。
unsafe fn release_cf_strings(items: &[CfStringRef]) {
    for &item in items {
        if !item.is_null() {
            // SAFETY: 由调用方保证每项均为本模块创建的有效 `CFStringRef`。
            unsafe { cf_release(item) };
        }
    }
}
