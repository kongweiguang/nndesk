//! 用真实 SCTP 通道核对浏览器和宿主的升级与终止条件。@author kongweiguang

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use nndesk_protocol::{ControlMessage, WebRtcSignalKind};
use nndesk_transport::{
    WebRtcHostBridge, WebRtcHostBridgeConfig, WebRtcInboundEvent, add_standard_offer_channels,
    media_pr_sctp_channel_config,
};
use str0m::{
    Candidate, Event, Input, Output, Rtc,
    change::SdpAnswer,
    net::{Protocol, Receive},
};
use tokio::{net::UdpSocket, sync::mpsc};

use super::webrtc_fixtures::expect_fallback;
use nndesk_protocol::WEBRTC_DC_CTRL;
use nndesk_transport::ordered_reliable_channel_config;

/// 仅改变浏览器创建的通道集合，复用真实 UDP、SDP 与宿主事件循环。
async fn negotiate(
    with_bulk: bool,
) -> (
    WebRtcHostBridge,
    mpsc::Receiver<ControlMessage>,
    mpsc::Receiver<WebRtcInboundEvent>,
    tokio::task::JoinHandle<()>,
) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(address, "udp").unwrap());
    let mut change = rtc.sdp_api();
    if with_bulk {
        add_standard_offer_channels(&mut change);
    } else {
        change.add_channel_with_config(ordered_reliable_channel_config(WEBRTC_DC_CTRL));
        change.add_channel_with_config(media_pr_sctp_channel_config());
    }
    let (offer, pending) = change.apply().unwrap();
    let (signals, mut signal_rx) = mpsc::channel(8);
    let (events, event_rx) = mpsc::channel(8);
    let (bridge, answer) = WebRtcHostBridge::accept_offer(
        &offer.to_sdp_string(),
        signals,
        events,
        Arc::new(|_| {}),
        WebRtcHostBridgeConfig {
            enable_stun: false,
            soft_fallback_timeout: Duration::from_secs(5),
            hard_negotiation_timeout: Duration::from_secs(3),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        signal_rx.recv().await,
        Some(ControlMessage::WebRtcSignal {
            kind: WebRtcSignalKind::Answer,
            ..
        })
    ));
    rtc.sdp_api()
        .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
        .unwrap();
    let (opened, mut open_rx) = mpsc::unbounded_channel();
    let driver = tokio::spawn(async move {
        let mut buf = [0; 2048];
        loop {
            match rtc.poll_output().unwrap() {
                Output::Transmit(tx) => {
                    if tx.destination.ip() == address.ip() {
                        socket.send_to(&tx.contents, tx.destination).await.unwrap();
                    }
                }
                Output::Event(Event::ChannelOpen(_, label)) => {
                    let _ = opened.send(label);
                }
                Output::Event(_) => (),
                Output::Timeout(deadline) => tokio::select! {
                    packet = socket.recv_from(&mut buf) => {
                        let (len, source) = packet.unwrap();
                        let recv = Receive::new(Protocol::Udp, source, address, &buf[..len]).unwrap();
                        rtc.handle_input(Input::Receive(Instant::now(), recv)).unwrap();
                    }
                    _ = tokio::time::sleep_until(deadline.into()) => rtc.handle_input(Input::Timeout(Instant::now())).unwrap(),
                },
            }
        }
    });
    let mut labels = std::collections::HashSet::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while labels.len() < if with_bulk { 3 } else { 2 } {
            labels.insert(open_rx.recv().await.unwrap());
        }
    })
    .await
    .unwrap();
    assert!(labels.contains(WEBRTC_DC_CTRL) && labels.contains(nndesk_protocol::WEBRTC_DC_MEDIA));
    (bridge, signal_rx, event_rx, driver)
}

/// 两条真实通道已开，第一条后续信令必须是硬超时，并应关闭信令发送端。
#[tokio::test]
async fn missing_bulk_keeps_hard_deadline_armed() {
    let (bridge, mut signals, _events, driver) = negotiate(false).await;
    assert!(!bridge.is_p2p_upgraded());
    expect_fallback(&mut signals, "hard_timeout").await;
    assert!(signals.recv().await.is_none());
    assert!(!bridge.is_alive());
    driver.abort();
}

/// 单线程运行时在填满队列与提交回退之间不会调度消费者，精确覆盖满载竞态。
#[tokio::test]
async fn hard_fallback_preempts_full_reliable_queue() {
    let (bridge, mut signals, mut events, driver) = negotiate(true).await;
    assert!(matches!(
        signals.recv().await,
        Some(ControlMessage::WebRtcSignal {
            kind: WebRtcSignalKind::UpgradeReady,
            ..
        })
    ));
    let message = ControlMessage::Ping {
        seq: 1,
        client_ts_us: 0,
    };
    let mut accepted = 0;
    while bridge.try_send_control(&message).unwrap() {
        accepted += 1;
    }
    assert!(accepted > 0 && bridge.is_p2p_upgraded());
    bridge.handle_signal(WebRtcSignalKind::FallbackRelay, "peer_closed");
    tokio::time::timeout(Duration::from_secs(1), async {
        expect_fallback(&mut signals, "peer_closed").await;
        assert!(matches!(events.recv().await, Some(WebRtcInboundEvent::FallbackToRelay { reason }) if reason == "peer_closed"));
        assert!(signals.recv().await.is_none());
    }).await.unwrap();
    assert!(
        !bridge.is_alive()
            && !bridge.is_control_ready()
            && !bridge.is_media_ready()
            && !bridge.is_bulk_ready()
    );
    driver.abort();
}
