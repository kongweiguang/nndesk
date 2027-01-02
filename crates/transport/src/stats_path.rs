//! 活跃路由路径快照投影、直连 sidecar 路径编号隔离与字节速率换算辅助。
//!
//! @author kongweiguang

use nndesk_application::ports::transport::PeerPathIdentity;
use nndesk_domain::TransportPathKind;

use crate::{
    path_addr::{classify_ip_path_kind, format_display_ip},
    stats::{
        ConnectionPathSnapshot, duration_to_ceil_millis_u32, duration_to_millis_f32,
        inspect_connection_path, inspect_iroh_path, snapshot_for_path_selection,
    },
};

/// 仅从已观测的路径和切换结果选择固定文案，未取得路径时不根据连接对象推断承载状态。
pub(crate) fn p2p_diagnostics(path: TransportPathKind, upgraded: bool) -> String {
    match (path, upgraded) {
        (TransportPathKind::Connecting, _) => "连接中",
        (TransportPathKind::Relay, _) => "中继 · 原生路径",
        (TransportPathKind::DirectLan, false) => "局域网直连 · 原生路径",
        (TransportPathKind::DirectWan, false) => "广域网直连 · 原生路径",
        (TransportPathKind::DirectLan, true) => "局域网直连 · P2P 升级路径",
        (TransportPathKind::DirectWan, true) => "广域网直连 · P2P 升级路径",
    }
    .to_owned()
}

/// 使用高位代次隔离 sidecar 与 Iroh 的路径编号空间。
pub(crate) fn inspect_route(
    conn: &crate::quic_adapter::QuicConn,
    epoch: u64,
) -> ConnectionPathSnapshot {
    match conn {
        crate::quic_adapter::QuicConn::Iroh(primary) => {
            snapshot_for_path_selection(inspect_connection_path(primary), true)
        }
        crate::quic_adapter::QuicConn::Noq(direct) => {
            let path_stats = direct.path_stats(noq::PathId::ZERO);
            let rtt = path_stats
                .as_ref()
                .map(|stats| stats.rtt)
                .unwrap_or_default();
            let remote = direct
                .path(noq::PathId::ZERO)
                .and_then(|path| path.remote_address().ok());
            ConnectionPathSnapshot {
                path_id: Some(noq::PathId::MAX.saturating_sub(epoch as u32)),
                path_kind: remote.map_or(TransportPathKind::Connecting, |addr| {
                    classify_ip_path_kind(addr.ip())
                }),
                rtt,
                rtt_ms: duration_to_ceil_millis_u32(rtt),
                rtt_ms_f32: duration_to_millis_f32(rtt),
                remote_addr: remote.map(|addr| format_display_ip(addr.ip())),
                path_stats,
            }
        }
    }
}

/// 读取当前路由身份时只读取路径快照，不获取统计器锁，也不推进其采样窗口。
pub(crate) fn inspect_active_path_identity(
    conn: &crate::quic_adapter::QuicConn,
    epoch: u64,
) -> PeerPathIdentity {
    let path = match conn {
        crate::quic_adapter::QuicConn::Iroh(primary) => inspect_iroh_path(primary).0,
        crate::quic_adapter::QuicConn::Noq(_) => inspect_route(conn, epoch),
    };
    identity_from_path(epoch, &path)
}

/// 将自定义路径快照投影为应用层身份；不读取或修改任何统计采样状态。
pub(crate) fn identity_from_path(epoch: u64, path: &ConnectionPathSnapshot) -> PeerPathIdentity {
    // `PathId` 公开数字 `Display`，但没有公开数值 getter；通过显示值转换避免依赖其私有布局。
    let path_id = path
        .path_id
        .and_then(|path_id| path_id.to_string().parse::<u64>().ok());
    PeerPathIdentity {
        epoch,
        path_id,
        path_kind: path.path_kind,
    }
}

/// 将统计窗口内传输字节数换算为 kbps，并安全饱和到 `u32::MAX`。
pub(crate) fn bytes_to_kbps(bytes: u64, elapsed_secs: f64) -> u32 {
    if elapsed_secs <= 0.0 || bytes == 0 {
        return 0;
    }
    let kbps = ((bytes as f64) * 8.0 / 1000.0) / elapsed_secs;
    if kbps >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        kbps.round() as u32
    }
}

