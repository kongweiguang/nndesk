//! Windows D3D11 跨设备同适配器共享纹理导入、`IDXGIKeyedMutex` RAII 守卫与句柄缓存。
//!
//! 设计原因与取舍：
//! - 解码线程（`MfHardwareDecoder` / `WinD3d11vaHevcDecoder`）与呈现器（`WinVideoSurfacePresenter`）
//!   各自持有独立 `ID3D11Device`；仅当两端位于同一 `DXGI_ADAPTER_DESC::AdapterLuid` 且源纹理携带
//!   有效共享句柄时，才经 `OpenSharedResource` 导入到呈现设备实现 100% VRAM `VideoProcessorBlt`；
//! - 跨适配器 `LUID` 不匹配、句柄缺失或互斥锁超时一律返回结构化回退原因，交由上层无缝回退 `CpuBgra`；
//! - `KeyedMutexGuard` 在 `Drop` 中无条件成对执行 `ReleaseSync`，彻底消除提前返回或错误路径死锁。
//!
//! @author kongweiguang

#![cfg(target_os = "windows")]

use std::collections::HashMap;

use windows::{
    Win32::{
        Foundation::HANDLE,
        Graphics::{
            Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D},
            Dxgi::{Common::DXGI_FORMAT, IDXGIDevice, IDXGIKeyedMutex},
        },
    },
    core::{HRESULT, Interface},
};

/// 消费端等待生产端 `IDXGIKeyedMutex` 的有界超时（毫秒），防止慢帧或异常退出阻塞 UI 泵。
pub const CONSUMER_KEYED_MUTEX_TIMEOUT_MS: u32 = 8;
/// 共享纹理句柄缓存上限：覆盖 3 槽环纹理及分辨率热切换瞬态，防止句柄无限累积。
const MAX_SHARED_CACHE_ENTRIES: usize = 8;

const HR_WAIT_OBJECT_0: HRESULT = HRESULT(0);
const HR_WAIT_ABANDONED: HRESULT = HRESULT(0x0000_0080);
const HR_WAIT_TIMEOUT: HRESULT = HRESULT(0x0000_0102);

/// 直接调用 `IDXGIKeyedMutex::AcquireSync` COM 虚表以保留原始 `HRESULT`。
///
/// 设计原因：`windows = 0.62.2` 的安全封装错误地对返回值调用 `.ok()`，
/// 会把 `WAIT_TIMEOUT (0x102)` 与 `WAIT_ABANDONED (0x80)` 等非负状态码吞成 `Ok(())`。
fn raw_acquire_sync(mutex: &IDXGIKeyedMutex, key: u64, timeout_ms: u32) -> HRESULT {
    // SAFETY: `mutex` 为有效 COM 对象，虚表签名与 `IDXGIKeyedMutex_Vtbl::AcquireSync` 一致。
    unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), key, timeout_ms) }
}

/// 源纹理与目标呈现器之间的共享路由判定结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SharedTextureRoute {
    /// 与呈现器同属一个 `ID3D11Device`，可零开销直接建立输入视图。
    SameDevice,
    /// 跨设备但同属同一物理显卡 `AdapterLuid`，可经 `OpenSharedResource` + `IDXGIKeyedMutex` 导入。
    OpenSharedSameLuid { handle: u64 },
    /// 无法安全共享，需无缝回退池化 CPU `BGRA8` 渲染路径。
    FallbackCpu(&'static str),
}

/// 纯函数路由决策：根据同设备状态、`AdapterLuid` 与共享句柄决定零拷贝导入或安全回退。
pub const fn decide_shared_texture_route(
    same_device: bool,
    src_luid: Option<(u32, i32)>,
    dst_luid: Option<(u32, i32)>,
    shared_handle: Option<u64>,
) -> SharedTextureRoute {
    if same_device {
        return SharedTextureRoute::SameDevice;
    }
    let (Some(src), Some(dst)) = (src_luid, dst_luid) else {
        return SharedTextureRoute::FallbackCpu("缺少 DXGI AdapterLuid，无法校验跨设备共享");
    };
    if src.0 != dst.0 || src.1 != dst.1 {
        return SharedTextureRoute::FallbackCpu(
            "源纹理与呈现器不在同一 GPU AdapterLuid，回退 BGRA8",
        );
    }
    match shared_handle {
        Some(handle) if handle != 0 => SharedTextureRoute::OpenSharedSameLuid { handle },
        _ => SharedTextureRoute::FallbackCpu("跨设备纹理未导出有效共享 DXGI 句柄，回退 BGRA8"),
    }
}

/// 查询 `ID3D11Device` 所属适配器的 `AdapterLuid` `(LowPart, HighPart)`。
pub fn query_device_adapter_luid(device: &ID3D11Device) -> Option<(u32, i32)> {
    let dxgi_device: IDXGIDevice = device.cast().ok()?;
    // SAFETY: 只读查询设备所属 DXGI 适配器固定 LUID。
    let adapter = unsafe { dxgi_device.GetAdapter().ok()? };
    let desc = unsafe { adapter.GetDesc().ok()? };
    Some((desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart))
}

/// `IDXGIKeyedMutex` RAII 释锁守卫：无论正常返回还是提前出错，析构必调用 `ReleaseSync`。
pub struct KeyedMutexGuard<'a> {
    mutex: &'a IDXGIKeyedMutex,
    release_key: u64,
    released: bool,
}

impl<'a> KeyedMutexGuard<'a> {
    /// 以有界超时获取 `acquire_key`，成功后绑定 `release_key` 供析构自动归还。
    ///
    /// 注意：遇到 `WAIT_ABANDONED` 时 Windows 仍将锁授予当前线程，但纹理可能处于半写状态，
    /// 故本方法立即调用 `ReleaseSync` 恢复锁态并返回错误供上层回退。
    pub fn acquire(
        mutex: &'a IDXGIKeyedMutex,
        acquire_key: u64,
        release_key: u64,
        timeout_ms: u32,
    ) -> Result<Self, String> {
        // 严格判定原始 `HRESULT`，绝不依赖会吞掉 `WAIT_TIMEOUT`/`WAIT_ABANDONED` 的 `.ok()` 封装。
        let hr = raw_acquire_sync(mutex, acquire_key, timeout_ms);
        if hr == HR_WAIT_OBJECT_0 {
            return Ok(Self {
                mutex,
                release_key,
                released: false,
            });
        }
        if hr == HR_WAIT_ABANDONED {
            unsafe {
                let _ = mutex.ReleaseSync(release_key);
            }
            return Err("IDXGIKeyedMutex 处于遗弃态，已立即释放并回退".to_owned());
        }
        if hr == HR_WAIT_TIMEOUT {
            return Err("IDXGIKeyedMutex AcquireSync 超时，回退 BGRA8".to_owned());
        }
        Err(format!("IDXGIKeyedMutex AcquireSync 失败：{hr:?}"))
    }

    /// 显式提前释放互斥键（便于调用方在执行 `Present` 前或测试中验证幂等释放）。
    #[allow(dead_code)]
    pub fn release_now(mut self) {
        if !self.released {
            self.released = true;
            unsafe {
                let _ = self.mutex.ReleaseSync(self.release_key);
            }
        }
    }
}

impl Drop for KeyedMutexGuard<'_> {
    /// 确保任何提前返回或异常展开路径都释放 `IDXGIKeyedMutex`。
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            unsafe {
                let _ = self.mutex.ReleaseSync(self.release_key);
            }
        }
    }
}

/// 缓存在呈现设备上的已打开跨设备共享纹理、实际几何/格式指纹及可选 `IDXGIKeyedMutex`。
#[derive(Clone)]
pub struct OpenedSharedTexture {
    pub texture: ID3D11Texture2D,
    pub keyed_mutex: Option<IDXGIKeyedMutex>,
    pub width: u32,
    pub height: u32,
    pub format: DXGI_FORMAT,
}

/// 按原始共享句柄缓存 `OpenSharedResource` 结果，并校验 `(Width, Height, Format)` 防止旧句柄 ABA 复用。
#[derive(Default)]
pub struct SharedTextureCache {
    entries: HashMap<u64, OpenedSharedTexture>,
}

impl SharedTextureCache {
    /// 清空全部已打开的跨设备共享纹理引用（设备丢失重建时必调）。
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// 当前已缓存的共享纹理句柄数。
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 缓存是否为空。
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 在目标 `device` 上打开或复用 `shared_handle` 对应的 `ID3D11Texture2D`，
    /// 并核验 `(Width, Height, Format)` 与传入表面一致，避免分辨率/格式热切后命中旧句柄 ABA 缓存。
    pub fn open_or_get(
        &mut self,
        device: &ID3D11Device,
        shared_handle: u64,
        expected_width: u32,
        expected_height: u32,
        expected_format: DXGI_FORMAT,
    ) -> Result<OpenedSharedTexture, String> {
        let even_w = expected_width & !1;
        let even_h = expected_height & !1;
        if let Some(existing) = self.entries.get(&shared_handle) {
            if existing.width == even_w
                && existing.height == even_h
                && existing.format == expected_format
            {
                return Ok(existing.clone());
            }
            // 旧句柄已被系统复用给新尺寸/格式纹理，立即驱逐后重新打开。
            self.entries.remove(&shared_handle);
        }
        if self.entries.len() >= MAX_SHARED_CACHE_ENTRIES {
            self.entries.clear();
        }
        let handle = HANDLE(shared_handle as usize as *mut core::ffi::c_void);
        let mut opened: Option<ID3D11Texture2D> = None;
        // SAFETY: `shared_handle` 已由路由层确认同属 `AdapterLuid` 且非零。
        unsafe {
            device
                .OpenSharedResource(handle, &mut opened)
                .map_err(|e| format!("OpenSharedResource 失败：{e}"))?;
        }
        let texture = opened.ok_or_else(|| "OpenSharedResource 返回空纹理".to_owned())?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 为有效 COM `ID3D11Texture2D`。
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Width != even_w || desc.Height != even_h || desc.Format != expected_format {
            return Err(format!(
                "共享纹理描述不匹配（期望 {even_w}x{even_h} {expected_format:?}，实际 {}x{} {:?}），回退 BGRA8",
                desc.Width, desc.Height, desc.Format
            ));
        }
        let keyed_mutex: Option<IDXGIKeyedMutex> = texture.cast().ok();
        let entry = OpenedSharedTexture {
            texture,
            keyed_mutex,
            width: desc.Width,
            height: desc.Height,
            format: desc.Format,
        };
        self.entries.insert(shared_handle, entry.clone());
        Ok(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::{
        Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
        Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, D3D11CreateDevice,
        },
        Dxgi::{
            Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
            IDXGIResource,
        },
    };

    #[test]
    fn shared_route_handles_same_device_luid_mismatch_and_missing_handle() {
        assert_eq!(
            decide_shared_texture_route(true, None, None, None),
            SharedTextureRoute::SameDevice
        );
        assert_eq!(
            decide_shared_texture_route(false, Some((10, 0)), Some((10, 0)), Some(0x1234)),
            SharedTextureRoute::OpenSharedSameLuid { handle: 0x1234 }
        );
        assert!(matches!(
            decide_shared_texture_route(false, Some((10, 0)), Some((11, 0)), Some(0x1234)),
            SharedTextureRoute::FallbackCpu(_)
        ));
        assert!(matches!(
            decide_shared_texture_route(false, None, Some((10, 0)), Some(0x1234)),
            SharedTextureRoute::FallbackCpu(_)
        ));
        assert!(matches!(
            decide_shared_texture_route(false, Some((10, 0)), Some((10, 0)), None),
            SharedTextureRoute::FallbackCpu(_)
        ));
        assert!(matches!(
            decide_shared_texture_route(false, Some((10, 0)), Some((10, 0)), Some(0)),
            SharedTextureRoute::FallbackCpu(_)
        ));
    }

    /// 真实双 D3D11 设备校验同 `AdapterLuid` 共享句柄导入、`KeyedMutexGuard` 获取/释放与缓存清理。
    #[test]
    fn cross_device_same_luid_open_and_keyed_mutex_roundtrip() {
        let create_dev = || {
            let (mut dev, mut ctx) = (None, None);
            let levels = [D3D_FEATURE_LEVEL_11_0];
            let hr = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
            };
            hr.ok().and(dev)
        };
        let (Some(dev_a), Some(dev_b)) = (create_dev(), create_dev()) else {
            return;
        };
        let luid_a = query_device_adapter_luid(&dev_a);
        let luid_b = query_device_adapter_luid(&dev_b);
        assert_eq!(luid_a, luid_b);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 16,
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
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };
        let mut src_tex = None;
        unsafe {
            dev_a
                .CreateTexture2D(&desc, None, Some(&mut src_tex))
                .expect("CreateTexture2D");
        }
        let src_tex = src_tex.expect("src tex");
        let src_res: IDXGIResource = src_tex.cast().expect("IDXGIResource");
        let handle = unsafe { src_res.GetSharedHandle().expect("GetSharedHandle") };
        let handle_u64 = handle.0 as usize as u64;
        let prod_mutex: IDXGIKeyedMutex = src_tex.cast().expect("producer keyed mutex");
        {
            let _g = KeyedMutexGuard::acquire(&prod_mutex, 0, 1, 100).expect("prod acquire 0");
        }

        let mut cache = SharedTextureCache::default();
        let opened = cache
            .open_or_get(&dev_b, handle_u64, 16, 16, DXGI_FORMAT_B8G8R8A8_UNORM)
            .expect("open shared");
        assert_eq!(cache.len(), 1);
        assert_eq!(
            (opened.width, opened.height, opened.format),
            (16, 16, DXGI_FORMAT_B8G8R8A8_UNORM)
        );
        // 尺寸/格式不一致时必须驱逐旧句柄缓存并拒绝 ABA 错配纹理。
        assert!(
            cache
                .open_or_get(&dev_b, handle_u64, 32, 32, DXGI_FORMAT_B8G8R8A8_UNORM)
                .is_err()
        );
        assert!(cache.is_empty());
        let opened = cache
            .open_or_get(&dev_b, handle_u64, 16, 16, DXGI_FORMAT_B8G8R8A8_UNORM)
            .expect("reopen shared");
        let cons_mutex = opened.keyed_mutex.as_ref().expect("consumer keyed mutex");
        // 未经释放的键 0 必然超时，证明跨设备互斥同步真实生效。
        assert!(KeyedMutexGuard::acquire(cons_mutex, 0, 0, 0).is_err());
        {
            let _g = KeyedMutexGuard::acquire(cons_mutex, 1, 0, 100).expect("cons acquire 1");
        }
        // RAII 析构释放后生产端可立即重新获取键 0。
        let _reacquired =
            KeyedMutexGuard::acquire(&prod_mutex, 0, 1, 100).expect("reacquire after drop");
        drop(_reacquired);
        cache.clear();
        assert_eq!(cache.len(), 0);
    }
}
