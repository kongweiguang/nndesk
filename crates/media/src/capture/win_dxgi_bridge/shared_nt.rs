//! WDDM 跨适配器 `D3D11_RESOURCE_MISC_SHARED_NTHANDLE` GPU DMA 共享通道（P2 零 CPU 拷贝快速路径）。
//!
//! 老旧驱动或跨厂商适配器拒绝 NT 共享句柄时，自动置位禁用标记并交由调用方平滑回退 Staging 路径。
//!
//! @author kongweiguang

use std::ptr;

use tracing::{debug, info};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
        Graphics::{
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
                D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Device1,
                ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC},
                DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex,
                IDXGIResource1,
            },
        },
    },
    core::Interface,
};

/// 跨卡 `IDXGIKeyedMutex` 单次等待上限（ms），超时立即回退 Staging 避免卡死采集线程。
const KEYED_MUTEX_TIMEOUT_MS: u32 = 100;

/// 单对跨适配器共享纹理、同步 `IDXGIKeyedMutex` 与 NT 内核句柄的 RAII 载体。
struct SharedNtHandlePair {
    src_texture: ID3D11Texture2D,
    dst_texture: ID3D11Texture2D,
    src_mutex: IDXGIKeyedMutex,
    dst_mutex: IDXGIKeyedMutex,
    nt_handle: HANDLE,
    capture_dev_raw: usize,
    encoder_dev_raw: usize,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl Drop for SharedNtHandlePair {
    /// 析构时释放跨适配器共享 NT 内核句柄（COM 纹理与互斥锁引用由字段自动释放）。
    fn drop(&mut self) {
        if !self.nt_handle.is_invalid() && !self.nt_handle.0.is_null() {
            // SAFETY: `nt_handle` 由 `IDXGIResource1::CreateSharedHandle` 创建且仅在此关闭一次。
            unsafe {
                let _ = CloseHandle(self.nt_handle);
            }
            self.nt_handle = HANDLE(ptr::null_mut());
        }
    }
}

/// 跨适配器共享 NT 句柄缓存状态机（严格经 `IDXGIKeyedMutex` 握手消除跨 GPU 撕裂竞态）。
pub(super) struct CrossAdapterSharedNt {
    pair: Option<SharedNtHandlePair>,
    disabled: bool,
}

impl CrossAdapterSharedNt {
    /// 构造尚未探测能力的空状态机。
    pub(super) const fn new() -> Self {
        Self {
            pair: None,
            disabled: false,
        }
    }

    /// 设备解绑时释放当前 NT 句柄并允许后续新适配器重新探测。
    pub(super) fn reset(&mut self) {
        self.pair = None;
        self.disabled = false;
    }

    /// 优先经 WDDM `SHARED_NTHANDLE | SHARED_KEYEDMUTEX` 完成严格同步的跨卡 GPU DMA 拷贝。
    pub(super) fn try_copy(
        &mut self,
        capture_ctx: &ID3D11DeviceContext,
        desktop_tex: &ID3D11Texture2D,
        src_desc: &D3D11_TEXTURE2D_DESC,
        encoder_device: &ID3D11Device,
        ensure_dst: impl FnOnce() -> Option<ID3D11Texture2D>,
    ) -> Option<ID3D11Texture2D> {
        if self.disabled {
            return None;
        }
        let capture_device = unsafe { desktop_tex.GetDevice() }.ok()?;
        let cap_raw = capture_device.as_raw() as usize;
        let enc_raw = encoder_device.as_raw() as usize;
        let valid = self.pair.as_ref().is_some_and(|p| {
            p.capture_dev_raw == cap_raw
                && p.encoder_dev_raw == enc_raw
                && p.width == src_desc.Width
                && p.height == src_desc.Height
                && p.format == src_desc.Format
        });
        if !valid {
            self.pair = None;
            let shared_desc = D3D11_TEXTURE2D_DESC {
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
                // KeyedMutex 与 NT Handle 共同确保跨物理 GPU 读写严格互斥，杜绝撕裂与黑闪。
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0
                    | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
            };
            let mut src_opt = None;
            if unsafe { capture_device.CreateTexture2D(&shared_desc, None, Some(&mut src_opt)) }
                .is_err()
            {
                self.disabled = true;
                return None;
            }
            let src_texture = src_opt?;
            let Ok(src_mutex) = src_texture.cast::<IDXGIKeyedMutex>() else {
                self.disabled = true;
                return None;
            };
            let dxgi_res: IDXGIResource1 = src_texture.cast().ok()?;
            let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
            let nt_handle = match unsafe { dxgi_res.CreateSharedHandle(None, access, None) } {
                Ok(h) if !h.is_invalid() && !h.0.is_null() => h,
                _ => {
                    self.disabled = true;
                    return None;
                }
            };
            let enc_dev1: ID3D11Device1 = match encoder_device.cast() {
                Ok(d) => d,
                Err(_) => {
                    unsafe {
                        let _ = CloseHandle(nt_handle);
                    }
                    self.disabled = true;
                    return None;
                }
            };
            let open_res: windows::core::Result<ID3D11Texture2D> =
                unsafe { enc_dev1.OpenSharedResource1(nt_handle) };
            let Ok(dst_texture) = open_res else {
                unsafe {
                    let _ = CloseHandle(nt_handle);
                }
                self.disabled = true;
                debug!("WDDM 跨适配器 SHARED_NTHANDLE 打开失败，透明回退 Staging 传输路径");
                return None;
            };
            let Ok(dst_mutex) = dst_texture.cast::<IDXGIKeyedMutex>() else {
                unsafe {
                    let _ = CloseHandle(nt_handle);
                }
                self.disabled = true;
                debug!("WDDM 跨适配器纹理不支持 IDXGIKeyedMutex，透明回退 Staging 传输路径");
                return None;
            };
            info!(
                width = src_desc.Width,
                height = src_desc.Height,
                "已启用 WDDM SHARED_NTHANDLE + KeyedMutex 跨显卡同步 DMA 快速通道"
            );
            self.pair = Some(SharedNtHandlePair {
                src_texture,
                dst_texture,
                src_mutex,
                dst_mutex,
                nt_handle,
                capture_dev_raw: cap_raw,
                encoder_dev_raw: enc_raw,
                width: src_desc.Width,
                height: src_desc.Height,
                format: src_desc.Format,
            });
        }
        let pair = self.pair.as_ref()?;
        let src_res: ID3D11Resource = desktop_tex.cast().ok()?;
        let mid_res: ID3D11Resource = pair.src_texture.cast().ok()?;
        let open_res: ID3D11Resource = pair.dst_texture.cast().ok()?;
        let enc_dst = ensure_dst()?;
        let enc_ctx = unsafe { encoder_device.GetImmediateContext() }.ok()?;
        let ring_res: ID3D11Resource = enc_dst.cast().ok()?;

        // 直接读取底层 COM 原始 HRESULT：避免 `windows-rs` 的 `Result<()>` 将正值 `WAIT_TIMEOUT (0x102)`
        // 或 `WAIT_ABANDONED (0x80)` 误视为 `Ok(())`，严格要求精确等于 `WAIT_OBJECT_0 (0)`。
        let prod_hr = unsafe {
            (Interface::vtable(&pair.src_mutex).AcquireSync)(
                pair.src_mutex.as_raw(),
                0,
                KEYED_MUTEX_TIMEOUT_MS,
            )
        };
        if prod_hr.0 != WAIT_OBJECT_0.0 as i32 {
            return None;
        }
        unsafe {
            capture_ctx.CopyResource(&mid_res, &src_res);
            let _ = pair.src_mutex.ReleaseSync(1);
        }

        let cons_hr = unsafe {
            (Interface::vtable(&pair.dst_mutex).AcquireSync)(
                pair.dst_mutex.as_raw(),
                1,
                KEYED_MUTEX_TIMEOUT_MS,
            )
        };
        if cons_hr.0 != WAIT_OBJECT_0.0 as i32 {
            // 释放异常/超时键槽 pair，允许下一帧重新建立健康共享句柄而非永久滞留 Staging。
            self.pair = None;
            return None;
        }
        unsafe {
            enc_ctx.CopyResource(&ring_res, &open_res);
            let _ = pair.dst_mutex.ReleaseSync(0);
        }
        Some(enc_dst)
    }
}
