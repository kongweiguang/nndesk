//! 代理软件（Clash / Mihomo / Surge / sing-box）`DIRECT` + `fake-ip-filter` 直连规则生成器，
//! 以及双角色（Agent 自动备份改配 / Chat 对话向导）AI 排障提示词生成器。
//!
//! 全部为纯字符串拼装函数：输入服务器/中继 URL、主机名或 IP，输出可直接复制粘贴的配置片段。
//!
//! @author kongweiguang

use serde::{Deserialize, Serialize};

use crate::domain::{
    diagnostics::LinkDiagReport,
    diagnostics_eval::{LinkDiagnosis, LinkRootCause},
};

/// NNDesk 需要直连放行的进程名（Windows 带 `.exe`，macOS/Linux 不带）。
pub const NNDESK_DIRECT_PROCESS_NAMES: [&str; 4] = [
    "nndesk-desktop.exe",
    "nndesk-host.exe",
    "nndesk-desktop",
    "nndesk-host",
];

/// 国内可用的公共 STUN 服务器，必须直连，否则 NAT 类型探测会被代理污染。
pub const DOMESTIC_STUN_HOSTS: [&str; 2] = ["stun.miwifi.com", "stun.chat.bilibili.com"];

/// 直连规则目标集合（已去重、已规范化为小写）。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProxyDirectTargets {
    /// 精确域名（含国内 STUN）。
    pub domains: Vec<String>,
    /// IPv4 CIDR（字面 IP 自动补 `/32`）。
    pub ipv4_cidrs: Vec<String>,
    /// IPv6 CIDR（字面 IP 自动补 `/128`）。
    pub ipv6_cidrs: Vec<String>,
}

/// 目标代理软件规则方言。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum ProxyRuleFlavor {
    /// Clash Premium / Clash Verge / Mihomo（Clash.Meta）YAML。
    ClashMihomo,
    /// Surge / Loon 风格 conf。
    Surge,
    /// sing-box JSON。
    SingBox,
}

/// AI 排障提示词角色。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AiPromptRole {
    /// 交给具备终端/文件权限的 AI Agent：先备份再自动改配并验证。
    Agent,
    /// 交给 ChatGPT 类对话助手：一步步问答式引导用户手动修改。
    Chat,
}

/// 从服务器/中继 URL、主机名、IP 或 CIDR 列表收集直连目标，并附加国内 STUN 域名。
///
/// 设计原因：用户填写的服务器地址格式五花八门（带协议、端口、路径、`[v6]`），统一在领域层解析，
/// 保证桌面/移动/Web 三端生成完全一致的规则；约束：非法字符的条目直接丢弃，绝不拼进配置。
pub fn collect_direct_targets(endpoints: &[String]) -> ProxyDirectTargets {
    let mut targets = ProxyDirectTargets::default();
    for raw in endpoints {
        for item in raw.split([',', ';', ' ', '\t', '\r', '\n']) {
            classify_endpoint(item, &mut targets);
        }
    }
    for stun in DOMESTIC_STUN_HOSTS {
        push_unique(&mut targets.domains, stun.to_owned());
    }
    targets
}

/// 生成指定方言的 `DIRECT` 直连规则片段（含 Clash `fake-ip-filter` / Surge `always-real-ip` / sing-box DNS 规则）。
///
/// 约束：规则需放在用户规则列表最顶部；仅新增条目，绝不覆盖用户原有规则。
pub fn build_proxy_direct_rules(flavor: ProxyRuleFlavor, endpoints: &[String]) -> String {
    let targets = collect_direct_targets(endpoints);
    match flavor {
        ProxyRuleFlavor::ClashMihomo => build_clash_rules(&targets),
        ProxyRuleFlavor::Surge => build_surge_rules(&targets),
        ProxyRuleFlavor::SingBox => build_sing_box_rules(&targets),
    }
}

/// 生成 Clash/Mihomo `dns.fake-ip-filter` 列表条目（每行 `- 'domain'`），防止 Fake-IP 污染打洞地址。
pub fn build_fake_ip_filter(endpoints: &[String]) -> String {
    let targets = collect_direct_targets(endpoints);
    targets
        .domains
        .iter()
        .map(|domain| format!("    - '{domain}'"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 生成双角色 AI 排障提示词：附带诊断结论、双端网络环境与需要放行的进程/域名/IP。
///
/// 设计原因：让用户把整段提示词直接粘贴给 AI，即可获得针对其代理软件或光猫的精确操作；
/// `Agent` 角色强制「先备份、只追加、改后验证、失败回滚」，防止 AI 破坏用户既有配置。
pub fn build_ai_troubleshoot_prompt(
    role: AiPromptRole,
    report: &LinkDiagReport,
    diagnosis: &LinkDiagnosis,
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
    let facts = format!(
        "【诊断结论】{}：{}\n【本机网络】{}，公网 IPv6：{}，TUN：{}，系统代理：{}\n【对端网络】{}，公网 IPv6：{}，TUN：{}\n【链路】路径 {:?}，RTT {}/{}/{} ms（均/最小/最大），抖动 {} ms，丢包 {:.1}%\n【需直连进程】{}\n【需直连域名/IP】{}\n如使用自建服务器，请检查服务器防火墙及安全组是否放行 UDP 7842 / 3478 / 3479。",
        diagnosis.headline,
        diagnosis.detail,
        report.local_env.nat_kind.label_zh(),
        yes_no(report.local_env.has_global_ipv6),
        report.local_env.tun_interface.as_deref().unwrap_or("无"),
        yes_no(report.local_env.proxy_detected),
        report.remote_env.nat_kind.label_zh(),
        yes_no(report.remote_env.has_global_ipv6),
        report.remote_env.tun_interface.as_deref().unwrap_or("无"),
        report.path_mode,
        report.rtt_avg_ms,
        report.rtt_min_ms,
        report.rtt_max_ms,
        report.jitter_ms,
        report.loss_percent,
        NNDESK_DIRECT_PROCESS_NAMES.join(", "),
        domain_items.join(", "),
    );
    let focus = prompt_focus(diagnosis.cause);
    match role {
        AiPromptRole::Agent => format!(
            "你是一名具备本机终端与文件读写权限的网络排障 Agent，运行环境为 {os}。远程桌面软件 NNDesk 无法 P2P 直连，诊断数据如下：\n{facts}\n\n请按以下步骤自动处理：\n1. {focus}\n2. 定位正在运行的代理客户端（Clash Verge / Mihomo / Surge / sing-box 等）及其当前生效的配置文件路径。\n3. 修改前必须先把原配置完整备份为「原文件名.nndesk-bak-时间戳」，并告诉我备份路径。\n4. 只在规则列表最顶部追加上述进程名、域名、IP 的 DIRECT 规则；Clash/Mihomo 还要把域名追加进 dns.fake-ip-filter；绝不删除或改写我已有的任何规则。\n5. 重载代理配置后，验证上述 STUN 域名解析出真实 IP（非 198.18.x.x）且 NNDesk 进程流量走 DIRECT。\n6. 任一步失败立即用备份回滚，并输出失败原因与人工处理建议。"
        ),
        AiPromptRole::Chat => format!(
            "我在用远程桌面软件 NNDesk（系统：{os}），它没能 P2P 直连，只能走中继。诊断数据如下：\n{facts}\n\n请你像耐心的网络工程师一样一步步指导我：\n1. {focus}\n2. 先问我用的是哪款代理软件或路由器/光猫型号，再给出对应界面的具体操作路径。\n3. 每次只给我一个步骤，等我回复结果后再继续。\n4. 修改配置前提醒我先备份；只新增 DIRECT 直连规则，不要让我删除已有规则。\n5. 最后告诉我如何确认修改已生效（例如重新运行 NNDesk 无感诊断显示为直连）。"
        ),
    }
}

/// 让 AI 按面板所用证据指导排查，涉及修改防火墙时先核实实际拦截记录。
fn prompt_focus(cause: LinkRootCause) -> &'static str {
    match cause {
        LinkRootCause::SameLanMissed => {
            "重点检查路由器 AP 隔离/访客网络与代理 TUN 是否接管了局域网网段（需放行 192.168.0.0/16、10.0.0.0/8、172.16.0.0/12）。"
        }
        LinkRootCause::LocalTunHijack | LinkRootCause::RemoteTunHijack => {
            "重点为 NNDesk 进程与服务器域名在代理 TUN 模式下添加 DIRECT 规则，并加入 fake-ip-filter。"
        }
        LinkRootCause::Ipv6FirewallBlocked => {
            "先验证两端的 IPv6 连通性，再检查防火墙日志。若确认拦截，只放行 NNDesk 所需的 UDP 流量。"
        }
        LinkRootCause::UdpBlocked => {
            "重点确认当前网络是否封禁 UDP，并给出切换网络或申请放行 UDP 的建议。"
        }
        LinkRootCause::BothSymmetricNat | LinkRootCause::SingleSymmetricNat => {
            "重点指导在路由器开启 UPnP/NAT-PMP、改为桥接拨号或启用 IPv6，以摆脱对称 NAT4。"
        }
        LinkRootCause::CgnatWithoutIpv6 => {
            "重点指导向运营商申请公网 IPv4，或在光猫与路由器开启 IPv6（SLAAC/DHCPv6-PD）。"
        }
        LinkRootCause::DirectHealthy => "当前已直连，仅需确认代理规则不会在后续劫持 NNDesk 流量。",
    }
}

/// 生成 Clash/Mihomo YAML 片段：`rules` 顶部 DIRECT 规则 + `dns.fake-ip-filter`。
fn build_clash_rules(targets: &ProxyDirectTargets) -> String {
    let mut lines = vec![
        "# NNDesk 直连规则（Clash / Clash Verge / Mihomo）：追加到 rules: 列表最顶部".to_owned(),
        "rules:".to_owned(),
    ];
    for process in NNDESK_DIRECT_PROCESS_NAMES {
        lines.push(format!("  - PROCESS-NAME,{process},DIRECT"));
    }
    for domain in &targets.domains {
        lines.push(format!("  - DOMAIN,{domain},DIRECT"));
    }
    for cidr in &targets.ipv4_cidrs {
        lines.push(format!("  - IP-CIDR,{cidr},DIRECT,no-resolve"));
    }
    for cidr in &targets.ipv6_cidrs {
        lines.push(format!("  - IP-CIDR6,{cidr},DIRECT,no-resolve"));
    }
    lines.push("# 追加到 dns.fake-ip-filter，避免 Fake-IP（198.18.0.0/15）污染打洞地址".to_owned());
    lines.push("dns:".to_owned());
    lines.push("  fake-ip-filter:".to_owned());
    for domain in &targets.domains {
        lines.push(format!("    - '{domain}'"));
    }
    lines.join("\n")
}

/// 生成 Surge conf 片段：`[Rule]` DIRECT 规则 + `[General] always-real-ip`。
fn build_surge_rules(targets: &ProxyDirectTargets) -> String {
    let mut lines = vec![
        "# NNDesk 直连规则（Surge）：追加到 [Rule] 段最顶部".to_owned(),
        "[Rule]".to_owned(),
    ];
    for process in NNDESK_DIRECT_PROCESS_NAMES {
        lines.push(format!("PROCESS-NAME,{process},DIRECT"));
    }
    for domain in &targets.domains {
        lines.push(format!("DOMAIN,{domain},DIRECT"));
    }
    for cidr in &targets.ipv4_cidrs {
        lines.push(format!("IP-CIDR,{cidr},DIRECT,no-resolve"));
    }
    for cidr in &targets.ipv6_cidrs {
        lines.push(format!("IP-CIDR6,{cidr},DIRECT,no-resolve"));
    }
    lines.push("# 合并到 [General] always-real-ip，等价于 Clash fake-ip-filter".to_owned());
    lines.push("[General]".to_owned());
    lines.push(format!("always-real-ip = {}", targets.domains.join(", ")));
    lines.join("\n")
}

/// 生成 sing-box JSON 片段：`route.rules` 与 `dns.rules` 各一条 direct 规则。
fn build_sing_box_rules(targets: &ProxyDirectTargets) -> String {
    let mut cidrs: Vec<String> = targets.ipv4_cidrs.clone();
    cidrs.extend(targets.ipv6_cidrs.iter().cloned());
    let process_names: Vec<String> = NNDESK_DIRECT_PROCESS_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let mut route_fields = vec![
        format!("\"process_name\": {}", json_string_array(&process_names)),
        format!("\"domain\": {}", json_string_array(&targets.domains)),
    ];
    if !cidrs.is_empty() {
        route_fields.push(format!("\"ip_cidr\": {}", json_string_array(&cidrs)));
    }
    route_fields.push("\"outbound\": \"direct\"".to_owned());
    format!(
        "// NNDesk 直连规则（sing-box）：分别插入 route.rules 与 dns.rules 数组最前面\n{{\n  \"route\": {{ \"rules\": [ {{ {} }} ] }},\n  \"dns\": {{ \"rules\": [ {{ \"domain\": {}, \"server\": \"local\" }} ] }}\n}}",
        route_fields.join(", "),
        json_string_array(&targets.domains),
    )
}

/// 解析单个端点条目并按域名 / IPv4 / IPv6 / CIDR 归类。
fn classify_endpoint(raw: &str, targets: &mut ProxyDirectTargets) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some((addr, prefix)) = trimmed.split_once('/')
        && !trimmed.contains("://")
        && prefix.parse::<u8>().is_ok()
    {
        if is_ipv4_literal(addr) && prefix.parse::<u8>().is_ok_and(|p| p <= 32) {
            push_unique(&mut targets.ipv4_cidrs, trimmed.to_owned());
        } else if is_ipv6_literal(addr) && prefix.parse::<u8>().is_ok_and(|p| p <= 128) {
            push_unique(&mut targets.ipv6_cidrs, trimmed.to_ascii_lowercase());
        }
        return;
    }
    let Some(host) = extract_host(trimmed) else {
        return;
    };
    if is_ipv4_literal(&host) {
        push_unique(&mut targets.ipv4_cidrs, format!("{host}/32"));
    } else if is_ipv6_literal(&host) {
        push_unique(&mut targets.ipv6_cidrs, format!("{host}/128"));
    } else if is_valid_domain(&host) {
        push_unique(&mut targets.domains, host);
    }
}

/// 从 URL 或 `host:port` 中提取小写主机名（剥离协议、用户信息、端口、路径与 IPv6 方括号）。
fn extract_host(raw: &str) -> Option<String> {
    let without_scheme = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once(']')?.0
    } else if host_port.matches(':').count() > 1 {
        host_port
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// 判断字符串是否为合法 IPv4 字面量（四段 0~255 十进制）。
fn is_ipv4_literal(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u8>().is_ok())
}

/// 判断字符串是否为 IPv6 字面量（宽松校验：仅十六进制、冒号与可选点分尾段）。
fn is_ipv6_literal(host: &str) -> bool {
    host.contains(':')
        && host.len() <= 45
        && host
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
}

/// 判断字符串是否为可安全拼入配置的域名（仅 `a-z0-9.-`，至少含一个点）。
fn is_valid_domain(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host
            .split('.')
            .all(|label| !label.is_empty() && label.len() <= 63 && !label.starts_with('-'))
        && host
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
}

/// 保序去重追加。
fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// 将字符串数组序列化为 JSON 数组字面量（输入已校验为安全字符，仍转义引号与反斜杠兜底）。
fn json_string_array(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|item| format!("\"{}\"", item.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// 布尔值转中文“有/无”。
pub(crate) fn yes_no(value: bool) -> &'static str {
    if value { "有" } else { "无" }
}
