//! 240ms 快照轮询、P1 稳态帧零冗余跳过与代次切换快照排序回归测试：
//! 验证稳态视频帧不会触发无意义的 `ViewerSessionSnapshot` 克隆与整棵 GPUI 树重排，
//! 而 `force_refresh`、`chrome_revision` 变更或代次切换时仍严格先同步快照再推入首帧。
//!
//! @author kongweiguang

use nndesk_desktop::viewer_session::{
    SNAPSHOT_POLL_INTERVAL_MS, SnapshotSyncInput, should_sync_snapshot_before_frame,
    should_sync_snapshot_for_event,
};
use nndesk_proto::{SessionGeneration, SessionPhase};
use nndesk_session_core::ports::media::{DecodedFrame, PixelFormat};
use nndesk_ui::{VideoFrameStore, session::should_clear_frame_store_for_snapshot};

fn test_frame(frame_seq: u64, fill: u8) -> DecodedFrame {
    DecodedFrame {
        frame_seq,
        capture_timestamp_us: frame_seq,
        decode_time_us: 1,
        width: 2,
        height: 2,
        stride: 8,
        pixel_format: PixelFormat::Bgra8,
        data: vec![fill; 16],
    }
}

/// 回归测试（P1）：稳态同代次且 `chrome_revision` 未变时跳过快照同步；
/// 代次切换、外壳修订号递增、`force_refresh` 或 240ms 轮询到期时必须在推帧前同步快照。
#[test]
fn snapshot_sync_skips_steady_frames_and_syncs_on_chrome_or_generation_change() {
    assert_eq!(SNAPSHOT_POLL_INTERVAL_MS, 240);

    // 兼容签名不再因帧到达而无条件返回 true。
    assert!(!should_sync_snapshot_before_frame(false, true, 0));
    assert!(!should_sync_snapshot_before_frame(false, true, 239));
    assert!(!should_sync_snapshot_before_frame(false, false, 239));
    assert!(should_sync_snapshot_before_frame(false, false, 240));
    assert!(should_sync_snapshot_before_frame(true, false, 0));

    let steady = SnapshotSyncInput {
        force_refresh: false,
        chrome_revision: 3,
        last_synced_chrome_revision: 3,
        current_generation: SessionGeneration(2),
        last_synced_generation: Some(SessionGeneration(2)),
        elapsed_since_last_snapshot_ms: 16,
    };
    assert!(!should_sync_snapshot_for_event(steady));

    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        chrome_revision: 4,
        ..steady
    }));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        current_generation: SessionGeneration(3),
        ..steady
    }));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        last_synced_generation: None,
        ..steady
    }));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        force_refresh: true,
        ..steady
    }));
    assert!(should_sync_snapshot_for_event(SnapshotSyncInput {
        elapsed_since_last_snapshot_ms: SNAPSHOT_POLL_INTERVAL_MS,
        ..steady
    }));

    // 模拟旧代次残余帧仍在画布，新代次首帧到来时先应用快照清理旧残帧、再推入新帧后必须存活。
    let mut store = VideoFrameStore::default();
    store
        .push_decoded_frame(&test_frame(1, 1))
        .expect("push old frame");
    assert!(store.current_image().is_some());

    assert!(should_clear_frame_store_for_snapshot(
        false,
        SessionPhase::NegotiatingStream,
        SessionPhase::Streaming
    ));
    store.clear();
    store
        .push_decoded_frame_owned(test_frame(2, 2))
        .expect("push fresh frame after snapshot sync");
    assert_eq!(store.last_frame_seq(), 2);
    assert!(store.current_image().is_some());
}
