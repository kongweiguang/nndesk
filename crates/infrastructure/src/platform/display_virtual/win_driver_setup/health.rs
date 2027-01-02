//! 虚拟显示器与虚拟音频驱动只读健康状态模型及纯函数汇总规则。
//!
//! @author kongweiguang

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{MTT_VDD_CONFIG_DIR, VB_CABLE_OFFICIAL_URL};
use crate::platform::{
    virtual_display::OnlineIddInterfaces, win_audio_endpoint::PairedVirtualMicRoute,
};

/// 虚拟显示器驱动只读健康状态（供桌面设置页与 CLI 复用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum VirtualDisplayDriverHealth {
    /// 虚拟显示器驱动已就绪并可直接控制。
    Ready { driver_name: String },
    /// 检测到虚拟显示器驱动在线，但当前进程缺少控制管道或配置目录写权限。
    PermissionRestricted { driver_name: String, detail: String },
    /// 未检测到可用的虚拟显示器驱动。
    NotInstalled,
    /// 当前操作系统不支持 Windows 虚拟显示器驱动运维。
    UnsupportedPlatform { detail: String },
}

/// 虚拟音频 / 虚拟麦克风驱动只读健康状态（供桌面设置页与 CLI 复用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum VirtualAudioDriverHealth {
    /// 已检测到严格同家族成对可用的虚拟麦克风渲染端与录音端。
    Ready {
        family_name: String,
        render_device_name: String,
        capture_device_name: String,
    },
    /// 尚未启用虚拟声卡，但检测到本机 Steam 官方 WHQL 虚拟音频驱动 `.inf`，可一键启用。
    SteamDriverAvailable { inf_paths: Vec<String> },
    /// 未配置成对虚拟声卡（仅可使用扬声器语音对讲），提供官方 VB-Cable 获取链接。
    NotConfigured { download_url: String },
    /// 当前操作系统不支持 Windows 虚拟音频驱动运维。
    UnsupportedPlatform { detail: String },
}

/// 探测到的单个本机虚拟显示器驱动候选条目（供设置页「驱动」分页下拉选择与健康诊断共用）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DetectedVirtualDisplayDriver {
    /// 跨持久化与底层路由通用的稳定驱动标识（如 `mtt_vdd`、`parsec_vdd`、`amyuni_usbmmidd_v2`、`gameviewer_vdd`）。
    pub id: String,
    /// 面向用户界面展示的清晰驱动名称。
    pub display_name: String,
    /// 当前是否已完全就绪可直接建屏；`false` 表示已安装但权限受限需先修复。
    pub ready: bool,
    /// 可选补充状态说明（如权限受限原因或控制方式摘要）。
    pub detail: Option<String>,
}

/// 本机虚拟外设驱动综合健康只读报告。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DriverHealthReport {
    /// 虚拟显示器驱动状态。
    pub virtual_display: VirtualDisplayDriverHealth,
    /// 虚拟音频 / 虚拟麦克风驱动状态。
    pub virtual_audio: VirtualAudioDriverHealth,
    /// 同安装目录下是否携带包含 `.inf` 的随包虚拟屏驱动目录 `{exe_dir}\drivers\vdd`。
    pub bundled_vdd_available: bool,
    /// 随包虚拟屏驱动目录完整路径（若存在）。
    pub bundled_vdd_dir: Option<String>,
    /// `C:\VirtualDisplayDriver` 下是否存在 NNDesk 托管安装标记文件。
    pub managed_vdd_installed: bool,
    /// 本机探测到的全部虚拟显示器驱动候选列表（按默认优先级排序并去重，含权限受限条目）。
    #[serde(default)]
    pub available_display_drivers: Vec<DetectedVirtualDisplayDriver>,
    /// 本机探测到的全部严格同家族成对虚拟麦克风声卡列表（按家族优先级排序并去重）。
    #[serde(default)]
    pub available_audio_drivers: Vec<PairedVirtualMicRoute>,
    /// 本机是否检测到含 `SteamStreamingMicrophone.inf` 的 Steam 官方 WHQL 驱动（即使已安装其他第三方虚拟声卡也如实上报）。
    #[serde(default)]
    pub steam_audio_available: bool,
}

/// 写入 `C:\VirtualDisplayDriver\.nndesk-managed-vdd.json` 的托管安装元数据。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManagedVddMarker {
    pub schema_version: u32,
    pub source_inf_name: String,
    pub published_oem_inf: Option<String>,
    #[serde(default)]
    pub hardware_id: Option<String>,
    pub installed_at_unix_ms: i64,
}

/// 纯函数健康汇总输入快照，用于将真实系统探测与状态汇总规则解耦，便于零硬件确定性单测。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DriverHealthProbeInputs {
    /// 当前真实在线的 IddCx 驱动接口快照。
    pub online_interfaces: OnlineIddInterfaces,
    /// 通过显示适配器枚举识别到的可用虚拟屏驱动名称（若存在，向后兼容单值输入）。
    pub usable_display_driver_name: Option<String>,
    /// 通过显示适配器枚举识别到的全部可用虚拟屏驱动列表 `(stable_id, display_name)`。
    pub usable_display_drivers: Vec<(String, String)>,
    /// 当 MttVDD 管道在线时，`C:\VirtualDisplayDriver` 是否对当前普通用户可写。
    pub mtt_config_dir_writable: bool,
    /// 当前检测到的成对可用虚拟麦克风路由（若存在，向后兼容单值输入）。
    pub paired_virtual_mic: Option<PairedVirtualMicRoute>,
    /// 当前检测到的全部成对可用虚拟麦克风路由列表。
    pub available_paired_virtual_mics: Vec<PairedVirtualMicRoute>,
    /// 本机探测到的 Steam 官方 WHQL 虚拟音频 `.inf` 路径列表。
    pub steam_audio_infs: Vec<PathBuf>,
    /// 随包虚拟屏驱动目录路径（仅当目录存在且包含 `.inf` 时为 `Some`）。
    pub bundled_vdd_dir: Option<PathBuf>,
    /// 是否存在 NNDesk 托管安装的虚拟屏驱动标记。
    pub managed_vdd_installed: bool,
}

/// 纯函数：根据探测快照汇总 `DriverHealthReport`。
///
/// 规则说明：
/// - 虚拟屏：仅当存在真实可握手驱动（MttVDD 管道在线无拒访且目录可写，或 Parsec/Amyuni 在线）或已挂载可用虚拟显示适配器时报告 `Ready`；
///   无其他可用驱动且 MttVDD 管道拒访或配置目录不可写时准确报告 `PermissionRestricted`，与 `evaluate_virtual_display_capability` 保持严格一致；
///   其余情况（含仅有未接 IOCTL 的 `sudo_vda_online` 且无可用显示适配器时）报告 `NotInstalled`；
/// - 虚拟音频：存在严格成对虚拟声卡即报告 `Ready`；否则仅当本机存在含 `SteamStreamingMicrophone.inf` 的 Steam WHQL 驱动时报告 `SteamDriverAvailable`；
///   其余情况报告 `NotConfigured` 并附带安全 HTTPS `VB_CABLE_OFFICIAL_URL`。
pub fn summarize_driver_health(inputs: DriverHealthProbeInputs) -> DriverHealthReport {
    let mtt_pipe_ready = inputs.online_interfaces.mtt_vdd_pipe_online
        && !inputs.online_interfaces.mtt_vdd_pipe_access_denied;
    let mtt_pnp_ready = inputs.online_interfaces.mtt_vdd_pnp_ready
        && !inputs.online_interfaces.mtt_vdd_pipe_access_denied;
    let mtt_online = mtt_pipe_ready || mtt_pnp_ready;
    let mtt_ready = mtt_online && inputs.mtt_config_dir_writable;
    let other_connectable_label = if inputs.online_interfaces.parsec_vdd_online {
        Some("Parsec Virtual Display Adapter")
    } else if inputs.online_interfaces.amyuni_vdd_online {
        Some("Amyuni Virtual Display (usbmmidd_v2)")
    } else {
        None
    };
    let usable_adapter_name = inputs
        .usable_display_driver_name
        .filter(|s| !s.trim().is_empty());

    let virtual_display = if mtt_ready {
        VirtualDisplayDriverHealth::Ready {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
        }
    } else if let Some(label) = other_connectable_label {
        VirtualDisplayDriverHealth::Ready {
            driver_name: label.to_owned(),
        }
    } else if let Some(ref name) = usable_adapter_name {
        VirtualDisplayDriverHealth::Ready {
            driver_name: name.clone(),
        }
    } else if inputs.online_interfaces.mtt_vdd_pipe_access_denied {
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
            detail: "虚拟显示器驱动拒绝访问，请以管理员身份运行并修复驱动权限".to_owned(),
        }
    } else if mtt_online && !inputs.mtt_config_dir_writable {
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
            detail: format!("{MTT_VDD_CONFIG_DIR} 目录不可写，请修复目录权限后重试"),
        }
    } else if inputs.online_interfaces.mtt_vdd_pnp_query_failed {
        VirtualDisplayDriverHealth::PermissionRestricted {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
            detail: "虚拟显示器驱动状态查询失败，请检查系统权限或设备管理器".to_owned(),
        }
    } else {
        VirtualDisplayDriverHealth::NotInstalled
    };

    let mut available_display_drivers: Vec<DetectedVirtualDisplayDriver> = Vec::new();
    let mut push_display = |entry: DetectedVirtualDisplayDriver| {
        if !available_display_drivers
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&entry.id))
        {
            available_display_drivers.push(entry);
        }
    };
    if mtt_ready {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: true,
            detail: Some("支持动态插拔与高刷虚拟屏".to_owned()),
        });
    } else if inputs.online_interfaces.mtt_vdd_pipe_access_denied {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: false,
            detail: Some("驱动拒绝访问，请以管理员身份修复权限".to_owned()),
        });
    } else if mtt_online && !inputs.mtt_config_dir_writable {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: false,
            detail: Some(format!("{MTT_VDD_CONFIG_DIR} 目录不可写，请修复目录权限")),
        });
    } else if inputs.online_interfaces.mtt_vdd_pnp_query_failed {
        push_display(DetectedVirtualDisplayDriver {
            id: "mtt_vdd".to_owned(),
            display_name: "Virtual Display Driver (MttVDD)".to_owned(),
            ready: false,
            detail: Some("驱动状态查询失败，请检查系统权限或设备管理器".to_owned()),
        });
    }
    if inputs.online_interfaces.parsec_vdd_online {
        push_display(DetectedVirtualDisplayDriver {
            id: "parsec_vdd".to_owned(),
            display_name: "Parsec Virtual Display Adapter".to_owned(),
            ready: true,
            detail: Some("支持动态插拔与保活心跳".to_owned()),
        });
    }
    if inputs.online_interfaces.amyuni_vdd_online {
        push_display(DetectedVirtualDisplayDriver {
            id: "amyuni_usbmmidd_v2".to_owned(),
            display_name: "Amyuni Virtual Display (usbmmidd_v2)".to_owned(),
            ready: true,
            detail: Some("支持槽位插拔虚拟屏".to_owned()),
        });
    }
    for (id, name) in &inputs.usable_display_drivers {
        let trimmed_name = name.trim();
        let trimmed_id = id.trim();
        if !trimmed_name.is_empty() && !trimmed_id.is_empty() {
            push_display(DetectedVirtualDisplayDriver {
                id: trimmed_id.to_owned(),
                display_name: trimmed_name.to_owned(),
                ready: true,
                detail: Some("已挂载可用虚拟显示适配器".to_owned()),
            });
        }
    }
    if let Some(ref name) = usable_adapter_name {
        let inferred_id = infer_display_driver_id_from_name(name);
        push_display(DetectedVirtualDisplayDriver {
            id: inferred_id.to_owned(),
            display_name: name.clone(),
            ready: true,
            detail: Some("已挂载可用虚拟显示适配器".to_owned()),
        });
    }

    let mut available_audio_drivers = inputs.available_paired_virtual_mics;
    if let Some(paired) = inputs.paired_virtual_mic {
        let exists = available_audio_drivers.iter().any(|item| {
            item.family == paired.family
                && item
                    .capture_device_id
                    .eq_ignore_ascii_case(&paired.capture_device_id)
        });
        if !exists {
            available_audio_drivers.insert(0, paired);
        }
    }
    let steam_audio_available = has_steam_microphone_inf(&inputs.steam_audio_infs);

    let virtual_audio = if let Some(paired) = available_audio_drivers.first() {
        VirtualAudioDriverHealth::Ready {
            family_name: paired.family.display_name().to_owned(),
            render_device_name: paired.render_device_name.clone(),
            capture_device_name: paired.capture_device_name.clone(),
        }
    } else if steam_audio_available {
        VirtualAudioDriverHealth::SteamDriverAvailable {
            inf_paths: inputs
                .steam_audio_infs
                .into_iter()
                .map(|p| p.display().to_string())
                .collect(),
        }
    } else {
        VirtualAudioDriverHealth::NotConfigured {
            download_url: VB_CABLE_OFFICIAL_URL.to_owned(),
        }
    };

    let bundled_vdd_available = inputs.bundled_vdd_dir.is_some();
    let bundled_vdd_dir = inputs
        .bundled_vdd_dir
        .map(|path| path.display().to_string());

    DriverHealthReport {
        virtual_display,
        virtual_audio,
        bundled_vdd_available,
        bundled_vdd_dir,
        managed_vdd_installed: inputs.managed_vdd_installed,
        available_display_drivers,
        available_audio_drivers,
        steam_audio_available,
    }
}

/// 根据已识别的虚拟显示器驱动展示名推导稳定标识，用于兼容仅传入单值名称的探测输入。
fn infer_display_driver_id_from_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nndesk") {
        "nndesk_idd"
    } else if lower.contains("sudo") {
        "sudo_vda"
    } else if lower.contains("mttvdd") || lower.contains("iddsample") {
        "mtt_vdd"
    } else if lower.contains("parsec") {
        "parsec_vdd"
    } else if lower.contains("amyuni") || lower.contains("usbmmidd") {
        "amyuni_usbmmidd_v2"
    } else if lower.contains("gameviewer") || lower.contains("uu") {
        "gameviewer_vdd"
    } else if lower.contains("oray") || lower.contains("todesk") {
        "oray_vdd"
    } else {
        "third_party_vdd"
    }
}

/// 判断给定 Steam 驱动 `.inf` 列表中是否包含必需的 `SteamStreamingMicrophone.inf`。
///
/// 设计原因：该函数属于跨平台可测试的纯逻辑汇总，调用方或单元测试在非 Windows 宿主上可能传入反斜杠分隔的
/// Windows 路径；若仅依赖 `Path::file_name()` 在 Unix 上无法识别 `\` 分隔符。此处统一按 `\` 与 `/` 取末段
/// 文件名做 ASCII 大小写无关比对，保证 Windows/Linux/macOS 判定完全一致。
fn has_steam_microphone_inf(infs: &[PathBuf]) -> bool {
    infs.iter().any(|path| {
        let raw = path.to_string_lossy();
        raw.rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("SteamStreamingMicrophone.inf"))
    })
}
