//! Windows IddCx 虚拟显示器生产级驱动握手状态机：MttVDD 管道、Parsec VDD（100ms 心跳）与 Amyuni `usbmmidd_v2` 编排。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use serde::{Deserialize, Serialize};

pub use crate::platform::win_idd_ioctl::{
    WindowsIddDriverTransport, encode_amyuni_plug_packet, encode_parsec_remove_buffer,
};
use crate::{
    error::InfraError,
    platform::win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError},
};

/// 手动扩展虚拟显示器槽位上限（0..3，最多动态挂载 3 块扩展虚拟屏）。
pub const MAX_EXTENDED_VIRTUAL_DISPLAYS: usize = 3;
/// 宿主机活跃物理屏 + 虚拟屏总数量硬上限（5 块）。
pub const MAX_TOTAL_ACTIVE_DISPLAYS: usize = 5;
/// Amyuni `usbmmidd_v2` 设备接口类 GUID：`{b5ffd75f-da40-4353-8ff8-b6daf6f1d8ca}`。
pub const AMYUNI_USBMMIDD_GUID_U128: u128 = 0xb5ffd75f_da40_4353_8ff8_b6daf6f1d8ca;
/// Amyuni `usbmmidd_v2` 插拔虚拟屏 `DeviceIoControl` 控制码（`0x00234004`）。
pub const AMYUNI_IOCTL_PLUG: u32 = 0x0023_4004;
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

/// 结构化虚拟显示器故障诊断分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum VirtualDisplayDiagKind {
    ElevationRequired,
    DriverNotInstalled,
    SlotLimitExceeded,
    DriverHandshakeTimeout,
    DisplayModeRejected,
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
    /// 探测被控端主硬件编码独显及其 LUID。
    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding>;

    /// 通过 MttVDD 同步设置活跃虚拟屏总数并绑定目标 GPU。
    fn mtt_set_display_count(
        &self,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
    ) -> Result<(), MttVddOpError>;

    /// 通过 Parsec VDD `VDD_IOCTL_ADD` 新增一块虚拟屏并返回 0-based `driver_index`。
    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic>;

    /// 通过 Parsec VDD `VDD_IOCTL_REMOVE` 移除指定 `driver_index` 虚拟屏。
    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic>;

    /// 发送一次 Parsec VDD `VDD_IOCTL_UPDATE` 保活心跳。
    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic>;

    /// 通过 Amyuni `usbmmidd_v2` 按槽位插屏或拔屏。
    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic>;
}

struct ParsecKeepaliveHandle {
    stop_pair: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl ParsecKeepaliveHandle {
    fn spawn(transport: Arc<dyn IddDriverTransport>) -> Result<Self, InfraError> {
        let stop_pair = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_pair = Arc::clone(&stop_pair);
        let join = thread::Builder::new()
            .name("nndesk-parsec-vdd-keepalive".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*worker_pair;
                let _ = transport.parsec_ping_keepalive();
                loop {
                    let Ok(guard) = lock.lock() else { break };
                    if *guard {
                        break;
                    }
                    match cvar.wait_timeout(guard, PARSEC_KEEPALIVE_INTERVAL) {
                        Ok((g, _)) if *g => break,
                        Ok((g, _)) => {
                            drop(g);
                            let _ = transport.parsec_ping_keepalive();
                        }
                        Err(_) => break,
                    }
                }
            })
            .map_err(|err| InfraError::VirtualDisplay {
                reason: format!("启动 Parsec VDD 100ms 保活心跳线程失败：{err}"),
            })?;
        Ok(Self {
            stop_pair,
            join: Some(join),
        })
    }

    fn stop(&mut self) {
        let (lock, cvar) = &*self.stop_pair;
        if let Ok(mut stop) = lock.lock() {
            *stop = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ParsecKeepaliveHandle {
    fn drop(&mut self) {
        self.stop();
    }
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

/// 生产级 IddCx 多驱动插拔屏协调器。
pub struct IddDriverController {
    transport: Arc<dyn IddDriverTransport>,
    state: Mutex<ControllerInner>,
}

#[derive(Default)]
struct ControllerInner {
    active_slots: Vec<PluggedIddSlot>,
    parsec_keepalive: Option<ParsecKeepaliveHandle>,
}

impl Default for IddDriverController {
    fn default() -> Self {
        Self::system()
    }
}

impl IddDriverController {
    /// 构造绑定真实 Windows 管道与 `DeviceIoControl` 的生产控制器。
    pub fn system() -> Self {
        Self::with_transport(Arc::new(WindowsIddDriverTransport::new()))
    }

    /// 注入自定义底层驱动传输。
    pub fn with_transport(transport: Arc<dyn IddDriverTransport>) -> Self {
        Self {
            transport,
            state: Mutex::new(ControllerInner::default()),
        }
    }

    /// 按优先级（`MttVDD -> Parsec VDD -> Amyuni usbmmidd_v2`）为指定 `slot` 执行真实插屏握手。
    pub fn plug_in_slot(
        &self,
        slot: u8,
        width: u32,
        height: u32,
        refresh_hz: u16,
        mode: VirtualDisplayMountMode,
    ) -> Result<(IddDriverProtocol, u16), VirtualDisplayDiagnostic> {
        let mut guard = self.state.lock().map_err(|_| VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            user_action_hint: "请重启被控端服务后重试".to_owned(),
        })?;
        if let Some(existing) = guard.active_slots.iter().find(|item| item.slot == slot) {
            return Ok((existing.protocol, existing.driver_index));
        }

        let target_mtt_count =
            u8::try_from(guard.active_slots.len().saturating_add(1)).unwrap_or(1);
        let encode_gpu = self.transport.probe_encode_gpu();
        let mut elevation_denied: Option<String> = None;

        match self.transport.mtt_set_display_count(
            target_mtt_count,
            encode_gpu.as_ref(),
            Some((width, height, refresh_hz)),
        ) {
            Ok(()) => {
                let idx = u16::from(slot);
                guard.active_slots.push(PluggedIddSlot {
                    slot,
                    protocol: IddDriverProtocol::MttVdd,
                    driver_index: idx,
                    device_name: String::new(),
                    mode,
                });
                return Ok((IddDriverProtocol::MttVdd, idx));
            }
            Err(MttVddOpError::ElevationRequired(reason)) => elevation_denied = Some(reason),
            Err(_) => {}
        }

        match self.transport.parsec_add_display() {
            Ok(driver_index) => {
                if guard.parsec_keepalive.is_none() {
                    match ParsecKeepaliveHandle::spawn(Arc::clone(&self.transport)) {
                        Ok(hb) => guard.parsec_keepalive = Some(hb),
                        Err(err) => {
                            let _ = self.transport.parsec_remove_display(driver_index);
                            return Err(VirtualDisplayDiagnostic {
                                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                                message: format!("Parsec VDD 100ms 保活线程启动失败：{err}"),
                                user_action_hint: "请检查系统线程资源或改用 WHQL MttVDD 驱动"
                                    .to_owned(),
                            });
                        }
                    }
                }
                guard.active_slots.push(PluggedIddSlot {
                    slot,
                    protocol: IddDriverProtocol::ParsecVdd,
                    driver_index,
                    device_name: String::new(),
                    mode,
                });
                return Ok((IddDriverProtocol::ParsecVdd, driver_index));
            }
            Err(diag) if diag.kind == VirtualDisplayDiagKind::ElevationRequired => {
                elevation_denied.get_or_insert(diag.message);
            }
            Err(_) => {}
        }

        match self.transport.amyuni_set_slot(slot, true) {
            Ok(()) => {
                let idx = u16::from(slot);
                guard.active_slots.push(PluggedIddSlot {
                    slot,
                    protocol: IddDriverProtocol::AmyuniUsbmmiddV2,
                    driver_index: idx,
                    device_name: String::new(),
                    mode,
                });
                return Ok((IddDriverProtocol::AmyuniUsbmmiddV2, idx));
            }
            Err(diag) if diag.kind == VirtualDisplayDiagKind::ElevationRequired => {
                elevation_denied.get_or_insert(diag.message);
            }
            Err(_) => {}
        }

        if let Some(reason) = elevation_denied {
            return Err(VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: reason,
                user_action_hint: "请以管理员提权运行或启动 NNDesk Windows 系统服务".to_owned(),
            });
        }
        Err(VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: "未检测到可握手的签名 IddCx 虚拟显示器驱动（MttVDD / Parsec VDD / Amyuni）"
                .to_owned(),
            user_action_hint: "请安装 WHQL 签名开源 Virtual-Display-Driver (MttVDD) 后重试"
                .to_owned(),
        })
    }

    /// 按槽位精确拔除单块虚拟显示器；最后一个 Parsec 槽位拔除后自动停止 100ms 保活线程。
    pub fn unplug_slot(&self, slot: u8) -> Result<(), InfraError> {
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        let Some(pos) = guard.active_slots.iter().position(|item| item.slot == slot) else {
            return Ok(());
        };
        let removed = guard.active_slots.remove(pos);
        let remaining_mtt = guard
            .active_slots
            .iter()
            .filter(|s| s.protocol == IddDriverProtocol::MttVdd)
            .count() as u8;
        let has_remaining_parsec = guard
            .active_slots
            .iter()
            .any(|s| s.protocol == IddDriverProtocol::ParsecVdd);
        if !has_remaining_parsec && let Some(mut hb) = guard.parsec_keepalive.take() {
            hb.stop();
        }
        drop(guard);
        self.unplug_driver_entry(&removed, remaining_mtt)
    }

    /// 拔除指定的持久化槽位记录（供冷启动自愈回收）。
    pub fn unplug_persisted_slots(&self, slots: &[PluggedIddSlot]) -> Result<(), InfraError> {
        if let Ok(mut guard) = self.state.lock() {
            guard.active_slots.clear();
            if let Some(mut hb) = guard.parsec_keepalive.take() {
                hb.stop();
            }
        }
        let mut errors = Vec::new();
        let mut mtt_done = false;
        for item in slots {
            if item.protocol == IddDriverProtocol::MttVdd {
                if !mtt_done {
                    mtt_done = true;
                    if let Err(err) = self.unplug_driver_entry(item, 0) {
                        errors.push(err.to_string());
                    }
                }
            } else if let Err(err) = self.unplug_driver_entry(item, 0) {
                errors.push(err.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(InfraError::VirtualDisplay {
                reason: format!(
                    "冷启动回收虚拟显示器驱动槽位部分失败：{}",
                    errors.join("；")
                ),
            })
        }
    }

    /// 返回当前活跃的驱动槽位列表与 Parsec 心跳运行状态。
    pub fn active_slots_and_heartbeat(&self) -> (Vec<PluggedIddSlot>, bool) {
        self.state
            .lock()
            .map(|g| (g.active_slots.clone(), g.parsec_keepalive.is_some()))
            .unwrap_or_default()
    }

    fn unplug_driver_entry(
        &self,
        entry: &PluggedIddSlot,
        remaining_mtt: u8,
    ) -> Result<(), InfraError> {
        match entry.protocol {
            IddDriverProtocol::MttVdd => {
                let gpu = self.transport.probe_encode_gpu();
                self.transport
                    .mtt_set_display_count(remaining_mtt, gpu.as_ref(), None)
                    .map_err(MttVddOpError::into_infra_error)
            }
            IddDriverProtocol::ParsecVdd => self
                .transport
                .parsec_remove_display(entry.driver_index)
                .map_err(VirtualDisplayDiagnostic::into_infra_error),
            IddDriverProtocol::AmyuniUsbmmiddV2 => self
                .transport
                .amyuni_set_slot(entry.slot, false)
                .map_err(VirtualDisplayDiagnostic::into_infra_error),
            IddDriverProtocol::PreAttachedIdd => Ok(()),
        }
    }
}

impl Drop for IddDriverController {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock()
            && let Some(mut hb) = guard.parsec_keepalive.take()
        {
            hb.stop();
        }
    }
}
