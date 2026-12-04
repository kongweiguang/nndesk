//! Plane 2 视频 GoP 保序发送与接收平面聚合门面（具体实现按职责拆分至 `video_sender` 与 `video_receiver`）。
//!
//! @author kongweiguang

pub use crate::video_receiver::{
    IncomingVideoQueue, VideoGopStreamOutcome, VideoRecvEvent, is_read_exact_stream_reset,
    read_video_gop_stream, run_video_receiver,
};
pub use crate::video_sender::{
    IDR_CALLBACK_THROTTLE, IDR_STALL_REMINDER_INTERVAL, IdrNeededCallback, SenderIdrDemandState,
    VIDEO_RESET_ERROR_CODE, VideoWriteGuard, VideoWriteOutcome, execute_guarded_video_write,
    in_flight_budget_for_link, run_video_sender,
};
