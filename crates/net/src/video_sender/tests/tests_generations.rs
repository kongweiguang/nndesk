//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::tests_budget_pause::make_display_frame;
use super::*;

/// hub 恢复后、sender 尚未处理合并 generation 前到达的修复 IDR 必须保留，且水印不能被新帧抬高。
#[tokio::test(flavor = "current_thread")]
async fn early_resume_idr_arriving_before_sender_wakes_is_accepted_not_dropped() {
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let hub = VideoSendHub::new(
        MediaRoute::new(client),
        VideoQueueConfig::default(),
        CancellationToken::new(),
        IdrCallbackSlots::default(),
    );
    let initial = DisplayBudgetAssignment {
        total_bitrate_kbps: 128,
        primary_display_id: 0,
        active_display_ids: vec![0, 1],
        paused_display_ids: Vec::new(),
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&initial);

    // 当前单线程 runtime 在首次 await 前不会运行 sender，因此可确定性构造合并代次。
    let at = Instant::now() + Duration::from_secs(30);
    assert!(
        hub.enqueue(make_display_frame(1, 100, true, at), false)
            .is_empty()
    );
    let paused = DisplayBudgetAssignment {
        total_bitrate_kbps: 64,
        primary_display_id: 0,
        active_display_ids: vec![0],
        paused_display_ids: vec![1],
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 0,
    };
    hub.apply_display_budget(&paused);
    // 让 sender 先完成第一代暂停清理并进入恢复等待，后续再制造第二代合并变化。
    yield_until_quiescent().await;
    let resumed = DisplayBudgetAssignment {
        total_bitrate_kbps: 128,
        primary_display_id: 0,
        active_display_ids: vec![0, 1],
        paused_display_ids: Vec::new(),
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&resumed);
    // 等待期间再完成一轮暂停/恢复；最终 watch 值是 false、generation=2，早期帧必须仍受保护。
    hub.apply_display_budget(&paused);
    hub.apply_display_budget(&resumed);

    // hub 已把修复阈值固定在 100；101 与 102 必须在 sender 处理最新 generation 前进入队列。
    assert!(
        hub.enqueue(make_display_frame(1, 101, true, at), false)
            .is_empty()
    );
    assert!(
        hub.enqueue(make_display_frame(1, 102, false, at), false)
            .is_empty()
    );
    assert_eq!(hub.display_metrics(1).expect("副屏槽位").enqueued_frames, 3);

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if hub.display_metrics(1).expect("副屏槽位").sent_frames >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("延迟 generation 清理不得删除提前到达的 IDR(101) 与 P(102)");

    let metrics = hub.display_metrics(1).expect("副屏槽位");
    assert_eq!(metrics.dropped_backlog_frames, 0);
    assert!(
        hub.skipping_displays().is_empty(),
        "IDR(101) 必须修复参考链并解除增量跳过状态"
    );
    hub.abort_all();
}

/// watch 合并后的 `暂停 → 恢复` 仍必须立即 reset 半帧旧流，并清理旧 deferred/pending。
#[tokio::test(flavor = "current_thread")]
async fn fast_pause_then_resume_generation_still_resets_half_written_gop_and_deferred() {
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

    // 同一任务内连续发布且不 await，接收方只可能观察到最终 false，但 generation 已前进到 1。
    pause_tx
        .send(budget_pause_state(1, true))
        .expect("发布预算暂停");
    pause_tx
        .send(budget_pause_state(1, false))
        .expect("立即发布预算恢复");
    let merged = *pause_rx.borrow();
    assert!(!merged.paused);
    assert_eq!(merged.generation, 1);

    let outcome = tokio::time::timeout(Duration::from_millis(300), write_task)
        .await
        .expect("generation 必须打断已经合并恢复的阻塞写入")
        .expect("写入任务未崩溃");
    assert!(matches!(outcome, SenderOperationOutcome::BudgetPaused));

    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, true);
    assert!(active_gop.is_none(), "半帧旧 GOP 必须立即取走并 reset");
    cleanup_budget_pause(
        (&mut active_gop, &mut draining_gop),
        &backlog,
        &mut recovery,
        &skip_flag,
        None,
        reset_code,
        1,
    );
    assert!(backlog.lock().expect("backlog").is_empty());
    assert!(!recovery.has_deferred_keyframe());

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
        "合并恢复不得放过半帧旧流: {read_result:?}"
    );

    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, Instant::now());
    let guard = backlog.lock().expect("backlog");
    assert!(guard.is_reference_chain_broken());
    assert_eq!(guard.broken_after_seq(), Some(11));
    drop(guard);
    assert!(recovery.begin_cycle(&backlog, Instant::now(), &skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// 旧代次不得出队新恢复 IDR；open_uni 尚未建流时中断关键帧也必须保留恢复需求。
#[test]
fn stale_generation_loop_cannot_dequeue_new_generation_resume_idr_nor_lose_recovery_on_open_uni_abort()
 {
    let now = Instant::now();

    // 场景 A：generation=0 的旧循环在 hub 已发布 generation=1 后尝试出队。
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    assert!(backlog.push(make_frame(100, true, now), now).is_empty());
    backlog.on_hub_budget_pause(1);
    backlog.on_hub_budget_resume(1);
    assert!(backlog.push(make_frame(101, true, now), now).is_empty());

    assert!(
        backlog.dequeue_for_sender_if_generation(now, 0).is_none(),
        "旧 generation 不得弹出新代次 IDR"
    );
    assert_eq!(backlog.len(), 1, "失败的代次检查不得消耗队列帧");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(100));
    let outcome = backlog
        .dequeue_for_sender_if_generation(now, 1)
        .expect("新 generation 必须能够出队");
    assert!(outcome.keyframe_repairs_chain);
    let (frame, _) = outcome.frame.expect("新代次 IDR 必须保留");
    assert_eq!(frame.header.frame_seq, 101);

    // 场景 B：修复 IDR 已出队且参考链/需求均清零，open_uni 尚未创建 active_gop。
    let (backlog, frame, keepalive) = dequeued_repair_idr_without_demand(1, 100, now);
    let mut recovery = SenderRecoveryCoordinator::new();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    assert!(matches!(
        recovery
            .handle_dequeued_frame(&backlog, frame, keepalive, now, &skip_flag, &on_idr_needed,),
        SenderFrameSelection::Ready {
            keyframe_repairs_chain: true,
            ..
        }
    ));
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(!guard.is_reference_chain_broken());
        assert!(!guard.take_drop_idr_demand());
    }

    let mut active_gop = None;
    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    // 精确模拟 open_uni 前的 BudgetPaused：没有活跃流，但当前帧是关键帧。
    reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, true);
    assert!(active_gop.is_none());
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(
            guard.take_drop_idr_demand(),
            "仅 frame_is_keyframe 分支就必须重新建立恢复需求"
        );
        // take 断言会消费一次性标志；恢复现场后继续走真实 cleanup/prepare，验证参考链与回调。
        guard.mark_budget_pause_reset();
    }

    let mut draining_gop = DrainingGopSlot::new();
    cleanup_budget_pause(
        (&mut active_gop, &mut draining_gop),
        &backlog,
        &mut recovery,
        &skip_flag,
        None,
        reset_code,
        1,
    );
    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, now);
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert!(
        recovery.begin_cycle(&backlog, now, &skip_flag, &on_idr_needed),
        "open_uni 前中断的修复 IDR 必须保留恢复需求"
    );
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);

    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(101, true, now), now)
            .is_empty()
    );
    let outcome = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender_if_generation(now, 1)
        .expect("恢复后的新周期必须出队");
    assert!(outcome.keyframe_repairs_chain);
    let (frame, keepalive) = outcome.frame.expect("恢复 IDR(101)");
    assert!(matches!(
        recovery
            .handle_dequeued_frame(&backlog, frame, keepalive, now, &skip_flag, &on_idr_needed,),
        SenderFrameSelection::Ready {
            keyframe_repairs_chain: true,
            ..
        }
    ));
}

/// 真实 `Poll::Pending` 的 `open_uni` 被预算暂停打断后，未写出关键帧必须重新触发 IDR 回调。
#[tokio::test(flavor = "current_thread")]
async fn pending_open_uni_budget_pause_restores_unwritten_idr_demand() {
    let (_server_ep, _client_ep, client, server) =
        loopback_connection_with_single_uni_stream().await;
    let mut first_send = client.open_uni().await.expect("占用唯一 Uni-Stream");
    first_send
        .write_all(&[0x5a])
        .await
        .expect("激活第一条 Uni-Stream");
    let mut first_recv = server.accept_uni().await.expect("接受第一条 Uni-Stream");
    let mut initial = [0u8; 1];
    first_recv
        .read_exact(&mut initial)
        .await
        .expect("读取第一条 Uni-Stream");
    assert_eq!(initial, [0x5a]);

    let now = Instant::now();
    let (backlog, frame, keepalive) = dequeued_repair_idr_without_demand(1, 101, now);
    let mut recovery = SenderRecoveryCoordinator::new();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    assert!(matches!(
        recovery
            .handle_dequeued_frame(&backlog, frame, keepalive, now, &skip_flag, &on_idr_needed,),
        SenderFrameSelection::Ready {
            keyframe_repairs_chain: true,
            ..
        }
    ));

    let mut active_gop = None;
    let route = MediaRoute::new(client.clone());
    let route_epoch = route.snapshot().0;
    let (pause_tx, pause_rx) = tokio::sync::watch::channel(budget_pause_state(1, false));
    let mut operation_pause_rx = pause_rx.clone();
    let open_entered = Arc::new(Notify::new());
    let open_task = {
        let route = route.clone();
        let client = client.clone();
        let entered = Arc::clone(&open_entered);
        tokio::spawn(async move {
            notify_when_pending(
                entered,
                run_until_sender_interrupt(
                    &route,
                    route_epoch,
                    &mut operation_pause_rx,
                    1,
                    client.open_uni(),
                ),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), open_entered.notified())
        .await
        .expect("真实 open_uni 必须先返回 Poll::Pending");
    assert!(active_gop.is_none());
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(!guard.is_reference_chain_broken());
        assert!(!guard.take_drop_idr_demand());
    }

    pause_tx
        .send(budget_pause_state(2, true))
        .expect("发布预算暂停");
    let outcome = tokio::time::timeout(Duration::from_millis(300), open_task)
        .await
        .expect("BudgetPaused 必须打断 Pending 的 open_uni")
        .expect("open_uni 任务未崩溃");
    assert!(matches!(outcome, SenderOperationOutcome::BudgetPaused));

    let reset_code = VarInt::from_u32(VIDEO_RESET_ERROR_CODE);
    reset_active_gop_for_budget_pause(&mut active_gop, &backlog, reset_code, true);
    assert!(active_gop.is_none());
    pause_tx
        .send(budget_pause_state(2, false))
        .expect("发布新代次恢复");

    // 不经过会独立造水印的完整清理，直接验证 reset 需求驱动真实 prepare 与回调。
    prepare_budget_resume(&backlog, &mut recovery, &skip_flag, now);
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert!(
        recovery.begin_cycle(&backlog, now, &skip_flag, &on_idr_needed),
        "未写出的修复 IDR 必须在恢复时重新触发 IDR 回调"
    );
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// stale gen1 清理不得消费 gen2 的恢复标记，也不得清空 gen2 的 IDR/P 帧。
#[test]
fn stale_gen1_cleanup_cannot_consume_gen2_resume_marker_or_wipe_gen2_frames() {
    let now = Instant::now();
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    assert!(backlog.push(make_frame(100, true, now), now).is_empty());

    // 1) sender 读到 gen1 暂停；2) hub 完成 gen1 恢复。
    backlog.on_hub_budget_pause(1);
    backlog.on_hub_budget_resume(1);
    // 3) hub 进入 gen2 暂停；4) hub 完成 gen2 恢复并接纳 IDR(201)/P(202)。
    backlog.on_hub_budget_pause(2);
    backlog.on_hub_budget_resume(2);
    assert!(backlog.push(make_frame(201, true, now), now).is_empty());
    assert!(backlog.push(make_frame(202, false, now), now).is_empty());
    assert_eq!(backlog.len(), 2);

    // 5) stale gen1 清理必须完全无副作用。
    backlog.cleanup_budget_pause_for_generation(1);
    assert_eq!(backlog.len(), 2, "stale gen1 不得删除 gen2 帧");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(100));

    // 6) gen2 清理才能消费自己的标记；若 gen1 已误消费，这里会退化成全清并暴露问题。
    backlog.cleanup_budget_pause_for_generation(2);
    assert_eq!(backlog.len(), 2, "gen2 清理必须保留恢复期 IDR/P");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(100));

    let first = backlog
        .dequeue_for_sender_if_generation(now, 2)
        .expect("gen2 IDR 必须仍可出队");
    assert!(first.keyframe_repairs_chain);
    let (frame, _) = first.frame.expect("IDR(201)");
    assert_eq!(frame.header.frame_seq, 201);
    assert_eq!(backlog.len(), 1, "P(202) 不得被任何一代清理误删");
    let second = backlog
        .dequeue_for_sender_if_generation(now, 2)
        .expect("gen2 P 帧必须仍可出队");
    let (frame, _) = second.frame.expect("P(202)");
    assert_eq!(frame.header.frame_seq, 202);
    assert!(!frame.is_keyframe());
}
