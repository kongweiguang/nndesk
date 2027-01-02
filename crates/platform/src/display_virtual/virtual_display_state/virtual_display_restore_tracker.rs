//! 虚拟显示器复合句柄令牌解析与会话期原始分辨率/DPI 恢复注册表模块。
//!
//! @author kongweiguang

use std::collections::HashMap;

/// 从 `VirtualDisplayHandle.token` 中提取精确的显示设备名。
pub fn device_name_from_token(token: &str) -> Option<&str> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(dev) = trimmed
        .split(';')
        .find_map(|s| s.trim().strip_prefix("device=").map(str::trim))
    {
        return (!dev.is_empty()).then_some(dev);
    }
    (!trimmed.starts_with("slot=")).then_some(trimmed)
}

/// 从复合令牌 `slot=N;device=\\.\DISPLAYx` 中提取可选槽位号 `slot`。
pub fn slot_from_token(token: &str) -> Option<u8> {
    token
        .trim()
        .split(';')
        .find_map(|s| s.trim().strip_prefix("slot=")?.trim().parse::<u8>().ok())
}

/// 单台显示设备的原始配置恢复键值条目 `(device_name, original_setting)`。
pub type DeviceSettingEntry<T> = (String, T);

/// 待恢复的分辨率与 DPI 缩放双列表快照。
pub type DisplayRestoreSnapshot<R, D> = (Vec<DeviceSettingEntry<R>>, Vec<DeviceSettingEntry<D>>);

/// 会话期间显示器原始分辨率与 DPI 缩放恢复注册表。
#[derive(Clone, Debug)]
pub struct DisplayRestoreTracker<R, D> {
    resolutions: HashMap<String, R>,
    dpi_scales: HashMap<String, D>,
}

impl<R, D> Default for DisplayRestoreTracker<R, D> {
    /// 构造无约束泛型的空恢复注册表。
    fn default() -> Self {
        Self {
            resolutions: HashMap::new(),
            dpi_scales: HashMap::new(),
        }
    }
}

/// 复制 `HashMap<String, V>` 中全部条目为有序键值切片。
fn clone_setting_entries<V: Clone>(map: &HashMap<String, V>) -> Vec<DeviceSettingEntry<V>> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

impl<R, D> DisplayRestoreTracker<R, D> {
    /// 构造空的显示器原始配置恢复表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 仅在该设备尚无记录时保存其首次修改前的原始分辨率快照。
    pub fn record_resolution_if_absent(&mut self, device_name: String, original: R) {
        self.resolutions.entry(device_name).or_insert(original);
    }

    /// 仅在该设备尚无记录时保存其首次修改前的原始 DPI 缩放快照。
    pub fn record_dpi_scale_if_absent(&mut self, device_name: String, original: D) {
        self.dpi_scales.entry(device_name).or_insert(original);
    }

    /// 先执行分辨率修改闭包 `apply`，仅在其返回 `Ok(())` 后记录首次修改前快照。
    pub fn apply_and_record_resolution<E>(
        &mut self,
        dev: &str,
        orig: R,
        apply: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        apply()?;
        self.record_resolution_if_absent(dev.to_owned(), orig);
        Ok(())
    }

    /// 先执行 DPI 缩放修改闭包 `apply`，仅在其返回 `Ok(())` 后记录首次修改前快照。
    pub fn apply_and_record_dpi_scale<E>(
        &mut self,
        dev: &str,
        orig: D,
        apply: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        apply()?;
        self.record_dpi_scale_if_absent(dev.to_owned(), orig);
        Ok(())
    }

    /// 复制当前待恢复的分辨率与 DPI 条目快照。
    pub fn snapshot_entries(&self) -> DisplayRestoreSnapshot<R, D>
    where
        R: Clone,
        D: Clone,
    {
        (
            clone_setting_entries(&self.resolutions),
            clone_setting_entries(&self.dpi_scales),
        )
    }

    /// 仅移除本次已成功恢复的设备条目。
    pub fn remove_restored(&mut self, restored_res: &[String], restored_dpi: &[String]) {
        for d in restored_res {
            self.resolutions.remove(d);
        }
        for d in restored_dpi {
            self.dpi_scales.remove(d);
        }
    }

    /// 使用外部恢复回调逐项恢复全部待复原条目；仅剔除成功条目并保留失败条目。
    pub fn restore_with(
        &mut self,
        mut restore_res: impl FnMut(&str, &R) -> Result<(), String>,
        mut restore_dpi: impl FnMut(&str, &D) -> Result<(), String>,
    ) -> Vec<String>
    where
        R: Clone,
        D: Clone,
    {
        let (resolutions, dpi_scales) = self.snapshot_entries();
        let (mut ok_res, mut ok_dpi, mut failures) = (Vec::new(), Vec::new(), Vec::new());
        for (dev, saved) in resolutions {
            restore_res(&dev, &saved).map_or_else(|e| failures.push(e), |()| ok_res.push(dev));
        }
        for (dev, saved) in dpi_scales {
            restore_dpi(&dev, &saved).map_or_else(|e| failures.push(e), |()| ok_dpi.push(dev));
        }
        self.remove_restored(&ok_res, &ok_dpi);
        failures
    }

    /// 查询指定设备当前留存的待恢复原始分辨率快照。
    pub fn resolution(&self, device_name: &str) -> Option<&R> {
        self.resolutions.get(device_name)
    }

    /// 查询指定设备当前留存的待恢复原始 DPI 缩放快照。
    pub fn dpi_scale(&self, device_name: &str) -> Option<&D> {
        self.dpi_scales.get(device_name)
    }

    /// 判断恢复表是否已全部清空。
    pub fn is_empty(&self) -> bool {
        self.resolutions.is_empty() && self.dpi_scales.is_empty()
    }
}
