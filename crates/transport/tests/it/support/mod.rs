//! 集成测试共享辅助模块。
//! @author kongweiguang

#[allow(dead_code)]
pub mod fixtures;
#[allow(dead_code)]
pub mod nat_sim;
#[allow(dead_code)]
pub mod nat_sim_v3;
#[allow(dead_code)]
pub mod punch_proxy;
#[cfg(feature = "webrtc-host")]
#[allow(dead_code)]
pub mod webrtc_fixtures;
#[cfg(feature = "webrtc-host")]
#[allow(dead_code)]
pub mod webrtc_lifecycle;
