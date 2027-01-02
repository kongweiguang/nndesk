//! macOS `CGEvent` 高精度滚轮有理数余量累加器与 Grapheme 簇感知 Unicode 分块策略。
//!
//! 设计原因：将 `1/120` 精细滚轮余数累积、`Shift+Scroll` 横滚换算及 20 码元 UTF-16 安全
//! 分块集中到独立跨平台纯逻辑模块，避免 `mac_cgevent` 主文件膨胀。
//!
//! @author kongweiguang

use std::time::{Duration, Instant};

/// `CGEventKeyboardSetUnicodeString` 单次事件安全上限（Apple 官方截断边界为 20 个 `UniChar`）。
pub const MAX_CGEVENT_UTF16_UNITS: usize = 20;


/// 离散滚轮每格对应的 macOS 滚动行数。
pub const MAC_SCROLL_LINES_PER_NOTCH: i32 = 3;

/// macOS 被控端高精度滚轮余量累加器的空闲重置阈值（超过后清空双轴余量与 Shift 映射态）。
pub const MAC_WHEEL_RESET_TIMEOUT: Duration = Duration::from_millis(300);


/// `CGEventCreateScrollWheelEvent2` 滚动单位。
#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacScrollUnit {
    Pixel = 0,
    Line = 1,
}

/// 经单位换算与 `Shift+Scroll` 处理后的 macOS 滚轮事件参数。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MacScrollAction {
    pub unit: MacScrollUnit,
    pub wheel_y: i32,
    pub wheel_x: i32,
    /// `Shift+Scroll` 转为水平滚动时剥离 `Shift` 标志，防止终端/浏览器双重翻转。
    pub clear_shift_flag: bool,
}

/// macOS 被控端高精度滚轮（`1/120` 微步）有理数余量累加器，按 X/Y 轴独立维护 `i32` 分子余数。
///
/// 设计原因：锁定协议中高精度微步以 `1/120` 格计量，而 `CGEventCreateScrollWheelEvent2` 的像素单位
/// 仅接受整数像素；旧实现将任意非零微步强行保底 `±1px` 会过度放大微小触控滑动。
/// 使用 `delta * 12 / 120` 有理数精确累积可消除浮点漂移并保证总量守恒（例如 `120 × 1 == 12px`）。
#[derive(Clone, Debug, Default)]
pub struct MacHighResWheelAccumulator {
    rem_x: i32,
    rem_y: i32,
    last_activity: Option<Instant>,
    last_shift_mapped: bool,
}

impl MacHighResWheelAccumulator {
    /// 创建空白的 macOS 高精度滚轮余量累加器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空双轴有理数余数、活动时间戳与 `Shift+Scroll` 轴映射态。
    pub fn reset(&mut self) {
        self.rem_x = 0;
        self.rem_y = 0;
        self.last_activity = None;
        self.last_shift_mapped = false;
    }

    /// 按当前单调时钟累积并计算本次需要注入的 macOS 滚轮事件参数；两轴像素均为 0 时返回 `None`。
    pub fn compute_action(
        &mut self,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
        shift_held: bool,
    ) -> Option<MacScrollAction> {
        self.compute_action_at(
            delta_x,
            delta_y,
            high_resolution,
            shift_held,
            Instant::now(),
        )
    }

    /// 以显式时间戳 `now` 计算 macOS 滚轮事件参数，便于确定性测试 `300ms` 超时重置与轴切换隔离。
    pub fn compute_action_at(
        &mut self,
        delta_x: i16,
        delta_y: i16,
        high_resolution: bool,
        shift_held: bool,
        now: Instant,
    ) -> Option<MacScrollAction> {
        if delta_x == 0 && delta_y == 0 {
            return None;
        }
        if let Some(last) = self.last_activity
            && now.saturating_duration_since(last) > MAC_WHEEL_RESET_TIMEOUT
        {
            self.reset();
        }

        // 先执行 Shift+Scroll 垂直->水平重映射再按目标轴累积，防止微步未满 1px 前串轴或丢失。
        let (eff_x, eff_y, clear_shift_flag) = if shift_held && delta_x == 0 && delta_y != 0 {
            (delta_y, 0, true)
        } else {
            (delta_x, delta_y, false)
        };
        if clear_shift_flag != self.last_shift_mapped {
            // 进入或退出 Shift 横滚映射时清空旧余数，杜绝残留垂直/水平余量串到另一轴。
            self.rem_x = 0;
            self.rem_y = 0;
            self.last_shift_mapped = clear_shift_flag;
        }

        self.last_activity = Some(now);
        if !high_resolution {
            // 离散滚轮到达时清空对应活跃轴的高精度余数，避免离散与精细滚动叠加跳变。
            if eff_x != 0 {
                self.rem_x = 0;
            }
            if eff_y != 0 {
                self.rem_y = 0;
            }
            return Some(MacScrollAction {
                unit: MacScrollUnit::Line,
                wheel_y: i32::from(eff_y).saturating_mul(MAC_SCROLL_LINES_PER_NOTCH),
                wheel_x: i32::from(eff_x).saturating_mul(MAC_SCROLL_LINES_PER_NOTCH),
                clear_shift_flag,
            });
        }

        let wheel_x = accumulate_high_res_axis(&mut self.rem_x, eff_x);
        let wheel_y = accumulate_high_res_axis(&mut self.rem_y, eff_y);
        if wheel_x == 0 && wheel_y == 0 {
            return None;
        }
        Some(MacScrollAction {
            unit: MacScrollUnit::Pixel,
            wheel_y,
            wheel_x,
            clear_shift_flag,
        })
    }
}

/// 按协议 `MouseWheel` 契约计算单次无状态 macOS `Pixel`/`Line` 滚轮步长，并处理 `Shift+Scroll` 水平滚动：
/// - `high_resolution == false`：离散滚轮格数（`±1`），映射为 `Line` 单位（每格 `3` 行）；
/// - `high_resolution == true`：`1/120` 精细微步按 `delta * 12 / 120` 取整，不足 `1px` 返回 `None`；
/// - 真实注入路径由 `MacCgEventInjector` 持有 `MacHighResWheelAccumulator` 进行跨事件余量累积。
pub fn compute_mac_scroll_action(
    delta_x: i16,
    delta_y: i16,
    high_resolution: bool,
    shift_held: bool,
) -> Option<MacScrollAction> {
    MacHighResWheelAccumulator::new().compute_action_at(
        delta_x,
        delta_y,
        high_resolution,
        shift_held,
        Instant::now(),
    )
}

/// 单轴 `1/120` 高精度微步有理数累加；方向反转清空旧余数，返回本次可输出整数像素。
fn accumulate_high_res_axis(remainder: &mut i32, delta: i16) -> i32 {
    if delta == 0 {
        return 0;
    }
    if *remainder != 0 && (*remainder > 0) != (delta > 0) {
        *remainder = 0;
    }
    let numerator = i32::from(delta)
        .saturating_mul(12)
        .saturating_add(*remainder);
    let pixels = numerator / 120;
    *remainder = numerator % 120;
    pixels
}

/// 将任意 UTF-8 文本按扩展字素簇（Grapheme Cluster）切分并打包为多个 UTF-16 块，
/// 每块严格满足 `1 <= len <= 20`（`CGEventKeyboardSetUnicodeString` 上限），绝不截断 UTF-16 代理对或合法字素簇。
pub fn chunk_unicode_for_cgevent(text: &str) -> Vec<Vec<u16>> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<Vec<u16>> = Vec::new();
    let mut current: Vec<u16> = Vec::new();

    for cluster in split_grapheme_clusters(text) {
        let cluster_units: Vec<u16> = cluster.encode_utf16().collect();
        if cluster_units.is_empty() {
            continue;
        }
        if cluster_units.len() <= MAX_CGEVENT_UTF16_UNITS {
            if !current.is_empty() && current.len() + cluster_units.len() > MAX_CGEVENT_UTF16_UNITS
            {
                chunks.push(std::mem::take(&mut current));
            }
            current.extend_from_slice(&cluster_units);
        } else {
            // 极端超长组合字素簇（>20 UTF-16 码元）：先刷出已有块，再按完整 `char` 边界安全切分，绝不拆裂代理对。
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            for ch in cluster.chars() {
                let mut pair = [0u16; 2];
                let encoded = ch.encode_utf16(&mut pair);
                if !current.is_empty() && current.len() + encoded.len() > MAX_CGEVENT_UTF16_UNITS {
                    chunks.push(std::mem::take(&mut current));
                }
                current.extend_from_slice(encoded);
            }
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// 零外部依赖的轻量 Unicode 字素簇切分器：
/// 正确保持 CRLF、组合变音符、变体选择符、肤色修饰符、ZWJ 复合 Emoji（如家庭/职业）及双字符国旗完整不断裂。
pub fn split_grapheme_clusters(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut cluster_start = 0usize;
    let mut prev_char: Option<char> = None;
    let mut regional_run = 0usize;

    for (idx, ch) in text.char_indices() {
        let Some(prev) = prev_char else {
            cluster_start = idx;
            prev_char = Some(ch);
            regional_run = usize::from(is_regional_indicator(ch));
            continue;
        };

        let should_join = if prev == '\r' && ch == '\n' {
            true
        } else if prev == '\u{200D}' {
            // ZWJ 之后紧跟的字符并入同一复合 Emoji 字素簇。
            true
        } else if ch == '\u{200D}' || is_extending_or_modifier(ch) {
            true
        } else {
            is_regional_indicator(prev)
                && is_regional_indicator(ch)
                && !regional_run.is_multiple_of(2)
        };

        if !should_join {
            result.push(&text[cluster_start..idx]);
            cluster_start = idx;
            regional_run = usize::from(is_regional_indicator(ch));
        } else if is_regional_indicator(ch) {
            regional_run += 1;
        } else {
            regional_run = 0;
        }
        prev_char = Some(ch);
    }

    if cluster_start < text.len() {
        result.push(&text[cluster_start..]);
    }
    result
}

/// 判断字符是否属于区域指示符（用于配对组合双字符国旗 Emoji）。
const fn is_regional_indicator(ch: char) -> bool {
    matches!(ch as u32, 0x1F1E6..=0x1F1FF)
}

/// 判断字符是否属于必须附着于前序基字符的组合音标、变体选择符、键帽或 Emoji 肤色修饰符。
const fn is_extending_or_modifier(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

