//! Windows D3D11 解码输出跨设备共享环纹理导出器（`D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX`）。
//!
//! 设计原因与取舍：
//! - Media Foundation 与 D3D11VA 解码器内部输出纹理池默认不携带 `SHARED_KEYEDMUTEX` 标志，
//!   跨设备直接调用 `GetSharedHandle()` 或传入异设备 `VideoProcessor` 会触发 `E_INVALIDARG`；
//! - 本模块在解码器自有 `ID3D11Device` 上维护 3 槽共享环纹理，仅在显存内执行 `CopySubresourceRegion`，
//!   无任何 PCIe 回读或 CPU 分配；
//! - 采用无阻塞键值协议（生产端空闲键 `0` -> 就绪键 `1`；若消费者尚未读取则立即以键 `1`
//!   覆盖旧帧），杜绝慢消费端反压冻结解码线程，并通过 RAII `ProducerKeyedMutexGuard`
//!   确保任意返回或异常路径都成对执行 `ReleaseSync`。
//!
//! @author kongweiguang

#![cfg(windows)]

use windows::{
    Win32::Graphics::{
        Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
            D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
        },
        Dxgi::{
            Common::{DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC},
            IDXGIDevice, IDXGIKeyedMutex, IDXGIResource,
        },
    },
    core::{HRESULT, Interface},
};

/// 解码共享环纹理槽位数：兼顾 1 帧在播、1 帧待呈与 1 帧解码写入，避免互相抢锁。
const SHARED_RING_SLOTS: usize = 3;
/// 生产端空闲键值（创建后默认与消费者归还后均为 `0`）。
pub const SHARED_MUTEX_PRODUCER_KEY: u64 = 0;
/// 消费端可读键值（生产端完成 GPU 拷贝并释放后置为 `1`）。
pub const SHARED_MUTEX_CONSUMER_KEY: u64 = 1;

const HR_WAIT_OBJECT_0: HRESULT = HRESULT(0);
const HR_WAIT_ABANDONED: HRESULT = HRESULT(0x0000_0080);

/// 直接调用 `IDXGIKeyedMutex::AcquireSync` COM 虚表以保留原始 `HRESULT`。
///
/// 设计原因：`windows = 0.62.2` 的安全封装错误地对返回值调用 `.ok()`，
/// 会把 `WAIT_TIMEOUT (0x102)` 与 `WAIT_ABANDONED (0x80)` 等非负状态码折叠为 `Ok(())`，
/// 导致双设备在未真实获锁时并发读写共享纹理。
fn raw_acquire_sync(mutex: &IDXGIKeyedMutex, key: u64, timeout_ms: u32) -> HRESULT {
    // SAFETY: `mutex` 为有效 COM 对象，虚表签名与 `IDXGIKeyedMutex_Vtbl::AcquireSync` 一致。
    unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), key, timeout_ms) }
}

/// 单个导出成功的跨设备共享 D3D11 视频表面元数据。
#[derive(Clone, Debug)]
pub(crate) struct ExportedSharedTexture {
    pub texture: ID3D11Texture2D,
    pub shared_handle: u64,
    pub adapter_luid: (u32, i32),
    pub acquire_key: u64,
    pub release_key: u64,
}

struct SharedRingSlot {
    texture: ID3D11Texture2D,
    shared_handle: u64,
    keyed_mutex: IDXGIKeyedMutex,
}

/// 生产端 `IDXGIKeyedMutex` RAII 释放守卫，确保任意退出路径均释放互斥键防止跨设备死锁。
struct ProducerKeyedMutexGuard<'a> {
    mutex: &'a IDXGIKeyedMutex,
    release_key: u64,
}

impl Drop for ProducerKeyedMutexGuard<'_> {
    /// 析构时无条件归还对应键值给消费端或空闲态。
    fn drop(&mut self) {
        // SAFETY: 仅在对应 `AcquireSync` 返回 `S_OK` 后构造本守卫，析构必成对调用 `ReleaseSync`。
        unsafe {
            let _ = self.mutex.ReleaseSync(self.release_key);
        }
    }
}

/// 查询 `ID3D11Device` 所属 DXGI 适配器的 `AdapterLuid` `(LowPart, HighPart)`。
pub(crate) fn query_device_adapter_luid(device: &ID3D11Device) -> Option<(u32, i32)> {
    let dxgi_device: IDXGIDevice = device.cast().ok()?;
    // SAFETY: 只读查询所属适配器的固定 LUID。
    let adapter = unsafe { dxgi_device.GetAdapter().ok()? };
    let desc = unsafe { adapter.GetDesc().ok()? };
    Some((desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart))
}

/// 按源纹理描述判断是否可用共享环导出并构建合法的 `D3D11_BOX` 裁剪区域。
const fn clamped_copy_box(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Option<D3D11_BOX> {
    if dst_w < 2 || dst_h < 2 || src_w < dst_w || src_h < dst_h {
        return None;
    }
    Some(D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: dst_w,
        bottom: dst_h,
        back: 1,
    })
}

/// 管理单解码设备上的 3 槽 `D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX` 显存共享环纹理。
pub(crate) struct SharedD3d11SurfaceExporter {
    device_raw: usize,
    adapter_luid: Option<(u32, i32)>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    slots: Vec<SharedRingSlot>,
    cursor: usize,
}

impl Default for SharedD3d11SurfaceExporter {
    fn default() -> Self {
        Self {
            device_raw: 0,
            adapter_luid: None,
            width: 0,
            height: 0,
            format: DXGI_FORMAT_UNKNOWN,
            slots: Vec::new(),
            cursor: 0,
        }
    }
}

impl SharedD3d11SurfaceExporter {
    /// 清空全部已分配共享环纹理（设备丢失或流冲刷重置时调用）。
    pub(crate) fn clear(&mut self) {
        self.slots.clear();
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT_UNKNOWN;
        self.cursor = 0;
    }

    /// 将解码输出纹理切片零 CPU 回读拷贝至共享环槽位，返回跨设备共享句柄与 `AdapterLuid`。
    ///
    /// 约束：若当前 GPU/驱动拒绝创建 `SHARED_KEYEDMUTEX` 纹理、设备变化或槽位暂忙，
    /// 返回 `None` 供上层保留同设备纹理或回退 CPU `BGRA8`。
    pub(crate) fn export_slice(
        &mut self,
        context: &ID3D11DeviceContext,
        src_texture: &ID3D11Texture2D,
        array_slice: u32,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Option<ExportedSharedTexture> {
        let even_w = width & !1;
        let even_h = height & !1;
        if even_w < 2 || even_h < 2 {
            return None;
        }
        // SAFETY: `GetDevice` 与 `GetDesc` 为只读 COM 查询。
        let device: ID3D11Device = unsafe { src_texture.GetDevice().ok()? };
        let device_raw = device.as_raw() as usize;
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_texture.GetDesc(&mut src_desc) };
        let copy_box = clamped_copy_box(src_desc.Width, src_desc.Height, even_w, even_h)?;

        if self.device_raw != device_raw
            || self.width != even_w
            || self.height != even_h
            || self.format != format
            || self.slots.is_empty()
        {
            self.rebuild_ring(&device, device_raw, even_w, even_h, format)?;
        }
        let adapter_luid = self.adapter_luid?;
        let slot_idx = self.cursor % self.slots.len();
        self.cursor = (slot_idx + 1) % self.slots.len();
        let slot = &self.slots[slot_idx];

        // 优先无阻塞获取空闲键 `0`；若消费端尚未读完旧帧，尝试以键 `1` 抢占覆写避免解码卡顿。
        // 注意：遇 `WAIT_ABANDONED (0x80)` 时 Windows 仍将互斥锁授予当前线程，必须立即归还 `PRODUCER_KEY`
        // 后再返回 `None`，防止该共享环槽位永久死锁。
        let acquired = raw_acquire_sync(&slot.keyed_mutex, SHARED_MUTEX_PRODUCER_KEY, 0);
        if acquired == HR_WAIT_ABANDONED {
            unsafe {
                let _ = slot.keyed_mutex.ReleaseSync(SHARED_MUTEX_PRODUCER_KEY);
            }
            return None;
        }
        let _guard = if acquired == HR_WAIT_OBJECT_0 {
            ProducerKeyedMutexGuard {
                mutex: &slot.keyed_mutex,
                release_key: SHARED_MUTEX_CONSUMER_KEY,
            }
        } else {
            let overwrite = raw_acquire_sync(&slot.keyed_mutex, SHARED_MUTEX_CONSUMER_KEY, 0);
            if overwrite == HR_WAIT_ABANDONED {
                unsafe {
                    let _ = slot.keyed_mutex.ReleaseSync(SHARED_MUTEX_PRODUCER_KEY);
                }
                return None;
            }
            if overwrite != HR_WAIT_OBJECT_0 {
                return None;
            }
            ProducerKeyedMutexGuard {
                mutex: &slot.keyed_mutex,
                release_key: SHARED_MUTEX_CONSUMER_KEY,
            }
        };

        let src_res: ID3D11Resource = src_texture.cast().ok()?;
        let dst_res: ID3D11Resource = slot.texture.cast().ok()?;
        // SAFETY: 同一 `ID3D11Device` 内显存到显存拷贝，且已持 `IDXGIKeyedMutex` 写锁。
        unsafe {
            context.CopySubresourceRegion(
                &dst_res,
                0,
                0,
                0,
                0,
                &src_res,
                array_slice,
                Some(&copy_box),
            );
            context.Flush();
        }
        Some(ExportedSharedTexture {
            texture: slot.texture.clone(),
            shared_handle: slot.shared_handle,
            adapter_luid,
            acquire_key: SHARED_MUTEX_CONSUMER_KEY,
            release_key: SHARED_MUTEX_PRODUCER_KEY,
        })
    }

    fn rebuild_ring(
        &mut self,
        device: &ID3D11Device,
        device_raw: usize,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Option<()> {
        self.clear();
        let luid = query_device_adapter_luid(device)?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };
        let mut slots = Vec::with_capacity(SHARED_RING_SLOTS);
        for _ in 0..SHARED_RING_SLOTS {
            let mut tex = None;
            // SAFETY: 按标准 D3D11 描述创建带 `SHARED_KEYEDMUTEX` 的单层默认池显存纹理。
            unsafe {
                device.CreateTexture2D(&desc, None, Some(&mut tex)).ok()?;
            }
            let texture = tex?;
            let dxgi_res: IDXGIResource = texture.cast().ok()?;
            let handle = unsafe { dxgi_res.GetSharedHandle().ok()? };
            if handle.is_invalid() {
                return None;
            }
            let keyed_mutex: IDXGIKeyedMutex = texture.cast().ok()?;
            slots.push(SharedRingSlot {
                texture,
                shared_handle: handle.0 as usize as u64,
                keyed_mutex,
            });
        }
        self.device_raw = device_raw;
        self.adapter_luid = Some(luid);
        self.width = width;
        self.height = height;
        self.format = format;
        self.slots = slots;
        self.cursor = 0;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamped_copy_box_guards_dimensions() {
        assert!(clamped_copy_box(1920, 1088, 1920, 1080).is_some());
        assert!(clamped_copy_box(1920, 1080, 1920, 1080).is_some());
        assert!(clamped_copy_box(640, 480, 1280, 720).is_none());
        assert!(clamped_copy_box(16, 16, 1, 16).is_none());
    }
}
