//! Windows 剪贴板格式探测、OLE HRESULT 分类与探针管道有界编码（纯函数，跨平台可测）。
//!
//! 拆分自 `clipboard_files/mod.rs`，隔离 Win32 格式枚举常量/状态机与核心 `ClipboardBackend` 契约。
//!
//! @author kongweiguang

use std::path::PathBuf;

/// `EnumClipboardFormats` 探测的格式遍历预算上限，防止异常/恶意剪贴板格式表无限遍历或引发卡顿。
#[doc(hidden)]
pub const MAX_CLIPBOARD_ENUM_FORMATS: usize = 4096;
/// Win32 `CF_UNICODETEXT` 标准格式 ID。
#[doc(hidden)]
pub const CF_UNICODETEXT_FORMAT_ID: u32 = 13;
/// Win32 `CF_HDROP` 标准格式 ID。
#[doc(hidden)]
pub const CF_HDROP_FORMAT_ID: u32 = 15;
/// Win32 `ERROR_SUCCESS` 零错误码。
#[doc(hidden)]
pub const WIN32_ERROR_SUCCESS: u32 = 0;

/// 剪贴板文件探针专用命名管道前缀（完整契约为 `<前缀><32 位 ASCII 十六进制字符>`）。
#[doc(hidden)]
pub const PROBE_PIPE_PREFIX: &str = r"\\.\pipe\nndesk-vclip-probe-";
/// 剪贴板文件探针单次 JSON 响应硬上限（256 KiB）。
#[doc(hidden)]
pub const MAX_PROBE_RESPONSE_BYTES: usize = 256 * 1024;

// 以下跨平台 HRESULT 常量与 Win32 SDK / `windows::Win32::Foundation::*` 逐位一致；
// Windows 编译目标上由 `clipboard_files_win.rs` 的编译期断言保证零漂移。
#[doc(hidden)]
pub const HRESULT_DV_E_FORMATETC: i32 = 0x8004_0064_u32 as i32;
#[doc(hidden)]
pub const HRESULT_DV_E_LINDEX: i32 = 0x8004_0068_u32 as i32;
#[doc(hidden)]
pub const HRESULT_DV_E_TYMED: i32 = 0x8004_0069_u32 as i32;
#[doc(hidden)]
pub const HRESULT_DV_E_DVASPECT: i32 = 0x8004_006B_u32 as i32;
#[doc(hidden)]
pub const HRESULT_CLIPBRD_E_CANT_OPEN: i32 = 0x8004_01D0_u32 as i32;
#[doc(hidden)]
pub const HRESULT_CLIPBRD_E_BAD_DATA: i32 = 0x8004_01D3_u32 as i32;
#[doc(hidden)]
pub const HRESULT_RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;

/// `IDataObject::GetData(CF_HDROP)` 失败后的精确分类结果。
///
/// 设计原因：仅当系统未宣告 `CF_HDROP` 且 OLE 明确返回格式/介质/切面/索引不支持 HRESULT 时，
/// 才能确认为空列表；剪贴板占用、数据损坏、COM 单元模式冲突或系统已宣告 `CF_HDROP` 却读取失败时，
/// 必须保留原始 HRESULT 上抛错误，触发上层 `RetryLater` 而非静默吞空推进轮询游标。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OleGetDataDisposition {
    /// 已确认当前剪贴板不含 `CF_HDROP` 文件列表，可安全返回空结果。
    EmptyConfirmed,
    /// 瞬时故障、COM 状态异常或格式宣告与读取矛盾，必须向上传播错误以触发重试。
    RetryableError { hr_code: i32 },
}

/// 根据 `IDataObject::GetData(CF_HDROP)` 的 HRESULT 与 `IsClipboardFormatAvailable(CF_HDROP)` 结果裁决分类。
///
/// 约束：采用跨平台 `i32` 表示 HRESULT，便于非 Windows CI 直接单测全部错误分支；
/// Windows 端由编译期断言确保常量与 `windows::Win32::Foundation::*` 精确相等。
#[doc(hidden)]
pub fn classify_ole_getdata_hresult(hr_code: i32, hdrop_available: bool) -> OleGetDataDisposition {
    let format_unsupported = matches!(
        hr_code,
        HRESULT_DV_E_FORMATETC | HRESULT_DV_E_TYMED | HRESULT_DV_E_DVASPECT | HRESULT_DV_E_LINDEX
    );
    if format_unsupported && !hdrop_available {
        OleGetDataDisposition::EmptyConfirmed
    } else {
        OleGetDataDisposition::RetryableError { hr_code }
    }
}

/// 当直接 `GetClipboardData(CF_HDROP)` 未返回句柄时的兜底路径裁决。
///
/// 设计原因：文件与文本混合剪贴板一旦由系统宣告 `CF_HDROP`，必须无视 `CF_UNICODETEXT` 继续走
/// 用户令牌探针或本地 OLE 读取；仅当系统未宣告 `CF_HDROP` 时，才以 `!has_unicode_text` 保护纯文本高频路径。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardFileFallback {
    /// 无需进一步探针或 OLE 读取，直接返回空列表。
    Skip,
    /// 需要走用户令牌探针或本地 `OleGetClipboard` 兜底读取。
    ProbeOrOle { hdrop_available: bool },
}

/// 计算直接读取 `CF_HDROP` 未命中后的兜底决策（纯函数，便于跨平台验证混合格式边界）。
#[doc(hidden)]
pub fn decide_clipboard_file_fallback(
    hdrop_available: bool,
    has_data_object: bool,
    has_unicode_text: bool,
) -> ClipboardFileFallback {
    if hdrop_available {
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: true,
        }
    } else if has_data_object && !has_unicode_text {
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: false,
        }
    } else {
        ClipboardFileFallback::Skip
    }
}

/// 零堆分配判断 UTF-16 剪贴板注册格式名是否为 `"DataObject"`（遵循 Windows 原子表 ASCII 大小写不敏感契约）。
#[doc(hidden)]
pub fn is_ole_data_object_format_name_utf16(units: &[u16]) -> bool {
    const TARGET: &[u8] = b"DataObject";
    if units.len() != TARGET.len() {
        return false;
    }
    units
        .iter()
        .zip(TARGET.iter())
        .all(|(&unit, &expected)| unit <= 0x7F && (unit as u8).eq_ignore_ascii_case(&expected))
}

/// 单步 `EnumClipboardFormats` 调用结果（格式 ID 与配对 `GetLastError` 错误码）。
///
/// 设计原因：将 Win32 枚举返回的 `(cur, last_error)` 显式建模为三态，杜绝把非零错误码与正常枚举结束混淆。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardFormatEnumStep {
    /// 返回了下一个非零剪贴板格式 ID。
    Format(u32),
    /// 返回 `0` 且 `GetLastError() == ERROR_SUCCESS`，表示枚举正常结束。
    End,
    /// 返回 `0` 且 `GetLastError() != ERROR_SUCCESS`，表示底层枚举失败。
    Error { win32_err: u32 },
}

impl ClipboardFormatEnumStep {
    /// 将 Win32 `(format_id, last_error)` 分类为下一格式、正常结束或枚举错误。
    ///
    /// 约束：仅当 `format_id == 0` 时错误码才有效；非零格式 ID 一律忽略遗留线程错误码。
    pub fn from_raw(format_id: u32, last_error: u32) -> Self {
        if format_id != 0 {
            Self::Format(format_id)
        } else if last_error == WIN32_ERROR_SUCCESS {
            Self::End
        } else {
            Self::Error {
                win32_err: last_error,
            }
        }
    }
}

/// `EnumClipboardFormats` 探测循环的终止原因，供诊断日志与跨平台边界测试区分三种终止状态。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClipboardFormatEnumStop {
    /// 命中快路径短路（已有 `CF_HDROP`/`CF_UNICODETEXT`、`DataObject` 快查命中，或枚举命中 `CF_HDROP`）。
    ShortCircuit,
    /// 枚举正常返回 `cur == 0 && err == ERROR_SUCCESS`。
    Exhausted,
    /// 达到 `max_formats` 遍历预算上限仍未耗尽格式表。
    BudgetReached { scanned: usize },
}

/// 单次剪贴板格式探测的状态归约结果（与 Win32 API 解耦）。
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClipboardFormatProbeOutcome {
    /// 是否确认存在 `CF_HDROP`（含快路径已知值与枚举命中结果）。
    pub hdrop_available: bool,
    /// 是否确认存在 `CF_UNICODETEXT`（含快路径已知值与枚举命中结果）。
    pub has_unicode_text: bool,
    /// 是否确认存在 OLE `DataObject`（注册 ID 快查/枚举命中或名称精确匹配）。
    pub has_data_object: bool,
    /// 探测循环的终止原因，用于区分短路、正常耗尽与预算上限。
    pub stop: ClipboardFormatEnumStop,
}

/// 按快路径短路 → 注册 ID 快查 → 有界枚举的统一契约探测剪贴板格式。
///
/// 设计原因与取舍：
/// - 若调用方已确认 `hdrop_available || has_unicode_text`，零注册、零快查、零枚举直接短路，
///   保证纯文本与常规 `CF_HDROP` 高频路径零额外开销；
/// - 仅当 `register_data_object_fmt()` 返回 `0` 或 `is_format_available` 未命中时才进入至多 `max_formats` 项的枚举；
/// - 枚举命中 `CF_HDROP` 立即提前结束（确定性文件优先）；命中 `DataObject` 或 `CF_UNICODETEXT` 时必须继续扫描，
///   确保 `DataObject`/`CF_UNICODETEXT` 与 `CF_HDROP`/`CF_UNICODETEXT` 在任意枚举顺序下分流结果一致；
/// - 遇到 Win32 枚举错误（且此前未命中 `CF_HDROP`）时返回 `Err(win32_err)`，由 Win32 层转为 `InfraError::Clipboard`
///   向上传播并触发上层重试，绝不静默返回无文件导致轮询游标误推进并永久漏报该剪贴板序列；
/// - 达到 `max_formats` 预算上限时记录 `tracing::warn!` 诊断：若已有确定性证据（已见 `DataObject` 或 `CF_UNICODETEXT`）
///   则按既有证据判定；若无任何确定性证据则返回 `has_data_object = false` 的安全受限结果，取舍是避免异常/恶意超大格式表
///   引发无限死循环重试风暴（有界退避优先于无尽重读）；
/// - 单个注册格式 `(0xC000..=0xFFFF)` 读取名称失败仅记 `debug` 诊断并继续扫描后续格式，绝不中断整体枚举。
#[doc(hidden)]
pub fn probe_clipboard_formats_with<FReg, FAvail, FEnum, FName>(
    hdrop_available: bool,
    has_unicode_text: bool,
    max_formats: usize,
    mut register_data_object_fmt: FReg,
    mut is_format_available: FAvail,
    mut enum_next_format: FEnum,
    mut read_format_name: FName,
) -> Result<ClipboardFormatProbeOutcome, u32>
where
    FReg: FnMut() -> u32,
    FAvail: FnMut(u32) -> bool,
    FEnum: FnMut(u32) -> ClipboardFormatEnumStep,
    FName: FnMut(u32, &mut [u16]) -> Option<usize>,
{
    if hdrop_available || has_unicode_text {
        return Ok(ClipboardFormatProbeOutcome {
            hdrop_available,
            has_unicode_text,
            has_data_object: false,
            stop: ClipboardFormatEnumStop::ShortCircuit,
        });
    }

    let data_object_fmt = register_data_object_fmt();
    if data_object_fmt != 0 && is_format_available(data_object_fmt) {
        return Ok(ClipboardFormatProbeOutcome {
            hdrop_available: false,
            has_unicode_text: false,
            has_data_object: true,
            stop: ClipboardFormatEnumStop::ShortCircuit,
        });
    }

    let mut found_unicode_text = false;
    let mut found_data_object = false;
    let mut name_buf = [0u16; 64];
    let mut cur = 0u32;
    let mut scanned = 0usize;

    for _ in 0..max_formats {
        match enum_next_format(cur) {
            ClipboardFormatEnumStep::End => {
                return Ok(ClipboardFormatProbeOutcome {
                    hdrop_available: false,
                    has_unicode_text: found_unicode_text,
                    has_data_object: found_data_object,
                    stop: ClipboardFormatEnumStop::Exhausted,
                });
            }
            ClipboardFormatEnumStep::Error { win32_err } => {
                return Err(win32_err);
            }
            ClipboardFormatEnumStep::Format(next_fmt) => {
                cur = next_fmt;
                scanned += 1;
                if cur == CF_HDROP_FORMAT_ID {
                    return Ok(ClipboardFormatProbeOutcome {
                        hdrop_available: true,
                        has_unicode_text: found_unicode_text,
                        has_data_object: found_data_object,
                        stop: ClipboardFormatEnumStop::ShortCircuit,
                    });
                } else if cur == CF_UNICODETEXT_FORMAT_ID {
                    found_unicode_text = true;
                } else if data_object_fmt != 0 && cur == data_object_fmt {
                    found_data_object = true;
                } else if !found_data_object && (0xC000..=0xFFFF).contains(&cur) {
                    match read_format_name(cur, &mut name_buf) {
                        Some(len) if len > 0 => {
                            let bounded = len.min(name_buf.len());
                            if is_ole_data_object_format_name_utf16(&name_buf[..bounded]) {
                                found_data_object = true;
                            }
                        }
                        _ => {
                            tracing::debug!(
                                format_id = cur,
                                "GetClipboardFormatNameW 未能读取注册剪贴板格式名，继续扫描后续格式"
                            );
                        }
                    }
                }
            }
        }
    }

    if found_data_object || found_unicode_text {
        tracing::warn!(
            scanned,
            max_formats,
            has_data_object = found_data_object,
            has_unicode_text = found_unicode_text,
            "EnumClipboardFormats 达到预算上限，按已收集的确定性证据完成判定"
        );
    } else {
        tracing::warn!(
            scanned,
            max_formats,
            "EnumClipboardFormats 达到预算上限且未发现确定性格式证据，按安全受限结果结束探测以避免重试风暴"
        );
    }

    Ok(ClipboardFormatProbeOutcome {
        hdrop_available: false,
        has_unicode_text: found_unicode_text,
        has_data_object: found_data_object,
        stop: ClipboardFormatEnumStop::BudgetReached { scanned },
    })
}

/// 校验探针子进程接收的命名管道路径是否严格符合本机独占探针契约。
///
/// 安全约束：仅允许 `\\.\pipe\nndesk-vclip-probe-<32 位 ASCII 十六进制字符>`（匹配 `Uuid::new_v4().simple()`），
/// 彻底阻断任意本地文件写入、路径穿越、额外路径段或非法字符注入。
#[doc(hidden)]
pub fn validate_probe_pipe_name(pipe_name: &str) -> bool {
    let Some(suffix) = pipe_name.strip_prefix(PROBE_PIPE_PREFIX) else {
        return false;
    };
    suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 将文件路径列表逐项序列化为严格不超过 `max_bytes` 字节的合法 JSON 数组字节流。
///
/// 设计原因：单次 `serde_json::to_vec(&paths)` 在 4096 条长路径下可能突破 256 KiB 响应上限，
/// 导致父进程硬拒收并在下一轮询反复拉起探针形成无限重试风暴；逐项预留逗号与收尾 `]` 后
/// 在安全边界处有界截断并保持前缀顺序，可确保父进程始终拿到合法 JSON 数组。
#[doc(hidden)]
pub fn encode_probe_paths_bounded(paths: &[PathBuf], max_bytes: usize) -> Vec<u8> {
    if max_bytes < 2 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(max_bytes.min(4096));
    out.push(b'[');
    let mut included = 0usize;
    for path in paths {
        let encoded = match serde_json::to_vec(path) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(error = %err, "跳过无法序列化为 UTF-8 JSON 的剪贴板文件路径");
                continue;
            }
        };
        let comma = usize::from(included > 0);
        // 预留逗号（若非首项）与数组闭合符 `]` 的空间，避免追加后突破上限。
        let needed = comma.saturating_add(encoded.len()).saturating_add(1);
        if out.len().saturating_add(needed) > max_bytes {
            tracing::warn!(
                included,
                total = paths.len(),
                max_bytes,
                "剪贴板探针文件路径 JSON 超出字节上限，已在合法数组边界截断以防重试风暴"
            );
            break;
        }
        if comma == 1 {
            out.push(b',');
        }
        out.extend_from_slice(&encoded);
        included += 1;
    }
    out.push(b']');
    out
}
