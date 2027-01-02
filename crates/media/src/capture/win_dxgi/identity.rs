//! Windows DXGI 输出身份校验、拓扑漂移有界重试与初始化错误分类辅助子模块。
//!
//! 拆离自 `win_dxgi.rs` 以固化输出重开防串屏不变量，并保持各模块职责单一且 `<500` 行。
//!
//! @author kongweiguang

use nndesk_session_core::{AppError, ports::media::DisplayInfo};
use tracing::warn;
use windows::Win32::Graphics::Dxgi::{DXGI_OUTPUT_DESC, IDXGIOutputDuplication};

use crate::capture::{
    rotation::{DisplayRotation, resolve_dxgi_rotation},
    win_desktop_wake::is_transient_dxgi_capture_hresult,
    win_dxgi_bridge::DxgiDuplicateFailure,
    win_dxgi_enum::CanonicalWindowsDisplayEntry,
};

/// DXGI 重开输出时遇两次工厂枚举间拓扑漂移的最大重试次数。
pub const MAX_DXGI_REOPEN_ATTEMPTS: usize = 3;

/// 校验重新打开的 `IDXGIOutput::GetDesc()` 是否仍对应期望设备且附着于桌面。
///
/// 约束：防止 `collect_canonical_windows_displays` 与二次 `CreateDXGIFactory1` 打开之间
/// 发生热插拔/PnP 槽位重排时，误将他屏或已脱离桌面的输出提交为当前复制会话。
pub fn validate_reopened_dxgi_output_desc(
    expected_name: &str,
    actual_name: &str,
    attached_to_desktop: bool,
) -> Result<(), AppError> {
    if !attached_to_desktop {
        return Err(AppError::NotFound(format!(
            "DXGI 输出 {expected_name} 已脱离桌面"
        )));
    }
    let expected = expected_name.trim();
    let actual = actual_name.trim();
    if expected.is_empty() || actual.is_empty() || !expected.eq_ignore_ascii_case(actual) {
        return Err(AppError::InvalidState(format!(
            "DXGI 重开输出身份不匹配：期望 {expected}，实际 {actual}"
        )));
    }
    Ok(())
}

/// 对 DXGI 输出重开流程执行有界重试：仅当单次尝试返回 `(err, true)` 时重新枚举，
/// 非可重试错误或预算耗尽时立即原样返回错误，确保外层得以保留既有会话不破坏。
pub fn resolve_reopened_dxgi_binding_with_retry<T, E>(
    max_attempts: usize,
    mut attempt: impl FnMut(usize) -> Result<T, (E, bool)>,
) -> Result<T, E> {
    let attempts = max_attempts.max(1);
    for idx in 0..attempts {
        match attempt(idx) {
            Ok(value) => return Ok(value),
            Err((_err, true)) if idx + 1 < attempts => continue,
            Err((err, _)) => return Err(err),
        }
    }
    unreachable!("max_attempts.max(1) guarantees at least one attempt")
}

/// 内部初始化失败包装，携带底层 `HRESULT` 与是否属于可唤醒重试的瞬态错误标志。
pub(super) struct DuplicationInitError {
    pub(super) error: AppError,
    pub(super) hresult: Option<i32>,
    pub(super) recoverable: bool,
}

impl From<AppError> for DuplicationInitError {
    fn from(error: AppError) -> Self {
        Self {
            error,
            hresult: None,
            recoverable: false,
        }
    }
}

impl From<DxgiDuplicateFailure> for DuplicationInitError {
    fn from(failure: DxgiDuplicateFailure) -> Self {
        // 仅瞬态桌面访问/切换错误允许启动重试；`DXGI_ERROR_UNSUPPORTED` 等确定性错误立即失败交由上层降级 GDI。
        Self {
            error: failure.error,
            hresult: failure.hresult,
            recoverable: failure
                .hresult
                .is_some_and(is_transient_dxgi_capture_hresult),
        }
    }
}

/// 判定 DXGI 启动重试预算耗尽时是否应降级进入延迟恢复态（`duplication: None`）而非直接中止会话：
/// - 仅当最后一次失败属于可恢复瞬态错误（如锁屏 `0x80070005`、`DXGI_ERROR_ACCESS_LOST` 或熄屏期暂无活跃输出）时允许降级，
///   让运行期恢复循环保持连接存活并在解锁/亮屏瞬间自动出画；
/// - 显式不可恢复错误（如指定不存在的显示器 ID）仍立即向上报错。
pub const fn should_defer_dxgi_startup_recovery(recoverable: bool) -> bool {
    recoverable
}

/// 结合启动重试预算耗尽时的最后一次 `HRESULT`，判定是否应进入延迟恢复态：
/// - 若完整唤醒与桌面同步重试后仍稳定返回 `DXGI_ERROR_UNSUPPORTED (0x887A0004)`，说明当前环境
///   （如 RDP 会话、虚拟机、基础显示驱动或双显卡路由受限）确定性不支持 DXGI Desktop Duplication，
///   返回 `false` 立即交还上层透明降级至 Windows GDI 采集，彻底避免永久黑屏空等首帧；
/// - 锁屏 `0x80070005`、`ACCESS_LOST` 或息屏无输出（`None`）继续进入延迟恢复态以保持解锁自动出画。
pub const fn should_defer_dxgi_startup_recovery_for_hresult(
    recoverable: bool,
    last_hresult: Option<i32>,
) -> bool {
    if !recoverable {
        return false;
    }
    match last_hresult {
        Some(code) => is_transient_dxgi_capture_hresult(code),
        None => true,
    }
}

/// 按统一身份优先级解析目标输出索引：
/// 1. 已记录的 `output_device_name` 存在时只按名称解析，名称失效即失败，确保 `ACCESS_LOST`/PnP 后锁定同一输出；
/// 2. 尚未记录名称时使用显式 `display_id`；
/// 3. 仅当没有显式 `display_id`（初始化默认主屏）时才选择主输出或首个输出。
///
/// 明确的陈旧 `display_id` 同样不回落主屏/首屏，避免静默串采另一块显示器。
pub(super) fn select_output_index_by_identity<T>(
    items: &[T],
    name_of: impl Fn(&T) -> &str,
    id_of: impl Fn(&T) -> u16,
    is_primary_of: impl Fn(&T) -> bool,
    stored_device_name: Option<&str>,
    explicit_display_id: Option<u16>,
) -> Option<usize> {
    if let Some(stored) = stored_device_name.map(str::trim).filter(|s| !s.is_empty()) {
        return items
            .iter()
            .position(|item| name_of(item).eq_ignore_ascii_case(stored));
    }
    if let Some(display_id) = explicit_display_id {
        return items.iter().position(|item| id_of(item) == display_id);
    }
    items
        .iter()
        .position(is_primary_of)
        .or_else(|| (!items.is_empty()).then_some(0))
}

/// 当请求目标未命中 DXGI 绑定表时，对照规范拓扑区分：
/// - 若目标在规范拓扑中有效但无 DXGI 绑定（`GdiOnly`），返回确定性的 `dxgi_gdi_only_target_error`；
/// - 若目标在规范拓扑中同样不存在或已断开，严格返回 `AppError::NotFound`。
pub(super) fn classify_missing_dxgi_binding(
    canonical: &[CanonicalWindowsDisplayEntry],
    stored_device_name: Option<&str>,
    explicit_display_id: Option<u16>,
) -> AppError {
    if let Some(entry) = select_output_index_by_identity(
        canonical,
        |item| item.info.name.as_str(),
        |item| item.info.id,
        |item| item.info.is_primary,
        stored_device_name,
        explicit_display_id,
    )
    .and_then(|idx| canonical.get(idx))
        && entry.dxgi_binding.is_none()
    {
        return crate::capture::dxgi_gdi_only_target_error(entry.info.id, &entry.info.name);
    }
    AppError::NotFound(format!(
        "未找到 DXGI 显示器 #{}",
        explicit_display_id.unwrap_or_default()
    ))
}

/// 纯函数：按输出设备名优先、显式编号次之的规则定位 DXGI 显示器索引，供单元测试锁死身份匹配。
pub fn select_dxgi_output_index(
    displays: &[DisplayInfo],
    stored_device_name: Option<&str>,
    explicit_display_id: Option<u16>,
) -> Option<usize> {
    select_output_index_by_identity(
        displays,
        |display| display.name.as_str(),
        |display| display.id,
        |display| display.is_primary,
        stored_device_name,
        explicit_display_id,
    )
}

/// 纯函数：严格按去空白且 ASCII 大小写不敏感的 `device_name` 在绑定列表中定位 DXGI 目标索引。
///
/// 约束：优先精确匹配 `(display_id, device_name)`，其次匹配发生合法重编号的同设备名；
/// 空设备名或目标设备消失时一律返回 `None`，严禁退化为按数字 ID 或主屏匹配他屏。
pub fn select_dxgi_binding_index_for_device<T>(
    items: &[T],
    name_of: impl Fn(&T) -> &str,
    id_of: impl Fn(&T) -> u16,
    display_id: u16,
    device_name: &str,
) -> Option<usize> {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        return None;
    }
    items
        .iter()
        .position(|item| {
            id_of(item) == display_id && name_of(item).trim().eq_ignore_ascii_case(trimmed)
        })
        .or_else(|| {
            items
                .iter()
                .position(|item| name_of(item).trim().eq_ignore_ascii_case(trimmed))
        })
}

/// 读取 duplication 权威旋转并诊断 output 不一致；未知枚举必须让上层降级而不能静默误转。
pub(super) fn query_display_rotation(
    duplication: &IDXGIOutputDuplication,
    output_desc: &DXGI_OUTPUT_DESC,
) -> Result<DisplayRotation, AppError> {
    // SAFETY: duplication 与 output_desc 来自同一次成功初始化，GetDesc 不保留任何帧资源。
    let dupl_raw = unsafe { duplication.GetDesc() }.Rotation.0;
    let output_raw = output_desc.Rotation.0;
    let (rotation, mismatched) = resolve_dxgi_rotation(dupl_raw, output_raw).map_err(|unknown| {
        AppError::Media(format!(
            "DXGI 未知显示旋转枚举 {unknown}（duplication={dupl_raw}, output={output_raw})，降级 GDI 以避免错误方向"
        ))
    })?;
    if mismatched {
        warn!(
            dupl_raw,
            output_raw,
            rotation = ?rotation,
            "DXGI duplication/output 旋转描述不一致，按 duplication 权威值恢复方向"
        );
    }
    Ok(rotation)
}
