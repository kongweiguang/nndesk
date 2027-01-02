//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::*;

/// 实际发送协程在暂停时必须清空积压并静默等待，恢复后只触发一次 IDR 请求，并在干净 IDR 写出后恢复增量。
#[tokio::test]
async fn budget_pause_actual_sender_is_silent_then_resume_requests_clean_idr() {
    let (_host_ep, _viewer_ep, client, server) = loopback_connections().await;
    let _server_reader = tokio::spawn(async move {
        if let Ok(mut recv) = server.accept_uni().await {
            let mut byte = [0u8; 1];
            let _ = recv.read_exact(&mut byte).await;
        }
    });

    let route = MediaRoute::new(client);
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let video_notify = Arc::new(Notify::new());
    let skip_flag = Arc::new(AtomicBool::new(false));
    let (pause_tx, pause_rx) = tokio::sync::watch::channel(budget_pause_state(1, true));
    let requests = Arc::new(AtomicUsize::new(0));
    let callback_notify = Arc::new(Notify::new());
    let counter = Arc::clone(&requests);
    let notify = Arc::clone(&callback_notify);
    let on_idr_needed: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        notify.notify_one();
    });

    // 发送协程启动前就暂停，并预置旧积压；队列被清空即可确定性确认 pause 清理已经完成。
    let t0 = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(19, false, t0), t0)
            .is_empty()
    );
    let shutdown = CancellationToken::new();
    let hooks = SenderSlotHooks {
        shared_skip_flag: Arc::clone(&skip_flag),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
        budget_pause_rx: pause_rx,
    };
    let task = tokio::spawn(run_video_sender_with_slot(
        route,
        Arc::clone(&backlog),
        Arc::clone(&video_notify),
        Arc::new(Notify::new()),
        on_idr_needed,
        hooks,
        shutdown.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while !backlog.lock().expect("backlog").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("暂停清理必须清空旧积压");

    // 暂停期间迟到的旧 P 帧不得被发送，也不得产生 IDR 回调。
    let late_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(20, false, late_at), late_at)
            .is_empty()
    );
    video_notify.notify_one();
    yield_until_quiescent().await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert_eq!(backlog.lock().expect("backlog").len(), 1);

    let callback = callback_notify.notified();
    tokio::pin!(callback);
    callback.as_mut().enable();
    pause_tx
        .send(budget_pause_state(1, false))
        .expect("恢复预算");
    tokio::time::timeout(Duration::from_secs(2), callback)
        .await
        .expect("恢复后必须立即请求一次干净 IDR");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // 旧 P 帧被跳过且队列排空，但参考链仍保持断链等待修复。
    tokio::time::timeout(Duration::from_secs(2), async {
        while !backlog.lock().expect("backlog").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("恢复后的旧 P 帧必须被跳过");
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());

    // 新 IDR 修复参考链并真正写出后，共享跳过标志解除，且没有额外 IDR 回调。
    let repair_at = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(21, true, repair_at), repair_at)
            .is_empty()
    );
    video_notify.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let sent = backlog.lock().expect("backlog").metrics().sent_frames;
            if sent >= 1 && !skip_flag.load(Ordering::Acquire) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("干净 IDR 必须修复参考链并完成写出");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("发送协程应响应取消")
        .expect("发送任务未崩溃");
}

/// 单元场景直接 `route.publish`（不经过 SidecarMux::switch）时，发送循环必须自行完成队列 epoch 隔离，
/// 并且仍然只触发一次 IDR 回调。
#[tokio::test]
async fn direct_route_publish_without_switch_still_isolates_backlog_and_fires_once() {
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let route = MediaRoute::new(client.clone());
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let t0 = Instant::now();
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push_for_epoch(make_frame(2, true, t0), false, 0, t0)
            .is_empty()
    );

    // 直接发布新代次，不调用 switch、不预清队列、不主动 wake。
    let new_epoch = route.publish(QuicConn::Iroh(client));
    assert_eq!(new_epoch, 1);

    let requests = Arc::new(AtomicUsize::new(0));
    let notified = Arc::new(Notify::new());
    let counter = Arc::clone(&requests);
    let callback_notify = Arc::clone(&notified);
    let on_idr_needed: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        callback_notify.notify_one();
    });
    let callback = notified.notified();
    tokio::pin!(callback);
    callback.as_mut().enable();

    let shutdown = CancellationToken::new();
    let hooks = SenderSlotHooks {
        shared_skip_flag: Arc::new(AtomicBool::new(false)),
        bp_handle: None,
        active_slot_count: Arc::new(AtomicUsize::new(1)),
        target_bitrate_kbps: Arc::new(AtomicU32::new(0)),
        budget_pause_rx: tokio::sync::watch::channel(budget_pause_state(0, false)).1,
    };
    let task = tokio::spawn(run_video_sender_with_slot(
        route,
        Arc::clone(&backlog),
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        on_idr_needed,
        hooks,
        shutdown.clone(),
    ));

    tokio::time::timeout(Duration::from_secs(2), callback)
        .await
        .expect("发送循环必须自行感知 route.publish 并触发一次 IDR");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    {
        let guard = backlog.lock().expect("backlog");
        assert!(guard.is_empty(), "发送循环必须淘汰旧 epoch IDR-B");
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(2));
    }
    yield_until_quiescent().await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "没有 SidecarMux::switch 的直接 publish 也不得双发"
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("发送循环应响应取消")
        .expect("发送任务未崩溃");
}

/// `SidecarMux::switch` 与发送循环 epoch reset 必须只产生一次 IDR 回调，绝不再双发。
#[tokio::test]
async fn sidecar_switch_and_sender_epoch_reset_fire_idr_exactly_once() {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 host 端点");
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 viewer 端点");
    let host_addr = host_ep.local_peer_address().expect("host 地址");
    let deadline = Instant::now() + Duration::from_secs(5);
    let (viewer_res, host_res) = tokio::join!(
        viewer_ep.connect_peer(host_addr, deadline),
        host_ep.accept_peer()
    );
    let viewer = viewer_res.expect("viewer 建链");
    let host = host_res.expect("host 接受建链");

    let requests = Arc::new(AtomicUsize::new(0));
    let notified = Arc::new(Notify::new());
    let counter = Arc::clone(&requests);
    let callback_notify = Arc::clone(&notified);
    host.set_on_display_idr_needed(Arc::new(move |_display_id| {
        counter.fetch_add(1, Ordering::SeqCst);
        callback_notify.notify_one();
    }));

    // 创建一个活跃显示槽位；正常入队不应触发 IDR 回调。
    let _ = host
        .video_hub
        .enqueue(make_frame(1, false, Instant::now()), false);

    let callback = notified.notified();
    tokio::pin!(callback);
    callback.as_mut().enable();
    let epoch = host.mux.switch(QuicConn::Iroh(host.conn.clone()));
    assert_eq!(epoch, 1);

    tokio::time::timeout(Duration::from_secs(2), callback)
        .await
        .expect("发送循环 epoch reset 必须触发一次 IDR 回调");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // 让已就绪的后续迭代执行后仍必须只有一次，证明 switch 不再与 sender 各自 fire。
    yield_until_quiescent().await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "SidecarMux::switch 与 sender epoch reset 不得重复触发 IDR 回调"
    );

    drop(host);
    drop(viewer);
    let shutdown_at = Instant::now() + Duration::from_secs(2);
    let _ = host_ep.shutdown(shutdown_at).await;
    let _ = viewer_ep.shutdown(shutdown_at).await;
}

/// 构造指定显示器的测试帧，显式覆盖通用构造器的默认 display_id=0，避免高 ID 主屏场景误测 0 号屏。
pub(super) fn make_display_frame(
    display_id: u16,
    seq: u64,
    keyframe: bool,
    at: Instant,
) -> QueuedVideoFrame {
    let mut frame = make_frame(seq, keyframe, at);
    frame.header.display_id = display_id;
    frame
}

/// 权威拓扑必须覆盖副屏先到导致的旧主屏误判，并同时约束既有及新建发送槽位。
/// 未登记屏幕必须保持暂停，直到后续权威快照显式接纳。
#[tokio::test]
async fn authoritative_display_budget_keeps_high_id_primary_active_even_if_secondary_arrived_first()
{
    let (_host_ep, _viewer_ep, client, _server) = loopback_connections().await;
    let hub = VideoSendHub::new(
        MediaRoute::new(client),
        VideoQueueConfig::default(),
        CancellationToken::new(),
        IdrCallbackSlots::default(),
    );

    // 副屏 0 先到会让旧兜底逻辑误选它为主屏；随后按 0、4、1、2、3 的非排序顺序到达。
    for (index, display_id) in [0, 4, 1, 2, 3].into_iter().enumerate() {
        let seq = index as u64 + 1;
        let evicted = hub.enqueue(
            make_display_frame(display_id, seq, true, Instant::now()),
            false,
        );
        assert!(evicted.is_empty(), "初始槽位 {display_id} 不应无故丢帧");
    }
    hub.set_target_bitrate_kbps(256);

    let assignment = DisplayBudgetAssignment {
        total_bitrate_kbps: 256,
        primary_display_id: 4,
        active_display_ids: vec![4, 0, 1, 2],
        paused_display_ids: vec![3],
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&assignment);
    assert_eq!(hub.target_bitrate_kbps(), 256);

    let primary_seq = 40;
    let primary_evicted = hub.enqueue(
        make_display_frame(4, primary_seq, true, Instant::now()),
        false,
    );
    assert!(
        !primary_evicted.contains(&primary_seq),
        "真实高 ID 主屏必须解除旧兜底误暂停并允许入队"
    );

    let paused_seq = 30;
    let paused_evicted = hub.enqueue(
        make_display_frame(3, paused_seq, true, Instant::now()),
        false,
    );
    assert_eq!(
        paused_evicted,
        vec![paused_seq],
        "权威 paused_display_ids 中的显示器必须拒绝新帧"
    );

    // 暂停名单中的显示器即使在快照下发后才重建槽位，也不得以默认 active 状态漏入首帧。
    assert!(hub.release_display(3));
    let recreated_paused_seq = 31;
    let recreated_evicted = hub.enqueue(
        make_display_frame(3, recreated_paused_seq, true, Instant::now()),
        false,
    );
    assert_eq!(recreated_evicted, vec![recreated_paused_seq]);

    // 快照外未登记的新屏幕必须初始暂停，不能借“不在 paused 列表”绕过四屏预算上限。
    let arriving_seq = 50;
    let arriving_evicted = hub.enqueue(
        make_display_frame(5, arriving_seq, true, Instant::now()),
        false,
    );
    assert_eq!(arriving_evicted, vec![arriving_seq]);

    // 只有后续权威快照显式把 5 纳入 active_display_ids，才允许恢复入队。
    let admitted_assignment = DisplayBudgetAssignment {
        total_bitrate_kbps: 320,
        primary_display_id: 4,
        active_display_ids: vec![4, 0, 1, 2, 5],
        paused_display_ids: vec![3],
        primary_bitrate_kbps: 64,
        secondary_bitrate_kbps: 64,
    };
    hub.apply_display_budget(&admitted_assignment);
    let admitted_seq = 51;
    let admitted_evicted = hub.enqueue(
        make_display_frame(5, admitted_seq, true, Instant::now()),
        false,
    );
    assert!(!admitted_evicted.contains(&admitted_seq));

    hub.abort_all();
}
