//! 单机本机网络环境预检真值与单端 AI 排障提示词生成器（未建立远端会话时使用）。
//!
//! 设计原因：未连接被控端时不存在「对端 NAT / 对端 IPv6 / 双端路径」，若强行套用双端 `diagnose_link`
//! 会产生「运营商大内网 + 被控端缺少公网 IPv6」或「双方都有公网 IPv6 但被防火墙拦截」等虚假结论；
//! 同时尚未执行 STUN 探测或离线/DNS 受限时，必须诚实区分「待检测 / 未能完成探测 / 真实告警」，绝不伪造绿点或红点。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::domain::{
    diagnostics::{NatTopologyKind, PeerNetEnvSnapshot},
    diagnostics_eval::{DiagHealthLevel, LinkDiagnosis, LinkRootCause},
    diagnostics_rules::{
        AiPromptRole, NNDESK_DIRECT_PROCESS_NAMES, collect_direct_targets, yes_no,
    },
};

/// 单机本机网络预检的真实生命周期状态，供 UI 精确渲染灰点待检 / 黄点提示 / 绿点就绪。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LocalEnvStatus {
    /// 尚未运行公网 STUN 探测且未发现本机 TUN 虚拟网卡（UI 应展示中性灰点「待检测」）。
    #[default]
    Unprobed,
    /// 已尝试探测，但 STUN 未返回结果（离线、内网沙箱、DNS 超时或被 Fake-IP 拦截，非确认的 UDP 封禁）。
    ProbeUnavailable,
    /// 本机具备良好的跨网 P2P 直连条件（锥形 NAT 或已拥有全局单播 IPv6）。
    Ready,
    /// 检出真实可操作的本机优化项（TUN 虚拟网卡、确认的 UDP 出站封禁、或无 IPv6 的对称 NAT4）。
    Advisory,
}

/// 单机本机预检结论值对象（同时携带精确 `LocalEnvStatus` 与兼容三态 `DiagHealthLevel`）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalEnvDiagnosis {
    pub status: LocalEnvStatus,
    pub cause: LinkRootCause,
    pub level: DiagHealthLevel,
    /// 折叠态或胶囊短徽标（如「待检测」「待确认」「直连就绪」「建议优化」「仅中继」）。
    pub badge: &'static str,
    pub headline: String,
    pub detail: String,
    pub suggest_guides: bool,
    /// 推荐默认选中的 AI 提示词角色（本机代理/TUN 优先 `Agent`，路由器/网络环境优先 `Chat`）。
    pub preferred_ai_role: AiPromptRole,
}

impl LocalEnvDiagnosis {
    /// 判断当前是否处于尚未点击探测的初始中性态（UI 据此渲染中性灰点而非成功绿点）。
    pub fn is_unprobed(&self) -> bool {
        self.status == LocalEnvStatus::Unprobed
    }

    /// 投影为通用 `LinkDiagnosis` 结构，便于与会话态共享展示组件的调用方平滑复用。
    pub fn into_link_diagnosis(self) -> LinkDiagnosis {
        LinkDiagnosis {
            cause: self.cause,
            level: self.level,
            headline: self.headline,
            detail: self.detail,
            suggest_guides: self.suggest_guides,
        }
    }
}

/// 评估单机本机网络环境（`probed == false` 表示仅完成零网络静态网卡/代理预检，尚未跑完公网 STUN）。
///
/// 优先级与取舍：
/// 1. 本机活跃 TUN 虚拟网卡在静态预检即可 100% 坐实，无需等待 STUN，立即给出 `Warning` 直连规则指引；
/// 2. `!probed && nat_kind == Unknown` 诚实返回 `Unprobed`（「待检测」），绝不伪造绿点“环境良好”或红点“UDP 封禁”；
/// 3. `probed && nat_kind == Unknown` 返回 `ProbeUnavailable`（`Warning`），区分离线/DNS/Fake-IP 与真实 UDP 封禁；
/// 4. 真实 `UdpBlocked` 仍可通过加密中继远控，等级与会话态一致定为 `Warning` 而非刺眼 `Critical`；
/// 5. 拥有全局 IPv6 或锥形 NAT 时如实判定 `Ready`，绝不拼接任何“被控端/双方”文案。
pub fn diagnose_local_env(env: &PeerNetEnvSnapshot, probed: bool) -> LocalEnvDiagnosis {
    if let Some(tun) = env.tun_interface.as_deref().filter(|_| env.has_tun()) {
        return LocalEnvDiagnosis {
            status: LocalEnvStatus::Advisory,
            cause: LinkRootCause::LocalTunHijack,
            level: DiagHealthLevel::Warning,
            badge: "建议优化",
            headline: "检测到本机代理 TUN 虚拟网卡".to_owned(),
            detail: format!(
                "本机虚拟网卡「{tun}」可能接管 UDP 打洞流量导致远控退回中继。建议复制下方代理直连规则，为 NNDesk 进程与 STUN 域名放行 DIRECT。"
            ),
            suggest_guides: true,
            preferred_ai_role: AiPromptRole::Agent,
        };
    }

    match env.nat_kind {
        NatTopologyKind::Unknown if !probed => {
            let detail = if env.proxy_detected {
                "已检测到本机开启系统代理（无 TUN 虚拟网卡）；点击「无感诊断」实测本机 NAT 类型与公网 IPv6 直连条件。"
            } else {
                "点击「无感诊断」实测本机 NAT 类型、公网 IPv6 与代理直连条件（全程无感，不中断现有连接）。"
            };
            LocalEnvDiagnosis {
                status: LocalEnvStatus::Unprobed,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Good,
                badge: "待检测",
                headline: "尚未检测本机 NAT 与公网环境".to_owned(),
                detail: detail.to_owned(),
                suggest_guides: env.proxy_detected,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
        NatTopologyKind::Unknown => {
            let (headline, detail) = if env.has_global_ipv6 {
                (
                    "未能完成 STUN 探测（已具备公网 IPv6）",
                    "本机已获取公网 IPv6，但公共 STUN 域名解析或探测未响应（可能受 DNS、代理 Fake-IP 或网络隔离影响）；若开启了代理，建议复制直连规则放行 STUN 域名。",
                )
            } else {
                (
                    "暂时无法探测公网 NAT 类型",
                    "公共 STUN 服务器未响应（可能当前处于离线/纯内网环境，或 DNS 被代理 Fake-IP 拦截），局域网直连不受影响；如需跨网直连请检查外网连通性或放行 STUN 域名。",
                )
            };
            LocalEnvDiagnosis {
                status: LocalEnvStatus::ProbeUnavailable,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Warning,
                badge: "待确认",
                headline: headline.to_owned(),
                detail: detail.to_owned(),
                suggest_guides: true,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
        NatTopologyKind::UdpBlocked => LocalEnvDiagnosis {
            status: LocalEnvStatus::Advisory,
            cause: LinkRootCause::UdpBlocked,
            level: DiagHealthLevel::Warning,
            badge: "仅中继",
            headline: "当前网络封禁了 UDP 出站".to_owned(),
            detail: "本机所在网络拦截了外部 UDP 通信（常见于企业网/校园网防火墙），跨网远控将自动通过加密中继连接，同局域网或切换热点可恢复直连。".to_owned(),
            suggest_guides: true,
            preferred_ai_role: AiPromptRole::Chat,
        },
        NatTopologyKind::Symmetric if !env.has_global_ipv6 => LocalEnvDiagnosis {
            status: LocalEnvStatus::Advisory,
            cause: LinkRootCause::SingleSymmetricNat,
            level: DiagHealthLevel::Warning,
            badge: "建议优化",
            headline: "本机为对称 NAT4 且无公网 IPv6".to_owned(),
            detail: "对称型 NAT 仅在对端具备锥形 NAT 或公网 IP 时可打洞直连；建议在路由器开启 UPnP、改桥接拨号或启用 IPv6 提升跨网直连率。".to_owned(),
            suggest_guides: true,
            preferred_ai_role: AiPromptRole::Chat,
        },
        NatTopologyKind::Symmetric => {
            let mut detail = "本机拥有公网 IPv6 可优先直连；IPv4 为对称 NAT4，仅在对端无 IPv6 且同为对称 NAT 时回退中继。".to_owned();
            append_system_proxy_hint(&mut detail, env.proxy_detected);
            LocalEnvDiagnosis {
                status: LocalEnvStatus::Ready,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Good,
                badge: "直连就绪",
                headline: "已具备公网 IPv6（IPv4 为对称 NAT4）".to_owned(),
                detail,
                suggest_guides: env.proxy_detected,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
        NatTopologyKind::Cone => {
            let (headline, base_detail) = if env.has_global_ipv6 {
                (
                    "本机双栈（锥形 NAT + 公网 IPv6）直连就绪",
                    "本机同时具备易打洞的锥形 NAT 与公网 IPv6，跨网 P2P 直连条件最优。",
                )
            } else {
                (
                    "本机锥形 NAT 直连环境良好",
                    "本机为易打洞的锥形 NAT，具备良好的跨网 P2P 直连条件（开启 IPv6 可进一步提升穿透率）。",
                )
            };
            let mut detail = base_detail.to_owned();
            append_system_proxy_hint(&mut detail, env.proxy_detected);
            LocalEnvDiagnosis {
                status: LocalEnvStatus::Ready,
                cause: LinkRootCause::DirectHealthy,
                level: DiagHealthLevel::Good,
                badge: "直连就绪",
                headline: headline.to_owned(),
                detail,
                suggest_guides: env.proxy_detected,
                preferred_ai_role: preferred_role_for_proxy(env.proxy_detected),
            }
        }
    }
}

/// 生成单机本机预检专属的双角色 AI 排障提示词（绝不混入虚假对端或虚假中继链路数据）。
///
/// 设计原因：当用户在主控台「设置 → 网络」或移动端「我的」尚未连接任何远端设备时复制 AI 提示词，
/// 提示词中的诊断结论必须与界面看到的 `LocalEnvDiagnosis` 100% 同源一致。
pub fn build_local_ai_troubleshoot_prompt(
    role: AiPromptRole,
    env: &PeerNetEnvSnapshot,
    local_diag: &LocalEnvDiagnosis,
    endpoints: &[String],
    host_os: &str,
) -> String {
    let targets = collect_direct_targets(endpoints);
    let mut domain_items: Vec<String> = targets.domains.clone();
    domain_items.extend(targets.ipv4_cidrs.iter().cloned());
    domain_items.extend(targets.ipv6_cidrs.iter().cloned());
    let os = if host_os.trim().is_empty() {
        "桌面系统"
    } else {
        host_os.trim()
    };
    let probed = !local_diag.is_unprobed();
    let facts = format!(
        "【本机预检结论】{}：{}\n【本机网络】NAT：{}，公网 IPv6：{}，TUN 虚拟网卡：{}，系统代理：{}\n【当前会话】尚未连接远端被控设备（本次仅为本机单端网络环境预检，不含对端数据）\n【需直连进程】{}\n【需直连域名/IP】{}",
        local_diag.headline,
        local_diag.detail,
        env.nat_kind.local_label_zh(probed),
        yes_no(env.has_global_ipv6),
        env.tun_interface.as_deref().unwrap_or("无"),
        yes_no(env.proxy_detected),
        NNDESK_DIRECT_PROCESS_NAMES.join(", "),
        domain_items.join(", "),
    );
    let focus = local_prompt_focus(local_diag);
    match role {
        AiPromptRole::Agent => format!(
            "你是一名具备本机终端与文件读写权限的网络配置与排障 Agent，运行环境为 {os}。我正在对远程桌面软件 NNDesk 执行本机单端网络预检，数据如下：\n{facts}\n\n请按以下步骤自动处理：\n1. {focus}\n2. 若本机运行着代理客户端（Clash Verge / Mihomo / Surge / sing-box 等），修改前必须先把原配置完整备份为「原文件名.nndesk-bak-时间戳」，并告知备份路径。\n3. 只在规则列表最顶部追加上述进程名、域名、IP 的 DIRECT 规则；Clash/Mihomo 还要把域名追加进 dns.fake-ip-filter；绝不删除或改写我已有的任何规则。\n4. 重载代理配置后，验证上述 STUN 域名解析出真实公网 IP（非 198.18.x.x）且 NNDesk 进程流量走 DIRECT。\n5. 任一步失败立即用备份回滚，并输出失败原因与人工处理建议。"
        ),
        AiPromptRole::Chat => format!(
            "我在用远程桌面软件 NNDesk（本机系统：{os}），目前尚未连接远端设备，先做了本机单端网络预检，数据如下：\n{facts}\n\n请你像耐心的网络工程师一样一步步指导我检查或优化本机直连环境：\n1. {focus}\n2. 先确认我本机是否开启了代理软件，或我使用的是哪款路由器/光猫型号，再给出对应界面的具体操作路径。\n3. 每次只给我一个步骤，等我回复结果后再继续。\n4. 修改任何配置前提醒我先备份；代理规则只新增 DIRECT 直连项，不要让我删除已有规则。\n5. 最后告诉我如何确认设置已生效（例如重新点击 NNDesk「无感诊断」查看本机 NAT 与 IPv6 状态）。"
        ),
    }
}

fn preferred_role_for_proxy(proxy_detected: bool) -> AiPromptRole {
    if proxy_detected {
        AiPromptRole::Agent
    } else {
        AiPromptRole::Chat
    }
}

fn append_system_proxy_hint(detail: &mut String, proxy_detected: bool) {
    if proxy_detected {
        detail.push_str("检测到系统代理开启，如遇流量绕行可为 NNDesk 配置直连规则。");
    }
}

fn local_prompt_focus(diag: &LocalEnvDiagnosis) -> &'static str {
    match (diag.status, diag.cause) {
        (_, LinkRootCause::LocalTunHijack) => {
            "重点为 NNDesk 进程与服务器/STUN 域名在代理 TUN 模式下添加 DIRECT 规则，并加入 fake-ip-filter。"
        }
        (LocalEnvStatus::ProbeUnavailable, _) => {
            "重点排查本机外网连通性或 DNS/代理 Fake-IP 是否拦截了公共 STUN 域名（需将 STUN 域名加入 fake-ip-filter 与 DIRECT）。"
        }
        (_, LinkRootCause::UdpBlocked) => {
            "重点确认本机当前网络防火墙是否封禁了外部 UDP，并给出切换网络、放行 UDP 或走加密中继的建议。"
        }
        (_, LinkRootCause::SingleSymmetricNat) => {
            "重点指导在本机路由器开启 UPnP/NAT-PMP、改为光猫桥接拨号或开启 IPv6，以改善对称 NAT4。"
        }
        (LocalEnvStatus::Unprobed, _) => {
            "请先指导我在 NNDesk 中点击「无感诊断」完成本机 NAT 探测，或提前为我的代理软件配置好 NNDesk 直连放行规则。"
        }
        (LocalEnvStatus::Ready, _) => {
            "本机当前已具备良好 P2P 直连条件；若我使用了代理软件，请帮我核对直连规则以防后续开启 TUN 时劫持流量。"
        }
        _ => "重点检查本机代理直连规则、路由器 UPnP 与 IPv6 配置。",
    }
}
