//! 虚拟声卡驱动家族识别、同家族成对虚拟麦克风路由解析与虚拟扬声器端点探测。
//!
//! 设计原因：与端点枚举/去重核心解耦，将中英文虚拟声卡特征表与同家族匹配约束集中维护，
//! 防止无头主机误把单边虚拟扬声器或物理音箱当作虚拟麦克风直通端点。
//!
//! @author kongweiguang

use super::{AudioDeviceBrief, normalize_device_selector};

/// 常见虚拟音频线/虚拟麦克风渲染端点名称特征表（小写子串与中文关键字匹配）。
const VIRTUAL_MIC_RENDER_PATTERNS: &[&str] = &[
    "cable input",
    "vb-audio",
    "virtual audio",
    "virtual cable",
    "blackhole",
    "voicemeeter",
    "nndesk virtual",
    "nndesk mic",
    "virtual mic",
    "steam streaming microphone",
    "gameviewer",
    "uuremote",
    "uu remote",
    "oray virtual",
    "虚拟音频",
    "虚拟声卡",
    "虚拟麦克风",
];

/// 常见虚拟扬声器/无头虚拟音频渲染端点名称特征表（小写子串与中文关键字匹配）。
const VIRTUAL_SPEAKER_PATTERNS: &[&str] = &[
    "virtual speaker",
    "nndesk virtual speaker",
    "steam streaming speakers",
    "virtual audio",
    "vb-audio",
    "cable input",
    "blackhole",
    "voicemeeter",
    "虚拟音频",
    "虚拟声卡",
    "虚拟扬声器",
];

/// 虚拟声卡驱动家族分类，用于确保虚拟麦克风注入渲染端与录音端严格落在同一声卡家族，根治多虚拟声卡错配哑麦 Bug。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum VirtualAudioFamily {
    Nndesk,
    VbCable,
    SteamStreaming,
    Voicemeeter,
    UuRemote,
    ToDesk,
    GenericVirtual,
}

impl VirtualAudioFamily {
    /// 返回虚拟声卡家族自动选择优先级（数值越小优先级越高）。
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::Nndesk => 0,
            Self::VbCable => 1,
            Self::SteamStreaming => 2,
            Self::Voicemeeter => 3,
            Self::UuRemote => 4,
            Self::ToDesk => 5,
            Self::GenericVirtual => 6,
        }
    }

    /// 返回面向用户界面与诊断提示的中文驱动家族名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Nndesk => "NNDesk 虚拟音频",
            Self::VbCable => "VB-Cable 虚拟声卡",
            Self::SteamStreaming => "Steam 虚拟声卡",
            Self::Voicemeeter => "VoiceMeeter 虚拟声卡",
            Self::UuRemote => "UU 远程虚拟音频",
            Self::ToDesk => "ToDesk 虚拟音频",
            Self::GenericVirtual => "通用虚拟声卡",
        }
    }
}

/// 严格同家族成对绑定的虚拟麦克风路由方案（渲染注入端 + 系统默认录音端）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PairedVirtualMicRoute {
    /// 所属虚拟声卡家族。
    pub family: VirtualAudioFamily,
    /// 虚拟声卡音频注入目标渲染设备 ID。
    pub render_device_id: String,
    /// 虚拟声卡音频注入目标渲染设备名称。
    pub render_device_name: String,
    /// 虚拟声卡被控端系统默认录音设备 ID。
    pub capture_device_id: String,
    /// 虚拟声卡被控端系统默认录音设备名称。
    pub capture_device_name: String,
}

/// 纯函数：将中英文音频端点友好名称归类到对应虚拟声卡家族；普通物理扬声器/耳机/麦克风返回 `None`。
///
/// 排序约束：`VoiceMeeter` 必须在 `VB-Audio` 之前识别，避免 `VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)`
/// 被误归入 `VbCable` 而与真正的 `CABLE Output` 错配。
pub fn classify_virtual_audio_family(device_name: &str) -> Option<VirtualAudioFamily> {
    let lower = device_name.trim().to_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("nndesk")
        && (lower.contains("virtual")
            || lower.contains("mic")
            || lower.contains("audio")
            || lower.contains("speaker")
            || lower.contains("虚拟"))
    {
        return Some(VirtualAudioFamily::Nndesk);
    }
    if lower.contains("voicemeeter") {
        return Some(VirtualAudioFamily::Voicemeeter);
    }
    if lower.contains("vb-audio") || lower.contains("cable input") || lower.contains("cable output")
    {
        return Some(VirtualAudioFamily::VbCable);
    }
    if lower.contains("steam streaming") {
        return Some(VirtualAudioFamily::SteamStreaming);
    }
    if lower.contains("uu远程虚拟")
        || lower.contains("uuremote")
        || lower.contains("uu remote")
        || lower.contains("gameviewer")
    {
        return Some(VirtualAudioFamily::UuRemote);
    }
    if lower.contains("todesk virtual audio")
        || lower.contains("oray virtual")
        || (lower.contains("todesk")
            && (lower.contains("virtual") || lower.contains("audio") || lower.contains("虚拟")))
    {
        return Some(VirtualAudioFamily::ToDesk);
    }
    if lower.contains("virtual audio")
        || lower.contains("virtual cable")
        || lower.contains("virtual mic")
        || lower.contains("virtual microphone")
        || lower.contains("virtual speaker")
        || lower.contains("blackhole")
        || lower.contains("scream")
        || lower.contains("虚拟音频")
        || lower.contains("虚拟声卡")
        || lower.contains("虚拟麦克风")
        || lower.contains("虚拟扬声器")
    {
        return Some(VirtualAudioFamily::GenericVirtual);
    }
    None
}

/// 纯函数：从在线渲染与录音设备列表中枚举全部严格同家族成对可用的虚拟麦克风路由（按家族优先级稳定排序并去重）。
///
/// 对齐约束：与 `nndesk-infrastructure::platform::win_audio_state::enumerate_paired_virtual_mic_devices` 逐项一致。
pub fn enumerate_paired_virtual_mic_devices(
    render_devices: &[AudioDeviceBrief],
    capture_devices: &[AudioDeviceBrief],
) -> Vec<PairedVirtualMicRoute> {
    let virtual_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = render_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();
    let virtual_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = capture_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();

    if virtual_renders.is_empty() || virtual_captures.is_empty() {
        return Vec::new();
    }

    let mut ranked_captures: Vec<(usize, &AudioDeviceBrief, VirtualAudioFamily)> = virtual_captures
        .iter()
        .enumerate()
        .map(|(idx, &(dev, fam))| (idx, dev, fam))
        .collect();
    ranked_captures.sort_by_key(|(idx, dev, fam)| {
        (
            fam.priority_rank(),
            capture_role_penalty(*fam, &dev.name),
            *idx,
        )
    });

    let mut routes = Vec::new();
    for (_, cap_dev, family) in ranked_captures {
        let Some(render_dev) = pick_best_render_for_family(&virtual_renders, family, Some(cap_dev))
        else {
            continue;
        };
        let duplicate = routes.iter().any(|existing: &PairedVirtualMicRoute| {
            existing.family == family
                && (existing.capture_device_id.eq_ignore_ascii_case(&cap_dev.id)
                    || existing
                        .capture_device_name
                        .eq_ignore_ascii_case(&cap_dev.name))
        });
        if !duplicate {
            routes.push(build_paired_route(family, render_dev, cap_dev));
        }
    }
    routes
}

/// 计算同家族录音端角色惩罚值（供单选与全量枚举共用）。
fn capture_role_penalty(family: VirtualAudioFamily, friendly_name: &str) -> u8 {
    let lower = friendly_name.to_lowercase();
    match family {
        VirtualAudioFamily::SteamStreaming => u8::from(!lower.contains("microphone")),
        VirtualAudioFamily::VbCable | VirtualAudioFamily::Voicemeeter => {
            u8::from(!(lower.contains("output") || lower.contains("out")))
        }
        _ => 0,
    }
}

/// 纯函数：从在线渲染与录音设备列表中解析严格同家族成对的虚拟麦克风路由。
///
/// 根因保障：
/// - 渲染端（注入音频）与录音端（切换系统默认麦）必须归属同一 `VirtualAudioFamily`，绝不跨声卡混配；
/// - 若指定 `preferred` 命中了某个成对虚拟声卡家族的渲染或录音端点（按 ID 或名称子串），优先选中该家族并精确跟随；
/// - 若某虚拟声卡仅存在单边（如只有虚拟扬声器但无同家族录音端），不判为可用虚拟麦克风；
/// - 若不存在任何成对虚拟声卡，返回 `None`，绝不回退物理扬声器或物理麦克风。
pub fn resolve_paired_virtual_mic_devices(
    render_devices: &[AudioDeviceBrief],
    capture_devices: &[AudioDeviceBrief],
    preferred: Option<&str>,
) -> Option<PairedVirtualMicRoute> {
    let pref = normalize_device_selector(preferred);

    let virtual_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = render_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();
    let virtual_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = capture_devices
        .iter()
        .filter_map(|dev| classify_virtual_audio_family(&dev.name).map(|fam| (dev, fam)))
        .collect();

    if virtual_renders.is_empty() || virtual_captures.is_empty() {
        return None;
    }

    if let Some(pref_selector) = pref.as_deref() {
        let matched_captures: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = virtual_captures
            .iter()
            .copied()
            .filter(|(dev, _)| device_matches_selector(dev, pref_selector))
            .collect();
        let matched_renders: Vec<(&AudioDeviceBrief, VirtualAudioFamily)> = virtual_renders
            .iter()
            .copied()
            .filter(|(dev, _)| device_matches_selector(dev, pref_selector))
            .collect();

        // 依次尝试所有命中录音端所属家族，避免首个命中单边残缺设备时漏掉后续已命中的成对偏好声卡。
        let mut tried_capture_families = Vec::new();
        for &(_, family) in &matched_captures {
            if tried_capture_families.contains(&family) {
                continue;
            }
            tried_capture_families.push(family);
            if let Some(cap_dev) = pick_best_capture_for_family(&matched_captures, family, None)
                && let Some(render_dev) =
                    pick_best_render_for_family(&matched_renders, family, Some(cap_dev)).or_else(
                        || pick_best_render_for_family(&virtual_renders, family, Some(cap_dev)),
                    )
            {
                return Some(build_paired_route(family, render_dev, cap_dev));
            }
        }

        // 若命中录音端均无配对渲染端，再依次尝试所有命中渲染端所属家族。
        let mut tried_render_families = Vec::new();
        for &(_, family) in &matched_renders {
            if tried_render_families.contains(&family) {
                continue;
            }
            tried_render_families.push(family);
            if let Some(render_dev) = pick_best_render_for_family(&matched_renders, family, None)
                && let Some(cap_dev) =
                    pick_best_capture_for_family(&virtual_captures, family, Some(render_dev))
            {
                return Some(build_paired_route(family, render_dev, cap_dev));
            }
        }
    }

    const PRIORITY_ORDER: [VirtualAudioFamily; 7] = [
        VirtualAudioFamily::Nndesk,
        VirtualAudioFamily::VbCable,
        VirtualAudioFamily::SteamStreaming,
        VirtualAudioFamily::Voicemeeter,
        VirtualAudioFamily::UuRemote,
        VirtualAudioFamily::ToDesk,
        VirtualAudioFamily::GenericVirtual,
    ];

    for family in PRIORITY_ORDER {
        if let Some(cap_dev) = pick_best_capture_for_family(&virtual_captures, family, None)
            && let Some(render_dev) =
                pick_best_render_for_family(&virtual_renders, family, Some(cap_dev))
        {
            return Some(build_paired_route(family, render_dev, cap_dev));
        }
    }
    None
}

/// 构造 `PairedVirtualMicRoute` 结果结构体。
fn build_paired_route(
    family: VirtualAudioFamily,
    render_dev: &AudioDeviceBrief,
    capture_dev: &AudioDeviceBrief,
) -> PairedVirtualMicRoute {
    PairedVirtualMicRoute {
        family,
        render_device_id: render_dev.id.clone(),
        render_device_name: render_dev.name.clone(),
        capture_device_id: capture_dev.id.clone(),
        capture_device_name: capture_dev.name.clone(),
    }
}

/// 剥离 `cpal` 端点 ID 可能携带的宿主前缀（如 `wasapi:` / `coreaudio:` / `alsa:`），与原生 COM Endpoint ID 对齐。
pub(super) fn strip_audio_host_prefix(selector: &str) -> &str {
    for prefix in ["wasapi:", "coreaudio:", "alsa:", "pipewire:", "jack:"] {
        if let Some(rest) = selector
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(prefix))
            .and_then(|_| selector.get(prefix.len()..))
        {
            return rest.trim();
        }
    }
    selector
}

/// 判断给定音频设备是否按精确 ID（兼容 `wasapi:` 等宿主前缀双向对齐）或非空大小写不敏感名称子串命中选择器。
fn device_matches_selector(dev: &AudioDeviceBrief, selector: &str) -> bool {
    let trimmed_sel = selector.trim();
    if trimmed_sel.is_empty() {
        return false;
    }
    let stripped_sel = strip_audio_host_prefix(trimmed_sel);
    let dev_id = dev.id.trim();
    if !dev_id.is_empty() {
        let stripped_dev_id = strip_audio_host_prefix(dev_id);
        if dev_id.eq_ignore_ascii_case(trimmed_sel)
            || dev_id.eq_ignore_ascii_case(stripped_sel)
            || stripped_dev_id.eq_ignore_ascii_case(trimmed_sel)
            || stripped_dev_id.eq_ignore_ascii_case(stripped_sel)
        {
            return true;
        }
    }
    let lower_sel = stripped_sel.to_lowercase();
    let dev_name_lower = dev.name.trim().to_lowercase();
    if dev_name_lower.is_empty() {
        return false;
    }
    dev_name_lower.contains(&lower_sel) || lower_sel.contains(&dev_name_lower)
}

/// 在同一虚拟声卡家族中挑选最匹配的渲染注入端点（优先真实麦克风注入端与同类子通道名）。
///
/// 对齐约束：与 `nndesk-infrastructure::platform::win_audio_state::pick_best_render_for_family` 保持逐项一致，
/// 严禁基础设施层与媒体层出现选端漂移。
fn pick_best_render_for_family<'a>(
    virtual_renders: &[(&'a AudioDeviceBrief, VirtualAudioFamily)],
    family: VirtualAudioFamily,
    counterpart_capture: Option<&AudioDeviceBrief>,
) -> Option<&'a AudioDeviceBrief> {
    virtual_renders
        .iter()
        .enumerate()
        .filter(|(_, (_, fam))| *fam == family)
        .min_by_key(|(idx, (dev, _))| {
            let lower = dev.name.to_lowercase();
            let role_penalty: u8 = match family {
                VirtualAudioFamily::SteamStreaming => u8::from(!lower.contains("microphone")),
                VirtualAudioFamily::VbCable | VirtualAudioFamily::Voicemeeter => {
                    u8::from(!lower.contains("input"))
                }
                _ => u8::from(!is_virtual_mic_render_endpoint_name(&dev.name)),
            };
            let overlap_bonus = counterpart_capture
                .map(|cap| shared_subchannel_score(&dev.name, &cap.name))
                .unwrap_or(0);
            (role_penalty, std::cmp::Reverse(overlap_bonus), *idx)
        })
        .map(|(_, (dev, _))| *dev)
}

/// 在同一虚拟声卡家族中挑选最匹配的录音端点（优先输出口/麦克风端与同类子通道名）。
fn pick_best_capture_for_family<'a>(
    virtual_captures: &[(&'a AudioDeviceBrief, VirtualAudioFamily)],
    family: VirtualAudioFamily,
    counterpart_render: Option<&AudioDeviceBrief>,
) -> Option<&'a AudioDeviceBrief> {
    virtual_captures
        .iter()
        .enumerate()
        .filter(|(_, (_, fam))| *fam == family)
        .min_by_key(|(idx, (dev, _))| {
            let role_penalty = capture_role_penalty(family, &dev.name);
            let overlap_bonus = counterpart_render
                .map(|ren| shared_subchannel_score(&ren.name, &dev.name))
                .unwrap_or(0);
            (role_penalty, std::cmp::Reverse(overlap_bonus), *idx)
        })
        .map(|(_, (dev, _))| *dev)
}

/// 计算两个同家族端点名称的共有特征词得分（用于多通道如 `CABLE-A` / `CABLE-B`、`VAIO` / `AUX` 精确配对）。
fn shared_subchannel_score(render_name: &str, capture_name: &str) -> usize {
    let tokenize = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| {
                !c.is_alphanumeric() && c != '-' && !('\u{4e00}'..='\u{9fff}').contains(&c)
            })
            .filter(|tok| {
                !tok.is_empty()
                    && !matches!(
                        *tok,
                        "input" | "output" | "in" | "out" | "speakers" | "microphone" | "mic"
                    )
            })
            .map(str::to_owned)
            .collect()
    };
    let a = tokenize(render_name);
    let b = tokenize(capture_name);
    a.iter().filter(|tok| b.contains(tok)).count()
}

/// 判断音频输出端点名称是否属于虚拟音频线/虚拟麦克风渲染端点（支持中英文且不区分大小写）。
///
/// 设计原因：供被控端自动探测虚拟麦克风注入通道（含 `CABLE Input`、`UU远程虚拟音频设备` 等），
/// 严格排除物理扬声器与耳机端点，避免主控端麦克风语音在宿主机物理外放产生回声。
pub fn is_virtual_mic_render_endpoint_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    VIRTUAL_MIC_RENDER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 判断音频输出端点名称是否属于虚拟扬声器/虚拟音频端点（供无物理音箱的无头被控端绑定环回渲染源）。
pub fn is_virtual_speaker_endpoint_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    VIRTUAL_SPEAKER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

