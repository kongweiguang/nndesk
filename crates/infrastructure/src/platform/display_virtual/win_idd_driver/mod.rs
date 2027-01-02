//! Windows IddCx 虚拟显示器生产级驱动握手状态机：MttVDD 管道、Parsec VDD（100ms 心跳）与 Amyuni `usbmmidd_v2` 编排。
//!
//! @author kongweiguang

mod counts;
mod plug;
mod rebinding;
mod types;
mod unplug;
mod unplug_mtt;

use std::sync::{Arc, Mutex, MutexGuard};

use rebinding::ParsecKeepaliveHandle;
pub use types::{
    AMYUNI_IOCTL_PLUG, AMYUNI_USBMMIDD_GUID_U128, IddDriverProtocol, IddDriverTransport,
    MAX_EXTENDED_VIRTUAL_DISPLAYS, MAX_TOTAL_ACTIVE_DISPLAYS, PARSEC_KEEPALIVE_INTERVAL,
    PARSEC_VDD_ADAPTER_GUID_U128, PARSEC_VDD_IOCTL_ADD, PARSEC_VDD_IOCTL_REMOVE,
    PARSEC_VDD_IOCTL_UPDATE, PARSEC_VDD_IOCTL_VERSION, PluggedIddSlot, SUDO_VDA_INTERFACE_GUID_U128,
    VirtualDisplayDiagKind, VirtualDisplayDiagnostic, VirtualDisplayMountMode,
    should_fallback_after_plug_diagnostic, validate_virtual_slot_quota,
};

pub use crate::platform::win_idd_ioctl::{
    WindowsIddDriverTransport, encode_amyuni_plug_packet, encode_parsec_remove_buffer,
};
use crate::{error::InfraError, platform::win_idd_mtt::MttVddOpError};

/// 生产级 IddCx 多驱动插拔屏协调器。
pub struct IddDriverController {
    transport: Arc<dyn IddDriverTransport>,
    state: Mutex<ControllerInner>,
    /// 串行化控制器的写操作（跨 transport/CCD I/O），但状态互斥锁始终在 I/O 前释放，
    /// 保证 `active_slots_and_heartbeat` 等查询与 SetupAPI/PnP 长等待互不阻塞。
    mutation_gate: Mutex<()>,
}

#[derive(Default)]
struct ControllerInner {
    active_slots: Vec<PluggedIddSlot>,
    protected_mtt: Vec<PluggedIddSlot>,
    mtt_inventory: counts::MttInventory,
    /// 上次核对时确认在线的冷启动旧屏槽位，卸载与逐个释放只按这份实时数据递减。
    mtt_live_protected: Vec<u8>,
    /// 最近一次归零已覆盖的旧屏集合，批量清记录时用于跳过重复的全局写入。
    mtt_zero_covered: Option<Vec<PluggedIddSlot>>,
    /// 最近一次 PnP 重启后旧输出名到新输出名的映射，等待端口句柄同步消费。
    device_rebindings: Vec<(String, String)>,
    parsec_keepalive: Option<ParsecKeepaliveHandle>,
    preferred_driver: Option<String>,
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
            mutation_gate: Mutex::new(()),
        }
    }

    /// 设置用户首选的虚拟显示器驱动标识（`None` 或 `"auto"` 表示按默认优先级自动选择）。
    pub fn set_preferred_driver(&self, preferred: Option<String>) {
        let normalized = preferred
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        if let Ok(mut guard) = self.state.lock() {
            guard.preferred_driver = normalized;
        }
    }

    /// 读取当前生效的用户首选虚拟显示器驱动标识（`None` 表示自动选择）。
    pub fn preferred_driver(&self) -> Option<String> {
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.preferred_driver.clone())
    }

    /// 获取控制器状态互斥锁；锁中毒时返回明确诊断错误（不可伪装成驱动缺失触发回退）。
    fn lock_state_diag(&self) -> Result<MutexGuard<'_, ControllerInner>, VirtualDisplayDiagnostic> {
        self.state.lock().map_err(|_| VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverFailed,
            message: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            user_action_hint: "请重启被控端服务后重试".to_owned(),
        })
    }

    /// 获取控制器写操作闸门（不持有状态锁，允许查询在 PnP/CCD 长等待期间正常返回）。
    fn lock_mutation_gate(&self) -> Result<MutexGuard<'_, ()>, VirtualDisplayDiagnostic> {
        self.mutation_gate
            .lock()
            .map_err(|_| VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverFailed,
                message: "IddCx 驱动控制器操作锁已中毒".to_owned(),
                user_action_hint: "请重启被控端服务后重试".to_owned(),
            })
    }

    /// 取出并清空最近一次 PnP 重启产生的旧输出名重排映射，供端口同步持久化句柄。
    pub fn take_device_rebindings(&self) -> Result<Vec<(String, String)>, InfraError> {
        self.state
            .lock()
            .map(|mut guard| std::mem::take(&mut guard.device_rebindings))
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            })
    }

    /// 查询指定槽位/设备是否由 MttVDD 池事务接管 CCD 分离（避免调用方重复分离）。
    pub fn mtt_pool_owns_ccd_detach(
        &self,
        slot: Option<u8>,
        device_name: &str,
    ) -> Result<bool, InfraError> {
        let guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        Ok(guard
            .active_slots
            .iter()
            .chain(guard.protected_mtt.iter())
            .any(|entry| {
                entry.protocol == IddDriverProtocol::MttVdd
                    && (entry.device_name.is_empty()
                        || entry.device_name.eq_ignore_ascii_case(device_name))
                    && slot.is_none_or(|slot| entry.slot == slot)
            }))
    }

    /// 把 MttVdd 结构化错误转换为统一诊断，保留并发占用/防黑屏/提权/超时语义。
    fn mtt_error_diag(err: MttVddOpError) -> VirtualDisplayDiagnostic {
        match err {
            MttVddOpError::ElevationRequired(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::ElevationRequired,
                message: reason,
                user_action_hint: "请以管理员提权运行或启动 NNDesk Windows 系统服务".to_owned(),
            },
            MttVddOpError::Busy(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverBusy,
                message: reason,
                user_action_hint: "其它进程正在使用虚拟显示器，请稍后重试".to_owned(),
            },
            MttVddOpError::WouldBlackout(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::WouldBlackout,
                message: reason,
                user_action_hint: "当前为唯一活跃显示器，已保留以防止黑屏".to_owned(),
            },
            MttVddOpError::Timeout(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverHandshakeTimeout,
                message: reason,
                user_action_hint: "请检查 MttVDD 设备状态后重试".to_owned(),
            },
            MttVddOpError::RollbackPending(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverFailed,
                message: reason,
                user_action_hint: "请重启 NNDesk 服务后重试".to_owned(),
            },
            MttVddOpError::PipeUnavailable(reason) => VirtualDisplayDiagnostic {
                kind: VirtualDisplayDiagKind::DriverNotInstalled,
                message: reason,
                user_action_hint: "请安装 WHQL 签名开源 Virtual-Display-Driver (MttVDD) 后重试"
                    .to_owned(),
            },
            MttVddOpError::PnpFailed(reason) | MttVddOpError::IoFailure(reason) => {
                VirtualDisplayDiagnostic {
                    kind: VirtualDisplayDiagKind::DriverFailed,
                    message: reason,
                    user_action_hint: "请检查 WHQL 签名 MttVDD 驱动与配置目录权限".to_owned(),
                }
            }
        }
    }

    /// 在 PnP 到达并激活虚拟显示适配器后，将实际 `\\.\DISPLAY#` 设备名回填到对应活跃槽位。
    ///
    /// 设计原因：插屏握手瞬间操作系统尚未分配 GDI 设备名，原实现将槽位 `device_name` 滞空；
    /// 激活成功后立即回填，保证控制器内存态与 `virtual_display_state.json` 持久化状态单一数据源一致。
    pub fn bind_slot_device_name(
        &self,
        slot: u8,
        device_name: impl Into<String>,
    ) -> Result<bool, InfraError> {
        let name = device_name.into();
        let _gate = self
            .mutation_gate
            .lock()
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器操作锁已中毒".to_owned(),
            })?;
        let mut guard = self.state.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
        })?;
        if let Some(entry) = guard.active_slots.iter_mut().find(|item| item.slot == slot) {
            entry.device_name = name;
            return Ok(true);
        }
        Ok(false)
    }

    /// 返回当前活跃的驱动槽位列表与 Parsec 心跳运行状态；状态锁中毒显式报错。
    pub fn active_slots_and_heartbeat(&self) -> Result<(Vec<PluggedIddSlot>, bool), InfraError> {
        self.state
            .lock()
            .map(|g| (g.active_slots.clone(), g.parsec_keepalive.is_some()))
            .map_err(|_| InfraError::VirtualDisplay {
                reason: "IddCx 驱动控制器状态锁已中毒".to_owned(),
            })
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
