//! Windows IddCx 虚拟显示器协议常量、诊断类型、槽位配额校验与底层传输特征定义。
//!
//! @author kongweiguang

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{
    error::InfraError,
    platform::win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError},
};

/// 手动扩展虚拟显示器槽位上限（0..3，最多动态挂载 3 块扩展虚拟屏）。
pub const MAX_EXTENDED_VIRTUAL_DISPLAYS: usize = 3;
/// 宿主机活跃物理屏 + 虚拟屏总数量硬上限（5 块）。
pub const MAX_TOTAL_ACTIVE_DISPLAYS: usize = 5;
/// Amyuni `usbmmidd_v2`设备接口类 GUID：`{b5ffd75f-da40-4353-8ff8-b6daf6f1d8ca}`。
pub const AMYUNI_USBMMIDD_GUID_U128: u128 = 0xb5ffd75f_da40_4353_8ff8_b6daf6f1d8ca;
/// Amyuni `usbmmidd_v2` 插拔虚拟屏 `DeviceIoControl` 控制码（`0x00234004`）。
pub const AMYUNI_IOCTL_PLUG: u32 = 0x0023_4004;
/// SudoVDA（SudoMaker Virtual Display Adapter）设备接口 GUID：`{e5bcc234-1e0c-418a-a0d4-ef8b7501414d}`。
pub const SUDO_VDA_INTERFACE_GUID_U128: u128 = 0xe5bcc234_1e0c_418a_a0d4_ef8b7501414d;
/// Parsec Virtual Display Adapter 设备接口 GUID：`{00b41627-04c4-429e-a26e-0265cf50c8fa}`。
pub const PARSEC_VDD_ADAPTER_GUID_U128: u128 = 0x00b41627_04c4_429e_a26e_0265cf50c8fa;
/// Parsec VDD 新增虚拟显示器槽位 IOCTL。
pub const PARSEC_VDD_IOCTL_ADD: u32 = 0x0022_e004;
/// Parsec VDD 按大端 `u16` 槽位索引移除虚拟显示器 IOCTL。
pub const PARSEC_VDD_IOCTL_REMOVE: u32 = 0x0022_a008;
/// Parsec VDD 心跳保活 IOCTL。
pub const PARSEC_VDD_IOCTL_UPDATE: u32 = 0x0022_a00c;
/// Parsec VDD 查询驱动次版本号 IOCTL。
pub const PARSEC_VDD_IOCTL_VERSION: u32 = 0x0022_e010;
/// Parsec VDD 保活心跳发送间隔（100ms）。
pub const PARSEC_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(100);

/// 虚拟显示器挂载运行模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayMountMode {
    #[default]
    Extended,
    HeadlessPrimary,
    SuperScreenExclusive,
}

/// 实际执行插拔屏握手的底层 IddCx 驱动协议家族。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum IddDriverProtocol {
    MttVdd,
    ParsecVdd,
    AmyuniUsbmmiddV2,
    PreAttachedIdd,
}

impl IddDriverProtocol {
    /// 返回跨配置持久化与 UI 下拉选择器通用的稳定协议标识。
    pub const fn stable_id(self) -> &'static str {
        match self {
            Self::MttVdd => "mtt_vdd",
            Self::ParsecVdd => "parsec_vdd",
            Self::AmyuniUsbmmiddV2 => "amyuni_usbmmidd_v2",
            Self::PreAttachedIdd => "pre_attached_idd",
        }
    }

    /// 将用户选择的驱动标识或展示名解析为对应的主动 IddCx 协议（不匹配则返回 `None`）。
    pub fn from_selector(selector: &str) -> Option<Self> {
        let lower = selector.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "auto" {
            return None;
        }
        if lower == "mtt_vdd"
            || lower.contains("mttvdd")
            || lower.contains("iddsample")
            || lower.contains("mikethetech")
        {
            return Some(Self::MttVdd);
        }
        if lower == "parsec_vdd" || lower.contains("parsec") {
            return Some(Self::ParsecVdd);
        }
        if lower == "amyuni_usbmmidd_v2" || lower.contains("amyuni") || lower.contains("usbmmidd") {
            return Some(Self::AmyuniUsbmmiddV2);
        }
        None
    }
}

/// 结构化虚拟显示器故障诊断分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDiagKind {
    ElevationRequired,
    DriverNotInstalled,
    SlotLimitExceeded,
    DriverHandshakeTimeout,
    DisplayModeRejected,
    DriverBusy,
    WouldBlackout,
    /// 驱动已存在但事务失败（PnP/I/O/回滚未完成），必须直接向上抛出，绝不降级抢占其它驱动。
    DriverFailed,
}

/// 仅当诊断明确表示驱动缺失/不可用时才允许回退探测已挂载的第三方虚拟适配器。
pub const fn should_fallback_after_plug_diagnostic(kind: VirtualDisplayDiagKind) -> bool {
    matches!(kind, VirtualDisplayDiagKind::DriverNotInstalled)
}

/// 面向应用层与 UI 引导弹窗的结构化诊断详情。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VirtualDisplayDiagnostic {
    pub kind: VirtualDisplayDiagKind,
    pub message: String,
    pub user_action_hint: String,
}

impl VirtualDisplayDiagnostic {
    /// 转换为基础设施层强类型错误。
    pub fn into_infra_error(self) -> InfraError {
        let full = format!("{}（建议操作：{}）", self.message, self.user_action_hint);
        match self.kind {
            VirtualDisplayDiagKind::ElevationRequired => InfraError::PermissionDenied {
                action: "virtual_display_idd",
                reason: full,
            },
            VirtualDisplayDiagKind::SlotLimitExceeded => {
                InfraError::invalid_input("virtual_display.slot", full)
            }
            VirtualDisplayDiagKind::DriverBusy => InfraError::Conflict { reason: full },
            VirtualDisplayDiagKind::WouldBlackout => InfraError::WouldBlackout { reason: full },
            VirtualDisplayDiagKind::DriverFailed => InfraError::VirtualDisplay { reason: full },
            _ => InfraError::VirtualDisplay { reason: full },
        }
    }
}

/// 校验扩展虚拟屏（最多 3 块）与活跃总屏数（物理 + 虚拟最多 5 块）配额红线。
pub fn validate_virtual_slot_quota(
    slot: u8,
    current_virtual_count: usize,
    active_physical_count: usize,
    mode: VirtualDisplayMountMode,
) -> Result<(), VirtualDisplayDiagnostic> {
    if usize::from(slot) >= MAX_EXTENDED_VIRTUAL_DISPLAYS {
        return Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::SlotLimitExceeded,
            message: format!(
                "虚拟显示器槽位编号 {slot} 超出允许范围（最多挂载 {MAX_EXTENDED_VIRTUAL_DISPLAYS} 块虚拟屏）"
            ),
            user_action_hint: "请复用空闲槽位或先拔除不再使用的扩展虚拟屏".to_owned(),
        });
    }
    if mode == VirtualDisplayMountMode::Extended {
        if current_virtual_count >= MAX_EXTENDED_VIRTUAL_DISPLAYS {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::SlotLimitExceeded,
                message: format!(
                    "已挂载 {current_virtual_count} 块扩展虚拟屏，达到 {MAX_EXTENDED_VIRTUAL_DISPLAYS} 块上限"
                ),
                user_action_hint: "请关闭一块现有扩展虚拟屏后再添加新屏幕".to_owned(),
            });
        }
        if active_physical_count.saturating_add(current_virtual_count) >= MAX_TOTAL_ACTIVE_DISPLAYS
        {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::SlotLimitExceeded,
                message: format!(
                    "物理屏（{active_physical_count} 块）与虚拟屏（{current_virtual_count} 块）已达 {MAX_TOTAL_ACTIVE_DISPLAYS} 块总上限"
                ),
                user_action_hint: "请切换至超级屏独占模式或移除多余扩展屏".to_owned(),
            });
        }
    }
    Ok(())
}

/// 底层 IddCx 驱动 I/O 传输抽象。
pub trait IddDriverTransport: Send + Sync {
    /// 附加单块 MttVDD 虚拟屏的唯一完整事务入口：完成 XML/PnP 事务、零闪屏复用、
    /// 有界等待与 CCD 激活；池事务是 MttVDD 数量与配置变更的单一真值源。
    fn mtt_attach_display(
        &self,
        slot: u8,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
        mode: VirtualDisplayMountMode,
        tracked_outputs: &[String],
    ) -> Result<crate::platform::mtt_vdd_pool::MttVddCountOutcome, MttVddOpError>;

    /// 分离单块 MttVDD 虚拟屏的唯一完整事务入口（`remaining_count` 可为 0 触发空闲停用）。
    fn mtt_release_display(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<crate::platform::mtt_vdd_pool::MttVddCountOutcome, MttVddOpError>;

    /// 取出最近一次事务产生的 `\.\DISPLAY#` 重排重绑映射，供控制器与端口句柄同步。
    fn take_mtt_rebindings(&self) -> Result<Vec<(String, String)>, MttVddOpError> {
        Ok(Vec::new())
    }

    /// 服务空闲回收无记录的托管 MttVDD，默认无操作。
    fn mtt_reclaim_idle(
        &self,
    ) -> Result<crate::platform::mtt_vdd_pool::MttVddIdleOutcome, MttVddOpError> {
        Ok(crate::platform::mtt_vdd_pool::MttVddIdleOutcome::AlreadyIdle)
    }

    /// 探测其它进程是否持有 MttVDD 跨进程活跃占用锁。
    fn mtt_other_process_active(&self) -> Result<bool, MttVddOpError> {
        Ok(false)
    }

    /// 启动自愈前尝试恢复上次失败/崩溃遗留的 MttVDD 事务恢复日志。
    fn mtt_recover_pending(&self) -> Result<bool, MttVddOpError> {
        Ok(false)
    }

    /// 探测被控端主硬件编码独显及其 LUID。
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding>;

    /// 通过 Parsec VDD `VDD_IOCTL_ADD` 新增一块虚拟屏并返回 0-based `driver_index`。
    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic>;

    /// 通过 Parsec VDD `VDD_IOCTL_REMOVE` 移除指定 `driver_index` 虚拟屏。
    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic>;

    /// 发送一次 Parsec VDD `VDD_IOCTL_UPDATE` 保活心跳。
    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic>;

    /// 通过 Amyuni `usbmmidd_v2` 按槽位插屏或拔屏。
    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic>;
}

/// 单个已通过 IddCx 驱动握手插入的虚拟屏槽位记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PluggedIddSlot {
    pub slot: u8,
    pub protocol: IddDriverProtocol,
    pub driver_index: u16,
    pub device_name: String,
    pub mode: VirtualDisplayMountMode,
}
