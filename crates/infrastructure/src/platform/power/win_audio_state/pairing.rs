//! 虚拟麦克风渲染端与录音端严格同家族配对算法及候选优选规则。
//!
//! 拆分自 `power/win_audio_state.rs`，隔离纯配对排序算法与持久化/家族枚举定义。
//!
//! @author kongweiguang

use nndesk_domain::AudioDeviceBrief;

use super::{
    CaptureEndpointInfo, PairedVirtualMicRoute, VIRTUAL_MIC_RENDER_PATTERNS, VirtualAudioFamily,
    classify_virtual_audio_family,
};

/// 纯函数：从在线渲染与录音设备列表中枚举全部严格同家族成对可用的虚拟麦克风路由（按家族优先级稳定排序并去重）。
///
/// 设计原因：为设置页「驱动」分页下拉选择器提供本机全部可用成对虚拟声卡清单（如 VB-Cable、Steam、VoiceMeeter、UU、ToDesk），
/// 同时复用与 `resolve_paired_virtual_mic_devices` 相同的同家族与子通道配对规则，杜绝单边残缺设备混入。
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

/// 计算同家族录音端角色惩罚值（供单选与全量枚举共用，确保排序规则单一真值源）。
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
/// - 注入渲染端与默认录音端必须属于同一 `VirtualAudioFamily`，根治多虚拟声卡环境错配哑麦；
/// - 若存在 `preferred` 且命中了某个成对家族中的渲染或录音端点，精确跟随该家族；
/// - 若只有单边虚拟设备（如仅有虚拟扬声器但无对应录音端），返回 `None`。
pub fn resolve_paired_virtual_mic_devices(
    render_devices: &[AudioDeviceBrief],
    capture_devices: &[AudioDeviceBrief],
    preferred: Option<&str>,
) -> Option<PairedVirtualMicRoute> {
    let pref = preferred.map(str::trim).filter(|s| {
        !s.is_empty() && !s.eq_ignore_ascii_case("default") && !s.eq_ignore_ascii_case("auto")
    });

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

    if let Some(pref_selector) = pref {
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

/// 判断音频渲染端点名称是否属于虚拟麦克风注入通道（与 `nndesk-media` 保持逐词一致，严禁跨 crate 漂移）。
pub(crate) fn is_virtual_mic_render_endpoint_name(friendly_name: &str) -> bool {
    let lower = friendly_name.trim().to_lowercase();
    VIRTUAL_MIC_RENDER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 在同一虚拟声卡家族中挑选最匹配的渲染注入端点（与 `nndesk-media::audio::devices::pick_best_render_for_family` 严格对齐）。
///
/// 设计约束：兜底分支统一以 `!is_virtual_mic_render_endpoint_name(&dev.name)` 作为 `role_penalty`，
/// 防止通用/第三方虚拟声卡存在多个渲染端点（如虚拟扬声器 + 虚拟麦克风）时，基础设施层与媒体层选出不同端点。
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

/// 从在线录音端点列表中挑选最佳虚拟麦克风（支持按指定 ID/名称子串优先匹配，严格仅匹配虚拟麦克风）。
///
/// 根因约束：
/// - 仅在 `ep.is_virtual_mic` 集合内匹配 `preferred_id_or_name`，防止误命中物理麦克风；
/// - 兼容 `cpal` 带宿主前缀的端点 ID（如 `wasapi:{0.0.1.00000000}.{...}`），剥离前缀后与 COM Endpoint ID 精确对齐，
///   消除因 ID 格式差异漏配而回落到其他虚拟声卡家族导致的哑麦 Bug。
pub fn select_best_virtual_microphone<'a>(
    endpoints: &'a [CaptureEndpointInfo],
    preferred_id_or_name: Option<&str>,
) -> Option<&'a CaptureEndpointInfo> {
    if let Some(pref) = preferred_id_or_name.map(str::trim).filter(|s| {
        !s.is_empty() && !s.eq_ignore_ascii_case("auto") && !s.eq_ignore_ascii_case("default")
    }) {
        let stripped_pref = strip_audio_host_prefix(pref);
        let pref_lower = stripped_pref.to_lowercase();
        if let Some(exact) = endpoints.iter().find(|ep| {
            ep.is_virtual_mic
                && (ep.id.eq_ignore_ascii_case(pref)
                    || ep.id.eq_ignore_ascii_case(stripped_pref)
                    || ep.friendly_name.to_lowercase().contains(&pref_lower))
        }) {
            return Some(exact);
        }
    }
    endpoints
        .iter()
        .filter(|ep| ep.is_virtual_mic)
        .min_by_key(|ep| {
            (
                ep.virtual_rank.unwrap_or(u8::MAX),
                ep.friendly_name.as_str(),
            )
        })
}

/// 剥离 `cpal` 端点 ID 可能携带的宿主前缀（如 `wasapi:` / `coreaudio:` / `alsa:`），与原生 COM ID 对齐。
fn strip_audio_host_prefix(selector: &str) -> &str {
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
