//! cpal/WASAPI 宿主访问与进程级 COM 套间归属守卫。
//!
//! 根因设计说明：
//! - cpal 0.18 在 Windows 上把 `IMMDeviceEnumerator` 缓存在进程级 `OnceLock` 中，而 STA COM 初始化保存在
//!   首个调用线程的 `thread_local!` 里，并在该线程退出时执行 `CoUninitialize()`；
//! - 一旦首次音频枚举发生在短生命周期线程（如测试线程、一次性探测线程），创建线程退出会销毁 COM 套间，
//!   之后任意线程复用静态枚举器接口指针就会触发 `0xC0000005` 访问违例；
//! - 因此在任何 cpal 宿主访问前拉起一条常驻（`park` 不退出）的线程完成 cpal WASAPI 初始化，
//!   使静态枚举器所属 STA 套间与进程同寿；所有业务线程统一经本模块入口访问 cpal；
//! - 初始化或派生线程失败时绝不回退在短生命周期调用线程建立静态枚举器，也不把就绪标记置为完成，
//!   保证失败可重试且不会向进程级 `OnceLock` 留下随线程退出失效的接口指针。
//!
//! @author kongweiguang

/// 获取受 COM 套间归属保护的默认 cpal 宿主。
#[cfg(feature = "desktop")]
pub(crate) fn default_cpal_host() -> cpal::Host {
    ensure_windows_wasapi_com_owner();
    cpal::default_host()
}

/// 在 Windows 上确保 cpal 的进程级 WASAPI 枚举器由常驻 STA 线程创建并持久存活。
#[cfg(all(feature = "desktop", windows))]
pub(crate) fn ensure_windows_wasapi_com_owner() {
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{Mutex, OnceLock, mpsc},
        thread,
    };

    use cpal::traits::HostTrait as _;

    // 用 OnceLock 而非 Once：仅常驻线程握手成功后才写入；Once 一旦闭包结束即永久完成，无法表达失败重试。
    static OWNER_READY: OnceLock<()> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());

    if OWNER_READY.get().is_some() {
        return;
    }
    let _guard = INIT_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    if OWNER_READY.get().is_some() {
        return;
    }

    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    // spawn 失败绝不能回退在调用线程初始化静态枚举器，宁可立即 panic 暴露线程资源耗尽，
    // 也不在短生命周期线程上污染 cpal 全局缓存。
    thread::Builder::new()
        .name("nndesk-wasapi-com".to_owned())
        .spawn(move || {
            // 这里必须直接调用 cpal::default_host()，避免重入上面的守卫锁；
            // 用 catch_unwind 捕获内部枚举器创建 panic（如 CoCreateInstance unwrap 失败）：
            // 只有未 panic 才发送 ready 并永久 park 保活 STA；若 panic 线程直接退出且不发送 ready。
            let init_result = catch_unwind(AssertUnwindSafe(|| {
                let _ = cpal::default_host().output_devices();
            }));
            if init_result.is_err() {
                return;
            }
            let _ = ready_tx.send(());
            loop {
                thread::park();
            }
        })
        .expect("failed to spawn persistent WASAPI COM owner thread");

    // 常驻线程未发送 ready 即退出时，recv 因发送端 drop 立即返回 Err（不会死锁），此处明确 panic 且不写 OWNER_READY。
    ready_rx
        .recv()
        .expect("WASAPI COM owner thread exited during initialization");
    OWNER_READY
        .set(())
        .expect("WASAPI COM owner state unexpectedly already set");
}

/// 非 Windows 平台无 STA COM 套间生命周期问题，保持空操作以统一调用入口。
#[cfg(all(feature = "desktop", not(windows)))]
pub(crate) fn ensure_windows_wasapi_com_owner() {}
