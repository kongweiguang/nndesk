//! 桌面端单实例保护与本机唤醒 IPC 回归测试：
//! 覆盖同目录重复启动拦截与前置唤醒、启动前早期唤醒缓冲、退出过渡态无缝接管、
//! 隔离数据目录（`NNDESK_CONFIG_ROOT`）互不干扰、残留 `.ipc` 自愈及伪造令牌拒绝。
//!
//! @author kongweiguang

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream},
    thread,
    time::Duration,
};

use crossbeam_channel::unbounded;
use nndesk_desktop::{
    LaunchMode,
    runtime::WindowCommand,
    single_instance::{SingleInstanceGuard, SingleInstanceOutcome, instance_scope_key},
};
use tempfile::TempDir;

#[test]
fn duplicate_launch_in_same_data_dir_activates_existing_primary_and_delivers_focus_command() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("首次获取单实例锁不应失败")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let second =
        SingleInstanceGuard::acquire_or_activate_with_timeout(dir.path(), Duration::from_secs(2))
            .expect("二次启动探测不应返回 IO 错误");

    match second {
        SingleInstanceOutcome::ActivatedExisting { primary_pid } => {
            assert_eq!(primary_pid, std::process::id());
        }
        other => panic!("同目录重复启动应唤醒已有实例，实际得到：{other:?}"),
    }

    let cmd = rx
        .recv_timeout(Duration::from_secs(1))
        .expect("主实例窗口通道应收到前置控制台命令");
    assert!(
        matches!(cmd, WindowCommand::FocusConsoleWindow),
        "唤醒指令必须是 FocusConsoleWindow"
    );

    drop(primary);
    assert!(
        !dir.path().join("nndesk-desktop.instance.ipc").exists(),
        "主实例释放守卫后应清理残留 .ipc 端点文件"
    );
}

#[test]
fn early_wakeup_before_window_channel_attached_is_buffered_and_replayed() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    // 模拟主实例仍在 DesktopRuntime::start() 初始化、尚未绑定 GPUI 窗口命令通道时收到重复启动。
    let second =
        SingleInstanceGuard::acquire_or_activate_with_timeout(dir.path(), Duration::from_secs(2))
            .expect("初始化期二次启动唤醒不应失败");
    assert!(matches!(
        second,
        SingleInstanceOutcome::ActivatedExisting { .. }
    ));

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let replayed = rx
        .recv_timeout(Duration::from_millis(500))
        .expect("绑定窗口命令通道后应立即回放启动期缓冲的 FocusConsoleWindow");
    assert!(matches!(replayed, WindowCommand::FocusConsoleWindow));
}

#[test]
fn shutdown_handoff_allows_relaunch_to_take_over_after_primary_exits() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    // 模拟主实例已退出事件循环并处于优雅关闭回收阶段，200ms 后彻底释放锁。
    primary.begin_shutdown();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(primary);
    });

    let relaunched =
        SingleInstanceGuard::acquire_or_activate_with_timeout(dir.path(), Duration::from_secs(3))
            .expect("退出交接期间重启探测不应失败");

    releaser.join().expect("旧实例释放线程应正常结束");

    match relaunched {
        SingleInstanceOutcome::Primary(new_guard) => {
            assert!(new_guard.listen_port() > 0);
        }
        other => panic!("旧实例退出后新实例应无缝接管为 Primary，实际得到：{other:?}"),
    }
}

#[test]
fn distinct_data_directories_do_not_collide_for_isolated_acceptance_runs() {
    let dir_a = TempDir::new().expect("创建隔离目录 A");
    let dir_b = TempDir::new().expect("创建隔离目录 B");

    let guard_a =
        SingleInstanceGuard::acquire_or_activate_with_timeout(dir_a.path(), Duration::from_secs(2))
            .expect("获取目录 A 单实例锁");
    let guard_b =
        SingleInstanceGuard::acquire_or_activate_with_timeout(dir_b.path(), Duration::from_secs(2))
            .expect("获取目录 B 单实例锁");

    assert!(matches!(guard_a, SingleInstanceOutcome::Primary(_)));
    assert!(matches!(guard_b, SingleInstanceOutcome::Primary(_)));
    assert_ne!(
        instance_scope_key(dir_a.path()),
        instance_scope_key(dir_b.path())
    );
}

#[test]
fn stale_ipc_file_is_replaced_cleanly_by_new_primary() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let ipc_path = dir.path().join("nndesk-desktop.instance.ipc");
    fs::write(&ipc_path, "999999 65530 deadbeefdeadbeefdeadbeefdeadbeef\n")
        .expect("写入模拟崩溃遗留的脏 .ipc 文件");

    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("存在脏 .ipc 文件时仍应成功获取锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("无存活主实例时应覆盖脏 .ipc 并成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let second =
        SingleInstanceGuard::acquire_or_activate_with_timeout(dir.path(), Duration::from_secs(2))
            .expect("二次启动应使用新写入的有效 .ipc 唤醒主实例");
    assert!(matches!(
        second,
        SingleInstanceOutcome::ActivatedExisting { .. }
    ));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(1)),
        Ok(WindowCommand::FocusConsoleWindow)
    ));
}

#[test]
fn forged_token_over_loopback_is_rejected_without_focusing_window() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("获取主实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), primary.listen_port());
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(1)).expect("连接本机监听端口");
    stream
        .set_read_timeout(Some(Duration::from_millis(400)))
        .expect("设置读超时");
    writeln!(stream, "FOCUS 00000000000000000000000000000000").expect("发送伪造令牌");
    stream.flush().expect("刷新写缓冲");

    let mut reply = String::new();
    let _ = BufReader::new(&stream).read_line(&mut reply);
    assert!(
        reply.trim().is_empty(),
        "伪造令牌不得收到 OK 响应，实际收到：{reply:?}"
    );
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "伪造令牌绝不能触发主控制台前置命令"
    );
}

#[test]
fn dropped_window_receiver_auto_transitions_to_shutting_down_and_hands_off_cleanly() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    primary.attach_activation_sender(tx);
    // 模拟 GPUI 事件循环已退出销毁接收端，但主线程尚未执行到 `begin_shutdown()` 的临界窗口。
    drop(rx);

    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(180));
        drop(primary);
    });

    let relaunched =
        SingleInstanceGuard::acquire_or_activate_with_timeout(dir.path(), Duration::from_secs(3))
            .expect("临界退出窗口内的二次启动探测不应失败");
    releaser.join().expect("旧实例释放线程应正常结束");

    assert!(
        matches!(relaunched, SingleInstanceOutcome::Primary(_)),
        "接收端已销毁时绝不能误报 ActivatedExisting，而应等待旧实例退出后成为 Primary，实际：{relaunched:?}"
    );
}

#[test]
fn shutting_down_primary_reads_authenticated_request_and_replies_without_reset() {
    use std::io::Read as _;

    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("获取主实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let ipc_raw =
        fs::read_to_string(dir.path().join("kong-desktop.instance.ipc")).expect("读取 .ipc");
    let record: serde_json::Value = serde_json::from_str(&ipc_raw).expect("解析 JSON .ipc 记录");
    let token = record["token"].as_str().expect("解析唤醒令牌").to_owned();

    primary.begin_shutdown();

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), primary.listen_port());

    let send_framed = |tok: &str| -> Vec<u8> {
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(1)).expect("连接监听端口");
        stream
            .set_read_timeout(Some(Duration::from_millis(600)))
            .expect("设置读超时");
        let payload = serde_json::to_vec(
            &kong_desktop_platform::ActivationPayload::builder(tok)
                .mode(kong_desktop_platform::ActivationMode::Interactive)
                .build(),
        )
        .expect("序列化帧载荷");
        let len = (payload.len() as u32).to_be_bytes();
        stream.write_all(&len).expect("发送帧头");
        stream.write_all(&payload).expect("发送帧体");
        stream.flush().expect("刷新写缓冲");
        let mut header = [0u8; 4];
        if stream.read_exact(&mut header).is_err() {
            return Vec::new();
        }
        let reply_len = u32::from_be_bytes(header) as usize;
        let mut body = vec![0u8; reply_len];
        stream.read_exact(&mut body).expect("读取响应帧体");
        body
    };

    // 1. 合法令牌应完整收到 `"shutting_down"` JSON 帧（无 TCP RST）。
    let authed_reply = send_framed(&token);
    assert_eq!(String::from_utf8_lossy(&authed_reply), "\"shutting_down\"");

    // 2. 伪造令牌即使在退出阶段也不得泄露状态。
    let forged_reply = send_framed("11111111111111111111111111111111");
    assert!(
        forged_reply.is_empty(),
        "伪造令牌在退出期也不得获得任何状态响应，实际：{forged_reply:?}"
    );
}

#[test]
fn scope_key_is_stable_and_normalizes_trailing_separators() {
    let dir = TempDir::new().expect("创建临时目录");
    let base = dir.path();
    let with_sep = base.join(".");
    assert_eq!(instance_scope_key(base), instance_scope_key(&with_sep));

    #[cfg(windows)]
    {
        let upper = std::path::PathBuf::from(base.to_string_lossy().to_uppercase());
        assert_eq!(instance_scope_key(base), instance_scope_key(&upper));
    }
}

#[test]
fn silent_duplicate_launch_pings_without_emitting_focus_command() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout_and_mode(
        dir.path(),
        Duration::from_secs(2),
        LaunchMode::MinimizedToTray,
    )
    .expect("首次静默启动获取单实例锁不应失败")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);

    let second = SingleInstanceGuard::acquire_or_activate_with_timeout_and_mode(
        dir.path(),
        Duration::from_secs(2),
        LaunchMode::MinimizedToTray,
    )
    .expect("静默重复启动探测不应返回 IO 错误");
    match second {
        SingleInstanceOutcome::AlreadyRunningSilent { primary_pid } => {
            assert_eq!(primary_pid, std::process::id());
        }
        other => panic!("静默重复启动必须返回 AlreadyRunningSilent，实际得到：{other:?}"),
    }

    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "静默重复启动绝不能向主实例投递 FocusConsoleWindow 命令"
    );

    // 对比确认：交互式重复启动仍正常唤醒并投递 FocusConsoleWindow。
    let interactive = SingleInstanceGuard::acquire_or_activate_with_timeout_and_mode(
        dir.path(),
        Duration::from_secs(2),
        LaunchMode::Interactive,
    )
    .expect("交互式重复启动探测不应返回 IO 错误");
    assert!(matches!(
        interactive,
        SingleInstanceOutcome::ActivatedExisting { .. }
    ));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(1)),
        Ok(WindowCommand::FocusConsoleWindow)
    ));
}

#[test]
fn silent_duplicate_during_startup_does_not_buffer_focus_command() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let silent = SingleInstanceGuard::acquire_or_activate_with_timeout_and_mode(
        dir.path(),
        Duration::from_secs(2),
        LaunchMode::MinimizedToTray,
    )
    .expect("启动期静默探测不应失败");
    assert!(matches!(
        silent,
        SingleInstanceOutcome::AlreadyRunningSilent { .. }
    ));

    let (tx, rx) = unbounded();
    primary.attach_window_command_sender(tx);
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "启动期静默 PING 不得置位 pending_focus 导致绑定后误弹出窗口"
    );
}

#[test]
fn silent_duplicate_launch_waits_for_shutting_down_primary_and_takes_over() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("首次获取单实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    primary.begin_shutdown();
    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        drop(primary);
    });

    let takeover = SingleInstanceGuard::acquire_or_activate_with_timeout_and_mode(
        dir.path(),
        Duration::from_secs(3),
        LaunchMode::MinimizedToTray,
    )
    .expect("退出交接期间静默启动探测不应失败");
    releaser.join().expect("旧实例释放线程应正常结束");

    match takeover {
        SingleInstanceOutcome::Primary(new_guard) => {
            assert!(new_guard.listen_port() > 0);
        }
        other => panic!("旧实例退出后静默启动也应接管为 Primary，实际得到：{other:?}"),
    }
}

#[test]
fn forged_ping_token_is_rejected_without_reply() {
    let dir = TempDir::new().expect("创建临时数据目录");
    let primary = match SingleInstanceGuard::acquire_or_activate_with_timeout(
        dir.path(),
        Duration::from_secs(2),
    )
    .expect("获取主实例锁")
    {
        SingleInstanceOutcome::Primary(guard) => guard,
        other => panic!("首次启动必须成为 Primary，实际得到：{other:?}"),
    };

    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), primary.listen_port());
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(1)).expect("连接本机监听端口");
    stream
        .set_read_timeout(Some(Duration::from_millis(400)))
        .expect("设置读超时");
    writeln!(stream, "PING 00000000000000000000000000000000").expect("发送伪造 PING 令牌");
    stream.flush().expect("刷新写缓冲");

    let mut reply = String::new();
    let _ = BufReader::new(&stream).read_line(&mut reply);
    assert!(
        reply.trim().is_empty(),
        "伪造 PING 令牌不得收到响应，实际收到：{reply:?}"
    );
}
