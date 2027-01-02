//! `InMemoryUiBridge` 的 `UiAppBridgeTools` 子接口实现。
//!
//! 拆离自 `memory_bridge/mod.rs` 以保持单文件 `<= 500` 行高内聚。
//!
//! @author kongweiguang

use nndesk_core::ports::system::PlatformPermissionState;
use nndesk_proto::{Device, DeviceId, QuickAppLaunchMode, QuickLaunchApp, TransferDirection};
use nndesk_ui::bridge::{
    DriverChoiceOption, DriverReadiness, FsDirectoryListing, InstalledAppDescriptor,
    PeripheralDriverSnapshot, PortForwardRuleView, TransferProgressItem, UiAppBridgeTools,
};
use uuid::Uuid;

use super::{InMemoryUiBridge, ext};

impl UiAppBridgeTools for InMemoryUiBridge {
    fn port_forward_rules(&self) -> Vec<PortForwardRuleView> {
        self.read_or_default(|g| g.port_forward_rules.clone())
    }

    fn port_forward_rules_for(&self, device_id: DeviceId) -> Vec<PortForwardRuleView> {
        self.filter_port_forward_rules(device_id)
    }

    fn add_port_forward_rule(
        &self,
        device_id: DeviceId,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.add_port_forward_rule_named(device_id, None, local_port, remote_host, remote_port)
    }

    fn add_port_forward_rule_named(
        &self,
        device_id: DeviceId,
        name: Option<String>,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<PortForwardRuleView, String> {
        self.with_mut(|g| {
            ext::add_port_forward_rule(g, device_id, name, local_port, remote_host, remote_port)
        })
    }

    fn toggle_port_forward_rule(
        &self,
        device_id: DeviceId,
        rule_id: Uuid,
        enabled: bool,
    ) -> Result<PortForwardRuleView, String> {
        self.with_mut(|guard| ext::toggle_port_forward_rule(guard, device_id, rule_id, enabled))
    }

    fn remove_port_forward_rule(&self, rule_id: Uuid) -> Result<(), String> {
        self.with_mut(|guard| ext::remove_port_forward_rule(guard, rule_id))
    }

    fn platform_permission_state(&self) -> PlatformPermissionState {
        self.read_or_default(|g| g.permission_state.clone())
    }

    fn open_permission_settings(&self, permission: &str) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.opened_permission_settings.push(permission.to_owned());
            Ok(())
        })
    }

    /// 在草稿上执行全部领域校验，模拟数据库事务的失败回滚。
    fn batch_add_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        apps: Vec<QuickLaunchApp>,
    ) -> Result<Device, String> {
        self.with_mut(|guard| {
            let device = guard
                .devices
                .iter_mut()
                .find(|device| device.id == device_id)
                .ok_or("未找到目标设备")?;
            let mut draft = device.clone();
            for app in apps {
                if app.launch_mode != mode
                    || (mode == QuickAppLaunchMode::StandaloneApp
                        && app.app_id.as_deref().is_none_or(|id| id.trim().is_empty()))
                {
                    return Err("应用模式不匹配或缺少远端目录标识".into());
                }
                draft
                    .upsert_quick_app(app, chrono::Utc::now())
                    .map_err(|err| err.to_string())?;
            }
            device.clone_from(&draft);
            Ok(draft)
        })
    }

    /// 使用领域排列校验拒绝过期快照或跨页行号。
    fn reorder_quick_apps(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
        ordered_ids: Vec<Uuid>,
    ) -> Result<Device, String> {
        self.with_mut(|guard| {
            let device = guard
                .devices
                .iter_mut()
                .find(|device| device.id == device_id)
                .ok_or("未找到目标设备")?;
            device
                .reorder_quick_apps_for_mode(mode, &ordered_ids, chrono::Utc::now())
                .map_err(|err| err.to_string())?;
            Ok(device.clone())
        })
    }

    /// 页签随设备保存，切换设备不共享临时偏好。
    fn set_device_last_app_tab(
        &self,
        device_id: DeviceId,
        mode: QuickAppLaunchMode,
    ) -> Result<(), String> {
        self.with_mut(|guard| {
            let device = guard
                .devices
                .iter_mut()
                .find(|device| device.id == device_id)
                .ok_or("未找到目标设备")?;
            device.last_app_tab = mode;
            Ok(())
        })
    }

    fn upsert_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<Device, String> {
        self.with_mut(|guard| ext::upsert_quick_app(guard, device_id, app))
    }

    fn remove_quick_app(&self, device_id: DeviceId, app_id: Uuid) -> Result<Device, String> {
        self.with_mut(|guard| ext::remove_quick_app(guard, device_id, app_id))
    }

    fn list_remote_installed_apps(
        &self,
        device_id: DeviceId,
    ) -> Result<Vec<InstalledAppDescriptor>, String> {
        self.with_ref(|guard| ext::list_remote_installed_apps(guard, device_id))
    }

    fn launch_quick_app(&self, device_id: DeviceId, app: QuickLaunchApp) -> Result<(), String> {
        self.with_mut(|guard| ext::launch_quick_app(guard, device_id, app))
    }

    fn local_hostname(&self) -> String {
        self.state
            .lock()
            .map(|g| g.local_hostname.clone())
            .unwrap_or_else(|_| nndesk_ui::i18n::t("common.local_machine").to_owned())
    }

    fn list_local_roots(&self) -> Result<FsDirectoryListing, String> {
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.local_fs, ""))
    }

    fn list_local_dir(&self, path: &str) -> Result<FsDirectoryListing, String> {
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.local_fs, path))
    }

    fn create_local_dir(&self, parent_path: &str, name: &str) -> Result<String, String> {
        self.with_mut(|guard| ext::fs::create_fs_dir(&mut guard.local_fs, parent_path, name))
    }

    fn list_remote_roots(&self, device_id: DeviceId) -> Result<FsDirectoryListing, String> {
        self.ensure_device_exists(device_id)?;
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.remote_fs, ""))
    }

    fn list_remote_dir(
        &self,
        device_id: DeviceId,
        path: &str,
    ) -> Result<FsDirectoryListing, String> {
        self.ensure_device_exists(device_id)?;
        self.with_ref(|guard| ext::fs::list_fs_dir(&guard.remote_fs, path))
    }

    fn create_remote_dir(
        &self,
        device_id: DeviceId,
        parent_path: &str,
        name: &str,
    ) -> Result<String, String> {
        self.ensure_device_exists(device_id)?;
        self.with_mut(|guard| ext::fs::create_fs_dir(&mut guard.remote_fs, parent_path, name))
    }

    fn start_file_download_to_dir(
        &self,
        device_id: DeviceId,
        remote_paths: Vec<String>,
        local_dir: String,
    ) -> Result<Vec<TransferProgressItem>, String> {
        self.with_mut(|guard| {
            ext::fs::enqueue_dir_transfers(
                guard,
                device_id,
                TransferDirection::Download,
                remote_paths,
                local_dir,
            )
        })
    }

    fn pause_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::pause_all_transfers(g);
            Ok(())
        })
    }

    fn resume_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::resume_all_transfers(g);
            Ok(())
        })
    }

    fn cancel_all_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::cancel_all_transfers(g);
            Ok(())
        })
    }

    fn clear_finished_transfers(&self) -> Result<(), String> {
        self.with_mut(|g| {
            ext::fs::clear_finished_transfers(g);
            Ok(())
        })
    }

    fn peripheral_driver_snapshot(&self) -> PeripheralDriverSnapshot {
        self.read_or_default(|g| g.peripheral_drivers.clone())
    }

    fn refresh_peripheral_drivers(&self) -> Result<PeripheralDriverSnapshot, String> {
        self.with_mut(|guard| {
            guard.peripheral_drivers.last_error = None;
            Ok(guard.peripheral_drivers.clone())
        })
    }

    fn install_virtual_display_driver(&self) -> Result<String, String> {
        self.with_mut(|guard| {
            if !guard.peripheral_drivers.virtual_display.can_install_bundled {
                let err = "未检测到随包虚拟显示器驱动安装包".to_owned();
                guard.peripheral_drivers.last_error = Some(err.clone());
                return Err(err);
            }
            guard.peripheral_drivers.virtual_display.readiness = DriverReadiness::Ready;
            guard.peripheral_drivers.virtual_display.driver_label = "MttVDD".to_owned();
            guard.peripheral_drivers.virtual_display.detail = "已就绪 · MttVDD".to_owned();
            guard.peripheral_drivers.virtual_display.can_install_bundled = false;
            guard
                .peripheral_drivers
                .virtual_display
                .managed_vdd_installed = true;
            if !guard
                .peripheral_drivers
                .virtual_display
                .available_drivers
                .iter()
                .any(|item| item.id == "mtt_vdd")
            {
                guard
                    .peripheral_drivers
                    .virtual_display
                    .available_drivers
                    .insert(
                        0,
                        DriverChoiceOption {
                            id: "mtt_vdd".to_owned(),
                            label: "Virtual Display Driver (MttVDD)".to_owned(),
                            detail: "支持动态插拔与高刷虚拟屏".to_owned(),
                            ready: true,
                        },
                    );
            }
            guard.peripheral_drivers.last_error = None;
            Ok("虚拟显示器驱动已安装就绪".to_owned())
        })
    }

    fn enable_steam_virtual_audio(&self) -> Result<String, String> {
        self.with_mut(|guard| {
            if !guard
                .peripheral_drivers
                .virtual_audio
                .can_enable_steam_audio
            {
                let err = "本机未检测到可启用的 Steam 虚拟声卡驱动".to_owned();
                guard.peripheral_drivers.last_error = Some(err.clone());
                return Err(err);
            }
            guard.peripheral_drivers.virtual_audio.readiness = DriverReadiness::Ready;
            guard.peripheral_drivers.virtual_audio.driver_label = "Steam 虚拟声卡".to_owned();
            guard.peripheral_drivers.virtual_audio.detail = "已就绪 · Steam 虚拟声卡".to_owned();
            guard
                .peripheral_drivers
                .virtual_audio
                .can_enable_steam_audio = false;
            if !guard
                .peripheral_drivers
                .virtual_audio
                .available_drivers
                .iter()
                .any(|item| item.id == "steam_streaming")
            {
                guard
                    .peripheral_drivers
                    .virtual_audio
                    .available_drivers
                    .insert(
                        0,
                        DriverChoiceOption {
                            id: "steam_streaming".to_owned(),
                            label: "Steam 虚拟声卡 · Steam Streaming Microphone".to_owned(),
                            detail: "Steam Streaming Microphone".to_owned(),
                            ready: true,
                        },
                    );
            }
            guard.peripheral_drivers.last_error = None;
            Ok("Steam 虚拟声卡已启用就绪".to_owned())
        })
    }

    fn open_external_driver_url(&self, url: &str) -> Result<(), String> {
        let trimmed = url.trim();
        if !trimmed.starts_with("https://") {
            return Err("仅允许打开安全的 HTTPS 外部驱动页面".to_owned());
        }
        self.with_mut(|guard| {
            guard.opened_driver_urls.push(trimmed.to_owned());
            Ok(())
        })
    }

    fn update_status(&self) -> nndesk_ui::bridge::UpdateStatusSnapshot {
        self.read_or_default(|g| g.update_status.clone())
    }

    fn check_for_updates(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            if !guard.update_status.configured {
                return Err(guard
                    .update_status
                    .unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "当前构建未配置更新信任根".to_owned()));
            }
            match guard.update_status.phase {
                nndesk_ui::bridge::UpdatePhase::Checking => Ok(()),
                nndesk_ui::bridge::UpdatePhase::Downloading { .. } => {
                    Err("正在下载更新包，请等待下载完成或先取消下载".to_owned())
                }
                nndesk_ui::bridge::UpdatePhase::Installing { .. } => {
                    Err("正在安装更新并准备重启，请稍候".to_owned())
                }
                _ => {
                    guard.update_status.phase = nndesk_ui::bridge::UpdatePhase::Checking;
                    Ok(())
                }
            }
        })
    }

    fn download_update(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            if !guard.update_status.can_self_install {
                return Err(guard
                    .update_status
                    .manual_update_reason
                    .clone()
                    .unwrap_or_else(|| "当前安装形态需前往发布页手动更新".to_owned()));
            }
            match &guard.update_status.phase {
                nndesk_ui::bridge::UpdatePhase::Available {
                    version,
                    size_bytes,
                    ..
                } => {
                    guard.download_update_calls += 1;
                    if !guard.defer_download_transition {
                        guard.update_status.phase = nndesk_ui::bridge::UpdatePhase::Downloading {
                            version: version.clone(),
                            received_bytes: 0,
                            total_bytes: *size_bytes,
                        };
                    }
                    Ok(())
                }
                nndesk_ui::bridge::UpdatePhase::Downloading { .. }
                | nndesk_ui::bridge::UpdatePhase::ReadyToInstall { .. } => Ok(()),
                _ => Err(nndesk_ui::i18n::t("common.bridge.err_no_update_to_download").to_owned()),
            }
        })
    }

    fn cancel_update_download(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            if let nndesk_ui::bridge::UpdatePhase::Downloading {
                version,
                total_bytes,
                ..
            } = &guard.update_status.phase
            {
                let ver = version.clone();
                let tag = nndesk_core::normalize_version_tag(&ver);
                let size = *total_bytes;
                guard.update_status.phase = nndesk_ui::bridge::UpdatePhase::Available {
                    version: ver,
                    release_tag: tag,
                    notes: String::new(),
                    published_at: String::new(),
                    size_bytes: size,
                };
            }
            Ok(())
        })
    }

    fn install_update_and_restart(&self) -> Result<(), String> {
        self.with_mut(|guard| match &guard.update_status.phase {
            nndesk_ui::bridge::UpdatePhase::ReadyToInstall { version, .. } => {
                let ver = version.clone();
                guard.install_restart_count = guard.install_restart_count.saturating_add(1);
                guard.update_status.phase =
                    nndesk_ui::bridge::UpdatePhase::Installing { version: ver };
                Ok(())
            }
            nndesk_ui::bridge::UpdatePhase::Installing { .. } => Ok(()),
            _ => Err(nndesk_ui::i18n::t("common.bridge.err_no_update_ready_to_install").to_owned()),
        })
    }

    fn open_releases_page(&self) -> Result<(), String> {
        self.with_mut(|guard| {
            guard.opened_releases_count = guard.opened_releases_count.saturating_add(1);
            Ok(())
        })
    }
}
