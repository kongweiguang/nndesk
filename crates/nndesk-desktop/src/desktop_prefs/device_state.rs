//! 下载目录、最近协助、端口映射、窗口尺寸记忆、自启防休眠与按设备媒体偏好（`desktop_prefs` 子模块）。
//!
//! @author kongweiguang

use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};

use nndesk_application::ports::system::{AutoStartMode, AutoStartPort};
use nndesk_domain::{DeviceId, EndpointIdentity, PortMappingRule};

use super::{
    DesktopPrefsManager, PORT_FORWARD_RULES_FILE, PersistedPortForwardRule, RECENT_ASSIST_FILE,
    SESSION_WINDOW_BOUNDS_FILE, SLEEP_INHIBIT_REASON,
    helpers::{
        deduplicate_recent_assist_targets, is_isolated_config_root, now_unix_ms, write_json_atomic,
    },
};
use crate::session_window_bounds::{PersistedScaleMode, RememberedWindowSize, SessionWindowSlot};

impl DesktopPrefsManager {
    /// 解析未显式指定目录时的默认文件接收落盘目录：
    /// - 隔离/测试模式落于 `root_dir/downloads`，严禁污染宿主机真实桌面；
    /// - 正式桌面模式优先用户真实桌面（拖入文件立即可见），其次系统「下载」目录，最后兜底 `root_dir/downloads`。
    pub fn resolve_download_dir(&self) -> PathBuf {
        let fallback = self.root_dir.join("downloads");
        if self.skip_os_side_effects || is_isolated_config_root() {
            return fallback;
        }
        nndesk_infrastructure::resolve_system_default_drop_dir(&fallback)
    }

    /// 读取持久化保存的最近协助目标列表。
    pub fn recent_assist_targets(&self) -> Vec<String> {
        self.recent_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 原子保存最近协助目标列表（自动去空、按对端 `EndpointIdentity` 保序去重并限长）。
    pub fn save_recent_assist_targets(&self, targets: Vec<String>) -> Result<(), String> {
        let cleaned = deduplicate_recent_assist_targets(targets);
        write_json_atomic(&self.root_dir.join(RECENT_ASSIST_FILE), &cleaned)?;
        *self
            .recent_targets
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = cleaned;
        Ok(())
    }

    /// 读取持久化保存的端口映射规则清单（按设备 ID 关联，重启后自动恢复）。
    pub fn persisted_port_forward_rules(&self) -> Vec<PersistedPortForwardRule> {
        self.port_forward_rules
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 新增或更新指定设备的端口映射规则并立即原子落盘。
    pub fn upsert_port_forward_rule(
        &self,
        device_id: Option<DeviceId>,
        rule: PortMappingRule,
    ) -> Result<(), String> {
        let mut guard = self
            .port_forward_rules
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        if let Some(existing) = next.iter_mut().find(|item| item.rule.id == rule.id) {
            if device_id.is_some() {
                existing.device_id = device_id;
            }
            existing.rule = rule;
        } else {
            next.push(PersistedPortForwardRule { device_id, rule });
        }
        write_json_atomic(&self.root_dir.join(PORT_FORWARD_RULES_FILE), &next)?;
        *guard = next;
        Ok(())
    }

    /// 从持久化清单中移除指定端口映射规则并立即原子落盘。
    pub fn remove_port_forward_rule(&self, rule_id: uuid::Uuid) -> Result<(), String> {
        let mut guard = self
            .port_forward_rules
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        let before = next.len();
        next.retain(|item| item.rule.id != rule_id);
        if next.len() != before {
            write_json_atomic(&self.root_dir.join(PORT_FORWARD_RULES_FILE), &next)?;
            *guard = next;
        }
        Ok(())
    }

    /// 从持久化清单中移除指定设备的全部端口映射规则（含归属设备 ID 或规则 ID 集合匹配）并单次原子落盘。
    pub fn remove_port_forward_rules_for_device(
        &self,
        device_id: DeviceId,
        rule_ids: &[uuid::Uuid],
    ) -> Result<(), String> {
        let mut guard = self
            .port_forward_rules
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        let before = next.len();
        next.retain(|item| item.device_id != Some(device_id) && !rule_ids.contains(&item.rule.id));
        if next.len() != before {
            write_json_atomic(&self.root_dir.join(PORT_FORWARD_RULES_FILE), &next)?;
            *guard = next;
        }
        Ok(())
    }

    /// 读取指定设备与窗口槽位的精确记忆会话窗口尺寸（损坏或非正记录返回 `None`，不做全局兜底）。
    pub fn remembered_session_window_size(
        &self,
        device_id: DeviceId,
        slot: SessionWindowSlot,
    ) -> Option<RememberedWindowSize> {
        self.session_window_bounds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(device_id, slot)
    }

    /// 按「设备精确记忆 → 全局最近尺寸 → None」解析会话窗口初始尺寸，覆盖快速协助与首次连接新设备。
    pub fn resolve_session_window_size(
        &self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
    ) -> Option<RememberedWindowSize> {
        self.session_window_bounds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_window_size(device_id, slot)
    }

    /// 更新并原子落盘指定设备或全局兜底的会话窗口尺寸；无效值或未实质变化时直接跳过磁盘写入。
    pub fn save_session_window_size_for(
        &self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
        size: RememberedWindowSize,
    ) -> Result<(), String> {
        let mut guard = self
            .session_window_bounds
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        if !next.upsert_window_size(device_id, slot, size, now_unix_ms()) {
            return Ok(());
        }
        write_json_atomic(&self.root_dir.join(SESSION_WINDOW_BOUNDS_FILE), &next)?;
        *guard = next;
        Ok(())
    }

    /// 更新并原子落盘指定设备与窗口槽位的会话窗口尺寸（委托给 `save_session_window_size_for` 复用统一落盘路径）。
    pub fn save_session_window_size(
        &self,
        device_id: DeviceId,
        slot: SessionWindowSlot,
        size: RememberedWindowSize,
    ) -> Result<(), String> {
        self.save_session_window_size_for(Some(device_id), slot, size)
    }

    /// 按「设备精确记忆 → 全局最近缩放模式 → None」解析会话初始画布缩放模式。
    pub fn resolve_session_scale_mode(
        &self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
    ) -> Option<PersistedScaleMode> {
        self.session_window_bounds
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_scale_mode(device_id, slot)
    }

    /// 立即更新并原子落盘画布缩放模式；仅修改缩放相关字段，绝不覆写已记录的窗口尺寸。
    pub fn save_session_scale_mode(
        &self,
        device_id: Option<DeviceId>,
        slot: SessionWindowSlot,
        mode: PersistedScaleMode,
    ) -> Result<(), String> {
        let mut guard = self
            .session_window_bounds
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        if !next.upsert_scale_mode(device_id, slot, mode, now_unix_ms()) {
            return Ok(());
        }
        write_json_atomic(&self.root_dir.join(SESSION_WINDOW_BOUNDS_FILE), &next)?;
        *guard = next;
        Ok(())
    }

    /// 清除指定设备的全部记忆会话窗口尺寸；若无对应记录则跳过磁盘写入。
    pub fn remove_session_window_sizes_for_device(
        &self,
        device_id: DeviceId,
    ) -> Result<(), String> {
        let mut guard = self
            .session_window_bounds
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut next = guard.clone();
        if !next.remove_device(device_id) {
            return Ok(());
        }
        write_json_atomic(&self.root_dir.join(SESSION_WINDOW_BOUNDS_FILE), &next)?;
        *guard = next;
        Ok(())
    }

    /// 仅限集成测试注入可控 `AutoStartPort`，在隔离环境下确定性验证自启写入失败时的修订号回滚行为。
    #[doc(hidden)]
    pub fn set_auto_start_for_test(&self, auto_start: Arc<dyn AutoStartPort>) {
        *self.auto_start.lock().unwrap_or_else(|p| p.into_inner()) = auto_start;
        self.allow_auto_start_in_test.store(true, Ordering::Release);
    }

    /// 只读查询当前操作系统开机自启实际状态；隔离模式下跳过真实系统查询并返回错误，供启动对账使用。
    pub fn is_auto_start_enabled(&self) -> Result<bool, String> {
        self.current_auto_start_mode()
            .map(AutoStartMode::is_enabled)
    }

    /// 只读查询当前操作系统登记的开机自启模式；隔离模式下跳过真实系统查询并返回错误，供启动对账使用。
    pub fn current_auto_start_mode(&self) -> Result<AutoStartMode, String> {
        if !self.allow_auto_start_in_test.load(Ordering::Acquire)
            && (self.skip_os_side_effects || is_isolated_config_root())
        {
            return Err("隔离测试环境跳过读取宿主机开机自启状态".to_owned());
        }
        let auto_start = Arc::clone(&self.auto_start.lock().unwrap_or_else(|p| p.into_inner()));
        auto_start.current_mode().map_err(|err| err.to_string())
    }

    /// 判断当前操作系统开机自启登记是否需要按期望模式与当前可执行文件路径重新写入对账。
    pub fn auto_start_needs_reconcile(&self, desired: AutoStartMode) -> Result<bool, String> {
        if !self.allow_auto_start_in_test.load(Ordering::Acquire)
            && (self.skip_os_side_effects || is_isolated_config_root())
        {
            return Ok(false);
        }
        let auto_start = Arc::clone(&self.auto_start.lock().unwrap_or_else(|p| p.into_inner()));
        auto_start
            .needs_reconcile(desired)
            .map_err(|err| err.to_string())
    }

    /// 将「开机自动启动」开关同步至跨平台 `AutoStartPort`（兼容旧调用方，映射为 `Interactive`/`Disabled`）。
    pub fn apply_auto_start(&self, enabled: bool) -> Result<(), String> {
        self.apply_auto_start_mode(if enabled {
            AutoStartMode::Interactive
        } else {
            AutoStartMode::Disabled
        })
    }

    /// 将指定 `AutoStartMode` 同步至跨平台 `AutoStartPort`（Windows Registry / macOS LaunchAgent / Linux XDG Autostart），
    /// 隔离测试模式跳过宿主机写入，正式环境失败时如实返回可读错误。
    pub fn apply_auto_start_mode(&self, mode: AutoStartMode) -> Result<(), String> {
        if !self.allow_auto_start_in_test.load(Ordering::Acquire)
            && (self.skip_os_side_effects || is_isolated_config_root())
        {
            return Ok(());
        }
        let auto_start = Arc::clone(&self.auto_start.lock().unwrap_or_else(|p| p.into_inner()));
        auto_start.set_mode(mode).map_err(|err| err.to_string())
    }

    /// 调用跨平台 `SleepInhibitPort` 实时开关防休眠/防息屏，并在退出时自动释放抑制句柄。
    pub fn apply_prevent_sleep(&self, enabled: bool) -> Result<(), String> {
        let mut active = self
            .sleep_prevented
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if *active == enabled {
            return Ok(());
        }
        if !(self.skip_os_side_effects || is_isolated_config_root()) {
            self.sleep_inhibitor
                .set_inhibited(enabled, SLEEP_INHIBIT_REASON)
                .map_err(|err| err.to_string())?;
        }
        *active = enabled;
        Ok(())
    }

    /// 退出应用时强制复位系统防休眠状态。
    pub fn reset_sleep_state(&self) {
        let _ = self.apply_prevent_sleep(false);
    }

    /// 按设备主键/端点摘要解析初始本地播放音量（0ms 内存读取，兜底全局或 `1.0`）。
    pub fn resolve_session_audio_volume(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> f32 {
        self.session_device_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_audio_volume(device_id, endpoint_id)
    }

    /// 持久化指定设备（或全局兜底）的本地播放音量（仅应在 `SliderEvent::Release` 或静音恢复时调用）。
    pub fn save_session_audio_volume(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
        volume: f32,
    ) -> Result<(), String> {
        let snapshot = {
            let mut store = self
                .session_device_prefs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            store.set_audio_volume(device_id, endpoint_id, volume);
            store.clone()
        };
        snapshot.save(&self.root_dir)
    }

    /// 按设备主键/端点摘要解析记忆的硬编解码偏好（`None` 表示跟随全局设置）。
    pub fn resolve_session_prefer_hardware_codec(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> Option<bool> {
        self.session_device_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_prefer_hardware_codec(device_id, endpoint_id)
    }

    /// 持久化指定设备（或全局兜底）的会话级硬编解码偏好（不被全局关闭覆写）。
    pub fn save_session_prefer_hardware_codec(
        &self,
        device_id: Option<DeviceId>,
        endpoint_id: Option<&EndpointIdentity>,
        prefer_hw: bool,
    ) -> Result<(), String> {
        let snapshot = {
            let mut store = self
                .session_device_prefs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            store.set_prefer_hardware_codec(device_id, endpoint_id, prefer_hw);
            store.clone()
        };
        snapshot.save(&self.root_dir)
    }

    /// 读取指定端点兜底记忆的期望串流配置（覆盖未收藏 `LanMdns` 设备与快速协助会话）。
    pub fn resolve_session_desired_profile(
        &self,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> Option<nndesk_domain::StreamProfile> {
        self.session_device_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_desired_profile(endpoint_id)
    }

    /// 保存指定端点兜底记忆的期望串流配置（`update_device_default_profile` 返回 `Ok(false)` 时调用）。
    pub fn save_session_desired_profile(
        &self,
        endpoint_id: Option<&EndpointIdentity>,
        profile: nndesk_domain::StreamProfile,
    ) -> Result<(), String> {
        let snapshot = {
            let mut store = self
                .session_device_prefs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            store.set_desired_profile(endpoint_id, profile);
            store.clone()
        };
        snapshot.save(&self.root_dir)
    }

    /// 读取无 `DeviceId` 临时协助会话的全局期望串流配置兜底。
    pub fn resolve_last_desired_profile(&self) -> Option<nndesk_domain::StreamProfile> {
        self.session_device_prefs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .resolve_last_desired_profile()
    }

    /// 保存无 `DeviceId` 临时协助会话的全局期望串流配置兜底。
    pub fn save_last_desired_profile(
        &self,
        profile: nndesk_domain::StreamProfile,
    ) -> Result<(), String> {
        let snapshot = {
            let mut store = self
                .session_device_prefs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            store.set_last_desired_profile(profile);
            store.clone()
        };
        snapshot.save(&self.root_dir)
    }

    /// 删除设备时联动清理其在 `session_device_prefs.json` 中的本机媒体偏好。
    pub fn remove_session_device_prefs(
        &self,
        device_id: DeviceId,
        endpoint_id: Option<&EndpointIdentity>,
    ) -> Result<(), String> {
        let snapshot = {
            let mut store = self
                .session_device_prefs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if !store.remove_device(device_id, endpoint_id) {
                return Ok(());
            }
            store.clone()
        };
        snapshot.save(&self.root_dir)
    }
}
