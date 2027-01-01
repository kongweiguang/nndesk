//! NNDesk 真机全链路 E2E 环回集成测试（零传输/编解码/鉴权 Mock）：
//! 真实拉起双 `IrohTransportEndpoint`、完整握手鉴权（成功与错误 PIN 拒绝）、硬件/软编视频帧经
//! Plane 2 传输并解码出有效 BGRA 画面、Plane 0/1 键鼠注入闭环、热切 `StreamProfile`、
//! Plane 3 BLAKE3 文件传输落盘核验、实测端到端延迟输出以及有界 `ShutdownDeadline` 回收。
//!
//! @author kongweiguang

use std::{
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};

use chrono::Utc;
use nndesk_application::{
    AppError, AuthMethod, BulkChannelKind, DefaultHostAuthVerifier, DisplayDescriptor,
    FileTransferService, HostSessionConfig, HostSessionOrchestrator, KeyState, ModifierFlags,
    ReliableInputEvent, ShutdownDeadline, ViewerConnectRequest,
    ports::{
        media::{
            CaptureOutcome, CapturedFrame, DisplayInfo, InputInjector, PixelFormat, ScreenCapturer,
        },
        storage::SettingsStore,
        transport::TransportEndpoint,
    },
};
use nndesk_desktop::{
    host_service::{HostRuntimeDeps, HostRuntimeService},
    runtime::DesktopRuntime,
    session_bridge::DesktopSessionBridge,
    shared_peer::{current_device_os, now_unix_us},
    viewer_session::{LiveViewerSession, ViewerSessionInit},
};
use nndesk_domain::{AccessMode, AccessPolicy, SessionPhase, StreamProfile};
use nndesk_infrastructure::{
    DataDirLayout, InfraError, SystemControlAdapter, SystemControlBackend, ThemePreference,
};
use nndesk_media::probe_local_codecs;
use nndesk_transport::{EndpointConfig, IrohTransportEndpoint};
use nndesk_ui::SessionCommandBridge;
use tempfile::TempDir;

const TEST_WIDTH: u32 = 1280;
const TEST_HEIGHT: u32 = 720;

/// 生成确定性动态渐变 BGRA 帧的采集器，用于全链路实测真实硬件编码器与解码器而不受桌面静止画面影响。
struct AnimatedPatternCapturer {
    width: u32,
    height: u32,
    frame_index: u32,
}

impl AnimatedPatternCapturer {
    /// 构造指定分辨率的动态渐变测试画面采集器。
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            frame_index: 0,
        }
    }
}

impl ScreenCapturer for AnimatedPatternCapturer {
    fn displays(&self) -> Result<Vec<DisplayInfo>, AppError> {
        Ok(vec![DisplayInfo {
            id: 0,
            name: "E2E Virtual Monitor".to_owned(),
            model_name: None,
            width: self.width,
            height: self.height,
            refresh_hz: 60,
            x: 0,
            y: 0,
            is_primary: true,
            is_virtual: true,
            scale_percent: 100,
            dpi_scale_percent: 100,
        }])
    }

    fn select_display(&mut self, _display_id: u16) -> Result<(), AppError> {
        Ok(())
    }

    fn capture_next(&mut self, _timeout_ms: u32) -> Result<CaptureOutcome, AppError> {
        let stride = self.width * 4;
        let mut data = vec![0u8; (stride * self.height) as usize];
        let shift = (self.frame_index.wrapping_mul(7) & 0xFF) as u8;
        for y in 0..self.height {
            let row = (y * stride) as usize;
            let g = ((y * 255) / self.height) as u8;
            for x in 0..self.width {
                let idx = row + (x * 4) as usize;
                let r = (((x * 255) / self.width) as u8).wrapping_add(shift);
                let b = 255u8.wrapping_sub(r);
                data[idx] = b;
                data[idx + 1] = g;
                data[idx + 2] = r;
                data[idx + 3] = 255;
            }
        }
        self.frame_index = self.frame_index.wrapping_add(1);
        Ok(CaptureOutcome::Frame(CapturedFrame {
            display_id: 0,
            width: self.width,
            height: self.height,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: now_unix_us(),
            dirty_rects: Vec::new(),
            data,
            cursor: None,
        }))
    }
}

/// 观测型输入注入器：记录经真实 Iroh Plane 0/1 传到被控端的键鼠事件，避免测试改动开发者真实桌面指针。
#[derive(Default)]
struct ObservedInputState {
    reliable_events: Vec<ReliableInputEvent>,
    mouse_moves: Vec<(u16, u16, u16)>,
}

struct RecordingInputInjector {
    state: Arc<Mutex<ObservedInputState>>,
}

impl InputInjector for RecordingInputInjector {
    fn inject_reliable(&mut self, event: &ReliableInputEvent) -> Result<(), AppError> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reliable_events
            .push(event.clone());
        Ok(())
    }

    fn inject_mouse_move(
        &mut self,
        display_id: u16,
        x_norm: u16,
        y_norm: u16,
    ) -> Result<(), AppError> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .mouse_moves
            .push((display_id, x_norm, y_norm));
        Ok(())
    }

    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }

    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reliable_events
            .push(ReliableInputEvent::ReleaseAllModifiers);
        Ok(())
    }
}

/// E2E 环回测试专用零副作用系统控制后端。
struct NoopSystemControl;

impl SystemControlBackend for NoopSystemControl {
    fn lock_screen(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn restart(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_remote_input_locked(&self, _locked: bool) -> Result<(), InfraError> {
        Ok(())
    }

    fn set_privacy_screen(&self, _enabled: bool) -> Result<(), InfraError> {
        Ok(())
    }
}

#[tokio::test]
async fn desktop_runtime_persists_identity_and_settings_in_isolated_root() {
    let temp = TempDir::new().expect("temp root");
    let layout = DataDirLayout::from_root(temp.path()).expect("layout");
    let handle = tokio::runtime::Handle::current();

    // 预置空虚拟屏恢复状态文件，验证 DesktopRuntime 启动时正确绑定 state_path 并自动清理残留。
    let vdisp_state_path = nndesk_infrastructure::virtual_display_state_path(layout.root());
    std::fs::create_dir_all(layout.root()).expect("create layout root");
    std::fs::write(
        &vdisp_state_path,
        format!(
            r#"{{"schema_version":{},"active_handles":[],"baseline_snapshot":null}}"#,
            nndesk_infrastructure::VIRTUAL_DISPLAY_STATE_SCHEMA_VERSION
        ),
    )
    .expect("seed empty vdisp state");
    assert!(vdisp_state_path.exists());

    let rt1 = DesktopRuntime::start(handle.clone(), layout.clone(), true)
        .await
        .expect("start desktop runtime 1");
    assert!(
        !vdisp_state_path.exists(),
        "DesktopRuntime 启动后必须经 SystemVirtualDisplayPort::with_state_file 清理残留状态文件"
    );
    let prod_deps = HostRuntimeDeps::production(
        Arc::clone(&rt1.endpoint),
        Arc::clone(&rt1.host_orchestrator),
        Arc::clone(&rt1.file_transfer),
        None,
        Vec::new(),
        layout.root().join("downloads"),
    );
    assert_eq!(
        prod_deps.prefer_vram_zero_copy,
        cfg!(any(windows, target_os = "macos"))
    );
    let id1 = rt1.endpoint.local_endpoint_id();
    let pin1 = rt1.temporary_pin();
    assert_eq!(pin1.len(), 6);

    let mut next_settings = rt1.settings_store.load().await.expect("load settings");
    next_settings.theme = ThemePreference::Dark;
    let saved = rt1
        .settings_store
        .save_if_revision_matches(&next_settings, next_settings.revision)
        .await
        .expect("save settings");
    assert_eq!(saved.theme, ThemePreference::Dark);

    rt1.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown runtime 1");

    // 再次从同一隔离根目录启动，节点 Ed25519 EndpointId 与持久化设置必须保持一致
    let rt2 = DesktopRuntime::start(handle, layout, true)
        .await
        .expect("start desktop runtime 2");
    assert_eq!(rt2.endpoint.local_endpoint_id(), id1);
    let reloaded = rt2.settings_store.load().await.expect("reload settings");
    assert_eq!(reloaded.theme, ThemePreference::Dark);
    rt2.shutdown(ShutdownDeadline::from_timeout(Duration::from_secs(5)))
        .await
        .expect("shutdown runtime 2");
}

#[path = "suites/e2e_loopback_pipeline.rs"]
mod e2e_loopback_pipeline;

#[path = "suites/relay_browser.rs"]
mod relay_browser;
