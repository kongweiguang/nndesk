//! `nndesk-transport` 统一集成测试二进制入口（P7：全部集成测试收敛为 1 个二进制）。
//! @author kongweiguang

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

struct ThreadCountingAllocator;

thread_local! {
    static TRACK_ALLOCS: Cell<bool> = const { Cell::new(false) };
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

unsafe impl GlobalAlloc for ThreadCountingAllocator {
    /// 仅在当前测试线程显式开启追踪时计数，避免并行测试线程互相污染。
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACK_ALLOCS.try_with(Cell::get).unwrap_or(false) {
            let _ = ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
            let _ = ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(layout.size())));
        }
        unsafe { System.alloc(layout) }
    }

    /// 对等转交系统释放器。
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: ThreadCountingAllocator = ThreadCountingAllocator;

pub(crate) fn reset_thread_alloc_stats() {
    ALLOC_COUNT.with(|c| c.set(0));
    ALLOC_BYTES.with(|b| b.set(0));
}

pub(crate) fn set_thread_alloc_tracking(enabled: bool) {
    TRACK_ALLOCS.with(|t| t.set(enabled));
}

pub(crate) fn take_thread_alloc_stats() -> (usize, usize) {
    (ALLOC_COUNT.with(Cell::get), ALLOC_BYTES.with(Cell::get))
}

mod abr;
mod abr_awdl_and_draining_gop;
mod anti_tun_and_stun_topology;
mod background_idle_stall;
mod congestion_drop;
mod control_forward_compat_and_force_relay;
mod custom_relay_routing;
mod idle_deadlock_and_idr_recovery;
mod iroh_loopback;
mod link_diag_executor;
mod mdns_interface_selection;
mod multi_display_gop_isolation;
mod nat_traversal_v2;
mod nat_traversal_v3;
mod oob_punch_and_sidecar;
mod p2p_sidecar_hot_swap;
mod qos_isolation;
mod relay_pacing_shaped_link;
mod relay_policy;
mod standalone_alpn;
mod still_refinement_transport;
mod stun_resilience_and_stride;
mod support;
mod telemetry_addrs;
mod udp_socket_resilience;
mod upgrade_environment;
mod upgrade_retry_budget;
mod v2_regressions;
#[cfg(feature = "webrtc-host")]
mod webrtc_host_bridge;
#[cfg(windows)]
mod windows_mta_bind;
mod zero_alloc_hotpath;
