//! `nndesk-host-runtime` 统一集成回归测试入口（整合原 `nndesk-host` 与 `nndesk-desktop` 重复测试）。
//!
//! @author kongweiguang

use std::{collections::HashSet, sync::Arc};

use nndesk_host_runtime::{
    BULK_SUBSTREAM_CHANNEL_CAPACITY, BoundedBulkSubstreams, BulkDispatchOutcome, DesktopMediaGate,
    MAX_ACTIVE_BULK_SUBSTREAMS, StartingPeerGuard,
};
use nndesk_proto::SessionId;
use nndesk_proto::{BulkFrame, FileBrowserFrame};
use parking_lot::Mutex as FastMutex;

fn sample_open_frame() -> BulkFrame {
    BulkFrame::FileBrowser(FileBrowserFrame::ListRoots)
}

#[test]
fn b02_caps_concurrent_bulk_substreams_at_32() {
    let mut table = BoundedBulkSubstreams::new();
    let mut receivers = Vec::new();

    for stream_id in 1..=(MAX_ACTIVE_BULK_SUBSTREAMS as u32) {
        let (outcome, rx) = table.dispatch(stream_id, sample_open_frame(), true);
        assert_eq!(outcome, BulkDispatchOutcome::Opened);
        assert!(rx.is_some());
        receivers.push(rx);
    }
    assert_eq!(table.active_count(), MAX_ACTIVE_BULK_SUBSTREAMS);

    // 第 33 条开流必须被硬限流拒绝并写入 Tombstone，绝不无限创建通道或任务。
    let overflow_id = MAX_ACTIVE_BULK_SUBSTREAMS as u32 + 1;
    let (outcome, rx) = table.dispatch(overflow_id, sample_open_frame(), true);
    assert_eq!(
        outcome,
        BulkDispatchOutcome::ResetAndTombstoned("max active substreams exceeded")
    );
    assert!(rx.is_none());
    assert!(table.is_tombstoned(overflow_id));
    assert_eq!(table.active_count(), MAX_ACTIVE_BULK_SUBSTREAMS);

    // 后续同 ID 残余帧必须被静默忽略。
    let (followup, _) = table.dispatch(overflow_id, sample_open_frame(), true);
    assert_eq!(followup, BulkDispatchOutcome::IgnoredTombstoned);

    // 正常关闭一条子流后，释放出的槽位应允许新子流接入。
    table.close_and_tombstone(1);
    assert_eq!(table.active_count(), MAX_ACTIVE_BULK_SUBSTREAMS - 1);
    let (reopened, rx_new) = table.dispatch(overflow_id + 1, sample_open_frame(), true);
    assert_eq!(reopened, BulkDispatchOutcome::Opened);
    assert!(rx_new.is_some());
}

#[tokio::test]
async fn b02_resets_stalled_substream_on_bounded_channel_overflow() {
    let mut table = BoundedBulkSubstreams::new();
    let (outcome, rx) = table.dispatch(7, sample_open_frame(), true);
    assert_eq!(outcome, BulkDispatchOutcome::Opened);
    let Some(mut rx) = rx else {
        panic!("expected receiver for opened substream");
    };

    // 首帧已占用 1 个槽位，继续无消费灌入至容量上限必须全部成功。
    for _ in 1..BULK_SUBSTREAM_CHANNEL_CAPACITY {
        let (step, _) = table.dispatch(7, sample_open_frame(), false);
        assert_eq!(step, BulkDispatchOutcome::Delivered);
    }

    // 第 65 帧触发有界溢出复位：立即摘除子流并记入 Tombstone，杜绝 OOM 与控制面阻塞。
    let (overflow, _) = table.dispatch(7, sample_open_frame(), false);
    assert_eq!(
        overflow,
        BulkDispatchOutcome::ResetAndTombstoned("substream queue overflow")
    );
    assert_eq!(table.active_count(), 0);
    assert!(table.is_tombstoned(7));

    // 发送端已释放，排空既有有界帧后接收端必须立即收到 EOF。
    let mut drained = 0usize;
    while rx.recv().await.is_some() {
        drained += 1;
    }
    assert_eq!(drained, BULK_SUBSTREAM_CHANNEL_CAPACITY);
}

#[test]
fn b02_rejects_invalid_opening_frame_without_allocating_substream() {
    let mut table = BoundedBulkSubstreams::new();
    let (outcome, rx) = table.dispatch(99, sample_open_frame(), false);
    assert_eq!(
        outcome,
        BulkDispatchOutcome::ResetAndTombstoned("invalid opening frame")
    );
    assert!(rx.is_none());
    assert_eq!(table.active_count(), 0);
    assert!(table.is_tombstoned(99));
}

#[test]
fn b07_starting_peer_guard_cleans_up_cancelled_handshake() {
    let peers = Arc::new(FastMutex::new(HashSet::new()));
    let sid_cancelled = SessionId::new();
    {
        let _guard = StartingPeerGuard::insert(Arc::clone(&peers), sid_cancelled);
        assert!(peers.lock().contains(&sid_cancelled));
    }
    assert!(!peers.lock().contains(&sid_cancelled));

    let sid_committed = SessionId::new();
    {
        let mut guard = StartingPeerGuard::insert(Arc::clone(&peers), sid_committed);
        guard.disarm();
    }
    assert!(peers.lock().contains(&sid_committed));
}

#[tokio::test]
async fn b07_desktop_media_gate_serializes_teardown_before_startup() {
    let gate = DesktopMediaGate::new();
    let order = Arc::new(FastMutex::new(Vec::<&'static str>::new()));

    let teardown = gate.acquire().await;
    let gate_clone = gate.clone();
    let order_clone = Arc::clone(&order);
    let startup = tokio::spawn(async move {
        let _guard = gate_clone.acquire().await;
        order_clone.lock().push("startup");
    });

    tokio::task::yield_now().await;
    order.lock().push("teardown");
    drop(teardown);

    startup.await.ok();
    assert_eq!(*order.lock(), vec!["teardown", "startup"]);
}

#[tokio::test]
async fn p2_3_bulk_substream_overflow_latches_error_instead_of_fake_eof() {
    use std::sync::atomic::Ordering;

    let mut table = BoundedBulkSubstreams::new();
    let (outcome, opened) = table.dispatch_with_overflow(42, sample_open_frame(), true);
    assert_eq!(outcome, BulkDispatchOutcome::Opened);
    let Some((mut rx, overflowed)) = opened else {
        panic!("expected receiver and overflow flag for opened substream");
    };
    assert!(!overflowed.load(Ordering::Acquire));

    for _ in 1..BULK_SUBSTREAM_CHANNEL_CAPACITY {
        let (step, _) = table.dispatch_with_overflow(42, sample_open_frame(), false);
        assert_eq!(step, BulkDispatchOutcome::Delivered);
    }
    let (overflow, _) = table.dispatch_with_overflow(42, sample_open_frame(), false);
    assert_eq!(
        overflow,
        BulkDispatchOutcome::ResetAndTombstoned("substream queue overflow")
    );
    assert!(overflowed.load(Ordering::Acquire));
    assert_eq!(table.active_count(), 0);
    assert!(table.is_tombstoned(42));

    let mut drained = 0usize;
    while rx.recv().await.is_some() {
        drained += 1;
    }
    assert_eq!(drained, BULK_SUBSTREAM_CHANNEL_CAPACITY);
    assert!(overflowed.load(Ordering::Acquire));
}
