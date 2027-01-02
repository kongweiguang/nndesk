//! 无感链路诊断响应路由器（`DiagProbeRouter`）、被控端 `DiagProbeResponse` 构造辅助与五态路径模式映射。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use nndesk_proto::{ControlMessage, MAX_DIAG_PROBE_PAYLOAD_BYTES, xorshift64_payload};
use nndesk_proto::{LinkPathMode, PeerNetEnvSnapshot, TransportPathKind};
use nndesk_session_core::ports::transport::PeerConnectionStats;
use tokio::sync::oneshot;

const HOST_ECHO_SEED_SALT: u64 = 0xD1A6_5EED_CAFE_BABE;

/// 单条 `DiagProbeResponse` 摘要（剥离大块下行字节后的轻量元数据）。
#[derive(Clone, Debug)]
pub struct DiagProbeReply {
    pub probe_id: u64,
    pub client_send_us: u64,
    pub host_env: PeerNetEnvSnapshot,
    pub downlink_bytes: usize,
}

type ProbeReplySender = oneshot::Sender<(Instant, DiagProbeReply)>;
type ProbeWaiterMap = HashMap<u64, ProbeReplySender>;

/// 活跃会话控制泵共享的 `DiagProbeResponse` 路由器：按 `probe_id` 唤醒正在等待的诊断协程。
#[derive(Clone, Default)]
pub struct DiagProbeRouter {
    next_id: Arc<AtomicU64>,
    waiters: Arc<StdMutex<ProbeWaiterMap>>,
}

impl DiagProbeRouter {
    /// 创建空的诊断响应路由器。
    pub fn new() -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            waiters: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    /// 分配单调递增的唯一 `probe_id` 并注册单次响应通道。
    pub fn register(&self) -> (u64, oneshot::Receiver<(Instant, DiagProbeReply)>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, tx);
        (id, rx)
    }

    /// 取消或超时回收指定 `probe_id` 的挂起等待槽。
    pub fn cancel(&self, probe_id: u64) {
        self.waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&probe_id);
    }

    /// 供主控端 Plane 0 接收泵调用：若消息为 `DiagProbeResponse` 则投递给对应等待者并返回 `true`。
    pub fn deliver_control_message(&self, message: &ControlMessage) -> bool {
        let ControlMessage::DiagProbeResponse {
            probe_id,
            client_send_us,
            host_env,
            downlink_payload,
        } = message
        else {
            return false;
        };
        let arrived_at = Instant::now();
        let tx = self
            .waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(probe_id);
        if let Some(sender) = tx {
            let _ = sender.send((
                arrived_at,
                DiagProbeReply {
                    probe_id: *probe_id,
                    client_send_us: *client_send_us,
                    host_env: host_env.clone(),
                    downlink_bytes: downlink_payload.len(),
                },
            ));
        }
        true
    }
}

/// 被控端收到 `ControlMessage::DiagProbeRequest` 时的一键响应构造纯函数：
/// 自动截断 `echo_bytes <= 512 KiB` 并用确定性抗压缩 `xorshift64` 填充下行测速载荷。
pub fn build_diag_probe_response(
    probe_id: u64,
    client_send_us: u64,
    echo_bytes: u32,
    host_env: PeerNetEnvSnapshot,
) -> ControlMessage {
    let clamped = (echo_bytes as usize).min(MAX_DIAG_PROBE_PAYLOAD_BYTES);
    let seed = probe_id ^ client_send_us ^ HOST_ECHO_SEED_SALT;
    let downlink_payload = if clamped == 0 {
        Vec::new()
    } else {
        xorshift64_payload(seed, clamped)
    };
    ControlMessage::DiagProbeResponse {
        probe_id,
        client_send_us,
        host_env,
        downlink_payload,
    }
}

/// 将传输层 `PeerConnectionStats` 精确映射为诊断领域模型的五态 `LinkPathMode`（区分公网 IPv4 与公网 IPv6 直连）。
pub fn classify_link_path_mode(stats: &PeerConnectionStats) -> LinkPathMode {
    match stats.path_kind {
        TransportPathKind::DirectLan => LinkPathMode::Lan,
        TransportPathKind::Relay => LinkPathMode::Relay,
        TransportPathKind::Connecting => LinkPathMode::Unknown,
        TransportPathKind::DirectWan => {
            let is_native_v6 = stats
                .remote_addr
                .as_deref()
                .and_then(|raw| raw.trim().parse::<IpAddr>().ok())
                .is_some_and(|ip| matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none()));
            if is_native_v6 {
                LinkPathMode::DirectIpv6
            } else {
                LinkPathMode::DirectIpv4
            }
        }
    }
}
