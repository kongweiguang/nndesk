//! 设置页独立「驱动」分页纯数据模型、下拉选项构建器、状态格式化与动作决策器。
//!
//! 视图渲染拆离至 `settings_drivers_view.rs`，异步后台驱动运维与下拉状态同步拆离至
//! `settings_drivers_actions.rs`，保持单文件 `<500` 行高内聚且零渲染耦合便于外置单元测试覆盖。
//!
//! @author kongweiguang

use gpui_kit::{SharedString, component::select::SelectItem};

pub(crate) use crate::console::settings_drivers_view::render_drivers_tab;
use crate::{
    bridge::{
        DriverReadiness, VirtualAudioDriverSummary,
        VirtualDisplayDriverSummary,
    },
    i18n::{t, tf},
};

/// 下拉选择器「自动选择（推荐）」哨兵值（与持久化 `None` 双向映射）。
pub const DRIVER_AUTO_VALUE: &str = "auto";

/// 驱动下拉框单条选项模型，实现 `gpui_kit::component::select::SelectItem`。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverSelectItem {
    pub value: String,
    pub label: SharedString,
    pub disabled: bool,
}

impl DriverSelectItem {
    /// 构造可用下拉选项。
    pub fn enabled(value: impl Into<String>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            disabled: false,
        }
    }

    /// 构造禁用（受限/不可直接选择）下拉选项，便于用户直观知晓已安装但需修复的驱动。
    pub fn disabled_item(value: impl Into<String>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            disabled: true,
        }
    }
}

impl SelectItem for DriverSelectItem {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }

    fn disabled(&self) -> bool {
        self.disabled
    }
}

/// 驱动维护当前进行中的目标，按块隔离禁用与加载文案，避免单块操作误伤另一块。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverActionTarget {
    VirtualDisplay,
    VirtualAudio,
    Refresh,
}

/// 本地进行中的驱动维护状态（明确目标块 + 面向用户的加载文案）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DriverBusyState {
    pub target: DriverActionTarget,
    pub label: String,
}

impl DriverBusyState {
    /// 构造指定目标块的进行中状态，供 UI 精确驱动该块的禁用态与进度文案。
    pub fn new(target: DriverActionTarget, label: impl Into<String>) -> Self {
        Self {
            target,
            label: label.into(),
        }
    }

    /// 仅当当前忙碌目标覆盖指定块（自身块或全局 `Refresh`）时返回有效提示文案。
    pub fn label_for(&self, row: DriverActionTarget) -> Option<&str> {
        let applies = self.target == row || self.target == DriverActionTarget::Refresh;
        applies
            .then_some(self.label.trim())
            .filter(|text| !text.is_empty())
    }
}

/// 虚拟显示器驱动主维护动作决策，纯数据模型便于单元测试覆盖全部就绪组合。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DisplayDriverAction {
    /// 后台维护操作进行中，禁用按钮并展示进行中文案。
    Busy(String),
    /// 未安装且随包存在可用驱动，展示主按钮「一键安装驱动」。
    InstallBundled,
    /// 驱动已存在但权限受限且随包具备修复条件，展示主按钮「一键修复驱动」。
    RepairBundled,
    /// 未安装或权限受限且无随包驱动，但存在官方安全下载链接，展示「获取虚拟屏驱动」。
    OpenDownloadPage(String),
    /// 已就绪或无可用安装/下载出口，展示低调「刷新」按钮。
    Refresh,
    /// 当前平台不支持虚拟显示器驱动管理，隐藏无效动作。
    None,
}

/// 虚拟麦克风驱动主维护动作决策，纯数据模型便于单元测试覆盖全部就绪组合。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioDriverAction {
    /// 后台维护操作进行中，禁用按钮并展示进行中文案。
    Busy(String),
    /// 检测到本机已安装 Steam 官方 WHQL 驱动，展示「启用 Steam 虚拟声卡」。
    EnableSteamAudio,
    /// 未检测到 Steam 且具备官方 VB-Cable 链接，展示「获取 VB-Cable」。
    OpenVbCable(String),
    /// 已就绪或暂无外部链接，仅展示低调「刷新」按钮。
    RefreshOnly,
    /// 当前平台不支持虚拟麦克风驱动管理，隐藏无效动作。
    None,
}

/// 纯函数：根据虚拟显示器摘要与用户偏好构建下拉列表选项与当前应选中的值。
///
/// 闭环规则：
/// - 若存在任意探测到的虚拟屏驱动（含就绪与受限条目），首项固定为「自动选择（推荐）」，随后列出全部驱动；
/// - 若用户偏好命中某个已就绪驱动，则精确选中该驱动；
/// - 若用户偏好对应驱动当前权限受限或已离线，则诚实选中该受限/离线占位条目（不假装选中「自动选择」），
///   让左右文案完全自洽，用户可一步改选「自动选择（推荐）」或其他就绪驱动清除失效偏好；
/// - 若本机未探测到任何虚拟屏驱动或平台不支持，返回空列表与空选中值（由 `Select` 呈现禁用占位说明）。
pub fn build_display_driver_select_items(
    summary: &VirtualDisplayDriverSummary,
    preferred: Option<&str>,
) -> (Vec<DriverSelectItem>, String) {
    if summary.readiness == DriverReadiness::Unsupported || summary.available_drivers.is_empty() {
        return (Vec::new(), String::new());
    }
    let has_ready = summary.available_drivers.iter().any(|opt| opt.ready);
    let mut items = Vec::with_capacity(summary.available_drivers.len() + 2);
    if has_ready {
        items.push(DriverSelectItem::enabled(
            DRIVER_AUTO_VALUE,
            t("settings.drivers.auto_select"),
        ));
    }
    for opt in &summary.available_drivers {
        if opt.ready {
            items.push(DriverSelectItem::enabled(opt.id.clone(), opt.label.clone()));
        } else {
            let label = if has_ready {
                tf(
                    "settings.drivers.restricted_fallback",
                    &[("label", opt.label.as_str())],
                )
            } else {
                tf(
                    "settings.drivers.restricted_needs_repair",
                    &[("label", opt.label.as_str())],
                )
            };
            items.push(DriverSelectItem::disabled_item(opt.id.clone(), label));
        }
    }
    let normalized_pref = preferred.map(str::trim).filter(|s| {
        !s.is_empty()
            && !s.eq_ignore_ascii_case(DRIVER_AUTO_VALUE)
            && !s.eq_ignore_ascii_case("default")
    });
    let selected =
        if !has_ready {
            String::new()
        } else if let Some(pref) = normalized_pref {
            if let Some(matched) = summary.available_drivers.iter().find(|opt| {
                opt.id.eq_ignore_ascii_case(pref) || opt.label.eq_ignore_ascii_case(pref)
            }) {
                matched.id.clone()
            } else {
                let missing_label = format_offline_display_pref_label(pref);
                items.push(DriverSelectItem::disabled_item(
                    pref.to_owned(),
                    missing_label,
                ));
                pref.to_owned()
            }
        } else {
            DRIVER_AUTO_VALUE.to_owned()
        };
    (items, selected)
}

/// 纯函数：根据虚拟麦克风摘要与用户偏好构建下拉列表选项与当前应选中的值。
///
/// 闭环规则：当已保存的虚拟声卡离线时，追加一条语义清晰的禁用回退占位项并保持选中（绝不暴露裸 COM GUID），
/// 确保用户一眼看懂回退原因并可通过点击「自动选择（推荐）」或其他声卡一键切换。
pub fn build_audio_driver_select_items(
    summary: &VirtualAudioDriverSummary,
    preferred: Option<&str>,
) -> (Vec<DriverSelectItem>, String) {
    if summary.readiness == DriverReadiness::Unsupported || summary.available_drivers.is_empty() {
        return (Vec::new(), String::new());
    }
    let mut items = Vec::with_capacity(summary.available_drivers.len() + 2);
    items.push(DriverSelectItem::enabled(
        DRIVER_AUTO_VALUE,
        t("settings.drivers.auto_select"),
    ));
    for opt in &summary.available_drivers {
        if opt.ready {
            items.push(DriverSelectItem::enabled(opt.id.clone(), opt.label.clone()));
        } else {
            items.push(DriverSelectItem::disabled_item(
                opt.id.clone(),
                opt.label.clone(),
            ));
        }
    }
    let normalized_pref = preferred.map(str::trim).filter(|s| {
        !s.is_empty()
            && !s.eq_ignore_ascii_case(DRIVER_AUTO_VALUE)
            && !s.eq_ignore_ascii_case("default")
    });
    let selected = if let Some(pref) = normalized_pref {
        let stripped_pref = strip_audio_prefix(pref);
        if let Some(matched) = summary.available_drivers.iter().find(|opt| {
            opt.ready
                && (opt.id.eq_ignore_ascii_case(pref)
                    || strip_audio_prefix(&opt.id).eq_ignore_ascii_case(stripped_pref)
                    || opt.label.eq_ignore_ascii_case(pref))
        }) {
            matched.id.clone()
        } else {
            let missing_label = format_offline_audio_pref_label(pref);
            items.push(DriverSelectItem::disabled_item(
                pref.to_owned(),
                missing_label,
            ));
            pref.to_owned()
        }
    } else {
        DRIVER_AUTO_VALUE.to_owned()
    };
    (items, selected)
}

/// 剥离 `cpal` 音频宿主前缀，确保 UI 偏好与底层 COM 端点 ID 匹配一致。
fn strip_audio_prefix(selector: &str) -> &str {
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

/// 将已离线/卸载的虚拟屏首选标识翻译为人类可读的下拉回退占位文案。
fn format_offline_display_pref_label(pref: &str) -> String {
    let lower = pref.trim().to_ascii_lowercase();
    let readable = match lower.as_str() {
        "mtt_vdd" => "Virtual Display Driver (MttVDD)",
        "parsec_vdd" => "Parsec Virtual Display Adapter",
        "amyuni_usbmmidd_v2" => "Amyuni Virtual Display (usbmmidd_v2)",
        "sudo_vda" => "SudoVDA Virtual Display",
        "gameviewer_vdd" => t("settings.drivers.third_party_iddcx_vdd"),
        "oray_vdd" => t("settings.drivers.third_party_vdd"),
        "nndesk_idd" => "NNDesk Virtual Display (IddCx)",
        "third_party_vdd" => t("settings.drivers.third_party_vdd"),
        _ => pref.trim(),
    };
    tf(
        "settings.drivers.offline_fallback_item",
        &[("name", readable)],
    )
}

/// 将已离线的虚拟声卡首选标识翻译为人类可读的下拉回退占位文案，屏蔽原始 Windows COM GUID。
fn format_offline_audio_pref_label(pref: &str) -> String {
    let stripped = strip_audio_prefix(pref.trim());
    let looks_like_raw_id = stripped.starts_with('{')
        || stripped.contains("}.{")
        || stripped.starts_with("\\\\?\\")
        || stripped.len() > 36
            && stripped
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, '-' | '{' | '}' | '.' | '_'));
    if looks_like_raw_id || stripped.is_empty() {
        t("settings.drivers.offline_audio_fallback_unknown").to_owned()
    } else {
        tf(
            "settings.drivers.offline_fallback_item",
            &[("name", stripped)],
        )
    }
}

pub use crate::console::settings_drivers_format::{
    format_virtual_audio_status, format_virtual_display_status,
    resolve_audio_driver_action, resolve_display_driver_action,
};
pub(crate) use crate::console::settings_drivers_format::non_empty_url;
