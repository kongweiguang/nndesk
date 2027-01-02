//! Linux 显示会话路由、Wayland 分数缩放坐标换算、KWin 滚轮倍率适配与 XDG Portal 恢复令牌自愈策略。
//!
//! 本模块保持完全跨平台纯逻辑（无 `#[cfg(target_os = "linux")]` 门控），确保在 Windows / macOS
//! 开发机与全平台 CI 中均可 100% 确定性运行单元测试。
//!
//! @author kongweiguang

use std::path::{Path, PathBuf};

use nndesk_session_core::ports::media::DisplayInfo;

/// XDG Desktop Portal `persist_mode = 2`（持久化权限直至用户显式撤销）。
pub const PORTAL_PERSIST_UNTIL_REVOKED: u32 = 2;

/// 旧版 KWin（`< 6.8.80`）通过 `xdg-desktop-portal-kde` fake input 通道注入离散滚轮时的缩放倍率。
pub const KWIN_FAKE_INPUT_UNITS_PER_STEP: i32 = 10;

/// 协议层高精度滚轮 `1/120` 格对应的单格标准步进值。
pub const HIGH_RES_WHEEL_DELTA_PER_NOTCH: i32 = 120;

/// Linux 桌面显示后端路由结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LinuxDisplayBackend {
    /// 原生 Wayland 会话（走 XDG Desktop Portal + PipeWire 零 GStreamer 采屏与 RemoteDesktop/uinput 输入）。
    Wayland,
    /// 原生 X11 会话（走 `x11rb` XRandR + XShm + XFixes + XTest）。
    X11,
}

/// Linux 显示会话检测所需的环境变量快照，显式传入以消除测试对全局环境变量的竞争。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LinuxSessionEnv {
    pub wayland_display: Option<String>,
    pub xdg_session_type: Option<String>,
    pub display: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub xdg_session_desktop: Option<String>,
}

impl LinuxSessionEnv {
    /// 从当前进程环境变量采集 Linux 显示会话快照。
    pub fn from_process() -> Self {
        Self {
            wayland_display: non_empty_env("WAYLAND_DISPLAY"),
            xdg_session_type: non_empty_env("XDG_SESSION_TYPE"),
            display: non_empty_env("DISPLAY"),
            xdg_current_desktop: non_empty_env("XDG_CURRENT_DESKTOP"),
            xdg_session_desktop: non_empty_env("XDG_SESSION_DESKTOP"),
        }
    }
}

/// 严格按“先 Wayland、后 X11”的优先级判定 Linux 显示后端，防止 XWayland 同时导出 `DISPLAY` 导致误落 X11。
///
/// 当两者均缺失（典型场景：`systemd --user` 服务未导入桌面环境变量或纯无头终端）时，
/// 返回包含 `systemctl --user import-environment` 修复指令的清晰中文诊断。
pub fn detect_linux_display_backend(env: &LinuxSessionEnv) -> Result<LinuxDisplayBackend, String> {
    let wayland_display = trim_non_empty(env.wayland_display.as_deref());
    let session_type = trim_non_empty(env.xdg_session_type.as_deref());
    let x11_display = trim_non_empty(env.display.as_deref());

    // 1. 严格优先判定 Wayland，彻底免疫 XWayland 兼容性设置 `DISPLAY=:0` 导致的误判。
    if wayland_display.is_some()
        || session_type.is_some_and(|kind| kind.eq_ignore_ascii_case("wayland"))
    {
        return Ok(LinuxDisplayBackend::Wayland);
    }

    // 2. 其次判定原生 X11 会话。
    if x11_display.is_some() || session_type.is_some_and(|kind| kind.eq_ignore_ascii_case("x11")) {
        return Ok(LinuxDisplayBackend::X11);
    }

    // 3. 均不可用时给出可执行的 systemd 用户环境导入诊断建议。
    Err(
        "未检测到可用的 Linux 图形显示会话（WAYLAND_DISPLAY、XDG_SESSION_TYPE 与 DISPLAY 均未设置）。\
若以 systemd 用户服务或 SSH 后台运行，请先在桌面会话中执行：\
`systemctl --user import-environment WAYLAND_DISPLAY XDG_SESSION_TYPE DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_DESKTOP DBUS_SESSION_BUS_ADDRESS`"
            .to_owned(),
    )
}

/// 读取当前进程环境并路由 Linux 显示后端。
pub fn detect_current_linux_display_backend() -> Result<LinuxDisplayBackend, String> {
    detect_linux_display_backend(&LinuxSessionEnv::from_process())
}

/// 判断当前 `XDG_CURRENT_DESKTOP` 是否包含指定桌面环境名（支持冒号分隔列表且大小写不敏感）。
pub fn desktop_env_contains(xdg_current_desktop: Option<&str>, target: &str) -> bool {
    let Some(raw) = trim_non_empty(xdg_current_desktop) else {
        return false;
    };
    raw.split(':')
        .map(str::trim)
        .any(|entry| entry.eq_ignore_ascii_case(target))
}

/// 判断当前 Wayland 合成器是否需要按物理/逻辑分辨率比值缩放 Portal 指针坐标（KDE 与 Niri 需要）。
pub fn should_scale_wayland_pointer(xdg_current_desktop: Option<&str>) -> bool {
    desktop_env_contains(xdg_current_desktop, "KDE")
        || desktop_env_contains(xdg_current_desktop, "niri")
}

/// 计算 Wayland 分数缩放场景下从物理像素坐标系到逻辑坐标系的缩放因子。
///
/// 仅在需要指针坐标换算的桌面（KDE / Niri）且物理与逻辑尺寸均合法时返回 `physical / logical`，
/// 其余情况安全退回 `1.0` 以避免除零或非有限浮点数污染 D-Bus 调用。
pub fn compute_wayland_pointer_scale(
    physical_extent: u32,
    logical_extent: u32,
    xdg_current_desktop: Option<&str>,
) -> f64 {
    if !should_scale_wayland_pointer(xdg_current_desktop)
        || physical_extent == 0
        || logical_extent == 0
    {
        return 1.0;
    }
    f64::from(physical_extent) / f64::from(logical_extent)
}

/// 将归一化屏幕坐标（`0..=65535`）换算为 Wayland Portal 单流逻辑坐标系内的浮点坐标。
///
/// 遵循 `org.freedesktop.portal.RemoteDesktop.NotifyPointerMotionAbsolute` 契约：
/// 坐标原点为目标流左上角 `(0.0, 0.0)`，范围夹紧在 `[0.0, max_logical]` 防止越界被合成器丢弃。
pub fn map_normalized_to_wayland_stream(
    x_norm: u16,
    y_norm: u16,
    logical_width: u32,
    logical_height: u32,
) -> (f64, f64) {
    if logical_width == 0 || logical_height == 0 {
        return (0.0, 0.0);
    }
    let max_x = f64::from(logical_width.saturating_sub(1));
    let max_y = f64::from(logical_height.saturating_sub(1));
    let x = ((f64::from(x_norm) / f64::from(u16::MAX)) * max_x).clamp(0.0, max_x);
    let y = ((f64::from(y_norm) / f64::from(u16::MAX)) * max_y).clamp(0.0, max_y);
    (x, y)
}

/// Wayland Portal 单个视频流的逻辑坐标系与分数缩放几何参数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaylandStreamGeometry {
    pub origin_x: i32,
    pub origin_y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub scale_x: f64,
    pub scale_y: f64,
}

/// 将物理全局坐标按分数缩放比值与流逻辑原点换算到 Portal 流局部逻辑坐标，并夹紧到流尺寸范围内。
pub fn map_physical_to_wayland_stream(
    physical_x: f64,
    physical_y: f64,
    stream: WaylandStreamGeometry,
) -> (f64, f64) {
    if stream.logical_width == 0 || stream.logical_height == 0 {
        return (0.0, 0.0);
    }
    let safe_sx = if stream.scale_x.is_finite() && stream.scale_x > 0.0 {
        stream.scale_x
    } else {
        1.0
    };
    let safe_sy = if stream.scale_y.is_finite() && stream.scale_y > 0.0 {
        stream.scale_y
    } else {
        1.0
    };
    let max_x = f64::from(stream.logical_width.saturating_sub(1));
    let max_y = f64::from(stream.logical_height.saturating_sub(1));
    let lx = ((physical_x / safe_sx) - f64::from(stream.origin_x)).clamp(0.0, max_x);
    let ly = ((physical_y / safe_sy) - f64::from(stream.origin_y)).clamp(0.0, max_y);
    (lx, ly)
}

/// 将相对鼠标位移按分数缩放因子换算为 Wayland Portal `NotifyPointerMotion` 逻辑增量。
pub fn map_relative_wayland_delta(dx: i16, dy: i16, scale: f64) -> (f64, f64) {
    let safe_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    (f64::from(dx) / safe_scale, f64::from(dy) / safe_scale)
}

/// 计算多显示器联合包围盒 `(left, top, width, height)`，供 X11 / uinput 绝对指针范围初始化使用。
///
/// 过滤宽高为 0 的异常条目，支持位于主屏左侧或上方的负坐标扩展屏。
pub fn compute_virtual_desktop_union(displays: &[DisplayInfo]) -> Option<(i32, i32, u32, u32)> {
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut found = false;

    for disp in displays {
        if disp.width == 0 || disp.height == 0 {
            continue;
        }
        let left = i64::from(disp.x);
        let top = i64::from(disp.y);
        let right = left.saturating_add(i64::from(disp.width));
        let bottom = top.saturating_add(i64::from(disp.height));
        min_x = min_x.min(left);
        min_y = min_y.min(top);
        max_x = max_x.max(right);
        max_y = max_y.max(bottom);
        found = true;
    }

    if !found || max_x <= min_x || max_y <= min_y {
        return None;
    }
    let width = u32::try_from(max_x - min_x).ok()?;
    let height = u32::try_from(max_y - min_y).ok()?;
    let left = i32::try_from(min_x).ok()?;
    let top = i32::try_from(min_y).ok()?;
    Some((left, top, width, height))
}

/// 解析 KWin 版本字符串并返回 `NotifyPointerAxisDiscrete` 单格滚轮倍率。
///
/// KWin `< 6.8.80` 的 `xdg-desktop-portal-kde` fake input 后端将 1 个参数单位当作 1/10 格滚轮，
/// 因此返回 `10`；KWin `>= 6.8.80`（含 Plasma 6.9 libei 后端）以及无法解析版本时返回 `1`。
pub fn kwin_portal_scroll_units_per_step(kwin_version: &str) -> i32 {
    let mut parts = kwin_version.trim().split('.').map(parse_leading_u32);
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => {
            let patch = parts.next().flatten().unwrap_or(0);
            if (major, minor, patch) < (6, 8, 80) {
                KWIN_FAKE_INPUT_UNITS_PER_STEP
            } else {
                1
            }
        }
        _ => 1,
    }
}

/// 综合当前桌面类型与 KWin 版本，计算最终传给 Portal `NotifyPointerAxisDiscrete` 的步进值。
pub fn scale_portal_discrete_scroll(
    discrete_steps: i32,
    xdg_current_desktop: Option<&str>,
    kwin_version: Option<&str>,
) -> i32 {
    if discrete_steps == 0 {
        return 0;
    }
    let multiplier = if desktop_env_contains(xdg_current_desktop, "KDE") {
        kwin_version.map_or(1, kwin_portal_scroll_units_per_step)
    } else {
        1
    };
    discrete_steps.saturating_mul(multiplier)
}

/// 高精度滚轮（`1/120` 格微步）转离散格数的残差累加器，防止触控板细小滑动被整除归零。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WheelStepAccumulator {
    remainder_x: i32,
    remainder_y: i32,
}

impl WheelStepAccumulator {
    /// 创建清零的滚轮微步累加器。
    pub const fn new() -> Self {
        Self {
            remainder_x: 0,
            remainder_y: 0,
        }
    }

    /// 将协议层滚轮增量换算为离散滚轮格数 `(steps_x, steps_y)`。
    ///
    /// - `high_resolution == false`：`delta_x`/`delta_y` 本身即为离散格数，直接透传并清零对应轴残差；
    /// - `high_resolution == true`：按 `120` 微步累计满 1 格输出，方向反转时丢弃反向旧残差保持跟手。
    pub fn consume(&mut self, delta_x: i16, delta_y: i16, high_resolution: bool) -> (i32, i32) {
        let sx = Self::consume_axis(&mut self.remainder_x, delta_x, high_resolution);
        let sy = Self::consume_axis(&mut self.remainder_y, delta_y, high_resolution);
        (sx, sy)
    }

    /// 重置水平与垂直残差（会话切换或失焦后调用）。
    pub fn reset(&mut self) {
        self.remainder_x = 0;
        self.remainder_y = 0;
    }

    /// 处理单轴离散/高精度滚轮换算。
    fn consume_axis(remainder: &mut i32, delta: i16, high_resolution: bool) -> i32 {
        if delta == 0 {
            return 0;
        }
        if !high_resolution {
            *remainder = 0;
            return i32::from(delta);
        }
        let d = i32::from(delta);
        if (*remainder > 0 && d < 0) || (*remainder < 0 && d > 0) {
            *remainder = 0;
        }
        let total = remainder.saturating_add(d);
        let steps = total / HIGH_RES_WHEEL_DELTA_PER_NOTCH;
        *remainder = total % HIGH_RES_WHEEL_DELTA_PER_NOTCH;
        steps
    }
}

/// 规范化 `XDG_SESSION_DESKTOP` 作为 Portal 恢复令牌文件名后缀，彻底阻断路径穿越与非法字符。
///
/// 仅允许 ASCII 字母、数字、下划线与连字符，统一转小写；缺失或含非法字符时回退为 `"unknown"`。
pub fn sanitize_session_desktop_suffix(xdg_session_desktop: Option<&str>) -> String {
    let Some(raw) = trim_non_empty(xdg_session_desktop) else {
        return "unknown".to_owned();
    };
    let lower = raw.to_ascii_lowercase();
    let is_safe = lower
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if is_safe { lower } else { "unknown".to_owned() }
}

/// 计算按 `XDG_SESSION_DESKTOP` 隔离的 Portal `restore_token` 持久化文件路径（如 `portal_token.kde`）。
///
/// 多桌面环境共用同一家目录（例如同时安装 GNOME 与 KDE）时，不同 portal 后端的令牌互不兼容，
/// 按桌面环境分后缀存储可避免切换桌面登录时互相覆盖失效。
pub fn portal_restore_token_path(base_dir: &Path, xdg_session_desktop: Option<&str>) -> PathBuf {
    let suffix = sanitize_session_desktop_suffix(xdg_session_desktop);
    base_dir.join(format!("portal_token.{suffix}"))
}

/// 计算旧版未分后缀的 Portal 令牌文件路径，便于首次升级时平滑迁移。
pub fn legacy_portal_restore_token_path(base_dir: &Path) -> PathBuf {
    base_dir.join("portal_token")
}

/// 解析 Linux 用户数据目录（优先 `$XDG_DATA_HOME/nndesk`，其次 `$HOME/.local/share/nndesk`）。
pub fn resolve_portal_token_dir(
    xdg_data_home: Option<&str>,
    home_dir: Option<&str>,
) -> Option<PathBuf> {
    if let Some(xdg) = trim_non_empty(xdg_data_home) {
        return Some(PathBuf::from(xdg).join("nndesk"));
    }
    trim_non_empty(home_dir).map(|home| PathBuf::from(home).join(".local/share/nndesk"))
}

/// XDG Portal `Start` 阶段结果抽象，供恢复令牌自愈状态机驱动决策。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortalStartOutcome {
    /// 启动成功并返回至少一个 PipeWire 流，同时可能携带 portal 轮换后的最新 `restore_token`。
    Success { new_token: Option<String> },
    /// Portal 返回成功码但流列表为空（典型原因：显示器热插拔导致旧 `restore_token` 失效）。
    NoStreams,
    /// 用户取消授权、D-Bus 超时或 Portal 服务异常。
    Failed(String),
}

/// Portal 恢复令牌自愈状态机输出动作。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PortalRecoveryAction {
    /// 会话已就绪；若 `persist_token` 为 `Some`，调用方必须立即落盘保存新令牌。
    Ready { persist_token: Option<String> },
    /// 旧令牌已失效：调用方必须清除磁盘旧令牌、关闭旧会话并以无令牌模式最多重试一次。
    ClearTokenAndRetryOnce,
    /// 不可自愈或已耗尽重试预算，终止连接并返回清晰中文错误。
    Abort(String),
}

/// XDG Desktop Portal `restore_token` 生命周期与失效自愈状态机。
///
/// 复刻并固化 Sunshine 的恢复策略：
/// - 首次连接携带已保存的 `restore_token` 与 `persist_mode = 2`（优先交给 `RemoteDesktop.SelectDevices`）；
/// - 成功收到变化后的新 `restore_token` 立即要求落盘；
/// - 若携带旧令牌时遇到 `NoStreams`，自动清除旧令牌并仅允许重试一次，杜绝死循环弹窗。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortalRestoreTokenStateMachine {
    current_token: Option<String>,
    retried_without_token: bool,
}

impl PortalRestoreTokenStateMachine {
    /// 以可选的磁盘已存令牌初始化状态机，空白字符串自动归一化为 `None`。
    pub fn new(initial_token: Option<String>) -> Self {
        let normalized = initial_token
            .as_deref()
            .and_then(|s| trim_non_empty(Some(s)))
            .map(str::to_owned);
        Self {
            current_token: normalized,
            retried_without_token: false,
        }
    }

    /// 返回当前尝试应携带的 `restore_token`（若为空则不附带该键值以触发授权选择器）。
    pub fn current_token(&self) -> Option<&str> {
        self.current_token.as_deref()
    }

    /// 判断是否已经执行过一次清旧令牌后的无令牌重试。
    pub const fn has_retried_without_token(&self) -> bool {
        self.retried_without_token
    }

    /// 根据本次 `Start` 阶段结果推进状态机，返回下一步确定性动作。
    pub fn on_start_outcome(&mut self, outcome: PortalStartOutcome) -> PortalRecoveryAction {
        match outcome {
            PortalStartOutcome::Success { new_token } => {
                let normalized = new_token
                    .as_deref()
                    .and_then(|s| trim_non_empty(Some(s)))
                    .map(str::to_owned);
                match normalized {
                    Some(tok) if self.current_token.as_deref() != Some(tok.as_str()) => {
                        self.current_token = Some(tok.clone());
                        PortalRecoveryAction::Ready {
                            persist_token: Some(tok),
                        }
                    }
                    _ => PortalRecoveryAction::Ready {
                        persist_token: None,
                    },
                }
            }
            PortalStartOutcome::NoStreams => {
                if self.current_token.is_some() && !self.retried_without_token {
                    self.current_token = None;
                    self.retried_without_token = true;
                    PortalRecoveryAction::ClearTokenAndRetryOnce
                } else {
                    PortalRecoveryAction::Abort(
                        "XDG Desktop Portal 未返回任何可用的显示器 PipeWire 流".to_owned(),
                    )
                }
            }
            PortalStartOutcome::Failed(reason) => PortalRecoveryAction::Abort(reason),
        }
    }
}

/// 读取进程环境变量并在仅含空白时归一化为 `None`。
fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .and_then(|val| trim_non_empty(Some(val.as_str())).map(str::to_owned))
}

/// 去除首尾空白并过滤空字符串。
fn trim_non_empty(input: Option<&str>) -> Option<&str> {
    input.map(str::trim).filter(|s| !s.is_empty())
}

/// 解析版本分段开头的连续 ASCII 数字（兼容 `6.8.80-beta1` 等发行版后缀）。
fn parse_leading_u32(segment: &str) -> Option<u32> {
    let digits_len = segment.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0 {
        return None;
    }
    segment[..digits_len].parse::<u32>().ok()
}
