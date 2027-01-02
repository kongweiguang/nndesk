//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::*;

/// 真实异步阻塞的打开流、发送预算等待与受守卫写入必须在路由 epoch 变化时立即被 watch 信号打断。
#[tokio::test]
async fn route_epoch_change_interrupts_blocked_open_budget_wait_and_guarded_write() {
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let base_epoch = route.snapshot().0;

    // 独立验证 wait_epoch_change：首次 poll 注册监听后发布新代次应立即唤醒。
    let waiter_entered = Arc::new(Notify::new());
    let waiter = {
        let route = route.clone();
        let entered = Arc::clone(&waiter_entered);
        tokio::spawn(async move {
            notify_when_pending(entered, route.wait_epoch_change(base_epoch)).await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), waiter_entered.notified())
        .await
        .expect("wait_epoch_change 必须先进入监听");
    let first_epoch = route.publish(QuicConn::Iroh(client.clone()));
    assert_eq!(first_epoch, base_epoch + 1);
    tokio::time::timeout(Duration::from_millis(200), waiter)
        .await
        .expect("wait_epoch_change 应及时唤醒")
        .expect("等待任务未崩溃");

    // 三个阻塞任务共同等待当前 epoch 再被同一次 publish 打断。
    let blocking_epoch = route.snapshot().0;

    // 1) 模拟阻塞的 open_uni Future（永不完成）。
    let open_entered = Arc::new(Notify::new());
    let open_task = {
        let route = route.clone();
        let entered = Arc::clone(&open_entered);
        tokio::spawn(async move {
            matches!(
                notify_when_pending(
                    entered,
                    run_until_route_epoch(&route, blocking_epoch, std::future::pending::<()>()),
                )
                .await,
                RouteEpochOutcome::RouteChanged
            )
        })
    };

    // 2) 模拟真实 wait_for_gop_send_budget 长期等待：速率极低且持续超额，只能靠 epoch 信号退出。
    let budget_entered = Arc::new(Notify::new());
    let budget_task = {
        let route = route.clone();
        let entered = Arc::clone(&budget_entered);
        tokio::spawn(async move {
            let start = Instant::now();
            let mut estimator = GopStreamEstimator::new(start);
            estimator.record_written(8 * 1024 * 1024, false, start, 1);
            let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let mut sample = || GopPacingSample {
                slot_bps: 1,
                budget_bytes: 4_096,
                route_changed: false,
                strict_relay_pacing: true,
            };
            let ctx = GopBudgetWaitCtx {
                estimator: &mut estimator,
                frame_bytes: 1_024,
                enqueued_at: start,
                budget: Duration::from_secs(10),
                backlog: &backlog,
                bp_handle: None,
                preempt_notify: &preempt,
                shutdown: &shutdown,
                sample_pacing: &mut sample,
            };
            matches!(
                notify_when_pending(
                    entered,
                    run_until_route_epoch(&route, blocking_epoch, wait_for_gop_send_budget(ctx)),
                )
                .await,
                RouteEpochOutcome::RouteChanged
            )
        })
    };

    // 3) 模拟真实 execute_guarded_video_write 阻塞写入（长预算 10s 且写 Future 永不完成）。
    let write_entered = Arc::new(Notify::new());
    let write_task = {
        let route = route.clone();
        let entered = Arc::clone(&write_entered);
        tokio::spawn(async move {
            let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let guard = VideoWriteGuard {
                budget: Duration::from_secs(10),
                is_keyframe: false,
                backlog: &backlog,
                preempt_notify: &preempt,
                shutdown: &shutdown,
            };
            let write_fut = std::future::pending::<Result<(), std::io::Error>>();
            matches!(
                notify_when_pending(
                    entered,
                    run_until_route_epoch(
                        &route,
                        blocking_epoch,
                        execute_guarded_video_write(write_fut, guard, |_| false),
                    ),
                )
                .await,
                RouteEpochOutcome::RouteChanged
            )
        })
    };

    for entered in [&open_entered, &budget_entered, &write_entered] {
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .expect("阻塞 Future 必须先进入 Pending 屏障");
    }

    let switched_at = Instant::now();
    let second_epoch = route.publish(QuicConn::Iroh(client));
    assert_eq!(second_epoch, blocking_epoch + 1);

    for (name, task) in [
        ("open_uni", open_task),
        ("gop_budget_wait", budget_task),
        ("guarded_write", write_task),
    ] {
        let interrupted = tokio::time::timeout(Duration::from_millis(300), task)
            .await
            .expect("epoch 变化应在 300ms 内打断阻塞操作")
            .expect("阻塞任务未崩溃");
        assert!(interrupted, "{name} 阻塞操作必须以 RouteChanged 退出");
    }
    assert!(
        switched_at.elapsed() < Duration::from_millis(250),
        "epoch 切换后应立即返回而不是等待超时轮询"
    );
}

/// 联合回归：阻塞写入被 epoch 切换打断的同时，旧 epoch IDR-B 被队列隔离淘汰，新 epoch IDR-C 保留并可修复链。
#[tokio::test]
async fn pending_old_epoch_idr_evicted_while_blocked_write_interrupted_and_new_epoch_idr_preserved()
{
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let blocking_epoch = route.snapshot().0;

    let write_entered = Arc::new(Notify::new());
    let write_task = {
        let route = route.clone();
        let backlog = Arc::clone(&backlog);
        let entered = Arc::clone(&write_entered);
        tokio::spawn(async move {
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let guard = VideoWriteGuard {
                budget: Duration::from_secs(10),
                is_keyframe: false,
                backlog: &backlog,
                preempt_notify: &preempt,
                shutdown: &shutdown,
            };
            let write_fut = std::future::pending::<Result<(), std::io::Error>>();
            notify_when_pending(
                entered,
                run_until_route_epoch(
                    &route,
                    blocking_epoch,
                    execute_guarded_video_write(write_fut, guard, |_| false),
                ),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), write_entered.notified())
        .await
        .expect("写入必须先进入阻塞屏障");

    // 阻塞期间旧 epoch IDR-B 入队，随后 route 切换同时执行队列隔离。
    let t0 = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push_for_epoch(make_frame(2, true, t0), false, blocking_epoch, t0)
            .is_empty()
    );
    let new_epoch = route.publish(QuicConn::Iroh(client));
    {
        let mut guard = backlog.lock().expect("backlog");
        guard.reset_for_route_epoch(new_epoch);
        assert!(guard.is_empty(), "旧 epoch IDR-B 必须被淘汰");
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(2));
        assert!(guard.take_drop_idr_demand());
    }

    let outcome = tokio::time::timeout(Duration::from_millis(300), write_task)
        .await
        .expect("epoch 变化必须立即打断阻塞写入")
        .expect("写入任务未崩溃");
    assert!(matches!(outcome, RouteEpochOutcome::RouteChanged));

    // 新 epoch IDR-C 入队后必须保留，且严格超过旧代次修复阈值。
    let new_idr = make_frame(3, true, Instant::now());
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push_for_epoch(new_idr.clone(), false, new_epoch, Instant::now())
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(Instant::now());
    assert!(outcome.keyframe_repairs_chain);
    assert!(!outcome.chain_broken);
    let (frame, _) = outcome.frame.expect("新 epoch IDR-C 必须保留");
    assert_eq!(frame.header.frame_seq, 3);
}

/// 预算暂停必须完整打断阻塞写入并清理旧 GOP/deferred/IDR 状态；恢复后旧 P 帧仍被跳过，
/// 只有新的干净 IDR 修复参考链后，后续增量才允许恢复发送。
#[tokio::test]
async fn blocked_write_and_deferred_idr_interrupted_on_budget_pause_then_resumed_requires_idr() {
    let (_host_ep, _viewer_ep, client, server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let route_epoch = route.snapshot().0;
    let mut send = client.open_uni().await.expect("打开旧 GOP Uni-Stream");
    send.write_all(&[0x5a]).await.expect("触发旧 GOP 建流");
    let mut server_recv = server.accept_uni().await.expect("接受旧 GOP Uni-Stream");
    let mut initial = [0u8; 1];
    server_recv
        .read_exact(&mut initial)
        .await
        .expect("读取旧 GOP 首字节");
    assert_eq!(initial, [0x5a]);
    let mut active_gop = Some(ActiveGopStream::new(send, Instant::now()));
    let mut draining_gop = DrainingGopSlot::new();

    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let t0 = Instant::now();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    // 构造“首帧排空保护 + deferred IDR(seq=10) + 待发旧 P 帧(seq=11)”的暂停前状态。
    backlog
        .lock()
        .expect("backlog")
        .begin_first_idr_stream_drain();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(10, true, t0), t0)
            .is_empty()
    );
    let deferred = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (deferred_frame, deferred_keepalive) = deferred.frame.expect("deferred IDR");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            deferred_frame,
            deferred_keepalive,
            t0,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Deferred
    ));
    assert!(recovery.has_deferred_keyframe());
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(11, false, t0), t0)
            .is_empty()
    );

    // 用真实守卫写入 Future 模拟旧 GOP 阻塞写，并通过 notify_when_pending 确保已进入 Pending。
    let (pause_tx, pause_rx) = tokio::sync::watch::channel(budget_pause_state(0, false));
    let mut operation_pause_rx = pause_rx.clone();
    let write_entered = Arc::new(Notify::new());
    let write_task = {
        let route = route.clone();
        let entered = Arc::clone(&write_entered);
        tokio::spawn(async move {
            let write_backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
                VideoQueueConfig::default(),
            )));
            let preempt = Arc::new(Notify::new());
            let shutdown = CancellationToken::new();
            let guard = VideoWriteGuard {
                budget: Duration::from_secs(10),
                is_keyframe: false,
                backlog: &write_backlog,
                preempt_notify: &preempt,
                shutdown: &shutdown,
            };
            let write_fut = std::future::pending::<Result<(), std::io::Error>>();
            notify_when_pending(
                entered,
                run_until_sender_interrupt(
                    &route,
                    route_epoch,
                    &mut operation_pause_rx,
                    0,
                    execute_guarded_video_write(write_fut, guard, |_| false),
                ),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(1), write_entered.notified())
        .await
        .expect("阻塞写入必须先进入 Pending 屏障");

    pause_tx
        .send(budget_pause_state(1, true))
        .expect("发布预算暂停");
    let outcome = tokio::time::timeout(Duration::from_millis(300), write_task)
        .await
        .expect("预算暂停必须立即打断阻塞写入")
        .expect("写入任务未崩溃");
    assert!(matches!(outcome, SenderOperationOutcome::BudgetPaused));

    cleanup_budget_pause(
        (&mut active_gop, &mut draining_gop),
        &backlog,
        &mut recovery,
        &skip_flag,
        None,
        VarInt::from_u32(VIDEO_RESET_ERROR_CODE),
        1,
    );
    assert!(active_gop.is_none(), "旧活跃 GOP 必须被取走并 reset");
    assert!(backlog.lock().expect("backlog").is_empty());
    assert!(!recovery.has_deferred_keyframe());
    assert!(!skip_flag.load(Ordering::Acquire));
    assert_eq!(callback_count.load(Ordering::SeqCst), 0);

    // 对端必须观察到旧流被 0x1002 reset，而不是继续等待半帧数据。
    let mut byte = [0u8; 1];
    let read_result =
        tokio::time::timeout(Duration::from_secs(1), server_recv.read_exact(&mut byte))
            .await
            .expect("读取 reset 后的旧 GOP");
    assert!(
        matches!(
            read_result,
            Err(iroh::endpoint::ReadExactError::ReadError(
                iroh::endpoint::ReadError::Reset(_)
            ))
        ),
        "旧 GOP 必须以 Reset 结束: {read_result:?}"
    );

    // 暂停期间即使误走一轮门控也不允许 IDR 回调。
    assert!(!recovery.begin_cycle(&backlog, Instant::now(), &skip_flag, &on_idr_needed,));
    yield_until_quiescent().await;
    assert_eq!(callback_count.load(Ordering::SeqCst), 0);

    // 模拟编码端未同步暂停、恢复前迟到一帧旧 P；恢复时仍必须强制干净 IDR。
    let late_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(11, false, late_at), late_at)
            .is_empty()
    );
    pause_tx
        .send(budget_pause_state(1, false))
        .expect("发布预算恢复");
    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, Instant::now());
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(
        backlog.lock().expect("backlog").broken_after_seq(),
        Some(11)
    );
    assert!(recovery.begin_cycle(&backlog, Instant::now(), &skip_flag, &on_idr_needed,));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    // 恢复后的旧 P 帧必须被跳过，不能占用发送路径。
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(Instant::now());
    let (old_delta, old_keepalive) = outcome.frame.expect("恢复前的旧 P 帧");
    assert!(!old_delta.is_keyframe());
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            old_delta,
            old_keepalive,
            Instant::now(),
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::SkippedDelta
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    // 新 IDR(seq=12) 严格超过修复阈值，出队后才允许解除跳过状态。
    let repair_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(12, true, repair_at), repair_at)
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(repair_at);
    assert!(outcome.keyframe_repairs_chain);
    let (repair_idr, repair_keepalive) = outcome.frame.expect("恢复 IDR");
    match recovery.handle_dequeued_frame(
        &backlog,
        repair_idr,
        repair_keepalive,
        repair_at,
        &skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::Ready {
            keyframe_repairs_chain,
            ..
        } => assert!(keyframe_repairs_chain),
        other => panic!("干净 IDR 必须修复参考链并进入发送路径: {other:?}"),
    }
    recovery.record_frame_write_success(&backlog, true, false, true, &skip_flag);
    assert!(!skip_flag.load(Ordering::Acquire));

    // 参考链修复后，后续增量恢复正常发送选择。
    let delta_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(13, false, delta_at), delta_at)
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(delta_at);
    let (delta, delta_keepalive) = outcome.frame.expect("修复后的增量帧");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            delta,
            delta_keepalive,
            delta_at,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Ready { .. }
    ));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}
