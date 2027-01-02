//! 无头被控端光标发布器与主屏编码帧零拷贝直连桥接（`session_pumps_media` 子模块）。
//!
//! @author kongweiguang

use std::{sync::Arc, time::Duration};

use nndesk_application::AppError;
use nndesk_media::HostMediaRunner;
use nndesk_transport::IrohPeerTransport;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{
    host_ext_handlers::WebRtcSessionSlot,
    session_pumps::{
        session_cursor::{CursorPublisher, CursorTransport},
        subordinate::SubordinateDisplayMap,
    },
};

/// 启动无头会话唯一的光标 FIFO 消费者，与桌面宿主共用有界确认语义。
pub(in crate::session_pumps) fn spawn_cursor_publisher(
    peer: Arc<IrohPeerTransport>,
    slot: WebRtcSessionSlot,
    cancel: CancellationToken,
) -> (CursorPublisher, JoinHandle<()>) {
    let transport: CursorTransport = Arc::new(move |message| {
        let peer = Arc::clone(&peer);
        let slot = slot.clone();
        Box::pin(async move { slot.send_control_prefer_p2p(&peer, &message).await.is_ok() })
    });
    CursorPublisher::spawn(transport, 64, cancel)
}

/// 无头被控端主屏编码帧桥接核心循环；通过接收闭包解耦具体通道类型，
/// 以便确定性验证 `recv_timeout` 等待期间取消后立即丢弃在途尾帧。
pub(super) fn run_headless_primary_video_bridge_loop<R, F>(
    mut recv_next: R,
    video_cancel: CancellationToken,
    mut send_frame: F,
) where
    R: FnMut(
        Duration,
    ) -> Result<
        nndesk_application::ports::media::EncodedFrame,
        std::sync::mpsc::RecvTimeoutError,
    >,
    F: FnMut(nndesk_application::ports::media::EncodedFrame) -> Result<(), AppError>,
{
    while !video_cancel.is_cancelled() {
        match recv_next(Duration::from_millis(25)) {
            Ok(frame) => {
                // `recv_timeout` 阻塞等待期间可能已触发取消，送出前必须立即复查避免发出陈旧尾帧。
                if video_cancel.is_cancelled() {
                    break;
                }
                if let Err(err) = send_frame(frame) {
                    debug!("无头被控端视频发送流结束：{err}");
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// 为单个 `HostMediaRunner` 挂载零拷贝直连视频入队任务；光标由共享邮箱泵驱动。
pub(crate) fn spawn_runner_bridges(
    runner: &HostMediaRunner,
    peer: Arc<IrohPeerTransport>,
    subordinate_runners: SubordinateDisplayMap,
    bridge_cancel: CancellationToken,
    runner_generation: u64,
) -> JoinHandle<()> {
    let encoded_rx = runner.encoded_receiver().clone();
    let video_cancel = bridge_cancel.clone();
    tokio::task::spawn_blocking(move || {
        run_headless_primary_video_bridge_loop(
            |timeout| {
                encoded_rx.recv_timeout(timeout).map_err(|err| {
                    if err.is_timeout() {
                        std::sync::mpsc::RecvTimeoutError::Timeout
                    } else {
                        std::sync::mpsc::RecvTimeoutError::Disconnected
                    }
                })
            },
            video_cancel,
            |frame| {
                subordinate_runners.send_sequenced_video_frame_owned(
                    &peer,
                    frame.header,
                    frame.payload,
                    runner_generation,
                )
            },
        );
    })
}
