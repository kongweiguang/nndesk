//! v3 应用层多槽位虚拟屏、单连接多屏订阅、高刷与 4:4:4/HDR 互斥协商、音频/PTY 端口与纯终端网格测试。
//!
//! @author kongweiguang

#[path = "support/mod.rs"]
mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use nndesk_application::{
    AppError, AudioDeviceBrief, AudioEndpointPort, AuthMethod, CodecCapabilities, ControlMessage,
    DEFAULT_SCROLLBACK_LINES, DefaultHostAuthVerifier, DisplayDescriptor, HostSessionConfig,
    HostSessionOrchestrator, PersistentTerminalPort, ReliableInputEvent, ShutdownDeadline,
    TerminalColor, TerminalOutputChunk, TerminalScreenGrid, TerminalSessionInfo,
    ViewerConnectRequest, ViewerSessionOrchestrator, VirtualDisplayMode,
    negotiate_stream_for_display,
    ports::{
        media::{InputInjector, VirtualDisplayHandle, VirtualDisplayPort, VirtualDisplaySpec},
        transport::{PeerAddress, TransportEndpoint},
    },
};
use nndesk_domain::{
    AccessMode, AccessPolicy, ChromaSubsampling, ColorDepth, DeviceOs, EndpointIdentity,
    QualityPreset, StreamProfile, VideoCodecKind,
};
use support::MemoryEndpoint;

fn endpoint(name: &str) -> EndpointIdentity {
    EndpointIdentity::parse(format!("nndesk_v3_{name}_0123456789")).expect("valid endpoint")
}

#[derive(Default)]
struct NoopInjector;

impl InputInjector for NoopInjector {
    fn inject_reliable(&mut self, _event: &ReliableInputEvent) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_move(&mut self, _d: u16, _x: u16, _y: u16) -> Result<(), AppError> {
        Ok(())
    }
    fn inject_mouse_relative(&mut self, _dx: i16, _dy: i16) -> Result<(), AppError> {
        Ok(())
    }
    fn release_all_modifiers(&mut self) -> Result<(), AppError> {
        Ok(())
    }
}

struct MultiSlotVirtualDisplaySpy {
    next_id: AtomicU16,
    active: Mutex<Vec<VirtualDisplayHandle>>,
}

impl Default for MultiSlotVirtualDisplaySpy {
    fn default() -> Self {
        Self {
            next_id: AtomicU16::new(100),
            active: Mutex::new(Vec::new()),
        }
    }
}

impl VirtualDisplayPort for MultiSlotVirtualDisplaySpy {
    fn create_or_activate(
        &self,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, AppError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handle = VirtualDisplayHandle::with_slot_mode(
            id,
            spec.slot,
            spec.mode,
            format!("vdd-slot-{}-id-{id}", spec.slot),
        );
        self.active.lock().expect("lock").push(handle.clone());
        Ok(handle)
    }

    fn restore_physical_topology(&self, handle: &VirtualDisplayHandle) -> Result<(), AppError> {
        self.active
            .lock()
            .expect("lock")
            .retain(|item| item.token != handle.token);
        Ok(())
    }

    fn restore_all(&self) -> Result<(), AppError> {
        self.active.lock().expect("lock").clear();
        Ok(())
    }
}

fn physical_display(id: u16, is_primary: bool) -> DisplayDescriptor {
    DisplayDescriptor {
        id,
        name: format!("显示屏 {}", id + 1),
        model_name: Some(format!("MON-{id}")),
        width: 2560,
        height: 1440,
        refresh_hz: 60,
        x: i32::from(id) * 2560,
        y: 0,
        is_primary,
        is_virtual: false,
        scale_percent: 100,
        dpi_scale_percent: 100,
    }
}

#[tokio::test]
async fn host_supports_3_extend_virtual_displays_5_total_cap_super_screen_and_multi_subscription() {
    let viewer_id = endpoint("viewer_multi");
    let host_id = endpoint("host_multi");
    let (viewer_ep, host_ep) = MemoryEndpoint::pair(viewer_id, host_id.clone());

    let spy_vdd = Arc::new(MultiSlotVirtualDisplaySpy::default());
    let mut host_caps = CodecCapabilities::baseline();
    host_caps.supports_virtual_display = true;
    host_caps.max_fps = 144;
    host_caps.max_width = 3840;
    host_caps.max_height = 2160;

    // 初始 2 块物理屏：允许最多再挂 3 块扩展虚拟屏（总屏 2 + 3 = 5）
    let host = Arc::new(
        HostSessionOrchestrator::new(
            AccessPolicy::default(),
            HostSessionConfig {
                host_name: "win-vdd-host".to_owned(),
                host_os: DeviceOs::Windows,
                capabilities: host_caps,
                displays: vec![physical_display(0, true), physical_display(1, false)],
                default_profile: StreamProfile::balanced(),
            },
            Arc::new(DefaultHostAuthVerifier),
            Some(spy_vdd.clone()),
        )
        .expect("host"),
    );

    let now = Utc::now();
    let pin = host
        .rotate_temporary_pin([1, 2, 3, 4, 5, 6, 7, 8], now, 600, false)
        .expect("pin");

    let host_clone = Arc::clone(&host);
    let host_ep_clone = Arc::clone(&host_ep);
    let accept_task = tokio::spawn(async move {
        let incoming = host_ep_clone.accept().await.expect("accept");
        host_clone
            .handle_incoming_peer(
                incoming,
                now,
                ShutdownDeadline::from_timeout(Duration::from_secs(3)),
            )
            .await
            .expect("host handshake")
    });

    let viewer = ViewerSessionOrchestrator::new(
        viewer_ep,
        host_id.clone(),
        None,
        AccessMode::FullControl,
        StreamProfile::balanced(),
    )
    .expect("viewer");

    viewer
        .connect(
            ViewerConnectRequest {
                target: PeerAddress::from_endpoint(host_id),
                device_id: None,
                access_mode: AccessMode::FullControl,
                profile: StreamProfile::balanced(),
                auth_method: AuthMethod::TemporaryPin,
                credential: pin.code().as_bytes().to_vec(),
                capabilities: CodecCapabilities::baseline(),
                client_name: "MultiScreenViewer".to_owned(),
                client_os: DeviceOs::Windows,
            },
            ShutdownDeadline::from_timeout(Duration::from_secs(3)),
        )
        .await
        .expect("viewer connected");

    let record = accept_task.await.expect("record");
    let mut injector = NoopInjector;

    // 连续挂载 3 块扩展虚拟屏（槽位 0、1、2），绝不误拆前序槽位！
    for slot in 0..3u8 {
        host.handle_control_message(
            record.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot,
                width: 1920,
                height: 1080,
                refresh_hz: 120,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect("attach extend slot");
    }
    let active_handles = host.session_virtual_displays(record.session_id);
    assert_eq!(active_handles.len(), 3);
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 3);

    // 越界槽位 3（第 4 块扩展屏）必须明确报错拒绝
    let over_err = host
        .handle_control_message(
            record.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot: 3,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect_err("4th extend slot must fail");
    assert!(matches!(over_err, AppError::InvalidState(_)));

    // 单连接多屏分窗订阅：订阅第 1 块扩展屏与物理副屏，关闭副屏仅退订不断主连接
    let middle_vdd_id = active_handles[1].display_id;
    host.handle_control_message(
        record.session_id,
        &ControlMessage::SubscribeDisplay {
            display_id: middle_vdd_id,
            profile: StreamProfile::high_refresh_game(),
        },
        &mut injector,
    )
    .expect("subscribe secondary display");
    assert!(
        host.subscribed_displays(record.session_id)
            .contains_key(&middle_vdd_id)
    );

    // 单独拔除中间槽位虚拟屏，其余 2 块虚拟屏保持完好且对应订阅自动清理
    host.handle_control_message(
        record.session_id,
        &ControlMessage::DetachVirtualDisplay {
            display_id: middle_vdd_id,
        },
        &mut injector,
    )
    .expect("detach single virtual display");
    assert_eq!(host.session_virtual_displays(record.session_id).len(), 2);
    assert_eq!(spy_vdd.active.lock().expect("lock").len(), 2);
    assert!(
        !host
            .subscribed_displays(record.session_id)
            .contains_key(&middle_vdd_id)
    );

    // 当物理屏增加到 4 块时（4 物理 + 已有 2 虚拟 -> 先清空重测：4 物理屏下挂第 2 块扩展虚拟屏触发 5 总屏上限）
    host.handle_control_message(
        record.session_id,
        &ControlMessage::RestoreDisplays,
        &mut injector,
    )
    .expect("restore all");
    assert!(spy_vdd.active.lock().expect("lock").is_empty());

    host.update_displays(vec![
        physical_display(0, true),
        physical_display(1, false),
        physical_display(2, false),
        physical_display(3, false),
    ]);
    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            mode: VirtualDisplayMode::Extend,
        },
        &mut injector,
    )
    .expect("5th total display allowed");
    let total_cap_err = host
        .handle_control_message(
            record.session_id,
            &ControlMessage::AttachVirtualDisplay {
                slot: 1,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                mode: VirtualDisplayMode::Extend,
            },
            &mut injector,
        )
        .expect_err("6th total display must be rejected");
    assert!(matches!(total_cap_err, AppError::InvalidState(_)));

    // 切换进入独占超级屏：自动卸下扩展虚拟屏，仅保留 1 块超级屏句柄
    host.handle_control_message(
        record.session_id,
        &ControlMessage::AttachVirtualDisplay {
            slot: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 144,
            mode: VirtualDisplayMode::SuperScreenExclusive,
        },
        &mut injector,
    )
    .expect("switch to super screen");
    let super_handles = host.session_virtual_displays(record.session_id);
    assert_eq!(super_handles.len(), 1);
    assert_eq!(
        super_handles[0].mode,
        VirtualDisplayMode::SuperScreenExclusive
    );

    // 会话断开时自动清空并恢复物理拓扑
    host.disconnect_session(
        record.session_id,
        "test done",
        ShutdownDeadline::from_timeout(Duration::from_secs(2)),
    )
    .await
    .expect("disconnect cleans up");
    assert!(spy_vdd.active.lock().expect("lock").is_empty());
}

#[test]
fn stream_negotiation_unlocks_144hz_for_virtual_display_and_arbitrates_444_hdr_exclusivity() {
    let mut caps = CodecCapabilities::baseline();
    caps.supported_codecs = vec![VideoCodecKind::Hevc, VideoCodecKind::H264];
    caps.supports_yuv444 = true;
    caps.supports_hdr10 = true;
    caps.yuv444_hdr_mutually_exclusive = true;
    caps.supports_virtual_display = true;
    caps.max_fps = 144;
    caps.max_width = 3840;
    caps.max_height = 2160;

    // 即使当前枚举到的物理主屏仅 60Hz，只要主机支持虚拟显示器高刷，请求 144fps 必须放行！
    let game_req = StreamProfile::high_refresh_game();
    let neg_high_fps = negotiate_stream_for_display(
        &game_req,
        None,
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_high_fps.target_fps, 144);
    assert!(neg_high_fps.true_opus_enabled);

    // 硬件声明 4:4:4 与 10-bit HDR 互斥：在真彩基础上打开 HDR -> 自动切常规色彩 4:2:0 + Bit10 并给出明确原因
    let prev_true_color = StreamProfile::office_true_color();
    let mut both_req = prev_true_color.clone();
    both_req.quality_preset = QualityPreset::Custom;
    both_req.color_depth = ColorDepth::Bit10;
    let neg_prefer_hdr = negotiate_stream_for_display(
        &both_req,
        Some(&prev_true_color),
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_prefer_hdr.chroma, ChromaSubsampling::Yuv420);
    assert_eq!(neg_prefer_hdr.color_depth, ColorDepth::Bit10);
    assert!(
        neg_prefer_hdr
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("HDR"))
    );

    // 在 HDR 基础上新开启真彩 4:4:4 -> 自动关闭 HDR 保留 Yuv444 + Bit8 并给出明确原因
    let prev_hdr = StreamProfile::ultra_hdr();
    let mut toggle_444 = prev_hdr.clone();
    toggle_444.quality_preset = QualityPreset::Custom;
    toggle_444.chroma = ChromaSubsampling::Yuv444;
    let neg_prefer_444 = negotiate_stream_for_display(
        &toggle_444,
        Some(&prev_hdr),
        &caps,
        &caps,
        &[physical_display(0, true)],
        Some(0),
    );
    assert_eq!(neg_prefer_444.chroma, ChromaSubsampling::Yuv444);
    assert_eq!(neg_prefer_444.color_depth, ColorDepth::Bit8);
    assert!(
        neg_prefer_444
            .adjustment_reasons
            .iter()
            .any(|r| r.contains("真彩"))
    );
}

#[test]
fn terminal_screen_grid_handles_split_utf8_cjk_sgr_scrollback_alt_screen_and_port_traits() {
    let mut grid = TerminalScreenGrid::new(4, 12, DEFAULT_SCROLLBACK_LINES);

    // 将中文 UTF-8 字符「远程」与 24-bit RGB SGR 序列故意拆成半截字节块逐次喂入
    let stream = "\x1b]0;NNDesk PowerShell\x07\x1b[1;38;2;37;99;235m远程\x1b[0mOK\r\nLine2\r\nLine3\r\nLine4\r\nLine5";
    for chunk in stream.as_bytes().chunks(3) {
        grid.feed_bytes(chunk);
    }

    assert_eq!(grid.title(), Some("NNDesk PowerShell"));
    assert_eq!(grid.scrollback_len(), 1);

    // 向上滚屏 1 行检查被顶入 scrollback 的首行：宽字符样式与选区纯文本提取
    grid.scroll_by(1);
    assert!(!grid.cursor().visible, "翻阅历史滚屏时应隐藏实时光标");
    let top_row = grid.visible_row(0).expect("row 0");
    assert_eq!(top_row[0].ch, '远');
    assert_eq!(top_row[0].fg, TerminalColor::Rgb(37, 99, 235));
    assert!(top_row[0].flags.bold && top_row[0].flags.wide);
    assert!(top_row[1].flags.wide_spacer);
    assert_eq!(top_row[2].ch, '程');
    assert_eq!(grid.extract_selection_text(0, 0, 0, 5), "远程OK");

    grid.set_scroll_offset(0);
    // 进入 vim 备用屏幕 (?1049h) 涂写内容再退出 (?1049l)，主屏幕内容与光标必须完好恢复
    grid.feed_bytes(b"\x1b[?1049h\x1b[2J\x1b[1;1HVIM ALT\x1b[?25l");
    assert!(grid.is_alternate_screen());
    assert_eq!(grid.extract_selection_text(0, 0, 0, 7), "VIM ALT");
    grid.feed_bytes(b"\x1b[?25h\x1b[?1049l");
    assert!(!grid.is_alternate_screen());
    assert_eq!(grid.extract_selection_text(3, 0, 3, 5), "Line5");

    // 校验 AudioEndpointPort 与 PersistentTerminalPort 动态分发对象安全性
    struct DummyAudioEndpoint;
    impl AudioEndpointPort for DummyAudioEndpoint {
        fn list_output_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
            Ok(Vec::new())
        }
        fn list_input_devices(&self) -> Result<Vec<AudioDeviceBrief>, AppError> {
            Ok(Vec::new())
        }
        fn activate_virtual_mic_as_default(
            &self,
            _preferred: Option<&str>,
        ) -> Result<Option<AudioDeviceBrief>, AppError> {
            Ok(None)
        }
        fn restore_original_default_mic(&self) -> Result<bool, AppError> {
            Ok(false)
        }
    }

    struct DummyPtyPort;
    impl PersistentTerminalPort for DummyPtyPort {
        fn list_sessions(&self) -> Result<Vec<TerminalSessionInfo>, AppError> {
            Ok(Vec::new())
        }
        fn open_session(
            &self,
            session_id: String,
            name: String,
            shell: Option<String>,
            rows: u16,
            cols: u16,
        ) -> Result<TerminalSessionInfo, AppError> {
            Ok(TerminalSessionInfo {
                session_id,
                name,
                shell: shell.unwrap_or_else(|| "pwsh".to_owned()),
                rows,
                cols,
                created_at_unix_secs: 0,
                alive: true,
            })
        }
        fn attach_session(
            &self,
            session_id: &str,
            rows: u16,
            cols: u16,
        ) -> Result<(TerminalSessionInfo, Vec<u8>), AppError> {
            Ok((
                TerminalSessionInfo {
                    session_id: session_id.to_owned(),
                    name: "Tab 1".to_owned(),
                    shell: "pwsh".to_owned(),
                    rows,
                    cols,
                    created_at_unix_secs: 0,
                    alive: true,
                },
                b"replay".to_vec(),
            ))
        }
        fn rename_session(&self, _id: &str, _name: String) -> Result<(), AppError> {
            Ok(())
        }
        fn write_stdin(&self, _id: &str, _data: &[u8]) -> Result<(), AppError> {
            Ok(())
        }
        fn resize_session(&self, _id: &str, _rows: u16, _cols: u16) -> Result<(), AppError> {
            Ok(())
        }
        fn drain_output(&self, _id: &str) -> Result<Vec<TerminalOutputChunk>, AppError> {
            Ok(Vec::new())
        }
        fn kill_session(&self, _id: &str) -> Result<(), AppError> {
            Ok(())
        }
        fn kill_all_sessions(&self) -> Result<(), AppError> {
            Ok(())
        }
    }

    let audio_port: Arc<dyn AudioEndpointPort> = Arc::new(DummyAudioEndpoint);
    let pty_port: Arc<dyn PersistentTerminalPort> = Arc::new(DummyPtyPort);
    assert!(!audio_port.recover_stale_endpoint_on_startup().expect("ok"));
    assert_eq!(
        pty_port
            .open_session("s1".to_owned(), "PS".to_owned(), None, 24, 80)
            .expect("open")
            .rows,
        24
    );
}
