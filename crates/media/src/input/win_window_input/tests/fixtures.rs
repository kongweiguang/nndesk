//! 窗口输入释放测试共用的脚本化系统事实与夹具。
//!
//! @author kongweiguang

use super::*;

/// 构造含 Ctrl 和左键的持键账本，释放测试不启动真实输入线程。
pub(super) fn release_ledger() -> WindowInputEngine {
    let mut engine = WindowInputEngine::with_worker(std::sync::Arc::new(WinSendInputWorker::new()));
    engine.keys.insert(match resolve_win_key(0x1d, None) {
        Some(v) => v,
        None => panic!("valid scancode 0x1d"),
    });
    engine.buttons.insert(MouseButton::Left);
    engine.held = Some(HeldInput {
        window_id: 7,
        stream_slot: 2,
        generation: 3,
        handle: 1001,
        input_epoch: 41,
        point: Some((120, 240)),
        mapped_rect: Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        },
    });
    engine
}

/// 三次外框查询的脚本化系统事实，只在第 `failure_at` 次返回几何不可用。
pub(super) struct ScriptedSystem {
    pub(super) desktop: VirtualDesktopBounds,
    state: Mutex<(std::collections::VecDeque<Option<Rect>>, usize)>,
}

impl ScriptedSystem {
    /// 构造恰好三次查询的脚本，并记录真实调用次数供断言检查点未被跳过。
    pub(super) fn new(rect: Rect, failure_at: usize) -> Self {
        let results = (1..=3)
            .map(|index| {
                if index == failure_at {
                    None
                } else {
                    Some(rect)
                }
            })
            .collect();
        Self {
            desktop: VirtualDesktopBounds {
                left: -1920,
                top: -100,
                width: 3840,
                height: 1080,
            },
            state: Mutex::new((results, 0)),
        }
    }

    /// 返回已经执行的外框查询次数。
    pub(super) fn calls(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1
    }
}

impl WindowInputSystem for ScriptedSystem {
    /// 测试窗口始终未最小化。
    fn is_iconic(&self, _: u64) -> bool {
        false
    }

    /// 前台始终是目标父窗口，隔离几何校验场景。
    fn foreground_window(&self) -> u64 {
        1001
    }

    /// 按脚本返回第几次真实外框查询结果。
    fn bounds(&self, _: &WindowInstanceToken, _: bool) -> Option<Rect> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.1 += 1;
        state
            .0
            .pop_front()
            .unwrap_or_else(|| panic!("外框查询超过脚本的三次检查点"))
    }

    /// 前台 UIPI 始终有效。
    fn check_foreground_integrity(&self) -> Result<(), WindowInputOutcome> {
        Ok(())
    }

    /// 命中点 UIPI 始终有效。
    fn check_point_integrity(&self, _: (i32, i32)) -> Result<(), WindowInputOutcome> {
        Ok(())
    }

    /// 命中根窗口始终是目标父窗口。
    fn window_root_at(&self, _: (i32, i32)) -> u64 {
        1001
    }

    /// 使用固定负坐标虚拟桌面，避免真实显示拓扑影响坐标断言。
    fn virtual_desktop_bounds(&self) -> VirtualDesktopBounds {
        self.desktop
    }
}

/// 只接受当前目标实例的发现器，父窗口前台与命中授权始终有效。
pub(super) struct AcceptDiscovery;

impl WindowDiscoveryPort for AcceptDiscovery {
    /// 本测试不枚举目录。
    fn enumerate(
        &self,
        _: &str,
        _: u32,
    ) -> Result<Vec<Window>, nndesk_session_core::WindowCaptureError> {
        Err(nndesk_session_core::WindowCaptureError::Unsupported)
    }

    /// 目标实例始终有效。
    fn validate(&self, _: &WindowInstanceToken) -> bool {
        true
    }

    /// 本测试没有子浮层。
    fn owned_popups(
        &self,
        _: &WindowInstanceToken,
    ) -> Result<Vec<Window>, nndesk_session_core::WindowCaptureError> {
        Ok(Vec::new())
    }

    /// 本测试不订阅生命周期。
    fn subscribe(
        &self,
    ) -> Result<
        Box<dyn nndesk_session_core::WindowLifecycleSubscription>,
        nndesk_session_core::WindowCaptureError,
    > {
        Err(nndesk_session_core::WindowCaptureError::Unsupported)
    }
}

/// 构造与 `release_ledger` 同身份、同外框的真实 InputTarget。
pub(super) fn scripted_target(system: Arc<ScriptedSystem>, rect: Rect) -> InputTarget {
    InputTarget {
        discovery: Arc::new(AcceptDiscovery),
        window: Window {
            window_id: 7,
            parent_window_id: None,
            token: WindowInstanceToken {
                handle: nndesk_session_core::NativeWindowHandle(1001),
                pid: 42,
                process_create_time_100ns: 123,
                class_name: "App".into(),
            },
            app_id: "app".into(),
            title: "App".into(),
            kind: nndesk_session_core::DiscoveredWindowKind::Main,
            rect,
            client_rect: rect,
            dpi_scale_percent: 100,
            minimized: false,
            maximized: false,
            focused: true,
            z_order: 0,
        },
        owned: Vec::new(),
        desktop: Arc::new(|| Ok(())),
        system,
    }
}
