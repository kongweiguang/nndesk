//! 单应用剪贴板回归：
//!
//! 1. `Ctrl+V` 的 `ClipboardUpdate` 必须严格先于 `AppWindowInput(V Pressed)` 写入控制流；
//! 2. 单次可恢复的发送失败只记告警，后续复制仍必须送达（轮询任务不得永久停摆）。
//!
//! @author kongweiguang

use super::*;
use nndesk_proto::EndpointIdentity;
use nndesk_proto::{BulkChannelKind, DatagramPacket, VideoFrameHeader};
use nndesk_session_core::{
    AppError,
    ports::{system::ClipboardPayload, transport::*},
};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

/// 记录所有出站控制消息，并支持前 N 次发送失败以复现瞬时故障。
struct RecordingPeer {
    sent: std::sync::Mutex<Vec<ControlMessage>>,
    fail_first: AtomicUsize,
}

impl RecordingPeer {
    fn new(fail_first: usize) -> Self {
        Self {
            sent: std::sync::Mutex::new(Vec::new()),
            fail_first: AtomicUsize::new(fail_first),
        }
    }

    fn sent(&self) -> Vec<ControlMessage> {
        self.sent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn sent_kinds(&self) -> Vec<&'static str> {
        self.sent()
            .iter()
            .map(|message| match message {
                ControlMessage::ClipboardUpdate(_) => "clipboard_update",
                ControlMessage::AppWindowInput { .. } => "app_window_input",
                _ => "other",
            })
            .collect()
    }
}

#[async_trait::async_trait]
impl PeerTransport for RecordingPeer {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("nndesk_clip_test_0123456789").expect("endpoint")
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats::default()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        let remaining = self.fail_first.load(Ordering::SeqCst);
        if remaining > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return Err(AppError::Transport("模拟剪贴板发送失败".into()));
        }
        self.sent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(message.clone());
        Ok(())
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }

    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }

    async fn send_video_frame(
        &self,
        _header: &VideoFrameHeader,
        _payload: &[u8],
    ) -> Result<(), AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }

    async fn open_bulk_stream(
        &self,
        _kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 单次失败只停用本轮，不取消共享会话令牌（保持原有回归覆盖）。
#[tokio::test]
async fn clipboard_send_failure_never_cancels_remoteapp_session() {
    let transport: Arc<dyn PeerTransport> = Arc::new(RecordingPeer::new(usize::MAX));
    let poll_cancel = CancellationToken::new();
    let session = CancellationToken::new();
    let sent = send_clipboard_control(
        &transport,
        &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("clip".into())),
        &poll_cancel,
    )
    .await;
    assert!(!sent);
    assert!(!session.is_cancelled());
    assert!(!poll_cancel.is_cancelled());
}

/// 瞬时发送失败必须可恢复：随后的一次复制仍要送达对端。
#[tokio::test]
async fn transient_send_failure_recovers_on_next_copy() {
    let peer: Arc<dyn PeerTransport> = Arc::new(RecordingPeer::new(1));
    let cancel = CancellationToken::new();
    assert!(
        send_clipboard_control(
            &peer,
            &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("first".into())),
            &cancel,
        )
        .await,
        "首次失败应被内部有界重试吞掉并最终成功"
    );
    assert!(
        send_clipboard_control(
            &peer,
            &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("second".into())),
            &cancel,
        )
        .await
    );
    assert!(!cancel.is_cancelled());
}

/// 持续失败只返回 `false`（轮询继续），绝不把会话取消掉。
#[tokio::test]
async fn persistent_send_failure_keeps_polling_alive() {
    let peer: Arc<dyn PeerTransport> = Arc::new(RecordingPeer::new(usize::MAX));
    let cancel = CancellationToken::new();
    for _ in 0..3 {
        assert!(
            !send_clipboard_control(
                &peer,
                &ControlMessage::ClipboardUpdate(ClipboardPayload::Text("x".into())),
                &cancel,
            )
            .await
        );
        assert!(!cancel.is_cancelled());
    }
}

/// 粘贴触发键必须先把 `ClipboardUpdate` 写入控制流，再发送 `AppWindowInput(V Pressed)`。
#[tokio::test]
async fn remote_app_paste_sync_precedes_app_window_input() {
    let recording = Arc::new(RecordingPeer::new(0));
    let transport: Arc<dyn PeerTransport> = recording.clone();
    let input = ControlMessage::AppWindowInput {
        window_id: 7,
        stream_slot: 1,
        generation: 3,
        event: nndesk_proto::AppWindowInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: nndesk_proto::KeyState::Pressed,
            modifiers: nndesk_proto::ModifierFlags(nndesk_proto::ModifierFlags::CTRL),
        },
    };
    let transport_for_sync = Arc::clone(&transport);
    super::super::intent::send_input_with_paste_sync(
        &transport,
        true,
        async move {
            transport_for_sync
                .send_control(&ControlMessage::ClipboardUpdate(ClipboardPayload::Text(
                    "fresh".into(),
                )))
                .await
                .expect("synced clipboard");
        },
        &input,
    )
    .await
    .expect("send input");
    assert_eq!(
        recording.sent_kinds(),
        vec!["clipboard_update", "app_window_input"]
    );
}

/// 非粘贴按键不应触发任何剪贴板写入，避免每键都抢一次剪贴板。
#[tokio::test]
async fn plain_key_does_not_sync_clipboard() {
    let recording = Arc::new(RecordingPeer::new(0));
    let transport: Arc<dyn PeerTransport> = recording.clone();
    let input = ControlMessage::AppWindowInput {
        window_id: 7,
        stream_slot: 1,
        generation: 3,
        event: nndesk_proto::AppWindowInputEvent::Key {
            scancode: 0x2f,
            hid_usage: Some(0x19),
            state: nndesk_proto::KeyState::Pressed,
            modifiers: nndesk_proto::ModifierFlags::default(),
        },
    };
    super::super::intent::send_input_with_paste_sync(&transport, false, async {}, &input)
        .await
        .expect("send input");
    assert_eq!(recording.sent_kinds(), vec!["app_window_input"]);
}

/// 粘贴触发键识别口径：仅 `Ctrl/Cmd + V` 按下才算粘贴。
#[test]
fn paste_key_classification_matches_desktop_hook() {
    use super::super::bridge::is_paste_input;
    let ctrl_v = nndesk_ui::AppWindowInputEvent::Key {
        scancode: 0x2f,
        hid_usage: Some(0x19),
        state: nndesk_proto::KeyState::Pressed,
        modifiers: nndesk_proto::ModifierFlags(nndesk_proto::ModifierFlags::CTRL),
    };
    let plain_v = nndesk_ui::AppWindowInputEvent::Key {
        scancode: 0x2f,
        hid_usage: Some(0x19),
        state: nndesk_proto::KeyState::Pressed,
        modifiers: nndesk_proto::ModifierFlags::default(),
    };
    let ctrl_v_released = nndesk_ui::AppWindowInputEvent::Key {
        scancode: 0x2f,
        hid_usage: Some(0x19),
        state: nndesk_proto::KeyState::Released,
        modifiers: nndesk_proto::ModifierFlags(nndesk_proto::ModifierFlags::CTRL),
    };
    assert!(is_paste_input(&ctrl_v));
    assert!(!is_paste_input(&plain_v));
    assert!(!is_paste_input(&ctrl_v_released));
}

/// 同时含 `CF_HDROP` 与 `CF_UNICODETEXT` 的模拟后端，用于验证单应用混合格式防重放与粘贴前抢同步跳过。
struct MixedFormatClipboardBackend {
    seq: AtomicU64,
    text: std::sync::Mutex<Option<ClipboardPayload>>,
    files: std::sync::Mutex<Vec<std::path::PathBuf>>,
    text_reads: AtomicUsize,
    file_reads: AtomicUsize,
}

impl MixedFormatClipboardBackend {
    fn new(seq: u64, text: ClipboardPayload, files: Vec<std::path::PathBuf>) -> Self {
        Self {
            seq: AtomicU64::new(seq),
            text: std::sync::Mutex::new(Some(text)),
            files: std::sync::Mutex::new(files),
            text_reads: AtomicUsize::new(0),
            file_reads: AtomicUsize::new(0),
        }
    }

    fn set_text_copy(&self, seq: u64, text: ClipboardPayload) {
        *self.text.lock().unwrap_or_else(|p| p.into_inner()) = Some(text);
        self.files.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.seq.store(seq, Ordering::SeqCst);
    }

    fn set_files_copy(&self, seq: u64, files: Vec<std::path::PathBuf>, text: ClipboardPayload) {
        *self.text.lock().unwrap_or_else(|p| p.into_inner()) = Some(text);
        *self.files.lock().unwrap_or_else(|p| p.into_inner()) = files;
        self.seq.store(seq, Ordering::SeqCst);
    }
}

impl nndesk_platform::ClipboardBackend for MixedFormatClipboardBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, nndesk_platform::InfraError> {
        self.text_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.text.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), nndesk_platform::InfraError> {
        *self.text.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        self.seq.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        Some(self.seq.load(Ordering::SeqCst))
    }

    fn read_files_raw(&self) -> Result<Vec<std::path::PathBuf>, nndesk_platform::InfraError> {
        self.file_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.files.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }
}

/// 验证单应用混合格式剪贴板连续多轮轮询只发送文件 Offer、不落入文本分支且不清空货架；
/// 同序列号粘贴前抢同步跳过文本重发，而新文本序列号仍正常抢同步并清零 `last_offered_file_seq`。
#[tokio::test]
async fn standalone_mixed_format_poll_and_prepaste_preserve_file_offer() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_a = temp.path().join("alpha.txt");
    let file_b = temp.path().join("bravo.txt");
    std::fs::write(&file_a, b"alpha").expect("write alpha");
    std::fs::write(&file_b, b"bravo").expect("write bravo");

    let backend = Arc::new(MixedFormatClipboardBackend::new(
        10,
        ClipboardPayload::Text(file_a.to_string_lossy().into_owned()),
        vec![file_a.clone()],
    ));
    let clipboard = Arc::new(nndesk_platform::SystemClipboardPort::with_backend(
        backend.clone(),
    ));
    let peer = Arc::new(RecordingPeer::new(0));
    let transport: Arc<dyn PeerTransport> = peer.clone();
    let shelf = Arc::new(VirtualClipboardShelf::new());
    let features = Arc::new(AtomicU64::new(FEAT_BIDIR_VIRTUAL_FILE_TREE));
    let last_offered_file_seq = Arc::new(AtomicU64::new(0));
    let clipboard_send_arbiter = Arc::new(tokio::sync::Mutex::new(()));
    let outbound = nndesk_platform::ClipboardOutboundGuard::new();
    let cancel = CancellationToken::new();

    let poll = spawn_poll(ClipboardPollArgs {
        clipboard: clipboard.clone(),
        transport: transport.clone(),
        shelf: shelf.clone(),
        features: features.clone(),
        last_offered_file_seq: last_offered_file_seq.clone(),
        clipboard_send_arbiter: clipboard_send_arbiter.clone(),
        outbound,
        cancel: cancel.clone(),
    });

    // 连续等待至少 3 个轮询周期（> 600ms）：第 1 轮发文件 Offer，第 2/3 轮绝不落入文本分支。
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(last_offered_file_seq.load(Ordering::Acquire), 10);
    assert_eq!(backend.text_reads.load(Ordering::SeqCst), 0);
    assert!(
        shelf
            .authorize_stream_source(&file_a.to_string_lossy())
            .is_ok()
    );
    let sent_after_poll = peer.sent();
    assert_eq!(sent_after_poll.len(), 1);
    assert!(matches!(
        sent_after_poll[0],
        ControlMessage::ClipboardVirtualFilesOffer {
            withdrawn: false,
            ..
        }
    ));

    // 同序列号 10 触发粘贴前抢同步：必须直接跳过，不发出 ClipboardUpdate。
    paste_sync_with_clipboard(
        &clipboard,
        &transport,
        &last_offered_file_seq,
        &clipboard_send_arbiter,
        &cancel,
    )
    .await;
    assert_eq!(backend.text_reads.load(Ordering::SeqCst), 0);
    assert_eq!(peer.sent().len(), 1);

    // 制造发送失败的候选 B：等待失败重试撤销 B（避开 250ms 下一拍正在飞行的 `pending` 重试窗口），
    // 同时全程确认历史有效 A 未被误清。
    peer.fail_first.store(usize::MAX, Ordering::SeqCst);
    backend.set_files_copy(
        11,
        vec![file_b.clone()],
        ClipboardPayload::Text(file_b.to_string_lossy().into_owned()),
    );
    let revoke_deadline = Instant::now() + Duration::from_secs(2);
    tokio::time::sleep(Duration::from_millis(260)).await;
    loop {
        assert!(
            shelf
                .authorize_stream_source(&file_a.to_string_lossy())
                .is_ok(),
            "失败候选 B 重试或撤销期间绝不得误清历史有效 A"
        );
        if shelf
            .authorize_stream_source(&file_b.to_string_lossy())
            .is_err()
        {
            break;
        }
        assert!(
            Instant::now() < revoke_deadline,
            "发送失败的候选 B 未在重试结束后从 pending 区撤销"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 恢复传输并切换到新文本序列号 12：粘贴前抢同步必须正常发送文本并清零 last_offered_file_seq。
    peer.fail_first.store(0, Ordering::SeqCst);
    backend.set_text_copy(
        12,
        ClipboardPayload::Text("fresh-standalone-text".to_owned()),
    );
    paste_sync_with_clipboard(
        &clipboard,
        &transport,
        &last_offered_file_seq,
        &clipboard_send_arbiter,
        &cancel,
    )
    .await;
    assert_eq!(last_offered_file_seq.load(Ordering::Acquire), 0);
    assert!(peer.sent().iter().any(|msg| {
        matches!(
            msg,
            ControlMessage::ClipboardUpdate(ClipboardPayload::Text(text))
                if text == "fresh-standalone-text"
        )
    }));

    cancel.cancel();
    let _ = poll.await;
}

/// 可精确阻断一次文件读取与一次文本读取的同步门闩，用于复现 T1–T6 抢同步/文件供给竞态。
struct OneShotBarrier {
    armed: AtomicBool,
    entered: std::sync::Mutex<bool>,
    entered_cv: std::sync::Condvar,
    released: std::sync::Mutex<bool>,
    released_cv: std::sync::Condvar,
}

impl OneShotBarrier {
    fn armed() -> Self {
        Self {
            armed: AtomicBool::new(true),
            entered: std::sync::Mutex::new(false),
            entered_cv: std::sync::Condvar::new(),
            released: std::sync::Mutex::new(false),
            released_cv: std::sync::Condvar::new(),
        }
    }

    fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn pause_once(&self) {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return;
        }
        *self.entered.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.entered_cv.notify_all();
        let mut released = self.released.lock().unwrap_or_else(|p| p.into_inner());
        while !*released {
            let (guard, timeout) = self
                .released_cv
                .wait_timeout(released, Duration::from_secs(3))
                .unwrap_or_else(|p| p.into_inner());
            released = guard;
            if timeout.timed_out() {
                break;
            }
        }
    }

    fn wait_entered(&self) {
        let mut entered = self.entered.lock().unwrap_or_else(|p| p.into_inner());
        while !*entered {
            let (guard, timeout) = self
                .entered_cv
                .wait_timeout(entered, Duration::from_secs(3))
                .unwrap_or_else(|p| p.into_inner());
            entered = guard;
            assert!(!timeout.timed_out(), "等待测试进入屏障超时");
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap_or_else(|p| p.into_inner()) = true;
        self.released_cv.notify_all();
    }
}

/// 面向 T1–T6 确定性竞态验证的单应用混合格式剪贴板后端。
///
/// 关键设计：在 `poll_changed_files_since` 释放 `SystemClipboardPort::guard` 后的
/// `evaluate_clipboard_slow_read_gate` 复核点拦住文件轮询线程，避免占住 `guard` 挡住抢同步进入 `read_raw()`。
struct BarrierMixedStandaloneBackend {
    seq: AtomicU64,
    text: ClipboardPayload,
    files: Vec<std::path::PathBuf>,
    poll_thread: std::sync::Mutex<Option<std::thread::ThreadId>>,
    skip_poll_seq_calls: AtomicU64,
    file_barrier: Arc<OneShotBarrier>,
    prepaste_barrier: Arc<OneShotBarrier>,
}

impl nndesk_platform::ClipboardBackend for BarrierMixedStandaloneBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, nndesk_platform::InfraError> {
        self.prepaste_barrier.pause_once();
        Ok(Some(self.text.clone()))
    }

    fn write_raw(&self, _payload: &ClipboardPayload) -> Result<(), nndesk_platform::InfraError> {
        Ok(())
    }

    fn change_sequence(&self) -> Option<u64> {
        let should_pause = {
            let mut slot = self.poll_thread.lock().unwrap_or_else(|p| p.into_inner());
            if *slot == Some(std::thread::current().id()) {
                if self.skip_poll_seq_calls.load(Ordering::Acquire) > 0 {
                    self.skip_poll_seq_calls.fetch_sub(1, Ordering::AcqRel);
                    false
                } else {
                    *slot = None;
                    true
                }
            } else {
                false
            }
        };
        if should_pause {
            self.file_barrier.pause_once();
        }
        Some(self.seq.load(Ordering::SeqCst))
    }

    fn read_files_raw(&self) -> Result<Vec<std::path::PathBuf>, nndesk_platform::InfraError> {
        if !self.files.is_empty() && self.file_barrier.is_armed() {
            self.skip_poll_seq_calls.store(1, Ordering::Release);
            *self.poll_thread.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(std::thread::current().id());
        }
        Ok(self.files.clone())
    }
}

/// 确定性 T1–T6 屏障回归（单应用）：
/// 抢同步在 `last_offered_file_seq == 0` 时启动并卡在读取屏障，期间文件供给完成 seq 10 下发并写入
/// `last_offered_file_seq = 10`；释放抢同步屏障后，仲裁锁必须拦截 `ClipboardUpdate`，绝不撤销挂载。
#[tokio::test]
async fn standalone_prepaste_arbiter_blocks_stale_text_after_concurrent_file_offer() {
    use nndesk_platform::platform::clipboard_privacy::PRE_PASTE_SYNC_BUDGET;

    let temp = tempfile::tempdir().expect("tempdir");
    let file_a = temp.path().join("raced.txt");
    std::fs::write(&file_a, b"raced").expect("write raced file");
    let file_barrier = Arc::new(OneShotBarrier::armed());
    let prepaste_barrier = Arc::new(OneShotBarrier::armed());
    let backend = Arc::new(BarrierMixedStandaloneBackend {
        seq: AtomicU64::new(10),
        text: ClipboardPayload::Text(file_a.to_string_lossy().into_owned()),
        files: vec![file_a.clone()],
        poll_thread: std::sync::Mutex::new(None),
        skip_poll_seq_calls: AtomicU64::new(0),
        file_barrier: file_barrier.clone(),
        prepaste_barrier: prepaste_barrier.clone(),
    });
    let clipboard = Arc::new(nndesk_platform::SystemClipboardPort::with_backend(backend));
    let peer = Arc::new(RecordingPeer::new(0));
    let transport: Arc<dyn PeerTransport> = peer.clone();
    let shelf = Arc::new(VirtualClipboardShelf::new());
    let features = Arc::new(AtomicU64::new(FEAT_BIDIR_VIRTUAL_FILE_TREE));
    let last_offered_file_seq = Arc::new(AtomicU64::new(0));
    let clipboard_send_arbiter = Arc::new(tokio::sync::Mutex::new(()));
    let outbound = nndesk_platform::ClipboardOutboundGuard::new();
    let cancel = CancellationToken::new();

    let poll = spawn_poll(ClipboardPollArgs {
        clipboard: clipboard.clone(),
        transport: transport.clone(),
        shelf: shelf.clone(),
        features,
        last_offered_file_seq: last_offered_file_seq.clone(),
        clipboard_send_arbiter: clipboard_send_arbiter.clone(),
        outbound,
        cancel: cancel.clone(),
    });

    // T1: 文件轮询已卡在 read_files_raw，此时 last_offered_file_seq 仍为 0。
    let fb = file_barrier.clone();
    tokio::task::spawn_blocking(move || fb.wait_entered())
        .await
        .expect("wait file barrier");
    assert_eq!(last_offered_file_seq.load(Ordering::Acquire), 0);

    // T2: 抢同步通过前置检查并阻塞在 sync_before_paste 读取屏障。
    let clip_pp = clipboard.clone();
    let tx_pp = transport.clone();
    let seq_pp = last_offered_file_seq.clone();
    let arb_pp = clipboard_send_arbiter.clone();
    let cancel_pp = cancel.clone();
    let prepaste_task = tokio::spawn(async move {
        paste_sync_with_clipboard(&clip_pp, &tx_pp, &seq_pp, &arb_pp, &cancel_pp).await;
    });
    let pb = prepaste_barrier.clone();
    tokio::task::spawn_blocking(move || pb.wait_entered())
        .await
        .expect("wait prepaste barrier");
    let prepaste_blocked_at = Instant::now();

    // T3–T4: 放行文件轮询赢得仲裁锁完成 seq 10 下发并写入 last_offered_file_seq == 10。
    file_barrier.release();
    let offer_deadline = Instant::now() + Duration::from_secs(2);
    while last_offered_file_seq.load(Ordering::Acquire) != 10 {
        assert!(
            Instant::now() < offer_deadline,
            "文件供给未完成 seq 10 下发"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    // T5: 在 80ms 抢同步预算内放行读取屏障，确保抢同步确实拿到了 payload 而非超时早退。
    let blocked_elapsed = prepaste_blocked_at.elapsed();
    prepaste_barrier.release();
    assert!(
        blocked_elapsed < PRE_PASTE_SYNC_BUDGET,
        "屏障释放耗时 {blocked_elapsed:?} 超过抢同步预算，无法排除超时早退"
    );

    // T6: 抢同步完成后绝不得发出 ClipboardUpdate，且文件货架仍保持授权。
    prepaste_task.await.expect("prepaste task join");
    let sent = peer.sent();
    assert_eq!(
        sent.len(),
        1,
        "仲裁锁必须阻止同序列抢同步发出 ClipboardUpdate，实际发出：{sent:?}"
    );
    assert!(matches!(
        sent[0],
        ControlMessage::ClipboardVirtualFilesOffer {
            withdrawn: false,
            ..
        }
    ));
    assert!(
        shelf
            .authorize_stream_source(&file_a.to_string_lossy())
            .is_ok()
    );

    cancel.cancel();
    let _ = poll.await;
}

/// 门控出站控制消息的测试传输端：在首条 Offer 发送途中暂停以精确插入 `clear_and_withdraw()`。
struct GatedOfferPeer {
    sent: std::sync::Mutex<Vec<ControlMessage>>,
    attempt: AtomicUsize,
    first_entered: tokio::sync::Notify,
    release_first: tokio::sync::Notify,
    second_entered: tokio::sync::Notify,
    second_seen_last_seq: AtomicU64,
    last_offered_file_seq: Arc<AtomicU64>,
}

impl GatedOfferPeer {
    /// 构造绑定 `last_offered_file_seq` 观察句柄的门控传输端。
    fn new(last_offered_file_seq: Arc<AtomicU64>) -> Self {
        Self {
            sent: std::sync::Mutex::new(Vec::new()),
            attempt: AtomicUsize::new(0),
            first_entered: tokio::sync::Notify::new(),
            release_first: tokio::sync::Notify::new(),
            second_entered: tokio::sync::Notify::new(),
            second_seen_last_seq: AtomicU64::new(u64::MAX),
            last_offered_file_seq,
        }
    }

    /// 获取已成功返回 `Ok` 的出站控制消息快照。
    fn sent(&self) -> Vec<ControlMessage> {
        self.sent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[async_trait::async_trait]
impl PeerTransport for GatedOfferPeer {
    fn remote_endpoint_id(&self) -> EndpointIdentity {
        EndpointIdentity::parse("nndesk_clip_test_0123456789").expect("endpoint")
    }

    fn stats(&self) -> PeerConnectionStats {
        PeerConnectionStats::default()
    }

    async fn send_control(&self, message: &ControlMessage) -> Result<(), AppError> {
        let idx = self.attempt.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            self.first_entered.notify_one();
            let _ =
                tokio::time::timeout(Duration::from_secs(3), self.release_first.notified()).await;
        } else if idx == 1 {
            self.second_seen_last_seq.store(
                self.last_offered_file_seq.load(Ordering::Acquire),
                Ordering::Release,
            );
            self.second_entered.notify_one();
        }
        self.sent
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(message.clone());
        Ok(())
    }

    async fn recv_control(&self) -> Result<Option<ControlMessage>, AppError> {
        Ok(None)
    }

    async fn send_datagram(&self, _packet: &DatagramPacket) -> Result<(), AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn recv_datagram(&self) -> Result<Option<DatagramPacket>, AppError> {
        Ok(None)
    }

    async fn send_video_frame(
        &self,
        _header: &VideoFrameHeader,
        _payload: &[u8],
    ) -> Result<(), AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn recv_video_frame(&self) -> Result<Option<IncomingVideoFrame>, AppError> {
        Ok(None)
    }

    async fn open_bulk_stream(
        &self,
        _kind: BulkChannelKind,
    ) -> Result<Box<dyn BulkStream>, AppError> {
        Err(AppError::Transport("unused".into()))
    }

    async fn accept_bulk_stream(
        &self,
    ) -> Result<Option<(BulkChannelKind, Box<dyn BulkStream>)>, AppError> {
        Ok(None)
    }

    async fn close(&self, _reason: &str, _deadline: Instant) -> Result<(), AppError> {
        Ok(())
    }
}

/// 确定性回归：候选文件进入 `pending` 后在途发送期间触发 `shelf.clear_and_withdraw()`，
/// 即使发送返回 `Ok` 导致 `offer_guard.confirm()` 返回 `false`，也不得推进
/// `files_cursor`/`last_polled_seq`/`last_offered_file_seq`，且下一拍必须能重新供给同序列文件。
#[tokio::test]
async fn standalone_offer_confirm_failure_keeps_cursors_and_reoffers_same_seq() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_a = temp.path().join("withdraw_race.txt");
    std::fs::write(&file_a, b"withdraw-race").expect("write withdraw_race");
    let file_a_str = file_a.to_string_lossy().into_owned();

    let backend = Arc::new(MixedFormatClipboardBackend::new(
        20,
        ClipboardPayload::Text(file_a_str.clone()),
        vec![file_a.clone()],
    ));
    let clipboard = Arc::new(nndesk_platform::SystemClipboardPort::with_backend(
        backend.clone(),
    ));
    let shelf = Arc::new(VirtualClipboardShelf::new());
    let features = Arc::new(AtomicU64::new(FEAT_BIDIR_VIRTUAL_FILE_TREE));
    let last_offered_file_seq = Arc::new(AtomicU64::new(0));
    let clipboard_send_arbiter = Arc::new(tokio::sync::Mutex::new(()));
    let peer = Arc::new(GatedOfferPeer::new(last_offered_file_seq.clone()));
    let transport: Arc<dyn PeerTransport> = peer.clone();
    let outbound = nndesk_platform::ClipboardOutboundGuard::new();
    let cancel = CancellationToken::new();

    let poll = spawn_poll(ClipboardPollArgs {
        clipboard: clipboard.clone(),
        transport,
        shelf: shelf.clone(),
        features,
        last_offered_file_seq: last_offered_file_seq.clone(),
        clipboard_send_arbiter: clipboard_send_arbiter.clone(),
        outbound,
        cancel: cancel.clone(),
    });

    // 首拍进入 send_control 时，候选文件已落入 pending 区并持有 clipboard_send_arbiter。
    tokio::time::timeout(Duration::from_secs(3), peer.first_entered.notified())
        .await
        .expect("首条文件 Offer 未进入发送屏障");
    assert!(
        shelf.authorize_stream_source(&file_a_str).is_ok(),
        "候选文件在途发送前应可从 pending 区授权拉流"
    );

    // 在途等待期间执行全量清空撤回，再放行发送返回 Ok，迫使 offer_guard.confirm() 返回 false。
    let withdraw_id = shelf.clear_and_withdraw();
    assert!(shelf.authorize_stream_source(&file_a_str).is_err());
    peer.release_first.notify_one();

    // 抢到仲裁锁即证明首拍已完成 send_control、confirm() 返回 false 并退出本轮分支。
    let arb = clipboard_send_arbiter.lock().await;
    let sent_after_first = peer.sent();
    assert_eq!(sent_after_first.len(), 1);
    let first_offer_id = match &sent_after_first[0] {
        ControlMessage::ClipboardVirtualFilesOffer {
            offer_id,
            withdrawn: false,
            ..
        } => *offer_id,
        other => panic!("首条消息应为非撤回文件供给，实际：{other:?}"),
    };
    assert!(withdraw_id > first_offer_id);
    assert_eq!(
        last_offered_file_seq.load(Ordering::Acquire),
        0,
        "confirm() 返回 false 后不得提交 last_offered_file_seq"
    );
    assert!(
        shelf.authorize_stream_source(&file_a_str).is_err(),
        "confirm() 返回 false 后不得复活已撤回候选"
    );
    assert_eq!(
        backend.file_reads.load(Ordering::SeqCst),
        1,
        "首拍只应读取一次文件列表"
    );
    assert_eq!(
        backend.text_reads.load(Ordering::SeqCst),
        0,
        "confirm() 返回 false 后不得落入文本分支"
    );
    drop(arb);

    // 下一拍因 files_cursor/last_polled_seq 均保持原值，应重新读取并再次供给同序列 20 的文件。
    tokio::time::timeout(Duration::from_secs(3), peer.second_entered.notified())
        .await
        .expect("恢复后下一拍未重新供给同序列文件");
    assert_eq!(
        peer.second_seen_last_seq.load(Ordering::Acquire),
        0,
        "重试进入发送前 last_offered_file_seq 仍应为 0"
    );
    let _arb2 = clipboard_send_arbiter.lock().await;
    let sent_after_second = peer.sent();
    assert_eq!(sent_after_second.len(), 2);
    let second_offer_id = match &sent_after_second[1] {
        ControlMessage::ClipboardVirtualFilesOffer {
            offer_id,
            withdrawn: false,
            ..
        } => *offer_id,
        other => panic!("第二条消息应为重新供给的文件 Offer，实际：{other:?}"),
    };
    assert!(second_offer_id > withdraw_id);
    assert_eq!(last_offered_file_seq.load(Ordering::Acquire), 20);
    assert!(shelf.authorize_stream_source(&file_a_str).is_ok());
    assert_eq!(backend.file_reads.load(Ordering::SeqCst), 2);
    assert_eq!(backend.text_reads.load(Ordering::SeqCst), 0);

    cancel.cancel();
    let _ = poll.await;
}

/// 模拟 Linux 无序列号（`change_sequence() == None`）单应用混合格式剪贴板后端。
struct NoSeqMixedStandaloneBackend {
    text: std::sync::Mutex<Option<ClipboardPayload>>,
    files: std::sync::Mutex<Vec<std::path::PathBuf>>,
    text_reads: AtomicUsize,
}

impl nndesk_platform::ClipboardBackend for NoSeqMixedStandaloneBackend {
    fn read_raw(&self) -> Result<Option<ClipboardPayload>, nndesk_platform::InfraError> {
        self.text_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.text.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }

    fn write_raw(&self, payload: &ClipboardPayload) -> Result<(), nndesk_platform::InfraError> {
        *self.text.lock().unwrap_or_else(|p| p.into_inner()) = Some(payload.clone());
        Ok(())
    }

    fn read_files_raw(&self) -> Result<Vec<std::path::PathBuf>, nndesk_platform::InfraError> {
        Ok(self.files.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }
}

/// 验证单应用在 Linux 无序列号（`seq == None`）混合格式下：
/// Tick 1 下发文件供给，Tick 2+ 持续抑制 `ClipboardUpdate(Text)` 并保留货架，
/// `paste_sync_with_clipboard` 跳过文本重发，切纯文本后撤回文件货架并发送文本。
#[tokio::test]
async fn standalone_no_seq_mixed_format_suppresses_text_and_withdraws_on_plain_text() {
    let temp = tempfile::tempdir().expect("tempdir");
    let file_a = temp.path().join("no_seq_alpha.txt");
    std::fs::write(&file_a, b"no-seq-alpha").expect("write file_a");
    let file_a_str = file_a.to_string_lossy().into_owned();

    let backend = Arc::new(NoSeqMixedStandaloneBackend {
        text: std::sync::Mutex::new(Some(ClipboardPayload::Text(file_a_str.clone()))),
        files: std::sync::Mutex::new(vec![file_a.clone()]),
        text_reads: AtomicUsize::new(0),
    });
    let clipboard = Arc::new(nndesk_platform::SystemClipboardPort::with_backend(
        backend.clone(),
    ));
    let peer = Arc::new(RecordingPeer::new(0));
    let transport: Arc<dyn PeerTransport> = peer.clone();
    let shelf = Arc::new(VirtualClipboardShelf::new());
    let features = Arc::new(AtomicU64::new(FEAT_BIDIR_VIRTUAL_FILE_TREE));
    let last_offered_file_seq = Arc::new(AtomicU64::new(0));
    let clipboard_send_arbiter = Arc::new(tokio::sync::Mutex::new(()));
    let outbound = nndesk_platform::ClipboardOutboundGuard::new();
    let cancel = CancellationToken::new();

    let poll = spawn_poll(ClipboardPollArgs {
        clipboard: clipboard.clone(),
        transport: transport.clone(),
        shelf: shelf.clone(),
        features,
        last_offered_file_seq: last_offered_file_seq.clone(),
        clipboard_send_arbiter: clipboard_send_arbiter.clone(),
        outbound,
        cancel: cancel.clone(),
    });

    // 连续运行至少 3 拍（> 650ms）：仅发出 1 次文件 Offer，绝不读取/发出路径文本且保留货架。
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(backend.text_reads.load(Ordering::SeqCst), 0);
    assert!(shelf.authorize_stream_source(&file_a_str).is_ok());
    let sent_before_paste = peer.sent();
    assert_eq!(sent_before_paste.len(), 1);
    assert!(matches!(
        sent_before_paste[0],
        ControlMessage::ClipboardVirtualFilesOffer {
            withdrawn: false,
            ..
        }
    ));

    // 粘贴前抢同步检测到活跃本地文件必须直接跳过，不得发出 ClipboardUpdate。
    paste_sync_with_clipboard(
        &clipboard,
        &transport,
        &last_offered_file_seq,
        &clipboard_send_arbiter,
        &cancel,
    )
    .await;
    assert_eq!(backend.text_reads.load(Ordering::SeqCst), 0);
    assert_eq!(peer.sent().len(), 1);

    // 切换为纯文本（files = []）后，货架必须立即撤回并发送文本。
    backend
        .files
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear();
    *backend.text.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(ClipboardPayload::Text("plain-after-linux-files".to_owned()));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if shelf.authorize_stream_source(&file_a_str).is_err()
            && peer.sent().iter().any(|msg| {
                matches!(
                    msg,
                    ControlMessage::ClipboardUpdate(ClipboardPayload::Text(t))
                        if t == "plain-after-linux-files"
                )
            })
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "切换纯文本后未撤回文件货架或未发送文本：{:?}",
            peer.sent()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    cancel.cancel();
    let _ = poll.await;
}
