//! Windows OLE 双虚表 COM 容器与 `IDataObjectAsyncCapability` + `IEnumFORMATETC` 实现。
//!
//! 根因设计（修复 Explorer 粘贴阻塞 STA 消息泵 Bug）：
//! - 当 `IDataObject` 未实现 `IDataObjectAsyncCapability` 时，Windows Explorer 在 UI/STA 线程同步拉取
//!   `IStream::Read`，导致远端弱网或大文件传输期间卡死 Explorer 窗口与 OLE STA 消息泵；
//! - `DualVtableDataObjectBox` 采用标准 `#[repr(C)]` 双虚表内存布局：
//!   - 槽位 0（基址偏移 `0`）：`IDataObject_Vtbl`（`OFFSET = 0`）；
//!   - 槽位 1（基址偏移 `+1 * size_of::<usize>()`）：`IDataObjectAsyncCapability_Vtbl`（**`windows::core` 中 `OFFSET` 严格为 `-1`**）；
//! - 两个虚表的 `QueryInterface(IID_IUnknown)` 均返回槽位 0 根地址（严格满足 COM Identity 对称自反传递律），
//!   并共享同一个跨线程 `AtomicU32` 引用计数；
//! - `GetAsyncMode` 返回 `TRUE` 让 Explorer 在独立后台工作线程拉流；`EndOperation` 若收到失败/取消 `HRESULT`（如 `E_ABORT`），
//!   立即无锁触发全部活跃 `IStream` 的 `VirtualFileCancelSignal`，0ms 唤醒阻塞读并通知对端停止发送。
//!
//! @author kongweiguang

use std::{
    ffi::c_void,
    ops::Deref,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, fence},
    },
};

use windows::{
    Win32::{
        Foundation::{
            DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, E_INVALIDARG,
            E_NOINTERFACE, E_NOTIMPL, E_POINTER, S_FALSE, S_OK,
        },
        System::{
            Com::{
                FORMATETC, IBindCtx, IDataObject, IDataObject_Vtbl, IEnumFORMATETC,
                IEnumFORMATETC_Impl, IEnumFORMATETC_Vtbl,
            },
            Ole::{DROPEFFECT, IDropSource, IDropSource_Impl, IDropSource_Vtbl},
            SystemServices::{MK_LBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::{
            IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl,
            IDataObjectAsyncCapability_Vtbl,
        },
    },
    core::{BOOL, GUID, HRESULT, IUnknown, IUnknownImpl, Interface, Ref, Result as WinResult},
};

use super::{
    com_box::{ComBox, ComSupportedIids},
    ole_data_object::VirtualFileDataObject,
};

/// 同时承载 `IDataObject`（槽位 0，`OFFSET = 0`）与 `IDataObjectAsyncCapability`（槽位 1，`OFFSET = -1`）的堆分配 COM 对象。
#[repr(C)]
pub(crate) struct DualVtableDataObjectBox<T: 'static = VirtualFileDataObject> {
    vtable_data_object: *const IDataObject_Vtbl,
    vtable_async_cap: *const IDataObjectAsyncCapability_Vtbl,
    ref_count: AtomicU32,
    inner: T,
}

// 编译期静态锁死双虚表指针偏移不变量，任何字段重排导致偏移偏离立即编译失败。
const _: () = {
    assert!(std::mem::offset_of!(DualVtableDataObjectBox, vtable_data_object) == 0);
    assert!(
        std::mem::offset_of!(DualVtableDataObjectBox, vtable_async_cap)
            == std::mem::size_of::<usize>()
    );
};

/// 槽位 0 静态 `IDataObject` 虚表（`OFFSET = 0`）。
static VIRTUAL_FILE_DATA_OBJECT_VTABLE: IDataObject_Vtbl =
    IDataObject_Vtbl::new::<DualVtableDataObjectBox<VirtualFileDataObject>, 0>();

/// 槽位 1 静态 `IDataObjectAsyncCapability` 虚表（`OFFSET = -1`，将 `base + 1` 接口指针精确回退至结构体基址 `base`）。
static VIRTUAL_FILE_ASYNC_CAP_VTABLE: IDataObjectAsyncCapability_Vtbl =
    IDataObjectAsyncCapability_Vtbl::new::<DualVtableDataObjectBox<VirtualFileDataObject>, -1>();

impl DualVtableDataObjectBox<VirtualFileDataObject> {
    /// 在堆上构造初始引用计数为 1 的双虚表 COM 对象并返回主接口 `IDataObject`。
    pub(crate) fn into_data_object(inner: VirtualFileDataObject) -> IDataObject {
        let boxed = Box::new(Self {
            vtable_data_object: &VIRTUAL_FILE_DATA_OBJECT_VTABLE,
            vtable_async_cap: &VIRTUAL_FILE_ASYNC_CAP_VTABLE,
            ref_count: AtomicU32::new(1),
            inner,
        });
        let raw = Box::into_raw(boxed).cast::<c_void>();
        // SAFETY: `DualVtableDataObjectBox` 为 `#[repr(C)]` 且偏移 0 处为有效静态 `IDataObject_Vtbl`，初始引用计数为 1。
        unsafe { IDataObject::from_raw(raw) }
    }
}

impl<T: 'static> Deref for DualVtableDataObjectBox<T> {
    type Target = T;

    /// 解引用访问内部托管的业务实现对象。
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// 双虚表 COM 容器在最终引用计数归零前的收尾钩子。
pub(crate) trait DualComCancelOnDrop: 'static {
    /// 当最后一个 COM 接口引用释放时触发，确保无锁取消任何未完结的后台拉流。
    fn on_final_release(&self);
}

impl DualComCancelOnDrop for VirtualFileDataObject {
    /// 对象最终释放时 0ms 无锁取消全部在途 `IStream`。
    fn on_final_release(&self) {
        self.cancel_all_active_streams();
    }
}

impl<T: DualComCancelOnDrop> IUnknownImpl for DualVtableDataObjectBox<T> {
    type Impl = T;

    /// 返回内部业务实现对象的共享引用。
    fn get_impl(&self) -> &Self::Impl {
        &self.inner
    }

    /// 返回内部业务实现对象的独占可变引用。
    fn get_impl_mut(&mut self) -> &mut Self::Impl {
        &mut self.inner
    }

    /// 消费双虚表容器并取出内部业务实现对象。
    fn into_inner(self) -> Self::Impl {
        self.inner
    }

    /// 响应双虚表 `QueryInterface`：
    /// - `IID_IUnknown` 与 `IID_IDataObject` 统一返回结构体偏移 0 根指针（严格保证双接口 `QueryInterface(IID_IUnknown)` 指针恒等）；
    /// - `IID_IDataObjectAsyncCapability` 返回槽位 1（`&self.vtable_async_cap`）指针；
    /// - 共享同一 `ref_count` 原子递增。
    unsafe fn QueryInterface(&self, iid: *const GUID, interface: *mut *mut c_void) -> HRESULT {
        if interface.is_null() {
            return E_POINTER;
        }
        if iid.is_null() {
            // SAFETY: 已检查 `interface` 非空，按 COM 契约在错误路径置空输出槽位。
            unsafe {
                ptr::write(interface, ptr::null_mut());
            }
            return E_POINTER;
        }

        // SAFETY: 已验证 `iid` 非空，只读复制 16 字节 GUID。
        let requested = unsafe { ptr::read(iid) };
        if requested == IUnknown::IID || requested == IDataObject::IID {
            self.AddRef();
            // SAFETY: `self` 已由 `OFFSET = 0` / `OFFSET = -1` 桩还原为 `DualVtableDataObjectBox` 偏移 0 基址。
            unsafe {
                ptr::write(interface, (self as *const Self).cast_mut().cast::<c_void>());
            }
            S_OK
        } else if requested == IDataObjectAsyncCapability::IID {
            self.AddRef();
            // SAFETY: `vtable_async_cap` 位于槽位 1，与 `VIRTUAL_FILE_ASYNC_CAP_VTABLE` 的 `OFFSET = -1` 严格配对。
            unsafe {
                ptr::write(
                    interface,
                    ptr::addr_of!(self.vtable_async_cap)
                        .cast_mut()
                        .cast::<c_void>(),
                );
            }
            S_OK
        } else {
            // SAFETY: 未命中支持的接口时按 COM 规范置空输出槽位。
            unsafe {
                ptr::write(interface, ptr::null_mut());
            }
            E_NOINTERFACE
        }
    }

    /// 跨线程安全地原子递增共享 COM 引用计数。
    fn AddRef(&self) -> u32 {
        self.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 跨线程安全地原子递减共享 COM 引用计数，归零时建立 Acquire 屏障并唯一释放堆内存。
    unsafe fn Release(this: *mut Self) -> u32 {
        // SAFETY: `windows::core` 虚表桩已按各自 `OFFSET`（0 或 -1）将 `this` 还原为合法堆对象根指针。
        let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::Release) };
        if prev == 1 {
            fence(Ordering::Acquire);
            // SAFETY: 引用计数从 1 归零且完成跨线程同步，先无锁通知未完结流取消再释放堆实例。
            unsafe {
                (*this).inner.on_final_release();
                drop(Box::from_raw(this));
            }
            0
        } else {
            prev - 1
        }
    }

    /// 判断当前共享原子引用计数是否恰好为 `1`。
    fn is_reference_count_one(&self) -> bool {
        self.ref_count.load(Ordering::Acquire) == 1
    }

    /// 经典 OLE 对象不启用 WinRT `IInspectable::GetTrustLevel`，固定返回 `E_NOTIMPL`。
    unsafe fn GetTrustLevel(&self, value: *mut i32) -> HRESULT {
        if !value.is_null() {
            // SAFETY: 已检查输出槽位非空。
            unsafe {
                ptr::write(value, 0);
            }
        }
        E_NOTIMPL
    }

    /// 满足 `windows::core::IUnknownImpl` 泛型签名约束（`DualVtableDataObjectBox` 不经 `ComObjectInner` 实例化）。
    fn to_object(&self) -> windows::core::ComObject<Self::Impl>
    where
        Self::Impl: windows::core::ComObjectInner<Outer = Self>,
    {
        unreachable!("DualVtableDataObjectBox 不使用 ComObjectInner 包装")
    }
}

impl IDataObjectAsyncCapability_Impl for DualVtableDataObjectBox<VirtualFileDataObject> {
    /// 允许 Shell 动态设置是否启用异步提取模式（默认开启 `TRUE`）。
    fn SetAsyncMode(&self, fdoopasync: BOOL) -> WinResult<()> {
        self.set_async_mode(fdoopasync.as_bool());
        Ok(())
    }

    /// 向 Windows Explorer 报告支持后台工作线程异步提取（默认返回 `TRUE`），彻底避免阻塞 STA 消息泵与资源管理器 UI。
    fn GetAsyncMode(&self) -> WinResult<BOOL> {
        Ok(BOOL::from(self.async_mode()))
    }

    /// Explorer 后台提取线程开始异步拉流操作时置位活动状态。
    fn StartOperation(&self, _pbcreserved: Ref<'_, IBindCtx>) -> WinResult<()> {
        self.set_in_async_operation(true);
        Ok(())
    }

    /// 查询当前是否正处于异步提取生命周期内。
    fn InOperation(&self) -> WinResult<BOOL> {
        Ok(BOOL::from(self.in_async_operation()))
    }

    /// Explorer 结束异步复制时回调：若 `hresult` 为错误或用户点击取消（`E_ABORT`），0ms 无锁唤醒并取消全部在途流。
    fn EndOperation(
        &self,
        hresult: HRESULT,
        _pbcreserved: Ref<'_, IBindCtx>,
        _dweffects: u32,
    ) -> WinResult<()> {
        self.set_in_async_operation(false);
        if hresult.is_err() {
            self.cancel_all_active_streams();
        }
        Ok(())
    }
}

/// 面向 `VirtualFileDataObject` 的轻量 `IEnumFORMATETC` 枚举器实现。
pub(crate) struct VirtualFileFormatEnumerator {
    formats: Vec<FORMATETC>,
    cursor: AtomicUsize,
}

impl ComSupportedIids for VirtualFileFormatEnumerator {
    /// 声明支持 `IEnumFORMATETC` 接口标识。
    fn matches_iid(iid: &GUID) -> bool {
        *iid == IEnumFORMATETC::IID
    }
}

type VirtualFileFormatEnumeratorBox = ComBox<VirtualFileFormatEnumerator, IEnumFORMATETC>;

static VIRTUAL_FILE_ENUM_FORMAT_VTABLE: IEnumFORMATETC_Vtbl =
    IEnumFORMATETC_Vtbl::new::<VirtualFileFormatEnumeratorBox, 0>();

impl VirtualFileFormatEnumerator {
    /// 构造从索引 0 开始的格式枚举器 COM 接口句柄。
    pub(crate) fn into_interface(formats: Vec<FORMATETC>) -> IEnumFORMATETC {
        ComBox::into_interface(
            Self {
                formats,
                cursor: AtomicUsize::new(0),
            },
            &VIRTUAL_FILE_ENUM_FORMAT_VTABLE,
        )
    }
}

impl IEnumFORMATETC_Impl for VirtualFileFormatEnumeratorBox {
    /// 按 COM 枚举器契约依次写出至多 `celt` 条 `FORMATETC` 记录。
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        if celt > 0 && rgelt.is_null() {
            return E_INVALIDARG;
        }
        if celt > 1 && pceltfetched.is_null() {
            return E_INVALIDARG;
        }

        let mut start = 0usize;
        let mut to_copy = 0usize;
        let _ = self
            .cursor
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let available = self.formats.len().saturating_sub(cur);
                let step = available.min(celt as usize);
                start = cur;
                to_copy = step;
                Some(cur + step)
            });

        for idx in 0..to_copy {
            // SAFETY: COM 调用方为 `rgelt` 提供至少 `celt` 个连续 `FORMATETC` 槽位。
            unsafe {
                ptr::write(rgelt.add(idx), self.formats[start + idx]);
            }
        }

        if !pceltfetched.is_null() {
            // SAFETY: 已检查 `pceltfetched` 非空。
            unsafe {
                ptr::write(pceltfetched, to_copy as u32);
            }
        }

        if to_copy == celt as usize {
            S_OK
        } else {
            S_FALSE
        }
    }

    /// 在格式枚举游标上向前跳过 `celt` 条记录。
    fn Skip(&self, celt: u32) -> WinResult<()> {
        let mut overflow = false;
        let _ = self
            .cursor
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                let target = cur.saturating_add(celt as usize);
                if target > self.formats.len() {
                    overflow = true;
                    Some(self.formats.len())
                } else {
                    overflow = false;
                    Some(target)
                }
            });
        if overflow {
            return Err(S_FALSE.into());
        }
        Ok(())
    }

    /// 将格式枚举游标重置回起始位置 `0`。
    fn Reset(&self) -> WinResult<()> {
        self.cursor.store(0, Ordering::Release);
        Ok(())
    }

    /// 克隆一份具有相同当前游标位置的独立 `IEnumFORMATETC` 实例。
    fn Clone(&self) -> WinResult<IEnumFORMATETC> {
        let cloned = VirtualFileFormatEnumerator {
            formats: self.formats.clone(),
            cursor: AtomicUsize::new(self.cursor.load(Ordering::Acquire)),
        };
        Ok(ComBox::into_interface(
            cloned,
            &VIRTUAL_FILE_ENUM_FORMAT_VTABLE,
        ))
    }
}

/// 面向 `DoDragDrop` 的 `IDropSource` 实现：响应 ESC / 右键 / 外部取消信号与左键松开落点。
pub(crate) struct VirtualFileDropSource {
    cancelled: Arc<AtomicBool>,
}

impl ComSupportedIids for VirtualFileDropSource {
    /// 声明支持 `IDropSource` 接口标识。
    fn matches_iid(iid: &GUID) -> bool {
        *iid == IDropSource::IID
    }
}

type VirtualFileDropSourceBox = ComBox<VirtualFileDropSource, IDropSource>;

static VIRTUAL_FILE_DROP_SOURCE_VTABLE: IDropSource_Vtbl =
    IDropSource_Vtbl::new::<VirtualFileDropSourceBox, 0>();

impl IDropSource_Impl for VirtualFileDropSourceBox {
    /// 决定拖拽继续、取消还是在当前目标释放：ESC、右键或外部取消信号立即中止拖拽；左键松开触发 Drop。
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool()
            || (grfkeystate.0 & MK_RBUTTON.0) != 0
            || self.cancelled.load(Ordering::Acquire)
        {
            self.cancelled.store(true, Ordering::Release);
            return DRAGDROP_S_CANCEL;
        }
        if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    /// 交由 Windows Shell 使用系统默认拖拽复制光标反馈。
    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// 构造 `DoDragDrop` 所需的 `IDropSource` 实例。
pub(crate) fn create_virtual_file_drop_source(cancelled: Arc<AtomicBool>) -> IDropSource {
    ComBox::into_interface(
        VirtualFileDropSource { cancelled },
        &VIRTUAL_FILE_DROP_SOURCE_VTABLE,
    )
}
