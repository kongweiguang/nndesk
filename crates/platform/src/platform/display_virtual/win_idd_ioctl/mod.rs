//! Parsec VDD 与 Amyuni `usbmmidd_v2` 底层 Win32 `cfgmgr32` 设备接口枚举与 `CreateFileW + DeviceIoControl` 实现。
//!
//! @author kongweiguang

mod sys_ioctl;

use std::sync::{Arc, Mutex};

use crate::platform::{
    mtt_vdd_pool::{MttVddCountOutcome, MttVddIdleOutcome, MttVddPool, MttVddPoolConfig},
    win_idd_driver::{
        AMYUNI_IOCTL_PLUG, IddDriverTransport, PARSEC_VDD_IOCTL_ADD, PARSEC_VDD_IOCTL_REMOVE,
        PARSEC_VDD_IOCTL_UPDATE, VirtualDisplayDiagKind, VirtualDisplayDiagnostic,
        VirtualDisplayMountMode,
    },
    win_idd_mtt::{HardwareEncodeGpuBinding, MttVddOpError, probe_primary_hardware_encode_gpu},
};

/// 构造 Amyuni `usbmmidd_v2` IOCTL `0x00234004` 的单字节插拔报文：高半字节 `0x10` 为插屏，`0x00` 为拔屏。
pub const fn encode_amyuni_plug_packet(slot: u8, plug_in: bool) -> [u8; 1] {
    let masked = slot & 0x0F;
    if plug_in { [0x10 | masked] } else { [masked] }
}

/// 构造 Parsec VDD `VDD_IOCTL_REMOVE (0x0022a008)` 所需的 32 字节定长输入缓冲（前 2 字节为大端 `u16` 索引）。
pub fn encode_parsec_remove_buffer(driver_index: u16) -> [u8; 32] {
    let mut buf = [0u8; 32];
    let be = driver_index.to_be_bytes();
    buf[0] = be[0];
    buf[1] = be[1];
    buf
}

/// 基于真实 Win32 `cfgmgr32` 设备接口枚举、`CreateFileW` 与 `DeviceIoControl` 的生产传输实现。
pub struct WindowsIddDriverTransport {
    mtt_pool: Arc<MttVddPool>,
    pending_rebindings: Mutex<Vec<(String, String)>>,
}

impl Default for WindowsIddDriverTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsIddDriverTransport {
    /// 以标准生产配置路径与真实 SetupAPI/CCD 端口构造 Windows IddCx 驱动传输器。
    pub fn new() -> Self {
        Self {
            mtt_pool: Arc::new(MttVddPool::new(
                MttVddPoolConfig::default(),
                Arc::new(crate::platform::win_mtt_pnp::WindowsMttVddPnpPort),
                Arc::new(crate::platform::mtt_vdd_pool::SystemMttVddDisplayEnumerator),
                Arc::new(crate::platform::mtt_vdd_pool::SystemMttVddCcdPort),
            )),
            pending_rebindings: Mutex::new(Vec::new()),
        }
    }

    /// 注入自定义 MttVDD 生命周期池（生产装配与集成测试共用）。
    pub fn with_mtt_pool(mtt_pool: Arc<MttVddPool>) -> Self {
        Self {
            mtt_pool,
            pending_rebindings: Mutex::new(Vec::new()),
        }
    }

    /// 记录最近事务产生的设备名重排映射；锁中毒显式报错。
    fn record_rebindings(
        &self,
        mut rebindings: Vec<(String, String)>,
    ) -> Result<(), MttVddOpError> {
        let mut guard = self
            .pending_rebindings
            .lock()
            .map_err(|_| MttVddOpError::IoFailure("MttVDD 待回填设备名队列锁已中毒".to_owned()))?;
        for pair in rebindings.drain(..) {
            if !guard.iter().any(|existing| {
                existing.0.eq_ignore_ascii_case(&pair.0) && existing.1.eq_ignore_ascii_case(&pair.1)
            }) {
                guard.push(pair);
            }
        }
        Ok(())
    }
}

impl IddDriverTransport for WindowsIddDriverTransport {
    /// 完整 MttVDD 池事务（XML/PnP/等待/CCD 激活/回滚闭环）。
    fn mtt_attach_display(
        &self,
        _slot: u8,
        count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        requested_mode: Option<(u32, u32, u16)>,
        mode: VirtualDisplayMountMode,
        tracked_outputs: &[String],
    ) -> Result<MttVddCountOutcome, MttVddOpError> {
        let result =
            self.mtt_pool
                .attach_display(count, gpu, requested_mode, mode, tracked_outputs);
        if let Ok(ref outcome) = result {
            self.record_rebindings(outcome.rebound.clone())?;
        }
        result
    }

    /// 释放路径同样走完整 MttVDD 池事务（末屏归零/防黑屏/回滚闭环）。
    fn mtt_release_display(
        &self,
        remaining_count: u8,
        gpu: Option<&HardwareEncodeGpuBinding>,
        tracked_outputs: &[String],
        target_device: Option<&str>,
    ) -> Result<MttVddCountOutcome, MttVddOpError> {
        let result =
            self.mtt_pool
                .detach_display(remaining_count, gpu, tracked_outputs, target_device);
        if let Ok(ref outcome) = result {
            self.record_rebindings(outcome.rebound.clone())?;
        }
        result
    }

    /// 取出并清空重排映射，确保控制器与端口句柄只消费一次；队列锁中毒显式报错。
    fn take_mtt_rebindings(&self) -> Result<Vec<(String, String)>, MttVddOpError> {
        self.pending_rebindings
            .lock()
            .map(|mut guard| std::mem::take(&mut *guard))
            .map_err(|_| MttVddOpError::IoFailure("MttVDD 待回填设备名队列锁已中毒".to_owned()))
    }

    /// 空闲回收：独占锁下写 count=0 并停用 PnP；无头唯一显示保持 count=1 存活。
    fn mtt_reclaim_idle(&self) -> Result<MttVddIdleOutcome, MttVddOpError> {
        self.mtt_pool.reclaim_idle()
    }

    /// 跨进程活动占用探测，供启动自愈在触碰显示/XML/PnP 前先行判断。
    fn mtt_other_process_active(&self) -> Result<bool, MttVddOpError> {
        self.mtt_pool.other_process_active()
    }

    /// 启动自愈时尝试恢复崩溃/回滚失败遗留的 MttVDD 事务恢复日志。
    fn mtt_recover_pending(&self) -> Result<bool, MttVddOpError> {
        self.mtt_pool.recover_pending()
    }

    fn probe_encode_gpu(&self) -> Option<HardwareEncodeGpuBinding> {
        probe_primary_hardware_encode_gpu()
    }

    fn parsec_add_display(&self) -> Result<u16, VirtualDisplayDiagnostic> {
        let in_buf = [0u8; 32];
        let out = sys_ioctl::parsec_ioctl(PARSEC_VDD_IOCTL_ADD, &in_buf)?;
        u16::try_from(out).map_err(|_| VirtualDisplayDiagnostic {
            kind: VirtualDisplayDiagKind::DriverNotInstalled,
            message: format!("Parsec VDD 返回异常槽位索引 {out}"),
            user_action_hint: "请检查 Parsec Virtual Display Adapter 驱动状态".to_owned(),
        })
    }

    fn parsec_remove_display(&self, driver_index: u16) -> Result<(), VirtualDisplayDiagnostic> {
        let in_buf = encode_parsec_remove_buffer(driver_index);
        let _ = sys_ioctl::parsec_ioctl(PARSEC_VDD_IOCTL_REMOVE, &in_buf)?;
        Ok(())
    }

    fn parsec_ping_keepalive(&self) -> Result<(), VirtualDisplayDiagnostic> {
        let in_buf = [0u8; 32];
        let _ = sys_ioctl::parsec_ioctl(PARSEC_VDD_IOCTL_UPDATE, &in_buf)?;
        Ok(())
    }

    fn amyuni_set_slot(&self, slot: u8, plug_in: bool) -> Result<(), VirtualDisplayDiagnostic> {
        let packet = encode_amyuni_plug_packet(slot, plug_in);
        sys_ioctl::amyuni_ioctl(AMYUNI_IOCTL_PLUG, &packet)
    }
}
