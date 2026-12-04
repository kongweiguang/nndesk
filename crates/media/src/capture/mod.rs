//! 屏幕采集策略抽象、多显示器枚举工厂与优雅降级入口。
//!
//! @author kongweiguang

pub mod cursor;
#[cfg(target_os = "linux")]
pub mod linux_pipewire_dl;
pub mod linux_session;
#[cfg(target_os = "linux")]
pub mod linux_wayland;
#[cfg(target_os = "linux")]
pub mod linux_x11;
#[cfg(target_os = "macos")]
pub mod mac_sck;
pub mod stub;
#[cfg(windows)]
pub mod win_dxgi;
#[cfg(windows)]
pub mod win_dxgi_bridge;
#[cfg(windows)]
pub mod win_dxgi_enum;
#[cfg(windows)]
pub mod win_dxgi_gpu;

use nndesk_application::{
    AppError,
    ports::media::{DisplayInfo, InputInjector, ScreenCapturer},
};

use crate::frame_pool::FrameBufferPool;

/// Microsoft Basic Render Driver 的 PCI Vendor ID。
pub const MS_BASIC_RENDER_VENDOR_ID: u32 = 0x1414;
/// Microsoft Basic Render Driver 的 PCI Device ID。
pub const MS_BASIC_RENDER_DEVICE_ID: u32 = 0x008C;

/// 常见虚拟显示器驱动名称子串特征表（统一小写匹配，覆盖主流 IddCx/VDD/SDD 虚拟屏驱动）。
const VIRTUAL_DISPLAY_PATTERNS: &[&str] = &[
    "nndesk",
    "virtual",
    "idd",
    "parsec",
    "gameviewer",
    "usb mobile monitor",
    "oray",
    "todesk",
    "indirect display",
    "vdd",
    "sdd",
    "mtt",
    "amyuni",
];

/// Windows 通用占位显示器名称黑名单（不区分大小写），命中时回退 `None` 交由上层展示规范序号。
const GENERIC_MONITOR_PLACEHOLDERS: &[&str] = &[
    "generic pnp monitor",
    "generic non-pnp monitor",
    "default monitor",
    "通用即插即用监视器",
    "通用非即插即用监视器",
    "默认监视器",
];

/// 判断显示适配器或显示器设备描述字符串是否属于虚拟显示器驱动（不区分大小写）。
///
/// 该纯函数跨平台可用，供 Windows DXGI/GDI 显示枚举与跨平台回归测试共享，
/// 通过显式虚拟驱动关键词白名单识别虚拟屏，避免误伤 NVIDIA/AMD/Intel 等物理 GPU。
pub fn is_virtual_display_device_string(device_string: &str) -> bool {
    let lower = device_string.to_ascii_lowercase();
    VIRTUAL_DISPLAY_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// 判断 DXGI 适配器是否为纯 `Microsoft Basic Render Driver` 兜底软件光栅化适配器（而非 IddCx 虚拟屏适配器）。
///
/// 设计原因：部分 IddCx 间接显示驱动会携带 `DXGI_ADAPTER_FLAG_SOFTWARE`，但其适配器或输出描述带有虚拟屏特征；
/// 仅当 PCI ID 严格为 `0x1414:0x008C` 且描述不含任何虚拟屏标识时才归类为基础软件渲染器。
pub fn is_microsoft_basic_render_adapter(
    vendor_id: u32,
    device_id: u32,
    adapter_desc: &str,
) -> bool {
    vendor_id == MS_BASIC_RENDER_VENDOR_ID
        && device_id == MS_BASIC_RENDER_DEVICE_ID
        && !is_virtual_display_device_string(adapter_desc)
}

/// 判定单个附着桌面的 DXGI 输出是否应纳入可用显示器拓扑列表。
///
/// 设计取舍：
/// 1. 放开 `DXGI_ADAPTER_FLAG_SOFTWARE` 限制，允许携带软件标志的 IddCx 间接显示适配器输出正常枚举与抓屏；
/// 2. 严格按 GDI `DeviceName`（如 `\\.\DISPLAY1`）去重，确保同一桌面输出不被硬件与软件适配器重复绑定；
/// 3. 仅在已有其他活跃物理/虚拟屏输出且当前适配器为非虚拟屏纯 `Microsoft Basic Render Driver` 时跳过冗余项，
///    同时保留无 GPU 虚拟机中 Basic Display 作为唯一主屏的兜底采集能力。
pub fn should_include_dxgi_adapter_output(
    vendor_id: u32,
    device_id: u32,
    _adapter_flags: u32,
    adapter_desc: &str,
    is_virtual_output: bool,
    already_claimed_device_name: bool,
    has_other_active_outputs: bool,
) -> bool {
    if already_claimed_device_name {
        return false;
    }
    if is_microsoft_basic_render_adapter(vendor_id, device_id, adapter_desc)
        && !is_virtual_output
        && has_other_active_outputs
    {
        return false;
    }
    true
}

/// 归一化从 EDID / Win32 CCD 提取的显示器友好型号名称（如 `Q27G2G3R4B`），
/// 自动剔除首尾空白、NUL 字符与系统通用占位名（如 `Generic PnP Monitor`）。
pub fn normalize_monitor_model_name(raw_name: &str) -> Option<String> {
    let cleaned = raw_name.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    if cleaned.is_empty() {
        return None;
    }
    if GENERIC_MONITOR_PLACEHOLDERS
        .iter()
        .any(|placeholder| cleaned.eq_ignore_ascii_case(placeholder))
    {
        return None;
    }
    Some(cleaned.to_owned())
}

/// 将原始显示器缩放百分比钳位到 `100..=300`，并在距离 Windows 标准档位
///（`100/125/150/175/200/225/250/300`）不超过 3% 时吸附至最近标准档位。
///
/// 取舍说明：允许保留用户显式设置的非标准缩放（例如 110%、135%），仅消除物理/逻辑像素比值
/// 取整带来的 ±1~3% 抖动误差。
pub fn normalize_display_scale_percent(raw_percent: u32) -> u16 {
    const STANDARD_STEPS: [u16; 8] = [100, 125, 150, 175, 200, 225, 250, 300];
    const SNAP_TOLERANCE: u16 = 3;
    let clamped = raw_percent.clamp(100, 300) as u16;
    if let Some(&nearest) = STANDARD_STEPS
        .iter()
        .min_by_key(|&&step| step.abs_diff(clamped))
        && nearest.abs_diff(clamped) <= SNAP_TOLERANCE
    {
        return nearest;
    }
    clamped
}

/// 根据显示模式物理宽度与桌面逻辑宽度估算缩放百分比，并经由标准档位吸附归一化。
///
/// 当任一宽度为 0 或物理宽度不大于逻辑宽度时保守回退至 `100`。
pub fn compute_display_scale_percent(physical_width: u32, logical_width: u32) -> u16 {
    if physical_width == 0 || logical_width == 0 || physical_width <= logical_width {
        return 100;
    }
    let raw = ((u64::from(physical_width) * 100 + u64::from(logical_width / 2))
        / u64::from(logical_width)) as u32;
    normalize_display_scale_percent(raw)
}

/// 屏幕采集后端策略枚举。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CaptureBackendKind {
    DxgiDesktopDuplication,
    MacScreenCaptureKit,
    LinuxWaylandPipeWire,
    LinuxX11Shm,
    Stub,
}

/// 配对构造的被控端屏幕采集器与键鼠输入注入器组合（在 Linux Wayland 下自动共享同一 Portal 会话）。
pub struct HostCaptureAndInput {
    pub backend: CaptureBackendKind,
    pub capturer: Box<dyn ScreenCapturer>,
    pub injector: Box<dyn InputInjector>,
}

/// 屏幕采集工厂：按平台优先实例化原生零拷贝/硬件桌面采集策略，失败时返回清晰诊断。
pub struct CaptureFactory;

impl CaptureFactory {
    /// 枚举当前主机所有可采集的物理与虚拟显示器。
    pub fn enumerate_displays() -> Result<Vec<DisplayInfo>, AppError> {
        #[cfg(windows)]
        {
            win_dxgi::enumerate_dxgi_displays()
        }
        #[cfg(target_os = "macos")]
        {
            mac_sck::enumerate_macos_displays()
        }
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend() {
                Ok(linux_session::LinuxDisplayBackend::Wayland) => {
                    if let Some(session) = linux_wayland::active_wayland_portal_session() {
                        return Ok(session
                            .streams
                            .iter()
                            .enumerate()
                            .map(|(idx, s)| s.to_display_info(idx == 0))
                            .collect());
                    }
                    // Wayland 启动期避免提前弹出 Portal 授权框；若 XWayland 导出了 DISPLAY 则尝试只读 XRandR 拓扑。
                    if std::env::var_os("DISPLAY").is_some()
                        && let Ok(displays) = linux_x11::enumerate_x11_displays()
                    {
                        return Ok(displays);
                    }
                    Ok(Vec::new())
                }
                Ok(linux_session::LinuxDisplayBackend::X11) => linux_x11::enumerate_x11_displays(),
                Err(diag) => Err(AppError::Media(diag)),
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            Ok(Vec::new())
        }
    }

    /// 创建指定显示器（`None` 表示主屏）的屏幕采集器，共享外部帧缓冲池以实现稳态零堆分配。
    pub fn create(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<(CaptureBackendKind, Box<dyn ScreenCapturer>), AppError> {
        #[cfg(windows)]
        {
            let capturer = win_dxgi::DxgiScreenCapturer::new(display_id, pool)?;
            Ok((
                CaptureBackendKind::DxgiDesktopDuplication,
                Box::new(capturer),
            ))
        }
        #[cfg(target_os = "macos")]
        {
            let capturer = mac_sck::MacSckScreenCapturer::new(display_id, pool)?;
            Ok((CaptureBackendKind::MacScreenCaptureKit, Box::new(capturer)))
        }
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend().map_err(AppError::Media)? {
                linux_session::LinuxDisplayBackend::Wayland => {
                    let capturer = linux_wayland::WaylandPortalCapturer::new(display_id, pool)?;
                    Ok((CaptureBackendKind::LinuxWaylandPipeWire, Box::new(capturer)))
                }
                linux_session::LinuxDisplayBackend::X11 => {
                    let capturer = linux_x11::X11ScreenCapturer::new(display_id, pool)?;
                    Ok((CaptureBackendKind::LinuxX11Shm, Box::new(capturer)))
                }
            }
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = (display_id, pool);
            Ok((
                CaptureBackendKind::Stub,
                Box::new(stub::StubScreenCapturer::new(
                    "当前平台尚未实现原生屏幕采集器",
                )),
            ))
        }
    }

    /// 一次性配对创建被控端屏幕采集器与键鼠输入注入器：
    /// 在 Linux Wayland 会话中显式共享同一 `WaylandPortalSharedSession`（优先零弹窗 `/dev/uinput`，
    /// 否则复用同一 Portal `RemoteDesktop` 会话），彻底消除二次弹窗授权；其余平台自动同步最新显示器拓扑。
    pub fn create_host_capture_and_input(
        display_id: Option<u16>,
        pool: FrameBufferPool,
    ) -> Result<HostCaptureAndInput, AppError> {
        #[cfg(target_os = "linux")]
        {
            match linux_session::detect_current_linux_display_backend().map_err(AppError::Media)? {
                linux_session::LinuxDisplayBackend::Wayland => {
                    let capturer = linux_wayland::WaylandPortalCapturer::new(display_id, pool)?;
                    let shared_session = capturer.shared_session();
                    let displays = capturer.displays().unwrap_or_default();
                    let injector = crate::input::InputInjectorFactory::create_for_wayland_session(
                        shared_session,
                        displays,
                    )?;
                    Ok(HostCaptureAndInput {
                        backend: CaptureBackendKind::LinuxWaylandPipeWire,
                        capturer: Box::new(capturer),
                        injector,
                    })
                }
                linux_session::LinuxDisplayBackend::X11 => {
                    let capturer = linux_x11::X11ScreenCapturer::new(display_id, pool)?;
                    let displays = capturer.displays().unwrap_or_default();
                    let injector =
                        Box::new(crate::input::linux_xtest::X11XTestInjector::new(displays)?);
                    Ok(HostCaptureAndInput {
                        backend: CaptureBackendKind::LinuxX11Shm,
                        capturer: Box::new(capturer),
                        injector,
                    })
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (backend, capturer) = Self::create(display_id, pool)?;
            let displays = capturer
                .displays()
                .unwrap_or_else(|_| Self::enumerate_displays().unwrap_or_default());
            let injector = crate::input::InputInjectorFactory::create(displays)?;
            Ok(HostCaptureAndInput {
                backend,
                capturer,
                injector,
            })
        }
    }
}
