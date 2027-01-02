//! 主控端单调时钟基准与抗抖动对钟滤波器（已下沉至零 UI 依赖的 `nndesk-client-runtime`）。
//!
//! @author kongweiguang

pub use nndesk_client_runtime::clock_sync::{
    CLOCK_SYNC_WINDOW_CAP, ClockSyncFilter, EncodeTimingTracker,
    MAX_CLOCK_ESTIMATED_CAPTURE_TO_RX_US, MAX_VALID_PING_RTT_US, MonotonicUnixClock,
    monotonic_unix_us,
};
