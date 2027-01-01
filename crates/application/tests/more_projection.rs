//! “更多”设备信息投影与只读 mDNS 列表行为测试。
//!
//! @author kongweiguang

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use chrono::Utc;
use nndesk_application::{
    AppError, DeviceDirectoryService, build_more_device_info_items,
    ports::{
        storage::DeviceRepository,
        system::WakeOnLanPort,
        transport::{DiscoveredLanPeer, LanDiscovery},
    },
};
use nndesk_domain::{
    CloudControllerEntry, Device, DeviceId, DeviceInfoItem, DeviceInfoKind, DeviceOs,
    EndpointIdentity, MacAddress, WakeOnLanConfig,
};

/// 构造通过领域格式校验的端点，测试仍沿用生产身份约束。
fn endpoint(raw: &str) -> EndpointIdentity {
    EndpointIdentity::parse(raw).expect("valid endpoint")
}

/// 构造最小的本机展示项，验证投影会强制修正本机标记。
fn local_item() -> DeviceInfoItem {
    DeviceInfoItem {
        endpoint_id: endpoint("local-node-0001"),
        name: "This Device".to_owned(),
        kind: DeviceInfoKind::LocalController,
        platform: "windows".to_owned(),
        online: Some(true),
        last_seen_at: None,
        relay_url: None,
        direct_addrs: Vec::new(),
        is_local: false,
        service_mode_summary: None,
    }
}

/// 构造云端主控端条目并保留其客户端类型与关联主机信息。
fn controller(
    id: &str,
    name: &str,
    platform: &str,
    client_kind: Option<&str>,
    host_endpoint_id: Option<&str>,
    online: bool,
) -> CloudControllerEntry {
    CloudControllerEntry {
        endpoint_id: endpoint(id),
        name: name.to_owned(),
        platform: platform.to_owned(),
        client_kind: client_kind.map(str::to_owned),
        host_endpoint_id: host_endpoint_id.map(endpoint),
        online,
        last_seen_at: None,
        relay_url: None,
        direct_addrs: Vec::new(),
    }
}

/// 确认本机条目始终置顶，且关联本机或云端主机的控制端仅从展示结果折叠。
#[test]
fn local_item_is_first_and_delegated_controllers_are_folded() {
    let local = local_item();
    let self_endpoint = endpoint("self-node-0001");
    let host_endpoint = endpoint("host-node-0001");
    let controllers = vec![
        controller(
            "self-node-0001",
            "Self",
            "windows",
            Some("desktop"),
            None,
            true,
        ),
        controller(
            "paired-host-0001",
            "Paired",
            "ios",
            Some("mobile"),
            Some("host-node-0001"),
            true,
        ),
        controller(
            "paired-self-0001",
            "Local Host",
            "windows",
            Some("web"),
            Some("self-node-0001"),
            true,
        ),
        controller(
            "standalone-0001",
            "Standalone",
            "android",
            Some("mobile"),
            None,
            false,
        ),
    ];
    let items =
        build_more_device_info_items(local, &[self_endpoint], &[host_endpoint], &controllers);

    assert_eq!(items[0].endpoint_id, endpoint("local-node-0001"));
    assert!(items[0].is_local);
    assert_eq!(items.len(), 2);
    assert_eq!(items[1].endpoint_id, endpoint("standalone-0001"));
    assert!(!items[1].is_local);
}

/// 确认「更多」仅保留本机与移动端/网页端主控，桌面伴生主控（含旧版无 `client_kind` 记录）与未知类型一律不展示。
#[test]
fn controllers_are_classified_deduplicated_and_sorted() {
    let entries = vec![
        controller(
            "mobile-0001",
            "zeta mobile",
            "android",
            Some("desktop"),
            None,
            true,
        ),
        controller(
            "web-0001",
            "alpha browser",
            "windows",
            Some("WeB"),
            None,
            true,
        ),
        controller(
            "web-0001",
            "duplicate should lose",
            "linux",
            Some("desktop"),
            None,
            true,
        ),
        controller(
            "desktop-0001",
            "Beta desktop",
            "linux",
            Some("desktop"),
            None,
            true,
        ),
        controller(
            "legacy-desktop-1",
            "DESKTOP-L9FG31V",
            "windows",
            None,
            None,
            false,
        ),
        controller("unknown-0001", "Unknown", "unknown", None, None, true),
        controller(
            "offline-mobile-1",
            "Offline mobile",
            "ios",
            None,
            None,
            false,
        ),
    ];
    let items = build_more_device_info_items(local_item(), &[], &[], &entries);

    assert_eq!(items.len(), 4);
    assert_eq!(items[1].endpoint_id, endpoint("mobile-0001"));
    assert_eq!(items[1].kind, DeviceInfoKind::MobileController);
    assert_eq!(items[2].endpoint_id, endpoint("web-0001"));
    assert_eq!(items[2].kind, DeviceInfoKind::BrowserController);
    assert_eq!(items[2].name, "alpha browser");
    assert_eq!(items[3].endpoint_id, endpoint("offline-mobile-1"));
    assert_eq!(items[3].name, "Offline mobile");
}

#[derive(Default)]
struct MemoryDeviceRepository {
    devices: Mutex<HashMap<DeviceId, Device>>,
    saves: AtomicUsize,
}

#[async_trait]
impl DeviceRepository for MemoryDeviceRepository {
    /// 返回当前内存设备快照供目录只读合并。
    async fn list_devices(&self) -> Result<Vec<Device>, AppError> {
        Ok(self
            .devices
            .lock()
            .expect("devices lock")
            .values()
            .cloned()
            .collect())
    }

    /// 按稳定主键读取保存的内存设备。
    async fn get_device(&self, id: DeviceId) -> Result<Option<Device>, AppError> {
        Ok(self.devices.lock().expect("devices lock").get(&id).cloned())
    }

    /// 按端点身份查重，模拟设备簿唯一节点约束。
    async fn find_by_endpoint(
        &self,
        endpoint_id: &EndpointIdentity,
    ) -> Result<Option<Device>, AppError> {
        Ok(self
            .devices
            .lock()
            .expect("devices lock")
            .values()
            .find(|device| &device.endpoint_id == endpoint_id)
            .cloned())
    }

    /// 计数并保存写操作，供测试确认列表读取没有写副作用。
    async fn save_device(&self, device: &Device) -> Result<(), AppError> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        self.devices
            .lock()
            .expect("devices lock")
            .insert(device.id, device.clone());
        Ok(())
    }

    /// 按端点单列原子更新默认画质配置。
    async fn update_device_default_profile(
        &self,
        endpoint_id: &EndpointIdentity,
        profile: &nndesk_domain::StreamProfile,
    ) -> Result<bool, AppError> {
        profile.validate()?;
        let mut map = self.devices.lock().expect("devices lock");
        if let Some(device) = map.values_mut().find(|d| &d.endpoint_id == endpoint_id) {
            device.default_profile = profile.clone();
            return Ok(true);
        }
        Ok(false)
    }

    /// 删除目标内存行并返回是否存在。
    async fn delete_device(&self, id: DeviceId) -> Result<bool, AppError> {
        Ok(self
            .devices
            .lock()
            .expect("devices lock")
            .remove(&id)
            .is_some())
    }
}

struct OneLanPeer(DiscoveredLanPeer);

#[async_trait]
impl LanDiscovery for OneLanPeer {
    /// 测试发现器不启动真实 LAN 广播。
    async fn start_advertising(&self, _name: &str, _os: DeviceOs) -> Result<(), AppError> {
        Ok(())
    }

    /// 测试发现器不持有需关闭的网络资源。
    async fn stop_advertising(&self) -> Result<(), AppError> {
        Ok(())
    }

    /// 返回固定 peer，隔离列表用例与真实网络状态。
    async fn discovered_peers(&self) -> Result<Vec<DiscoveredLanPeer>, AppError> {
        Ok(vec![self.0.clone()])
    }
}

/// 确认 mDNS 能修正当前列表快照名称，但读取过程不会持久化覆盖设备簿备注。
#[tokio::test]
async fn merged_lan_name_is_display_only_for_saved_placeholders() {
    let saved = Device::new(
        "NNDesk-Host",
        endpoint("saved-host-0001"),
        DeviceOs::Windows,
        Utc::now(),
    )
    .expect("saved device");
    let repo = Arc::new(MemoryDeviceRepository::default());
    repo.devices
        .lock()
        .expect("devices lock")
        .insert(saved.id, saved.clone());
    let discovery = Arc::new(OneLanPeer(DiscoveredLanPeer {
        endpoint_id: saved.endpoint_id.clone(),
        device_name: "Studio Workstation".to_owned(),
        os: DeviceOs::Windows,
        addresses: vec!["192.168.1.8:4433".to_owned()],
        discovered_at: Utc::now(),
    }));
    let directory = DeviceDirectoryService::new(repo.clone(), Some(discovery), None);

    let merged = directory.list_merged_devices().await.expect("merged list");
    assert_eq!(merged[0].name, "Studio Workstation");
    assert_eq!(repo.saves.load(Ordering::SeqCst), 0);
    assert_eq!(
        repo.get_device(saved.id).await.expect("load").unwrap().name,
        "NNDesk-Host"
    );
}

/// 记录显式 WoL 配置下发的测试端口，验证 `wake_wol` 不依赖全局设备查询。
#[derive(Default)]
struct SpyWolPort {
    sent: Mutex<Vec<WakeOnLanConfig>>,
}

#[async_trait]
impl WakeOnLanPort for SpyWolPort {
    async fn send_magic_packet(&self, config: &WakeOnLanConfig) -> Result<(), AppError> {
        config.validate()?;
        self.sent.lock().expect("wol lock").push(config.clone());
        Ok(())
    }
}

/// 确认 `wake_wol` 发送前拦截非法配置、成功路径原样下发配置、未注入端口时明确报错。
#[tokio::test]
async fn wake_wol_validates_and_sends_explicit_config() {
    let wol = Arc::new(SpyWolPort::default());
    let directory = DeviceDirectoryService::new(
        Arc::new(MemoryDeviceRepository::default()),
        None,
        Some(wol.clone()),
    );
    let config = WakeOnLanConfig {
        mac_address: MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("mac"),
        broadcast_addr: "255.255.255.255".into(),
        port: 9,
    };
    directory
        .wake_wol(&config)
        .await
        .expect("send explicit wol");
    assert_eq!(
        wol.sent.lock().expect("wol lock").as_slice(),
        std::slice::from_ref(&config)
    );

    let invalid = WakeOnLanConfig {
        mac_address: MacAddress::parse("AA:BB:CC:DD:EE:FF").expect("mac"),
        broadcast_addr: "".into(),
        port: 9,
    };
    assert!(directory.wake_wol(&invalid).await.is_err());
    assert_eq!(wol.sent.lock().expect("wol lock").len(), 1);

    let without_wol =
        DeviceDirectoryService::new(Arc::new(MemoryDeviceRepository::default()), None, None);
    assert!(without_wol.wake_wol(&config).await.is_err());
}

/// 验证本机与远端主控条目的空白 `relay_url` 会折叠为 `None`，且 `direct_addrs` 会裁剪空白、剔除空项并保序去重。
#[test]
fn more_projection_normalizes_relay_url_and_direct_addrs_for_local_and_remote() {
    let mut local = local_item();
    local.relay_url = Some("   \t ".to_owned());
    local.direct_addrs = vec![
        " 192.168.1.10:4433 ".to_owned(),
        "".to_owned(),
        "   ".to_owned(),
        "10.0.0.2:5000".to_owned(),
        "192.168.1.10:4433".to_owned(),
        "\t10.0.0.2:5000\n".to_owned(),
    ];

    let mut mobile = controller(
        "mobile-norm-001",
        "Phone",
        "ios",
        Some("mobile"),
        None,
        true,
    );
    mobile.relay_url = Some("  https://relay.example.com/  ".to_owned());
    mobile.direct_addrs = vec![
        " 203.0.113.10:4433 ".to_owned(),
        " ".to_owned(),
        "203.0.113.10:4433".to_owned(),
        " [2001:db8::1]:4433 ".to_owned(),
    ];

    let mut web = controller("web-norm-001", "Browser", "web", Some("web"), None, false);
    web.relay_url = Some("".to_owned());
    web.direct_addrs = vec!["   ".to_owned(), "".to_owned()];

    let items = build_more_device_info_items(local, &[], &[], &[mobile, web]);

    assert_eq!(items.len(), 3);
    assert_eq!(items[0].endpoint_id, endpoint("local-node-0001"));
    assert_eq!(items[0].relay_url, None);
    assert_eq!(
        items[0].direct_addrs,
        vec!["192.168.1.10:4433".to_owned(), "10.0.0.2:5000".to_owned()]
    );

    assert_eq!(items[1].endpoint_id, endpoint("mobile-norm-001"));
    assert_eq!(
        items[1].relay_url.as_deref(),
        Some("https://relay.example.com/")
    );
    assert_eq!(
        items[1].direct_addrs,
        vec![
            "203.0.113.10:4433".to_owned(),
            "[2001:db8::1]:4433".to_owned()
        ]
    );

    assert_eq!(items[2].endpoint_id, endpoint("web-norm-001"));
    assert_eq!(items[2].relay_url, None);
    assert!(items[2].direct_addrs.is_empty());
}
