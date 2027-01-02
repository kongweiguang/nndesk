//! 应用编辑等待必须与真实写入结果保持一致。
//! @author kongweiguang

#[allow(clippy::module_inception)]
#[path = "../../src/ui_bridge/account_apps/app_edit_wait.rs"]
mod app_edit_wait;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{ShutdownDeadline, ports::storage::DeviceRepository};
use nndesk_desktop::{runtime::DesktopRuntime, ui_bridge::DesktopUiBridge};
use nndesk_domain::{
    Device, DeviceOs, EndpointIdentity, LocalDeviceProvenance, QuickAppLaunchMode, QuickLaunchApp,
};
use nndesk_infrastructure::DataDirLayout;
use tempfile::TempDir;

/// 锁被占用直到界面超时后，迟到的编辑不能再修改持久化状态。
#[test]
fn timeout_before_lock_never_writes_later() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let guard = lock.try_lock().unwrap();
    let wrote = Arc::new(AtomicBool::new(false));
    let (done_sender, done_receiver) = mpsc::channel();
    let task_lock = Arc::clone(&lock);
    let task_wrote = Arc::clone(&wrote);
    let result = app_edit_wait::wait_for_edit(
        runtime.handle(),
        Duration::from_millis(30),
        move |state| async move {
            let _guard = task_lock.lock().await;
            if !app_edit_wait::begin_edit(&state) {
                return Err("已取消".into());
            }
            task_wrote.store(true, Ordering::SeqCst);
            let _ = done_sender.send(());
            Ok(())
        },
    );
    assert!(result.is_err());
    drop(guard);
    let _ = done_receiver.recv_timeout(Duration::from_secs(1));
    assert!(!wrote.load(Ordering::SeqCst), "界面报错后后台仍然写入");
}

/// 写入已越过取消边界后即使超过等待预算也返回真实结果。
#[test]
fn started_edit_returns_actual_result_after_timeout() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let handle = runtime.handle().clone();
    let (started_sender, started_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = tokio::sync::oneshot::channel();
    let (result_sender, result_receiver) = mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let result = app_edit_wait::wait_for_edit(
            &handle,
            Duration::from_millis(30),
            move |state| async move {
                assert!(app_edit_wait::begin_edit(&state));
                started_sender.send(()).unwrap();
                release_receiver.await.unwrap();
                Ok(42)
            },
        );
        result_sender.send(result).unwrap();
    });
    started_receiver
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(matches!(
        result_receiver.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    release_sender.send(()).unwrap();
    assert_eq!(
        result_receiver
            .recv_timeout(Duration::from_secs(2))
            .unwrap(),
        Ok(42)
    );
    waiter.join().unwrap();
}

/// 真实 `persist_apps` 在 sync_lock 前超时后不得写入设备资料或 cached_devices。
#[test]
fn production_edit_timeout_before_sync_lock_never_touches_device_or_cache() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let dir = TempDir::new().expect("temp dir");
    let layout = DataDirLayout::from_root(dir.path()).expect("layout");
    let desktop = runtime
        .block_on(DesktopRuntime::start(
            runtime.handle().clone(),
            layout,
            true,
        ))
        .expect("desktop runtime");
    let endpoint = EndpointIdentity::parse("d".repeat(64)).expect("endpoint");
    let device =
        Device::new("Unchanged-Device", endpoint, DeviceOs::Windows, Utc::now()).expect("device");
    let device_id = device.id;
    runtime.block_on(async {
        desktop
            .device_repo
            .save_device(&device)
            .await
            .expect("save device");
        desktop
            .device_repo
            .set_device_provenance(device_id, LocalDeviceProvenance::ExplicitLocal)
            .await
            .expect("mark local");
    });
    desktop.set_cached_devices(vec![device.clone()]);
    let bridge = DesktopUiBridge::new(Arc::clone(&desktop));

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    desktop
        .account_sync
        .set_next_sync_lock_hook_for_test(Arc::new(move || {
            let _ = entered_tx.send(());
            tokio::task::block_in_place(|| {
                let receiver = release_rx.lock().unwrap_or_else(|p| p.into_inner());
                let _ = receiver.recv_timeout(Duration::from_secs(5));
            });
        }));
    let (result_tx, result_rx) = mpsc::channel();
    let (apply_tx, apply_rx) = mpsc::channel();
    let bridge_thread = Arc::clone(&bridge);
    let app = QuickLaunchApp {
        launch_mode: QuickAppLaunchMode::DesktopQuick,
        app_id: Some("must-not-persist.app".to_string()),
        id: uuid::Uuid::new_v4(),
        name: "Must-Not-Persist".to_string(),
        executable_path: "C:/Tools/must-not-persist.exe".to_string(),
        args: Vec::new(),
        icon_key: None,
    };
    let operation = std::thread::spawn(move || {
        let result = bridge_thread.persist_apps_with_timeout_for_test(
            device_id,
            Duration::from_millis(30),
            move |directory, id| async move {
                let updated = directory.batch_add_quick_apps(id, vec![app]).await?;
                let _ = apply_tx.send(());
                Ok(updated)
            },
        );
        let _ = result_tx.send(result);
    });
    entered_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("operation must reach sync-lock gate");

    // 正确实现会在门控释放前返回超时；旧实现会在这里阻塞，释放后才暴露误写入。
    let early_result = result_rx.recv_timeout(Duration::from_millis(250));
    release_tx.send(()).expect("release sync-lock gate");
    let result = match early_result {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => result_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("operation result after gate release"),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("operation disconnected before returning a result")
        }
    };
    operation.join().expect("operation thread join");
    let late_apply = apply_rx.recv_timeout(Duration::from_millis(200));
    let stored = runtime
        .block_on(desktop.device_repo.get_device(device_id))
        .expect("query device")
        .expect("device row");
    let cached = desktop.cached_devices();
    runtime
        .block_on(desktop.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(3))))
        .expect("shutdown");

    assert!(result.is_err(), "锁等待超时必须取消编辑：{result:?}");
    assert!(late_apply.is_err(), "超时后不得执行业务 apply");
    assert_eq!(stored.name, device.name);
    assert_eq!(stored.quick_apps, device.quick_apps);
    assert_eq!(cached, vec![device], "超时后 cached_devices 不得变化");
}
