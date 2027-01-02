//! 主控端「使用安全中转连接」（`SetForceRelay`）目标寻址纯决策模块（零 UI / 零平台依赖）。
//!
//! 设计原因：目标票据未携带 `relay_url` 时必须确定性回退至本机活跃 Home Relay，
//! 两者均不可用时返回明确的中文不可用原因，避免 UI 显示已开启而底层仍直连。
//!
//! @author kongweiguang

use std::sync::Arc;

use nndesk_application::ports::transport::PeerAddress;
use nndesk_domain::TransportPathKind;

/// 读取本机 Endpoint 当前活跃 Home Relay URL 的回调（由组合根注入，单测可替换）。
pub type HomeRelayProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// 强制中转寻址决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForceRelayResolution {
    /// 未开启强制中转：目标地址保持原样（直连优先）。
    NotRequested,
    /// 使用目标票据自带的中继地址。
    TargetRelay(String),
    /// 目标未携带中继，回退本机活跃 Home Relay。
    LocalHomeRelay(String),
    /// 目标与本机都没有可用中继：无法强制中转。
    Unavailable,
}

impl ForceRelayResolution {
    /// 是否已经确定一条可用的中继路径。
    pub const fn has_relay(&self) -> bool {
        matches!(self, Self::TargetRelay(_) | Self::LocalHomeRelay(_))
    }
}

/// 不可用时展示给用户的中文原因（不暴露底层错误码）。
pub const FORCE_RELAY_UNAVAILABLE_REASON: &str =
    "本机尚未连上中继服务器，暂时无法切换安全中转；请检查「设置 → 网络」中继策略后重试";

/// 把可能为空白的 URL 规整为 `None`，避免空字符串被当作有效中继。
fn normalize_relay(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

/// 仅做判定、不修改目标：返回本次强制中转应使用的中继来源。
pub fn resolve_force_relay(
    force: bool,
    target_relay: Option<&str>,
    local_home_relay: Option<&str>,
) -> ForceRelayResolution {
    if !force {
        return ForceRelayResolution::NotRequested;
    }
    if let Some(url) = normalize_relay(target_relay) {
        return ForceRelayResolution::TargetRelay(url);
    }
    match normalize_relay(local_home_relay) {
        Some(url) => ForceRelayResolution::LocalHomeRelay(url),
        None => ForceRelayResolution::Unavailable,
    }
}

/// 按决策改写建链目标：确定中继后清空直连地址并补齐 `relay_url`，从寻址层阻止打洞切回直连；
/// 不可用时保持目标原样（会话仍可直连建立，由调用方向用户提示）。
pub fn apply_force_relay_to_target(
    target: &mut PeerAddress,
    force: bool,
    local_home_relay: Option<&str>,
) -> ForceRelayResolution {
    let resolution = resolve_force_relay(force, target.relay_url.as_deref(), local_home_relay);
    match &resolution {
        ForceRelayResolution::TargetRelay(url) | ForceRelayResolution::LocalHomeRelay(url) => {
            target.relay_url = Some(url.clone());
            target.direct_addrs.clear();
        }
        ForceRelayResolution::NotRequested | ForceRelayResolution::Unavailable => {}
    }
    resolution
}

/// 中继路径本身不能证明原生升级被禁用，必须依据成功拨号的约束决定是否重绑。
pub fn force_relay_requires_rebind(
    enabled: bool,
    dial_forced: bool,
    path: TransportPathKind,
) -> bool {
    if enabled {
        !dial_forced
    } else {
        path == TransportPathKind::Relay
    }
}
