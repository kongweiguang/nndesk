//! 路由代次切换回归：队列 epoch 隔离、旧 IDR 废弃、阻塞发送操作即时中断与单一 IDR 回调。@author kongweiguang

use std::{
    future::Future,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use iroh::{
    Endpoint, RelayMode,
    endpoint::{QuicTransportConfig, VarInt, presets},
};
use nndesk_proto::domain::stream::DisplayBudgetAssignment;
use nndesk_proto::{FrameFlags, PROTOCOL_ALPN, VideoFrameHeader, WireVideoCodec};
use nndesk_session_core::ports::transport::TransportEndpoint;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    endpoint::{EndpointConfig, IrohTransportEndpoint},
    multiplexer_sidecar::{MediaRoute, RouteEpochOutcome, run_until_route_epoch},
    quic_adapter::QuicConn,
    ticket_addr::peer_address_to_endpoint_addr,
    video_display_hub::{IdrCallbackSlots, VideoSendHub},
    video_gop_stream::{
        ActiveGopStream, DrainingGopSlot, GopBudgetWaitCtx, GopPacingSample, GopStreamEstimator,
    },
    video_idr_demand::IdrNeededCallback,
    video_queue::{QueuedVideoFrame, VideoFrameBacklog, VideoQueueConfig},
    video_sender::SenderSlotHooks,
    video_sender_recovery::{
        SenderDeferredOutcome, SenderFrameSelection, SenderRecoveryCoordinator,
    },
};
use crate::{
    video_gop_stream::wait_for_gop_send_budget,
    video_sender_budget::reset_active_gop_for_budget_pause,
    video_sender_write::run_video_sender_with_slot,
};

/// 建立一对仅绑定环回的真实 Iroh 连接并保留端点句柄直到测试结束。
async fn loopback_connections() -> (
    IrohTransportEndpoint,
    IrohTransportEndpoint,
    iroh::endpoint::Connection,
    iroh::endpoint::Connection,
) {
    let host_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 host 端点");
    let viewer_ep = IrohTransportEndpoint::bind(EndpointConfig::loopback())
        .await
        .expect("绑定 viewer 端点");
    let host_addr = host_ep.local_peer_address().expect("host 地址");
    let endpoint_addr = peer_address_to_endpoint_addr(&host_addr, true).expect("转换端点地址");
    let host_raw = host_ep.current_endpoint().expect("host 底层端点");
    let viewer_raw = viewer_ep.current_endpoint().expect("viewer 底层端点");
    let accept = tokio::spawn(async move {
        let incoming = host_raw.accept().await.expect("接受入站连接");
        incoming.await.expect("完成入站握手")
    });
    let client = viewer_raw
        .connect(endpoint_addr, PROTOCOL_ALPN)
        .await
        .expect("发起环回连接");
    let server = accept.await.expect("接受任务未崩溃");
    (host_ep, viewer_ep, client, server)
}

/// 建立仅允许一条活跃 Uni-Stream 的真实环回连接，用于确定性地让下一次 `open_uni` 返回 Pending。
async fn loopback_connection_with_single_uni_stream() -> (
    Endpoint,
    Endpoint,
    iroh::endpoint::Connection,
    iroh::endpoint::Connection,
) {
    let transport_config = || {
        QuicTransportConfig::builder()
            .max_concurrent_uni_streams(VarInt::from_u32(1))
            .build()
    };
    let server_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .expect("配置 server 环回地址")
        .alpns(vec![PROTOCOL_ALPN.to_vec()])
        .transport_config(transport_config())
        .bind()
        .await
        .expect("绑定单流 server 端点");
    let client_ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_ip_transports()
        .bind_addr((Ipv4Addr::LOCALHOST, 0))
        .expect("配置 client 环回地址")
        .transport_config(transport_config())
        .bind()
        .await
        .expect("绑定单流 client 端点");
    let server_addr = server_ep.addr();
    let accept = tokio::spawn(async move {
        let incoming = server_ep.accept().await.expect("接受入站连接");
        let connection = incoming.await.expect("完成入站握手");
        (server_ep, connection)
    });
    let client = client_ep
        .connect(server_addr, PROTOCOL_ALPN)
        .await
        .expect("发起单流环回连接");
    let (server_ep, server) = accept.await.expect("接受任务未崩溃");
    (server_ep, client_ep, client, server)
}

/// 构造测试用视频帧。
fn make_sized_frame(seq: u64, keyframe: bool, payload_len: usize, at: Instant) -> QueuedVideoFrame {
    let flags = if keyframe {
        FrameFlags::empty()
            .with(FrameFlags::KEY_FRAME)
            .with(FrameFlags::END_OF_ACCESS_UNIT)
    } else {
        FrameFlags::empty().with(FrameFlags::END_OF_ACCESS_UNIT)
    };
    let payload = Bytes::from(vec![0x33; payload_len]);
    let header = VideoFrameHeader::new(
        seq,
        seq.saturating_mul(16_666),
        0,
        WireVideoCodec::Hevc,
        flags,
        payload.len() as u32,
    );
    QueuedVideoFrame {
        header,
        payload,
        enqueued_at: at,
    }
}

/// 构造默认 128 字节载荷的测试帧。
fn make_frame(seq: u64, keyframe: bool, at: Instant) -> QueuedVideoFrame {
    make_sized_frame(seq, keyframe, 128, at)
}

/// 构造“修复 IDR 已出队、参考链与一次性恢复需求均已清零”的前置状态。
///
/// 设计原因：先由 hub 完成暂停/恢复并真正出队修复 IDR，再断言两项状态清零，
/// 避免后续 reset 断言把 hub 预置的断链误记到 `frame_is_keyframe` 分支上。
fn dequeued_repair_idr_without_demand(
    generation: u64,
    seq: u64,
    now: Instant,
) -> (Arc<StdMutex<VideoFrameBacklog>>, QueuedVideoFrame, bool) {
    assert!(seq > 0, "修复序号必须为正数");
    let mut backlog = VideoFrameBacklog::new(VideoQueueConfig::default());
    assert!(backlog.push(make_frame(seq - 1, true, now), now).is_empty());
    backlog.on_hub_budget_pause(generation);
    backlog.on_hub_budget_resume(generation);
    assert!(backlog.push(make_frame(seq, true, now), now).is_empty());
    let outcome = backlog
        .dequeue_for_sender_if_generation(now, generation)
        .expect("修复 IDR 必须在当前代次出队");
    assert!(outcome.keyframe_repairs_chain);
    let (frame, keepalive) = outcome.frame.expect("已出队修复 IDR");
    let backlog = Arc::new(StdMutex::new(backlog));
    {
        let mut guard = backlog.lock().expect("backlog");
        assert!(!guard.is_reference_chain_broken());
        assert!(!guard.take_drop_idr_demand());
    }
    (backlog, frame, keepalive)
}

/// 构造可原子计数的 IDR 回调，供回归测试精确断言恢复请求次数。
fn counting_callback() -> (IdrNeededCallback, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let callback: IdrNeededCallback = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    });
    (callback, count)
}

/// 构造测试用预算暂停状态，显式指定代次以还原 watch 合并前的真实发布序列。
fn budget_pause_state(generation: u64, paused: bool) -> BudgetPauseState {
    BudgetPauseState { generation, paused }
}

/// 让已经就绪的后续循环迭代充分执行，替代实时 `sleep` 窗口，避免调度延迟波动影响去重断言。
async fn yield_until_quiescent() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

/// 在 Future 首次 poll 返回 Pending 后发出屏障通知，确保测试在切换 epoch 前必定已经进入阻塞路径。
async fn notify_when_pending<F: Future>(entered: Arc<Notify>, future: F) -> F::Output {
    let mut future = Box::pin(future);
    let mut notified = false;
    std::future::poll_fn(move |cx| {
        let poll = future.as_mut().poll(cx);
        if poll.is_pending() && !notified {
            notified = true;
            entered.notify_one();
        }
        poll
    })
    .await
}

mod tests_budget_pause;
mod tests_epoch;
mod tests_generations;
mod tests_interrupts;
