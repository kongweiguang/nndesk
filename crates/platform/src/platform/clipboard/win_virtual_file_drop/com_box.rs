//! 零外部过程宏依赖的轻量 Windows COM 单接口引用计数容器 `ComBox<T, I>`。
//!
//! 设计动机与取舍：
//! - `windows 0.62` 的 `#[implement]` 宏展开会直接引用 crate 根路径 `::windows_core`，要求在
//!   `Cargo.toml` 额外直引 `windows-core`；在共享工作区不改动 `Cargo.toml` 的前提下，直接复用
//!   `windows::core::{IUnknownImpl, Interface}` 与各接口生成的 `*_Vtbl::new::<Self, 0>()`，
//!   以标准 `#[repr(C)]` 布局（首字段为 vtable 指针）与原子引用计数实现等价且完全可控的 COM 对象生命周期。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ops::Deref,
    ptr,
    sync::atomic::{AtomicU32, Ordering, fence},
};

use windows::{
    Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL, E_POINTER, S_OK},
    core::{GUID, HRESULT, IUnknown, IUnknownImpl, Interface},
};

/// 声明某 COM 实现对象支持响应哪些接口 `IID`（除 `IUnknown::IID` 外）。
pub(crate) trait ComSupportedIids: 'static {
    /// 判断 `QueryInterface` 请求的 `iid` 是否命中本对象实现的接口（含父接口如 `ISequentialStream`）。
    fn matches_iid(iid: &GUID) -> bool;
}

/// 标准 COM 堆分配对象布局：首字段严格放置目标接口的静态 vtable 指针（`OFFSET = 0`）。
#[repr(C)]
pub(crate) struct ComBox<T: ComSupportedIids, I: Interface + 'static> {
    vtable: *const I::Vtable,
    inner: T,
    ref_count: AtomicU32,
}

impl<T: ComSupportedIids, I: Interface + 'static> ComBox<T, I> {
    /// 在堆上构造初始引用计数为 1 的 COM 对象，并将所有权移交给强类型接口句柄 `I`。
    pub(crate) fn into_interface(inner: T, vtable: &'static I::Vtable) -> I {
        let boxed = Box::new(Self {
            vtable,
            inner,
            ref_count: AtomicU32::new(1),
        });
        let raw = Box::into_raw(boxed).cast::<c_void>();
        // SAFETY: `ComBox` 为 `#[repr(C)]` 且首字段即指向有效 `'static` `I::Vtable` 的指针，
        // 初始引用计数为 1，符合 `Interface::from_raw` 的 COM ABI 契约。
        unsafe { I::from_raw(raw) }
    }
}

impl<T: ComSupportedIids, I: Interface + 'static> Deref for ComBox<T, I> {
    type Target = T;

    /// 透传访问内部业务状态字段，保持接口实现方法简洁直观。
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T: ComSupportedIids, I: Interface + 'static> IUnknownImpl for ComBox<T, I> {
    type Impl = T;

    /// 返回内部业务实现只读引用。
    fn get_impl(&self) -> &Self::Impl {
        &self.inner
    }

    /// 返回内部业务实现可变引用。
    fn get_impl_mut(&mut self) -> &mut Self::Impl {
        &mut self.inner
    }

    /// 消费包装结构并返回内部业务对象。
    fn into_inner(self) -> Self::Impl {
        self.inner
    }

    /// 响应 COM `IUnknown::QueryInterface`，支持 `IUnknown::IID` 与 `T::matches_iid` 声明的接口族。
    unsafe fn QueryInterface(&self, iid: *const GUID, interface: *mut *mut c_void) -> HRESULT {
        if interface.is_null() {
            return E_POINTER;
        }
        if iid.is_null() {
            // SAFETY: 已检查 `interface` 非空，按 COM 规范出错时置空输出槽位。
            unsafe {
                ptr::write(interface, ptr::null_mut());
            }
            return E_POINTER;
        }

        // SAFETY: 已检查 `iid` 非空，按只读方式读取调用方传入的 16 字节 `GUID`。
        let requested = unsafe { ptr::read(iid) };
        if requested == IUnknown::IID || T::matches_iid(&requested) {
            self.AddRef();
            // SAFETY: `self` 位于 `ComBox` 首地址即 COM 接口指针，写入非空输出槽位。
            unsafe {
                ptr::write(interface, (self as *const Self).cast_mut().cast::<c_void>());
            }
            S_OK
        } else {
            // SAFETY: 未匹配接口时按 COM 规范置空输出槽位并返回 `E_NOINTERFACE`。
            unsafe {
                ptr::write(interface, ptr::null_mut());
            }
            E_NOINTERFACE
        }
    }

    /// 原子递增 COM 引用计数并返回递增后的计数。
    fn AddRef(&self) -> u32 {
        self.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 原子递减 COM 引用计数，归零时在 Acquire 屏障后通过 `Box::from_raw` 析构并释放对象。
    unsafe fn Release(this: *mut Self) -> u32 {
        // SAFETY: COM 契约保证调用 `Release` 时 `this` 指向仍存活的 `ComBox` 堆实例。
        let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::Release) };
        if prev == 1 {
            fence(Ordering::Acquire);
            // SAFETY: 引用计数已从 1 减至 0 且建立 Acquire 同步，当前线程拥有唯一释放权。
            unsafe {
                drop(Box::from_raw(this));
            }
            0
        } else {
            prev - 1
        }
    }

    /// 判断当前引用计数是否为 1。
    fn is_reference_count_one(&self) -> bool {
        self.ref_count.load(Ordering::Acquire) == 1
    }

    /// 经典 Win32 OLE COM 对象不实现 WinRT 信任级别查询。
    unsafe fn GetTrustLevel(&self, value: *mut i32) -> HRESULT {
        if !value.is_null() {
            // SAFETY: 已验证输出槽位非空。
            unsafe {
                ptr::write(value, 0);
            }
        }
        E_NOTIMPL
    }

    /// 经典 COM 对象不通过 `ComObject<Self::Impl>` 装箱分发。
    fn to_object(&self) -> windows::core::ComObject<Self::Impl>
    where
        Self::Impl: windows::core::ComObjectInner<Outer = Self>,
    {
        unreachable!("ComBox 不参与 ComObjectInner 包装")
    }
}
