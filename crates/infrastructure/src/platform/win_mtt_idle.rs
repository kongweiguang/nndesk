//! NNDesk 托管 MttVDD 的空闲配置和冷启动回收。
//!
//! 26.12.3 的 Driver.cpp::loadSettings 会把零屏钳制为一屏。空闲时保留 XML 中的零屏意图，
//! 同时用 CCD 断开精确匹配的桌面路径，避免 SETDISPLAYCOUNT / RELOAD_DRIVER 再次挂屏。
//!
//! @author kongweiguang

use std::{collections::HashMap, fs, io::ErrorKind, path::Path, sync::Mutex};

#[cfg(windows)]
use crate::platform::{
    virtual_display_ccd::detach_matching_virtual_adapter,
    virtual_display_win::enumerate_host_display_adapters,
};
use crate::{
    error::InfraError,
    platform::{
        virtual_display::{DisplayAdapterInfo, DisplayModeCandidate},
        win_driver_setup::{
            MANAGED_VDD_MARKER_SCHEMA_VERSION, MTT_VDD_DEFAULT_HARDWARE_ID, ManagedVddMarker,
            NNDESK_MANAGED_VDD_MARKER_FILENAME,
        },
        win_idd_mtt::{
            MttVddOpError, probe_primary_hardware_encode_gpu, write_mtt_vdd_settings_xml,
        },
    },
    storage::atomic::{atomic_write_file, ensure_regular_or_missing},
};

/// 桌面端和服务使用不同的状态目录，以同一托管标记上的共享锁表示本进程仍持有屏。
/// 不新增跨进程状态文件。最后一个句柄关闭或宿主崩溃时，内核自动释放锁。
#[derive(Default)]
pub(super) struct ManagedMttUsage {
    active: Mutex<Option<fs::File>>,
}

impl ManagedMttUsage {
    /// 同一入口处理冷启动和末屏拔除，返回值表示是否受托管。未托管时由调用方决定是否执行常规拔屏。
    pub(super) fn reset_if_managed(
        &self,
        xml_path: &Path,
        disconnect: impl FnOnce() -> Result<(), InfraError>,
    ) -> Result<bool, MttVddOpError> {
        let Some(dir) = xml_path.parent() else {
            return Ok(false);
        };
        if !is_managed_mtt(dir).map_err(mtt_idle_error)? {
            return Ok(false);
        }
        self.change_count(dir, 0, || {
            persist_idle_count(xml_path)
                .and_then(|()| disconnect())
                .map_err(mtt_idle_error)
        })?;
        Ok(true)
    }

    /// 插屏成功才保留共享锁，归零前必须独占标记。另一进程仍在用屏时直接跳过回收，禁止等待或抢占。
    pub(super) fn change_count(
        &self,
        dir: &Path,
        count: u8,
        apply: impl FnOnce() -> Result<(), MttVddOpError>,
    ) -> Result<(), MttVddOpError> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| MttVddOpError::IoFailure("MttVDD 使用状态锁已中毒".to_owned()))?;
        if count > 0 && active.is_some() {
            return apply();
        }
        if count == 0 {
            let marker = open_marker(dir).map_err(mtt_idle_error)?;
            *active = None;
            return match marker.try_lock() {
                Ok(()) => apply(),
                Err(fs::TryLockError::WouldBlock) => Ok(()),
                Err(fs::TryLockError::Error(e)) => Err(mtt_idle_error(InfraError::storage_io(
                    "独占 MttVDD 托管标记",
                    e,
                ))),
            };
        }
        let marker = lock_shared_marker(dir).map_err(mtt_idle_error)?;
        apply()?;
        *active = Some(marker);
        Ok(())
    }
}

/// 管道不可用时可直接激活预挂屏，此时没有驱动计数变化，需要按应用槽位独立保存占用锁。
#[derive(Default)]
pub(super) struct PreAttachedMttUsage {
    slots: Mutex<HashMap<u8, fs::File>>,
}

impl PreAttachedMttUsage {
    /// 在激活前保护匹配的托管输出，失败时由局部句柄自动解锁。其他驱动不访问 MttVDD 目录。
    pub(super) fn activate(
        &self,
        dir: &Path,
        slot: u8,
        device_id: &str,
        activate: impl FnOnce() -> Result<(), InfraError>,
    ) -> Result<(), InfraError> {
        if !device_id.eq_ignore_ascii_case(MTT_VDD_DEFAULT_HARDWARE_ID) || !is_managed_mtt(dir)? {
            return activate();
        }
        let marker = lock_shared_marker(dir)?;
        let mut slots = self.lock_slots()?;
        activate()?;
        slots.insert(slot, marker);
        Ok(())
    }

    /// 管道可能在写入正数之后失败。末个复用屏分离后也要归零，其他进程仍持锁时不写配置。
    pub(super) fn release(&self, slot: u8, xml_path: &Path) -> Result<(), InfraError> {
        if self.lock_slots()?.remove(&slot).is_some() {
            // 此时对应的桌面路径已经分离，只需修正磁盘屏数，不重复操作其他输出。
            ManagedMttUsage::default()
                .reset_if_managed(xml_path, || Ok(()))
                .map_err(MttVddOpError::into_infra_error)?;
        }
        Ok(())
    }

    /// 状态损坏时禁止不带占用保护继续激活托管屏。
    fn lock_slots(&self) -> Result<std::sync::MutexGuard<'_, HashMap<u8, fs::File>>, InfraError> {
        self.slots.lock().map_err(|_| InfraError::VirtualDisplay {
            reason: "MttVDD 预挂槽位锁已中毒".to_owned(),
        })
    }
}

/// 首屏已由驱动注册且目标模式存在时，后续 CCD 激活足够。重载会异步更换 GDI 名称，使会话拿到旧句柄。
pub(super) fn can_reuse_idle_mtt(
    adapters: &[DisplayAdapterInfo],
    mode: (u32, u32, u16),
    modes: impl FnOnce(&str) -> Result<Vec<DisplayModeCandidate>, InfraError>,
) -> Result<bool, InfraError> {
    let mut matching = adapters.iter().filter(|adapter| {
        adapter
            .device_id
            .eq_ignore_ascii_case(MTT_VDD_DEFAULT_HARDWARE_ID)
    });
    let Some(output) = matching.next() else {
        return Ok(false);
    };
    if output.active || output.mirroring_driver || matching.next().is_some() {
        return Ok(false);
    }
    Ok(modes(&output.device_name)?
        .iter()
        .any(|m| (m.width, m.height, m.refresh_hz) == mode))
}

/// 所有进程只打开已有的托管标记，不能通过创建空文件获得设备所有权。
fn open_marker(dir: &Path) -> Result<fs::File, InfraError> {
    fs::File::open(dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME))
        .map_err(|e| InfraError::storage_io("打开 MttVDD 托管标记", e))
}

/// 管道插屏与直接复用使用相同的共享锁，正在归零时拒绝并发激活。
fn lock_shared_marker(dir: &Path) -> Result<fs::File, InfraError> {
    let marker = open_marker(dir)?;
    marker
        .try_lock_shared()
        .map_err(|e| InfraError::storage_io("共享 MttVDD 托管标记", e.into()))?;
    Ok(marker)
}

/// 空闲迁移写入受限时沿用驱动的提权诊断，便于宿主区分访问受限和配置损坏。
pub(super) fn mtt_idle_error(error: InfraError) -> MttVddOpError {
    match &error {
        InfraError::StorageIo { source, .. } if source.kind() == ErrorKind::PermissionDenied => {
            MttVddOpError::ElevationRequired(error.to_string())
        }
        InfraError::PermissionDenied { .. } => MttVddOpError::ElevationRequired(error.to_string()),
        _ => MttVddOpError::IoFailure(error.to_string()),
    }
}

/// 托管目录允许普通用户写入，服务读取前拒绝目录重定向、符号链接和异常大的文件。
fn read_config(path: &Path) -> Result<Option<String>, InfraError> {
    let Some(dir) = path.parent() else {
        return Err(InfraError::invalid_input("path", "MttVDD 配置缺少父目录"));
    };
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InfraError::storage_io("检查 MttVDD 配置目录", e)),
        Ok(meta) if !meta.is_dir() || is_reparse_point(&meta) => {
            return Err(InfraError::invalid_input(
                "path",
                "拒绝重定向的 MttVDD 配置目录",
            ));
        }
        Ok(_) => {}
    }
    ensure_regular_or_missing(path)?;
    match fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(InfraError::storage_io("检查 MttVDD 配置文件", e)),
        Ok(meta) if meta.len() > 1024 * 1024 => {
            return Err(InfraError::invalid_input("path", "MttVDD 配置超过 1 MiB"));
        }
        Ok(_) => {}
    }
    fs::read_to_string(path)
        .map(Some)
        .map_err(|e| InfraError::storage_io("读取 MttVDD 配置文件", e))
}

/// Windows 目录联接也会重定向路径，仅检查符号链接无法覆盖该情况。
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

/// 只接受当前 schema 和 MttVDD 身份，兼容早期未记录 hardware_id 的同名 INF。
pub(super) fn is_managed_mtt(dir: &Path) -> Result<bool, InfraError> {
    let path = dir.join(NNDESK_MANAGED_VDD_MARKER_FILENAME);
    let Some(raw) = read_config(&path)? else {
        return Ok(false);
    };
    let marker: ManagedVddMarker =
        serde_json::from_str(&raw).map_err(|e| InfraError::CorruptConfiguration {
            path: path.display().to_string(),
            reason: format!("解析虚拟屏托管标记失败：{e}"),
        })?;
    Ok(marker.schema_version == MANAGED_VDD_MARKER_SCHEMA_VERSION
        && marker.source_inf_name.eq_ignore_ascii_case("MttVDD.inf")
        && marker
            .hardware_id
            .as_deref()
            .is_none_or(|id| id.eq_ignore_ascii_case(MTT_VDD_DEFAULT_HARDWARE_ID)))
}

/// 仅替换 monitors/count 的数字，保留原始 XML 的注释、换行、GPU、EDID 及高刷参数。
fn set_idle_count(xml: &mut String, path: &Path) -> Result<bool, InfraError> {
    let invalid = |reason: String| InfraError::CorruptConfiguration {
        path: path.display().to_string(),
        reason,
    };
    let doc = roxmltree::Document::parse(xml).map_err(|e| invalid(e.to_string()))?;
    let root = doc.root_element();
    let mut counts = root
        .children()
        .filter(|node| node.has_tag_name("monitors"))
        .flat_map(|node| node.children())
        .filter(|node| node.has_tag_name("count"));
    let bad_count = || invalid("需要唯一有效的 vdd_settings/monitors/count 数值节点".to_owned());
    let count = counts.next().ok_or_else(bad_count)?;
    if !root.has_tag_name("vdd_settings")
        || counts.next().is_some()
        || count.children().count() != 1
    {
        return Err(bad_count());
    }
    let range = count
        .first_child()
        .filter(|n| n.is_text())
        .ok_or_else(bad_count)?
        .range();
    let raw = &xml[range.clone()];
    let value = raw.trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad_count());
    }
    if value == "0" {
        return Ok(false);
    }
    let start = range.start + raw.len() - raw.trim_start().len();
    xml.replace_range(start..start + value.len(), "0");
    Ok(true)
}

/// 安装时只初始化缺失的配置。模板和内置生成器都从零屏开始，避免先写入一屏再修改的中间状态。
pub(super) fn initialize_mtt_settings(
    config_dir: &Path,
    inf_path: &Path,
) -> Result<(), InfraError> {
    let xml_path = config_dir.join("vdd_settings.xml");
    ensure_regular_or_missing(&xml_path)?;
    if xml_path
        .try_exists()
        .map_err(|e| InfraError::storage_io("检查 MttVDD 既有配置", e))?
    {
        return Ok(());
    }
    let template = inf_path.with_file_name("vdd_settings.xml");
    if let Some(mut xml) = read_config(&template)? {
        set_idle_count(&mut xml, &template)?;
        atomic_write_file(&xml_path, xml.as_bytes())
    } else {
        let gpu = probe_primary_hardware_encode_gpu();
        write_mtt_vdd_settings_xml(&xml_path, 0, gpu.as_ref(), None)
            .map_err(|e| e.into_infra_error())
    }
}

/// 旧版安装及异常退出可能留下非零屏数。已有配置只改屏数，不重建模板或重载驱动。
pub(super) fn persist_idle_count(path: &Path) -> Result<(), InfraError> {
    if let Some(mut xml) = read_config(path)?
        && set_idle_count(&mut xml, path)?
    {
        atomic_write_file(path, xml.as_bytes())?;
    }
    Ok(())
}

/// 无物理输出时保留无头主屏。只匹配官方硬件 ID，不凭“虚拟显示器”这种通用名称拔屏。
fn idle_targets(adapters: &[DisplayAdapterInfo]) -> impl Iterator<Item = &str> {
    let has_physical = adapters.iter().any(|a| {
        a.active
            && !a.mirroring_driver
            && a.detected_virtual_driver.is_none()
            && !a
                .device_id
                .eq_ignore_ascii_case(MTT_VDD_DEFAULT_HARDWARE_ID)
    });
    adapters
        .iter()
        .filter(move |a| {
            has_physical
                && a.active
                && !a.mirroring_driver
                && a.device_id
                    .eq_ignore_ascii_case(MTT_VDD_DEFAULT_HARDWARE_ID)
        })
        .map(|a| a.device_name.as_str())
}

/// 从当前交互式会话的桌面分离空闲的 MttVDD，保留驱动和管道供下次插屏。
#[cfg(windows)]
pub(super) fn disconnect_idle_mtt() -> Result<(), InfraError> {
    let adapters = enumerate_host_display_adapters()?;
    for name in idle_targets(&adapters) {
        detach_matching_virtual_adapter(name, Some(MTT_VDD_DEFAULT_HARDWARE_ID))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/win_mtt_idle.rs"]
mod tests;
