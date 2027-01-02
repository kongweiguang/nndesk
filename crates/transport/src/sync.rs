//! 无中毒语义的同步锁薄封装，隔离 `std::sync::{Mutex, RwLock}` 的毒化恐慌。
//!
//! 设计原因与取舍：
//! - 当前轨道严禁改动根 `Cargo.toml` 引入新依赖，因此先以 `FastMutex` / `FastRwLock`
//!   在 `crates/transport` 内部彻底消除 `.lock().unwrap()` 引起的双恐慌 `abort()`（B04）
//!   与单会话异常导致的级联崩溃（B06）；
//! - 后续合流引入 `parking_lot` 时，仅需替换本文件内部实现即可零侵入切换。
//!
//! @author kongweiguang

use std::sync::{
    Mutex as StdMutex, MutexGuard as StdMutexGuard, RwLock as StdRwLock,
    RwLockReadGuard as StdRwLockReadGuard, RwLockWriteGuard as StdRwLockWriteGuard,
};

/// 无中毒语义的互斥锁：持锁线程发生 panic 展开时仍安全交还内部状态，绝不在 `Drop` 中二次 panic。
#[derive(Debug, Default)]
pub(crate) struct FastMutex<T: ?Sized>(StdMutex<T>);

impl<T> FastMutex<T> {
    /// 构造新的无中毒互斥锁。
    #[inline]
    pub(crate) const fn new(value: T) -> Self {
        Self(StdMutex::new(value))
    }
}

impl<T: ?Sized> FastMutex<T> {
    /// 获取互斥锁守卫；若锁此前被异常展开污染，自动恢复内部数据而不引发二次恐慌。
    #[inline]
    pub(crate) fn lock(&self) -> StdMutexGuard<'_, T> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 无中毒语义的读写锁：统一吸收毒化状态，确保只读查询与 `Drop` 路径永不 panic。
#[derive(Debug, Default)]
pub(crate) struct FastRwLock<T: ?Sized>(StdRwLock<T>);

impl<T> FastRwLock<T> {
    /// 构造新的无中毒读写锁。
    #[inline]
    pub(crate) const fn new(value: T) -> Self {
        Self(StdRwLock::new(value))
    }
}

impl<T: ?Sized> FastRwLock<T> {
    /// 获取共享读锁守卫。
    #[inline]
    pub(crate) fn read(&self) -> StdRwLockReadGuard<'_, T> {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 获取独占写锁守卫。
    #[inline]
    pub(crate) fn write(&self) -> StdRwLockWriteGuard<'_, T> {
        self.0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
