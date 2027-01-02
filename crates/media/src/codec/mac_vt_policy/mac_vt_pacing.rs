//! macOS 高刷分数帧率单调相位抽帧器（防 144Hz -> 72fps 折半）、VideoToolbox JIT 2ms 第二帧延迟投递估算器
//! 以及 Metal 面积平均缩小与光标坐标对齐纯算法模块（无平台 `cfg` 门控，三端全量可测）。
//!
//! @author kongweiguang

use nndesk_session_core::ports::media::CursorInfo;

/// 144Hz 等高刷屏 vblank 整数倍边界抖动容差（500 微秒），避免 `0.5~1.7us` 名义余量下误丢整拍 vblank。
pub const FRACTIONAL_PACER_JITTER_TOLERANCE_US: u64 = 500;

/// VideoToolbox 异步流水第二帧提前投递量（2,000 微秒 = 2ms）：
/// 在首帧即将完成前 2ms 才从最新单槽取出待编帧送入媒体引擎，将排队陈旧度降至接近 0ms 同时保持硬件满载。
pub const VT_JIT_SECOND_FRAME_LEAD_US: u64 = 2_000;

/// JIT 第二帧延迟投递单次可取消等待上限（50,000 微秒 = 50ms），防止异常长帧卡死调度循环。
pub const VT_JIT_MAX_HOLD_US: u64 = 50_000;

/// 纳入媒体引擎单帧服务耗时 EWMA 的最大有效样本阈值（50,000 微秒 = 50ms），过滤休眠或系统卡顿离群值。
pub const VT_SVC_SAMPLE_MAX_US: u64 = 50_000;

/// Metal 面积平均缩小 Compute Shader 单维最大双线性采样网格阶数（`4x4` 双线性 tap 覆盖 `8x8` 源纹素）。
pub const METAL_AREA_SCALE_MAX_GRID_TAPS: i32 = 4;

/// 判断目标采集帧率在给定物理刷新率下是否落入 ScreenCaptureKit 分数帧率折半盲区：
///
/// 设计原因：当 `display_hz / 2 < target_fps < display_hz`（例如 144Hz 显示器请求 90/100/120fps）时，
/// SCK `minimumFrameInterval = 1 / target_fps` 介于 1 个与 2 个物理 vblank 之间，会导致每次回调错过首拍
/// vblank 滑落至第 2 个 vblank，帧率直接折半锁死在 `72fps`；此时应将 SCK 设为 `kCMTimeZero` 原生刷新率采集，
/// 交由 `FractionalFramePacer` 按精确有理数单调相位累加抽帧。
pub const fn needs_fractional_capture_pacing(target_fps: u16, display_hz: u16) -> bool {
    display_hz > 0 && target_fps > (display_hz / 2) && target_fps < display_hz
}

/// 零浮点误差的分数帧率单调相位累加抽帧器（Bresenham 有理数余数累加）。
///
/// 设计约束与取舍：
/// - 采用 `1_000_000 / fps` 整数步长 + `1_000_000 % fps` 精确余数进位，连续运行数小时累计相位漂移严格为 `0us`；
/// - 引入 `500us` 抖动容差兼容 144Hz 扫描周期与 GCD 队列微秒级唤醒抖动；
/// - 屏幕静止超过一拍帧间隔后自动重锚定相位基准，杜绝静置恢复瞬间突发连放积压帧。
#[derive(Clone, Debug)]
pub struct FractionalFramePacer {
    target_fps: u16,
    display_hz: u16,
    force_active: bool,
    next_due_us: u64,
    phase_rem: u64,
    initialized: bool,
}

impl FractionalFramePacer {
    /// 按目标帧率与显示器物理刷新率创建抽帧器（仅在落入分数折半区间时自动激活相位过滤）。
    pub const fn new(target_fps: u16, display_hz: u16) -> Self {
        Self {
            target_fps: if target_fps == 0 { 60 } else { target_fps },
            display_hz,
            force_active: false,
            next_due_us: 0,
            phase_rem: 0,
            initialized: false,
        }
    }

    /// 创建强制启用相位限速的抽帧器（供 `SCStream.updateConfiguration` 失败时做软件节拍回退）。
    pub const fn new_forced(target_fps: u16) -> Self {
        let mut pacer = Self::new(target_fps, 0);
        pacer.force_active = true;
        pacer
    }

    /// 返回当前是否启用上层相位累加抽帧（为 `true` 时底层 `SCStream` 应设 `minimumFrameInterval = kCMTimeZero`）。
    pub const fn is_fractional_active(&self) -> bool {
        self.force_active || needs_fractional_capture_pacing(self.target_fps, self.display_hz)
    }

    /// 动态更新目标帧率与显示器刷新率；当参数实质变化时重置相位锚点。
    pub fn reconfigure(&mut self, target_fps: u16, display_hz: u16) {
        let clamped_fps = target_fps.max(1);
        if self.target_fps != clamped_fps || self.display_hz != display_hz {
            self.target_fps = clamped_fps;
            self.display_hz = display_hz;
            self.reset_phase();
        }
    }

    /// 显式开关强制软件抽帧模式（用于动态重配底层 SCK 帧间隔失败时的兜底节拍控制）。
    pub fn set_force_active(&mut self, force: bool) {
        if self.force_active != force {
            self.force_active = force;
            self.reset_phase();
        }
    }

    /// 清空相位累加状态，使下一帧到达时立即放行并重新建立节拍起点。
    pub fn reset_phase(&mut self) {
        self.next_due_us = 0;
        self.phase_rem = 0;
        self.initialized = false;
    }

    /// 判定在单调时间戳 `arrival_us` 到达的采集帧是否应放行送入编码管线。
    pub fn should_accept(&mut self, arrival_us: u64) -> bool {
        if !self.is_fractional_active() {
            return true;
        }
        let fps = u64::from(self.target_fps.max(1));
        let base_step_us = 1_000_000 / fps;
        let rem_step = 1_000_000 % fps;

        if self.initialized
            && arrival_us.saturating_add(FRACTIONAL_PACER_JITTER_TOLERANCE_US) < self.next_due_us
        {
            return false;
        }

        if !self.initialized || arrival_us > self.next_due_us.saturating_add(base_step_us) {
            self.initialized = true;
            self.phase_rem = rem_step;
            self.next_due_us = arrival_us.saturating_add(base_step_us);
        } else {
            self.phase_rem += rem_step;
            let carry = if self.phase_rem >= fps {
                self.phase_rem -= fps;
                1
            } else {
                0
            };
            self.next_due_us = self.next_due_us.saturating_add(base_step_us + carry);
        }
        true
    }
}

/// VideoToolbox 异步编码线程对单槽待编帧的投递时机裁决结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JitSubmitDecision {
    /// 媒体引擎空闲或已进入前帧完成前 `lead_us`（默认 2ms）窗口，立即取出最新帧送编。
    SubmitNow,
    /// 前帧仍在硬件编码中且距预计完成超过 `lead_us`，在独立编码线程执行可取消等待 `wait_us` 微秒。
    Hold { wait_us: u64 },
    /// VideoToolbox 已有 2 帧在途（`in_flight >= 2`），继续将新帧保留在外部最新单槽原地覆写。
    EngineFull,
}

/// macOS 零拷贝编码线程综合背压与紧急 IDR 后的最终投递动作。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MacZeroCopySubmitAction {
    /// 立即从单槽邮箱取出最新帧提交硬件编码。
    SubmitNow,
    /// 暂缓提交并在条件变量上等待指定微秒（可被新帧/完成回调/强制 IDR 即时唤醒）。
    WaitUs(u64),
}

/// 裁决 macOS 零拷贝编码线程在存在待编帧时的提交时机：
/// - 紧急 IDR（显式 `RequestIdr`、会话重置或编码器仍有未满足关键帧请求）**绝不受下游背压阻塞**，
///   只要硬件引擎未满（`in_flight < 2`）立即提交，防止丢包断链求 IDR 时与背压互锁；
/// - 仅普通 P 帧在 `is_backpressured == true` 时等待 `2_000us`，让单槽邮箱持续原地覆写最新帧并立即 `CFRelease` 旧帧。
pub const fn decide_mac_zero_copy_submit(
    is_backpressured: bool,
    urgent_idr: bool,
    jit: JitSubmitDecision,
) -> MacZeroCopySubmitAction {
    if urgent_idr {
        return match jit {
            JitSubmitDecision::EngineFull => MacZeroCopySubmitAction::WaitUs(25_000),
            JitSubmitDecision::SubmitNow | JitSubmitDecision::Hold { .. } => {
                MacZeroCopySubmitAction::SubmitNow
            }
        };
    }
    if is_backpressured {
        return MacZeroCopySubmitAction::WaitUs(2_000);
    }
    match jit {
        JitSubmitDecision::SubmitNow => MacZeroCopySubmitAction::SubmitNow,
        JitSubmitDecision::Hold { wait_us } => MacZeroCopySubmitAction::WaitUs(wait_us),
        JitSubmitDecision::EngineFull => MacZeroCopySubmitAction::WaitUs(25_000),
    }
}

/// VideoToolbox 硬件媒体引擎服务耗时 EWMA 估算与 JIT 2ms 第二帧延迟投递调度器。
///
/// 设计原因：Apple Silicon 媒体引擎每次串行编码一帧；若在首帧刚提交时立刻将第二帧塞入 VT 内部队列，
/// 第二帧会在 VT 内部白等约一个完整编码周期（4K HEVC ~10ms），期间采集到的更新画面无法替换它。
/// 将第二帧留在我们的可覆写单槽中直到首帧预计完成前 `2_000us` 再投递，既保证硬件引擎零断流衔接，
/// 又让等待窗口内新到达的采集帧随时替换旧帧（并立即 `CFRelease` 旧 `IOSurface`），端到端陈旧度直降 ~9ms。
#[derive(Clone, Debug)]
pub struct JitEncodeScheduler {
    in_flight: u8,
    lead_us: u64,
    last_submit_us: u64,
    last_done_us: u64,
    svc_est_us: u64,
}

impl Default for JitEncodeScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl JitEncodeScheduler {
    /// 使用默认 `2_000us`（2ms）提前量创建 JIT 编码调度器。
    pub const fn new() -> Self {
        Self::with_lead_us(VT_JIT_SECOND_FRAME_LEAD_US)
    }

    /// 使用自定义提前量（微秒，`0` 表示关闭延迟立即投递第二帧）创建调度器。
    pub const fn with_lead_us(lead_us: u64) -> Self {
        Self {
            in_flight: 0,
            lead_us,
            last_submit_us: 0,
            last_done_us: 0,
            svc_est_us: 0,
        }
    }

    /// 返回当前 VideoToolbox 内部在途帧数（稳态范围 `0..=2`）。
    pub const fn in_flight(&self) -> u8 {
        self.in_flight
    }

    /// 返回当前常规 P 帧的媒体引擎服务耗时 EWMA 估算值（微秒）。
    pub const fn svc_est_us(&self) -> u64 {
        self.svc_est_us
    }

    /// 在单调微秒时间戳 `now_us` 评估外部最新单槽中的待编帧是否应立即投递给 VideoToolbox。
    pub const fn poll_submission(&self, now_us: u64) -> JitSubmitDecision {
        if self.in_flight >= 2 {
            return JitSubmitDecision::EngineFull;
        }
        if self.in_flight == 1 && self.lead_us > 0 && self.svc_est_us > self.lead_us {
            let engine_start_us = if self.last_submit_us > self.last_done_us {
                self.last_submit_us
            } else {
                self.last_done_us
            };
            let due_us = engine_start_us
                .saturating_add(self.svc_est_us)
                .saturating_sub(self.lead_us);
            if now_us < due_us {
                let wait_us = due_us - now_us;
                let bounded = if wait_us > VT_JIT_MAX_HOLD_US {
                    VT_JIT_MAX_HOLD_US
                } else {
                    wait_us
                };
                return JitSubmitDecision::Hold { wait_us: bounded };
            }
        }
        JitSubmitDecision::SubmitNow
    }

    /// 记录一帧已在 `submit_us` 成功调用 `VTCompressionSessionEncodeFrame` 送入硬件队列。
    pub fn on_submitted(&mut self, submit_us: u64) {
        self.in_flight = self.in_flight.saturating_add(1);
        self.last_submit_us = submit_us;
    }

    /// 当 `VTCompressionSessionEncodeFrame` 同步返回错误未入队时回滚在途计数。
    pub fn on_submit_failed(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }

    /// 在 VideoToolbox 输出回调触发时更新在途帧数与引擎服务耗时 EWMA（4/5 历史权重 + 1/5 新样本）。
    ///
    /// 约束：显式请求的 IDR 关键帧体积与耗时显著高于稳态 P 帧，不纳入 `svc_est_us` 以免高估常规帧服务时间。
    pub fn on_completed(
        &mut self,
        submit_us: u64,
        done_us: u64,
        valid_output: bool,
        was_keyframe_request: bool,
    ) {
        self.in_flight = self.in_flight.saturating_sub(1);
        let start_us = submit_us.max(self.last_done_us);
        let svc_us = done_us.saturating_sub(start_us);
        if valid_output && !was_keyframe_request && svc_us > 0 && svc_us < VT_SVC_SAMPLE_MAX_US {
            self.svc_est_us = if self.svc_est_us == 0 {
                svc_us
            } else {
                (self.svc_est_us.saturating_mul(4).saturating_add(svc_us)) / 5
            };
        }
        self.last_done_us = done_us;
    }

    /// 会话重建或停止时清零在途计数与历史时间戳。
    pub fn reset(&mut self) {
        self.in_flight = 0;
        self.last_submit_us = 0;
        self.last_done_us = 0;
        self.svc_est_us = 0;
    }
}

/// 根据源屏幕物理像素尺寸 `(src_width, src_height)` 与请求输出上限 `(limit_width, limit_height)` 解析等比缩小目标尺寸：
/// - 当上限为 `0`、源尺寸 `< 2`，或正偶数对齐后的上限已覆盖源尺寸时返回 `None`，走原生 1:1 采集以允许屏幕后续动态上调物理分辨率；
/// - 当任一维度需要缩小时，严格按源屏物理宽高比等比内接并对齐正偶数，根治 `3456x2234 -> 3456x2160` 非等比挤压变形。
pub const fn resolve_downscale_dimensions(
    src_width: u32,
    src_height: u32,
    limit_width: u32,
    limit_height: u32,
) -> Option<(u32, u32)> {
    let even_src_w = src_width & !1;
    let even_src_h = src_height & !1;
    let even_lim_w = limit_width & !1;
    let even_lim_h = limit_height & !1;
    if even_src_w < 2 || even_src_h < 2 || even_lim_w < 2 || even_lim_h < 2 {
        return None;
    }
    if even_lim_w >= even_src_w && even_lim_h >= even_src_h {
        return None;
    }
    let sw = src_width as u128;
    let sh = src_height as u128;
    let lw = even_lim_w as u128;
    let lh = even_lim_h as u128;
    let (raw_w, raw_h) = if lw * sh <= lh * sw {
        let h = ((sh * lw + sw / 2) / sw) as u32;
        (even_lim_w, h)
    } else {
        let w = ((sw * lh + sh / 2) / sh) as u32;
        (w, even_lim_h)
    };
    let out_w = clamp_even_dim(raw_w, even_lim_w);
    let out_h = clamp_even_dim(raw_h, even_lim_h);
    if out_w >= even_src_w && out_h >= even_src_h {
        None
    } else {
        Some((out_w, out_h))
    }
}

/// 在 `const fn` 中将尺寸钳制到 `[2, max_even]` 并向下对齐正偶数。
const fn clamp_even_dim(raw: u32, max_even: u32) -> u32 {
    let capped = (if raw > max_even { max_even } else { raw }) & !1;
    if capped < 2 { 2 } else { capped }
}

/// 计算当前帧经可选 Metal 面积平均缩小后的真实有效输出尺寸，保证 144Hz 抽帧跳过拍 `pending_cursor` 与出帧 `aligned_cursor` 同坐标系。
pub const fn resolve_effective_frame_dimensions(
    frame_width: u32,
    frame_height: u32,
    desired_limit: Option<(u32, u32)>,
    can_metal_downscale: bool,
) -> (u32, u32) {
    if !can_metal_downscale {
        return (frame_width, frame_height);
    }
    match desired_limit {
        Some((lim_w, lim_h)) => {
            match resolve_downscale_dimensions(frame_width, frame_height, lim_w, lim_h) {
                Some((dst_w, dst_h))
                    if should_use_metal_area_downscaler(
                        frame_width,
                        frame_height,
                        dst_w,
                        dst_h,
                    ) =>
                {
                    (dst_w, dst_h)
                }
                _ => (frame_width, frame_height),
            }
        }
        None => (frame_width, frame_height),
    }
}

/// 判断是否应启用 Metal GPU 双平面面积平均（Area-Average）缩小器：
/// 仅当目标尺寸为合法正偶数且任意维度严格小于源物理采集尺寸时启用，避免 SCK 自带双线性缩放在 Retina 文字上发虚锯齿。
pub const fn should_use_metal_area_downscaler(
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> bool {
    src_width > 0
        && src_height > 0
        && dst_width >= 2
        && dst_height >= 2
        && dst_width.is_multiple_of(2)
        && dst_height.is_multiple_of(2)
        && dst_width <= src_width
        && dst_height <= src_height
        && (dst_width < src_width || dst_height < src_height)
}

/// 计算 Metal 面积平均 Compute Shader 单维双线性采样网格阶数 `n = clamp(ceil(ratio / 2), 1, 4)`：
/// 每个硬件双线性采样点天然混合 `2x2` 相邻源纹素，因此 `n x n` 网格即可完整覆盖 `(2n) x (2n)` 源区域。
pub const fn compute_metal_area_grid_taps(src_width: u32, dst_width: u32) -> i32 {
    if src_width == 0 || dst_width == 0 {
        return 1;
    }
    let denom = (dst_width as u64).saturating_mul(2);
    let raw = (src_width as u64).div_ceil(denom);
    if raw <= 1 {
        1
    } else if raw >= METAL_AREA_SCALE_MAX_GRID_TAPS as u64 {
        METAL_AREA_SCALE_MAX_GRID_TAPS
    } else {
        raw as i32
    }
}

/// 按源采集帧尺寸 `(src_width, src_height)` 到缩放输出帧尺寸 `(dst_width, dst_height)` 的比例同步换算光标坐标：
///
/// 约束：当源坐标落在 `[0, src_dim - 1]` 屏内合法区间时，四舍五入结果严格钳制在 `[0, dst_dim - 1]`，
/// 防止最右/最下边缘像素因半入取整越界到 `dst_dim` 导致主控端本地叠加光标错位或闪烁。
pub const fn scale_cursor_position(
    x: i32,
    y: i32,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> (i32, i32) {
    if src_width == 0
        || src_height == 0
        || dst_width == 0
        || dst_height == 0
        || (src_width == dst_width && src_height == dst_height)
    {
        return (x, y);
    }
    (
        scale_single_axis(x, src_width, dst_width),
        scale_single_axis(y, src_height, dst_height),
    )
}

/// 单轴整数四舍五入比例换算并保护屏内右/下边界不越界。
const fn scale_single_axis(coord: i32, src_extent: u32, dst_extent: u32) -> i32 {
    let src = src_extent as i64;
    let dst = dst_extent as i64;
    let c = coord as i64;
    let half = src / 2;
    let scaled = if c >= 0 {
        (c * dst + half) / src
    } else {
        (c * dst - half) / src
    };
    if coord >= 0 && (coord as u32) < src_extent {
        let max_valid = dst - 1;
        if scaled > max_valid {
            max_valid as i32
        } else {
            scaled as i32
        }
    } else if scaled < i32::MIN as i64 {
        i32::MIN
    } else if scaled > i32::MAX as i64 {
        i32::MAX
    } else {
        scaled as i32
    }
}

/// 在启用 Metal 面积平均缩小时按输出分辨率等比对齐 `CursorInfo` 坐标，保留可见性与光标形状载荷不变。
pub fn scale_cursor_info_for_frame(
    mut cursor: CursorInfo,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> CursorInfo {
    let (sx, sy) = scale_cursor_position(
        cursor.x, cursor.y, src_width, src_height, dst_width, dst_height,
    );
    cursor.x = sx;
    cursor.y = sy;
    cursor
}
