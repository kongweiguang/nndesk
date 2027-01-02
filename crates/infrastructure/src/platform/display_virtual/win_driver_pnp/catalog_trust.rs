//! Windows 驱动 `.cat` 目录 Authenticode 签名叶级发布者证书提取与 `TrustedPublisher` 导入。
//!
//! @author kongweiguang

use std::{ffi::c_void, path::Path, ptr};

use windows::Win32::Foundation::GetLastError;

use crate::{error::InfraError, platform::win_power_win32::to_wide_null};

/// `CryptQueryObject` / `CertOpenStore` 常量定义（来自 Windows SDK `wincrypt.h`）。
const CERT_QUERY_OBJECT_FILE: u32 = 1;
const CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED: u32 = 1 << 8;
const CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBEDDED: u32 = 1 << 10;
const CERT_QUERY_FORMAT_FLAG_BINARY: u32 = 1 << 1;
const CERT_STORE_PROV_SYSTEM_W: *const u8 = 10 as *const u8;
const CERT_SYSTEM_STORE_LOCAL_MACHINE: u32 = 2 << 16;
const CERT_STORE_OPEN_EXISTING_FLAG: u32 = 0x0000_4000;
const CERT_STORE_ADD_REPLACE_EXISTING: u32 = 3;
const X509_ASN_ENCODING: u32 = 0x0000_0001;
const PKCS_7_ASN_ENCODING: u32 = 0x0001_0000;
const CMSG_SIGNER_CERT_INFO_PARAM: u32 = 7;

#[link(name = "crypt32")]
unsafe extern "system" {
    fn CryptQueryObject(
        object_type: u32,
        object: *const c_void,
        expected_content_type_flags: u32,
        expected_format_type_flags: u32,
        flags: u32,
        msg_and_cert_encoding_type: *mut u32,
        content_type: *mut u32,
        format_type: *mut u32,
        cert_store: *mut *mut c_void,
        msg: *mut *mut c_void,
        context: *mut *const c_void,
    ) -> i32;
    fn CryptMsgGetParam(
        crypt_msg: *mut c_void,
        param_type: u32,
        index: u32,
        data: *mut c_void,
        data_size: *mut u32,
    ) -> i32;
    fn CryptMsgClose(crypt_msg: *mut c_void) -> i32;
    fn CertGetSubjectCertificateFromStore(
        cert_store: *mut c_void,
        cert_encoding_type: u32,
        cert_id: *const c_void,
    ) -> *const c_void;
    fn CertOpenStore(
        store_provider: *const u8,
        encoding_type: u32,
        crypt_prov: usize,
        flags: u32,
        para: *const c_void,
    ) -> *mut c_void;
    fn CertAddCertificateContextToStore(
        cert_store: *mut c_void,
        cert_context: *const c_void,
        add_disposition: u32,
        store_context: *mut *const c_void,
    ) -> i32;
    fn CertFreeCertificateContext(cert_context: *const c_void) -> i32;
    fn CertCloseStore(cert_store: *mut c_void, flags: u32) -> i32;
}

struct OwnedCertStore(*mut c_void);
impl Drop for OwnedCertStore {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 配对释放 `CryptQueryObject` / `CertOpenStore` 返回的证书存储句柄。
            let _ = unsafe { CertCloseStore(self.0, 0) };
        }
    }
}

struct OwnedCryptMsg(*mut c_void);
impl Drop for OwnedCryptMsg {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 配对释放 `CryptQueryObject` 返回的 PKCS#7 消息句柄。
            let _ = unsafe { CryptMsgClose(self.0) };
        }
    }
}

struct OwnedCertContext(*const c_void);
impl Drop for OwnedCertContext {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 配对释放 `CertGetSubjectCertificateFromStore` 返回的证书上下文。
            let _ = unsafe { CertFreeCertificateContext(self.0) };
        }
    }
}

/// 从已签名的驱动 `.cat` 目录文件中提取叶级签名者证书，并幂等导入 `LocalMachine\TrustedPublisher`。
///
/// 安全约束：仅导入叶级发布者证书而不修改 `LocalMachine\Root`，Windows PnP 安装时仍会强制校验完整根证书链。
pub(crate) fn trust_catalog_signer_certificate(cat_path: &Path) -> Result<(), InfraError> {
    let cat_wide = to_wide_null(&cat_path.to_string_lossy());
    let mut embedded_store: *mut c_void = ptr::null_mut();
    let mut crypt_msg: *mut c_void = ptr::null_mut();

    // SAFETY: `cat_wide` 为合法 NUL 结尾宽路径，仅从目标 `.cat` 文件读取 PKCS#7 签名信息。
    let query_ok = unsafe {
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            cat_wide.as_ptr().cast::<c_void>(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED | CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBEDDED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut embedded_store,
            &mut crypt_msg,
            ptr::null_mut(),
        )
    };
    if query_ok == 0 || embedded_store.is_null() || crypt_msg.is_null() {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "解析驱动目录签名 {} 失败（Win32 错误码 {}）",
                cat_path.display(),
                err.0
            ),
        });
    }
    let _store_guard = OwnedCertStore(embedded_store);
    let _msg_guard = OwnedCryptMsg(crypt_msg);

    let mut cert_info_len = 0u32;
    // SAFETY: 先查询 `CMSG_SIGNER_CERT_INFO_PARAM` 缓冲大小，再精确分配后读取不透明 `CERT_INFO`。
    let size_ok = unsafe {
        CryptMsgGetParam(
            crypt_msg,
            CMSG_SIGNER_CERT_INFO_PARAM,
            0,
            ptr::null_mut(),
            &mut cert_info_len,
        )
    };
    if size_ok == 0 || cert_info_len == 0 {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "读取驱动签名者证书信息长度失败（{}，Win32 错误码 {}）",
                cat_path.display(),
                err.0
            ),
        });
    }

    let mut cert_info_buf = vec![0u8; cert_info_len as usize];
    // SAFETY: `cert_info_buf` 大小严格匹配上一步查询的 `cert_info_len`。
    let read_ok = unsafe {
        CryptMsgGetParam(
            crypt_msg,
            CMSG_SIGNER_CERT_INFO_PARAM,
            0,
            cert_info_buf.as_mut_ptr().cast::<c_void>(),
            &mut cert_info_len,
        )
    };
    if read_ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "读取驱动签名者证书信息失败（{}，Win32 错误码 {}）",
                cat_path.display(),
                err.0
            ),
        });
    }

    // SAFETY: 使用不透明 `CERT_INFO` 在 `.cat` 内嵌证书存储中定位精确叶级签名者证书。
    let signer_cert = unsafe {
        CertGetSubjectCertificateFromStore(
            embedded_store,
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            cert_info_buf.as_ptr().cast::<c_void>(),
        )
    };
    if signer_cert.is_null() {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "在驱动目录 {} 中未找到叶级签名者证书（Win32 错误码 {}）",
                cat_path.display(),
                err.0
            ),
        });
    }
    let _cert_guard = OwnedCertContext(signer_cert);

    let store_name_wide = to_wide_null("TrustedPublisher");
    // SAFETY: 打开本机 `LocalMachine\TrustedPublisher` 系统证书存储以幂等登记驱动发布者证书。
    let trusted_store = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            CERT_SYSTEM_STORE_LOCAL_MACHINE | CERT_STORE_OPEN_EXISTING_FLAG,
            store_name_wide.as_ptr().cast::<c_void>(),
        )
    };
    if trusted_store.is_null() {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "打开本机 TrustedPublisher 证书存储失败（Win32 错误码 {}）",
                err.0
            ),
        });
    }
    let _trusted_guard = OwnedCertStore(trusted_store);

    // SAFETY: 将叶级签名者证书按替换模式写入 `LocalMachine\TrustedPublisher`。
    let add_ok = unsafe {
        CertAddCertificateContextToStore(
            trusted_store,
            signer_cert,
            CERT_STORE_ADD_REPLACE_EXISTING,
            ptr::null_mut(),
        )
    };
    if add_ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(InfraError::VirtualDisplay {
            reason: format!(
                "将驱动签名者证书导入 TrustedPublisher 失败（Win32 错误码 {}）",
                err.0
            ),
        });
    }
    Ok(())
}
