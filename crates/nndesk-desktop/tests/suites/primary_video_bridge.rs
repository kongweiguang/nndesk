//! 桌面端单会话主屏视频桥接泵（`run_primary_video_bridge_loop`）热切换、恢复与取消回归测试。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crossbeam_channel::bounded;
use nndesk_application::ports::media::EncodedFrame;
use nndesk_protocol::VideoFrameHeader;
use tokio_util::sync::CancellationToken;

use super::run_primary_video_bridge_loop;

/// 构造可辨识帧序号与载荷的测试编码帧。
fn sample_frame(frame_seq: u64, payload_tag: u8) -> EncodedFrame {
    EncodedFrame {
        header: VideoFrameHeader {
            frame_seq,
            capture_timestamp_us: frame_seq * 16_000,
            display_id: 0,
            codec: 1,
            flags: 0,
            payload_len: 1,
            encode_time_us: 100,
        },
        payload: vec![payload_tag],
    }
}

/// 在有界超时内等待观测到指定 `(frame_seq, runner_generation)` 记录。
fn wait_for_frame(
    received: &Arc<Mutex<Vec<(u64, u64)>>>,
    expected: (u64, u64),
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let observed = Arc::clone(received);
    std::thread::spawn(move || {
        while Instant::now() < deadline {
            if observed
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&expected)
            {
                let _ = done_tx.send(());
                return;
            }
            std::thread::yield_now();
        }
    });
    done_rx
        .recv_timeout(timeout + Duration::from_millis(50))
        .is_ok()
}

/// 热切换竞态：先将槽位推进到 `(rx2, gen=2)` 再关闭旧 `tx1`，桥接线程不得退出并应继续转发新代次帧。
#[test]
fn primary_video_bridge_survives_hot_swap_disconnect() {
    let (tx1, rx1) = bounded(4);
    let (tx2, rx2) = bounded(4);
    let slot = Arc::new(Mutex::new((rx1, 1_u64)));
    let cancel = CancellationToken::new();
    let received = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));

    let slot_bg = Arc::clone(&slot);
    let cancel_bg = cancel.clone();
    let recv_bg = Arc::clone(&received);
    let bridge = std::thread::spawn(move || {
        run_primary_video_bridge_loop(slot_bg, cancel_bg, |frame, runner_gen| {
            recv_bg
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((frame.header.frame_seq, runner_gen));
            Ok(())
        });
    });

    tx1.send(sample_frame(1, 0x01)).expect("send gen1 frame");
    assert!(wait_for_frame(&received, (1, 1), Duration::from_secs(1)));

    // 先推进槽位代次再释放旧发送端，模拟 rebuild 热切换顺序。
    *slot.lock().unwrap_or_else(|p| p.into_inner()) = (rx2, 2);
    drop(tx1);

    tx2.send(sample_frame(2, 0x02)).expect("send gen2 frame");
    assert!(
        wait_for_frame(&received, (2, 2), Duration::from_secs(1)),
        "热切换关闭旧通道后桥接泵必须继续转发新代次帧"
    );

    cancel.cancel();
    bridge.join().expect("bridge thread should join cleanly");
}

/// 恢复竞态：旧 `tx1` 先断连而槽位尚未推进（模拟编码器崩溃等待恢复监控），桥接泵须存活并在 `(rx2, gen=2)` 安装后继续转发。
#[test]
fn primary_video_bridge_waits_for_recovery_runner_after_disconnect() {
    let (tx1, rx1) = bounded(4);
    let (tx2, rx2) = bounded(4);
    let slot = Arc::new(Mutex::new((rx1, 1_u64)));
    let cancel = CancellationToken::new();
    let received = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));

    let slot_bg = Arc::clone(&slot);
    let cancel_bg = cancel.clone();
    let recv_bg = Arc::clone(&received);
    let bridge = std::thread::spawn(move || {
        run_primary_video_bridge_loop(slot_bg, cancel_bg, |frame, runner_gen| {
            recv_bg
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((frame.header.frame_seq, runner_gen));
            Ok(())
        });
    });

    tx1.send(sample_frame(10, 0x10)).expect("send gen1 frame");
    assert!(wait_for_frame(&received, (10, 1), Duration::from_secs(1)));

    // 先断开旧通道，暂不替换槽位，使桥接线程实际进入 Disconnected 同代次等待分支。
    drop(tx1);
    assert!(
        !bridge.is_finished(),
        "同代次旧通道断开后桥接线程绝不能提前退出"
    );

    *slot.lock().unwrap_or_else(|p| p.into_inner()) = (rx2, 2);
    tx2.send(sample_frame(20, 0x20)).expect("send gen2 frame");
    assert!(
        wait_for_frame(&received, (20, 2), Duration::from_secs(1)),
        "恢复监控安装新运行器后桥接泵必须自动接管并转发帧"
    );

    cancel.cancel();
    bridge.join().expect("bridge thread should join cleanly");
}

/// 取消退出：即使当前通道处于同代次断开等待状态，`cancel()` 也必须在 `< 1s` 内干净结束桥接线程。
#[test]
fn primary_video_bridge_exits_promptly_on_cancel_while_disconnected() {
    let (tx1, rx1) = bounded::<EncodedFrame>(4);
    let slot = Arc::new(Mutex::new((rx1, 1_u64)));
    let cancel = CancellationToken::new();
    drop(tx1);

    let cancel_bg = cancel.clone();
    let bridge = std::thread::spawn(move || {
        run_primary_video_bridge_loop(slot, cancel_bg, |_frame, _runner_gen| Ok(()));
    });

    let started = Instant::now();
    cancel.cancel();
    bridge.join().expect("bridge thread should exit on cancel");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "取消令牌触发后桥接线程应在 1s 内退出，实际 {:?}",
        started.elapsed()
    );
}

/// 用零容量通道把旧帧固定在接收中途，换代或取消后再交付，避免依赖线程调度时序。
fn pending_frame_during_transition(replace: bool) -> Vec<(u64, u64)> {
    let (old_tx, old_rx) = bounded(0);
    let (new_tx, new_rx) = bounded(1);
    let slot = Arc::new(Mutex::new((old_rx, 1)));
    let cancel = CancellationToken::new();
    let _cancel_on_exit = cancel.clone().drop_guard();
    let (observed_tx, observed_rx) = std::sync::mpsc::channel();
    let worker_slot = Arc::clone(&slot);
    let worker_cancel = cancel.clone();
    let bridge = std::thread::spawn(move || {
        run_primary_video_bridge_loop(worker_slot, worker_cancel.clone(), |frame, gen_id| {
            observed_tx.send((frame.header.frame_seq, gen_id)).unwrap();
            if gen_id == 2 {
                worker_cancel.cancel();
            }
            Ok(())
        });
    });
    let mut select = crossbeam_channel::Select::new();
    select.send(&old_tx);
    let pending = select
        .select_timeout(Duration::from_secs(2))
        .expect("桥接泵未接收");
    if replace {
        *slot.lock().unwrap() = (new_rx, 2);
        new_tx.send(sample_frame(20, 2)).unwrap();
    } else {
        cancel.cancel();
    }
    pending.send(&old_tx, sample_frame(10, 1)).unwrap();
    let mut observed = Vec::new();
    loop {
        match observed_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(frame) => observed.push(frame),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("桥接泵未及时退出"),
        }
    }
    bridge.join().unwrap();
    observed
}

/// 取消已发生，不能再把等待接收期间排队的旧帧交给发送端。
#[test]
fn primary_video_bridge_discards_inflight_frame_after_cancel() {
    assert!(pending_frame_during_transition(false).is_empty());
}

/// 新槽接管后才返回的旧帧不能再调用发送函数，新槽的首帧仍要正常传递。
#[test]
fn primary_video_bridge_discards_inflight_frame_after_replacement() {
    assert_eq!(pending_frame_during_transition(true), vec![(20, 2)]);
}
