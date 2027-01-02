//! 拆分子测试模块（保持单文件 <= 500 行）。
//! @author kongweiguang

use super::*;

/// 路由代次切换必须清空旧 epoch 延迟关键帧、同步跳过标志，并在下一轮立即请求一次干净 IDR。
#[test]
fn route_epoch_reset_clears_deferred_keyframe_and_requests_fresh_idr() {
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    let skip_flag = AtomicBool::new(false);
    let callback_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&callback_count);
    let on_idr_needed: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    let mut recovery = SenderRecoveryCoordinator::new();
    let t0 = Instant::now();

    // 第一帧 IDR 写入后进入排空保护期。
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(guard.push(make_frame(1, true, t0), t0).is_empty());
    }
    let first = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (first_frame, first_keepalive) = first.frame.expect("首帧 IDR");
    match recovery.handle_dequeued_frame(
        &backlog,
        first_frame,
        first_keepalive,
        t0,
        &skip_flag,
        &on_idr_needed,
    ) {
        SenderFrameSelection::Ready { .. } => {}
        other => panic!("首帧 IDR 应直接就绪: {other:?}"),
    }
    recovery.record_frame_write_success(&backlog, true, false, true, &skip_flag);
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );

    // 排空保护期间第二个 IDR 被延迟到 deferred 槽。
    let deferred_at = t0 + Duration::from_millis(10);
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(
            guard
                .push(make_frame(2, true, deferred_at), deferred_at)
                .is_empty()
        );
    }
    let second = backlog
        .lock()
        .expect("backlog")
        .dequeue_for_sender(deferred_at);
    let (second_frame, second_keepalive) = second.frame.expect("延迟关键帧");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            second_frame,
            second_keepalive,
            deferred_at,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Deferred
    ));
    assert!(recovery.has_deferred_keyframe());

    // 路由 epoch 切换：队列先做 epoch 隔离，再彻底重置恢复协调器。
    let reset_at = t0 + Duration::from_millis(20);
    backlog.lock().expect("backlog").reset_for_route_epoch(1);
    recovery.on_route_epoch_reset(reset_at, &skip_flag);
    assert!(
        !recovery.has_deferred_keyframe(),
        "旧 epoch 延迟关键帧必须被清空"
    );
    assert!(skip_flag.load(Ordering::Acquire));
    assert!(matches!(
        recovery.resolve_deferred_keyframe(&backlog, reset_at),
        SenderDeferredOutcome::Idle
    ));

    // 下一轮立即触发一次新链路干净 IDR 请求，且不产生重复即时回调。
    assert!(recovery.begin_cycle(&backlog, reset_at, &skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(!recovery.begin_cycle(&backlog, reset_at, &skip_flag, &on_idr_needed));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// 队列 epoch 隔离必须淘汰旧 epoch IDR、拒绝迟到旧帧，同时保留新 epoch 关键帧并维持严格修复序号。
#[test]
fn route_epoch_reset_evicts_old_idr_and_preserves_only_repairing_new_epoch_keyframe() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    backlog.update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    let t0 = Instant::now();

    assert!(
        backlog
            .push_for_epoch(make_frame(2, true, t0), false, 0, t0)
            .is_empty()
    );
    assert!(backlog.has_pending_keyframe());

    backlog.reset_for_route_epoch(1);
    assert_eq!(backlog.route_epoch(), 1);
    assert!(backlog.is_empty(), "旧 epoch IDR 必须被精准淘汰");
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(2));
    assert!(backlog.take_drop_idr_demand());

    // 单调保护：重复/倒退 reset 完全幂等；迟到旧 epoch 帧不得重新入队。
    backlog.reset_for_route_epoch(1);
    backlog.reset_for_route_epoch(0);
    assert_eq!(
        backlog.push_for_epoch(make_frame(4, true, t0), false, 0, t0),
        vec![4]
    );
    assert!(backlog.is_empty());

    // 新 epoch IDR-C 严格超过旧代次已见序号，必须能修复参考链。
    let new_idr = make_frame(3, true, t0);
    assert!(
        backlog
            .push_for_epoch(new_idr.clone(), false, 1, t0)
            .is_empty()
    );
    assert!(backlog.has_pending_keyframe());
    assert!(backlog.keyframe_repairs_reference_chain(&new_idr));
    let outcome = backlog.dequeue_for_sender(t0);
    assert!(!outcome.chain_broken);
    assert!(outcome.keyframe_repairs_chain);
    let (frame, _) = outcome.frame.expect("新 epoch IDR-C");
    assert_eq!(frame.header.frame_seq, 3);
    assert!(!backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), None);

    // 已经属于新 epoch 的 IDR 在 reset 时不得被误删。
    let mut preserved = VideoFrameBacklog::new(VideoQueueConfig::default());
    preserved.update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    assert!(
        preserved
            .push_for_epoch(make_frame(10, false, t0), false, 0, t0)
            .is_empty()
    );
    assert_eq!(
        preserved.push_for_epoch(make_frame(11, true, t0), false, 1, t0),
        vec![10],
        "新 IDR 入队时按既有语义替换旧待发帧"
    );
    preserved.reset_for_route_epoch(1);
    assert_eq!(preserved.len(), 1);
    let outcome = preserved.dequeue_for_sender(t0);
    let (frame, _) = outcome.frame.expect("保留的新 epoch IDR");
    assert_eq!(frame.header.frame_seq, 11);
}

/// 一次性断链通知被 `maintain_for_sender` 消费后，持续断链状态仍必须拒绝不够新的旧 IDR。
#[test]
fn persistent_break_rejects_old_idr_after_drop_notification_was_consumed() {
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    backlog.update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    let t0 = Instant::now();

    assert!(backlog.push(make_frame(10, true, t0), t0).is_empty());
    for seq in 11..=15 {
        let _ = backlog.push(make_frame(seq, false, t0), t0);
    }
    assert!(backlog.is_reference_chain_broken());
    assert_eq!(backlog.broken_after_seq(), Some(15));
    assert!(backlog.has_pending_keyframe());

    // 先消费一次性通知，模拟 maintain_for_sender 已经把 drop_broke_reference_chain 取走。
    let maintenance = backlog.maintain_for_sender(t0);
    assert!(maintenance.chain_broken);
    assert!(!backlog.take_drop_idr_demand());

    // 再出队旧 IDR(seq=10)：本次 dequeue 不再携带 chain_broken，但持续断链仍然存在。
    let outcome = backlog.dequeue_for_sender(t0);
    assert!(!outcome.chain_broken);
    assert!(!outcome.keyframe_repairs_chain);
    let (old_idr, old_keepalive) = outcome.frame.expect("旧 IDR 应被弹出以供裁决");
    assert_eq!(old_idr.header.frame_seq, 10);

    let backlog = Arc::new(StdMutex::new(backlog));
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();
    let selection = recovery.handle_dequeued_frame(
        &backlog,
        old_idr,
        old_keepalive,
        t0,
        &skip_flag,
        &on_idr_needed,
    );

    assert!(
        matches!(selection, SenderFrameSelection::SkippedDelta),
        "持续断链下不够新的 IDR 绝不能进入 Ready: {selection:?}"
    );
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining(),
        "被拒绝的旧 IDR 不得重新武装首帧排空保护"
    );
    assert!(backlog.lock().expect("backlog").is_reference_chain_broken());
    assert_eq!(
        backlog.lock().expect("backlog").broken_after_seq(),
        Some(15)
    );
    assert!(recovery.idr_state().is_skipping_deltas());
    assert!(skip_flag.load(Ordering::Acquire));
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
}

/// deferred IDR 暂存期间发生新丢帧后，释放前必须识别为过期并丢弃，同时维持 IDR 请求。
#[test]
fn deferred_idr_becomes_stale_when_new_loss_raises_break_threshold() {
    let backlog = Arc::new(StdMutex::new(VideoFrameBacklog::new(
        VideoQueueConfig::default(),
    )));
    backlog
        .lock()
        .expect("backlog")
        .update_link_state(Duration::ZERO, nndesk_domain::TransportPathKind::DirectLan);
    let t0 = Instant::now();
    let skip_flag = AtomicBool::new(false);
    let (on_idr_needed, callback_count) = counting_callback();
    let mut recovery = SenderRecoveryCoordinator::new();

    // 首帧 IDR(seq=1) 写入后进入排空保护。
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(1, true, t0), t0)
            .is_empty()
    );
    let first = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (first_frame, first_keepalive) = first.frame.expect("首帧 IDR");
    assert!(matches!(
        recovery.handle_dequeued_frame(
            &backlog,
            first_frame,
            first_keepalive,
            t0,
            &skip_flag,
            &on_idr_needed,
        ),
        SenderFrameSelection::Ready { .. }
    ));
    recovery.record_frame_write_success(&backlog, true, false, true, &skip_flag);
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );

    // 排空保护期间 IDR(seq=10) 被放入 deferred 槽。
    assert!(
        backlog
            .lock()
            .expect("backlog")
            .push(make_frame(10, true, t0), t0)
            .is_empty()
    );
    let second = backlog.lock().expect("backlog").dequeue_for_sender(t0);
    let (deferred_frame, deferred_keepalive) = second.frame.expect("deferred IDR");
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

    // 暂存期间 P 帧溢出，把修复阈值抬到 15；随后首帧排空结束。
    {
        let mut guard = backlog.lock().expect("backlog");
        for seq in 11..=15 {
            let _ = guard.push(make_frame(seq, false, t0), t0);
        }
        assert!(guard.is_reference_chain_broken());
        assert_eq!(guard.broken_after_seq(), Some(15));
        guard.mark_first_idr_stream_drained();
    }

    let outcome = recovery.resolve_deferred_keyframe(&backlog, t0);
    assert!(
        matches!(outcome, SenderDeferredOutcome::Stale),
        "deferred IDR(seq=10) 已低于 broken_after_seq=15，必须判定为过期: {outcome:?}"
    );
    assert!(!recovery.has_deferred_keyframe());

    // 模拟 video_sender 的 Stale 分支：只维持恢复请求，不进入发送路径。
    recovery.maintain_idr_request_for_stale_keyframe(t0, &skip_flag, &on_idr_needed);
    assert!(skip_flag.load(Ordering::Acquire));
    assert!(recovery.idr_state().is_skipping_deltas());
    assert_eq!(callback_count.load(Ordering::SeqCst), 1);
    assert!(
        !backlog
            .lock()
            .expect("backlog")
            .is_first_idr_stream_draining()
    );
}

/// 70 kbps 单屏中继目标的大 IDR 预算必须按 64 kbps 编码器底线估算，显著高于 350 kbps 口径且仍受 8s 上限约束。
#[test]
fn large_keyframe_budget_uses_encoder_min_bitrate_floor_and_stays_capped() {
    let t0 = Instant::now();
    let large_idr = make_sized_frame(1, true, 256 * 1024, t0);
    let budget_for = |target_kbps: u32| {
        let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
        backlog.update_link_state(
            Duration::from_millis(50),
            nndesk_domain::TransportPathKind::Relay,
        );
        backlog.update_target_bitrate(target_kbps);
        // 标记首帧已交付，避免 6s 首帧慢链路地板掩盖 large_keyframe_size_budget 的差异。
        backlog.begin_first_idr_stream_drain();
        backlog.mark_first_idr_stream_drained();
        backlog.frame_budget(&large_idr)
    };

    let at_70_kbps = budget_for(70);
    let at_350_kbps = budget_for(350);
    assert_eq!(
        at_70_kbps,
        Duration::from_secs(8),
        "70 kbps 口径应显著抬高估算并命中 MAX_KEYFRAME_BUDGET 上限"
    );
    assert!(
        at_350_kbps < at_70_kbps,
        "70 kbps 估算必须显著大于 350 kbps 口径: 70={at_70_kbps:?}, 350={at_350_kbps:?}"
    );
    assert!(
        at_70_kbps.saturating_sub(at_350_kbps) >= Duration::from_secs(1),
        "码率口径差异必须真实影响序列化耗时: 70={at_70_kbps:?}, 350={at_350_kbps:?}"
    );
    assert!(
        at_70_kbps <= Duration::from_secs(8),
        "大关键帧总超时必须保持有界"
    );
}
