//! 跨平台音频输出（播放/环回）与输入（麦克风）端点枚举、虚拟声卡识别及按 ID/名称精确选择器。
//!
//! 安全红线：输出端点查询与输入端点查询严格隔离，无输出设备时绝不跨流向回退至物理麦克风。
//!
//! @author kongweiguang

use cpal::{
    Device, Host,
    traits::{DeviceTrait, HostTrait},
};
use nndesk_application::AppError;
pub use nndesk_domain::AudioDeviceBrief;

/// 常见虚拟音频线/虚拟麦克风渲染端点名称特征表（统一小写子串匹配）。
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
];

/// 常见虚拟扬声器/无头虚拟音频渲染端点名称特征表（统一小写子串匹配）。
const VIRTUAL_SPEAKER_PATTERNS: &[&str] = &[
    "virtual speaker",
    "nndesk virtual speaker",
    "steam streaming speakers",
    "virtual audio",
    "vb-audio",
    "cable input",
    "blackhole",
    "voicemeeter",
];

/// 音频端点描述信息类型别名：直接对齐领域契约 `nndesk_domain::AudioDeviceBrief`，
/// 供 `CodecCapabilities` 能力上报、控制中心「声音 / 外设」下拉菜单与端口热切换零转换共享。
pub type AudioDeviceInfo = AudioDeviceBrief;

/// 判断音频输出端点名称是否属于虚拟音频线/虚拟麦克风渲染端点（不区分大小写）。
///
/// 设计原因：供被控端自动探测虚拟麦克风注入通道，严格排除物理扬声器与耳机端点，
/// 避免主控端麦克风语音在宿主机物理外放产生回声。
pub fn is_virtual_mic_render_endpoint_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_MIC_RENDER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 判断音频输出端点名称是否属于虚拟扬声器端点（供无物理音箱的无头被控端绑定环回渲染源）。
pub fn is_virtual_speaker_endpoint_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_SPEAKER_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 扫描本机全部 `cpal` 音频输出设备，返回首个命中虚拟麦克风渲染端点特征的设备名称。
///
/// 约束说明：只读枚举不打开音频流；未安装虚拟声卡驱动时返回 `None`，绝不回退默认物理扬声器。
pub fn probe_virtual_mic_render_device() -> Option<String> {
    let host = cpal::default_host();
    let devices = host.output_devices().ok()?;
    for dev in devices {
        if let Ok(desc) = dev.description() {
            let name = desc.name().to_owned();
            if is_virtual_mic_render_endpoint_name(&name) {
                return Some(name);
            }
        }
    }
    None
}

/// 扫描本机输出设备中可用的虚拟扬声器端点 ID（用于无默认物理播放设备时安全兜底环回）。
///
/// 安全约束：仅在 `output_devices()` 渲染流向中检索虚拟扬声器，严禁访问任何 `input_devices()`。
pub fn probe_virtual_speaker_output_device() -> Option<AudioDeviceInfo> {
    enumerate_audio_output_devices()
        .into_iter()
        .find(|dev| is_virtual_speaker_endpoint_name(&dev.name))
}

/// 归一化设备选择器文本：`None`、空串或 `"default"` 均视为跟随系统默认设备。
pub fn normalize_device_selector(selector: Option<&str>) -> Option<String> {
    let trimmed = selector?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// 枚举当前主机全部可用的音频播放（输出）设备列表，默认设备排在首位。
pub fn enumerate_audio_output_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_key = host
        .default_output_device()
        .and_then(|dev| extract_device_identity(&dev));
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    collect_device_infos(devices, default_key.as_deref())
}

/// 枚举当前主机全部可用的麦克风（输入）设备列表，默认设备排在首位。
pub fn enumerate_audio_input_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_key = host
        .default_input_device()
        .and_then(|dev| extract_device_identity(&dev));
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    collect_device_infos(devices, default_key.as_deref())
}

/// 按选择器（设备后端 ID、`host:id` 或友好名称）解析目标音频输出设备。
///
/// 设计约束与取舍：
/// - 当 `selector` 为 `Some(target)` 时严格精确匹配输出端点，找不到立即返回 `AppError::NotFound`，
///   绝不静默回退到其他扬声器（防止虚拟麦克风误外放）；
/// - 当 `selector` 为 `None` 时优先使用系统默认输出设备；若系统无默认输出设备，仅尝试绑定已安装的
///   虚拟扬声器输出端点；若仍不存在则明确返回无播放设备错误，**严禁回退打开物理麦克风输入设备**。
pub fn resolve_output_device(host: &Host, selector: Option<&str>) -> Result<Device, AppError> {
    if let Some(target) = selector {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("音频输出设备标识符不能为空".to_owned()));
        }
        return find_device_in_iter(host.output_devices(), trimmed, "音频输出设备");
    }

    if let Some(default_out) = host.default_output_device() {
        return Ok(default_out);
    }

    // 无默认物理播放设备时，仅允许在输出设备列表中寻找虚拟扬声器，绝不触碰 input_devices。
    if let Ok(outputs) = host.output_devices() {
        for dev in outputs {
            if let Ok(desc) = dev.description()
                && is_virtual_speaker_endpoint_name(desc.name())
            {
                return Ok(dev);
            }
        }
    }

    Err(AppError::NotFound(
        "本机未检测到可用的音频播放输出设备（已拒绝回退物理麦克风）".to_owned(),
    ))
}

/// 按选择器（设备后端 ID、`host:id` 或友好名称）解析目标麦克风输入设备。
///
/// 约束说明：仅在输入流向设备中查找，绝不回退至输出环回端点。
pub fn resolve_input_device(host: &Host, selector: Option<&str>) -> Result<Device, AppError> {
    if let Some(target) = selector {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return Err(AppError::Media("麦克风输入设备标识符不能为空".to_owned()));
        }
        return find_device_in_iter(host.input_devices(), trimmed, "麦克风输入设备");
    }

    host.default_input_device()
        .ok_or_else(|| AppError::NotFound("本机未检测到可用的默认麦克风输入设备".to_owned()))
}

/// 提取单个 `cpal::Device` 的后端唯一标识（优先 `DeviceId::id()`，回退设备名称）。
fn extract_device_identity(dev: &Device) -> Option<String> {
    if let Ok(id) = dev.id() {
        return Some(id.id().to_owned());
    }
    dev.description().ok().map(|d| d.name().to_owned())
}

/// 将设备迭代器汇总为有序 `Vec<AudioDeviceInfo>`，保证默认设备置顶以便 UI 直接展示。
fn collect_device_infos<I>(devices: I, default_key: Option<&str>) -> Vec<AudioDeviceInfo>
where
    I: Iterator<Item = Device>,
{
    let mut list = Vec::new();
    for dev in devices {
        let Ok(desc) = dev.description() else {
            continue;
        };
        let name = desc.name().to_owned();
        if name.trim().is_empty() {
            continue;
        }
        let id = dev
            .id()
            .map(|d| d.id().to_owned())
            .unwrap_or_else(|_| name.clone());
        let is_default = default_key
            .is_some_and(|def| def.eq_ignore_ascii_case(&id) || def.eq_ignore_ascii_case(&name));
        let is_virtual =
            is_virtual_mic_render_endpoint_name(&name) || is_virtual_speaker_endpoint_name(&name);
        list.push(AudioDeviceInfo {
            id,
            name,
            is_default,
            is_virtual,
        });
    }
    list.sort_by_key(|info| !info.is_default);
    list
}

/// 在给定方向的 `cpal` 设备迭代器中按后端 ID、`host:id` 或友好名称精确匹配目标设备。
fn find_device_in_iter<I>(
    iter_res: Result<I, cpal::Error>,
    target: &str,
    kind_label: &'static str,
) -> Result<Device, AppError>
where
    I: Iterator<Item = Device>,
{
    let devices =
        iter_res.map_err(|err| AppError::Media(format!("枚举{kind_label}失败：{err}")))?;
    for dev in devices {
        let id_matched = dev.id().is_ok_and(|dev_id| {
            dev_id.id().eq_ignore_ascii_case(target)
                || dev_id.to_string().eq_ignore_ascii_case(target)
        });
        if id_matched {
            return Ok(dev);
        }
        if let Ok(desc) = dev.description()
            && desc.name().eq_ignore_ascii_case(target)
        {
            return Ok(dev);
        }
    }
    Err(AppError::NotFound(format!(
        "未找到指定{kind_label}：{target}"
    )))
}
