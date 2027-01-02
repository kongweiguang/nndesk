//! Windows 文件剪贴板 OLE 错误分类、混合格式分流、管道名校验、有界 JSON 编码与命名管道端到端回归测试。
//!
//! @author kongweiguang

use std::path::PathBuf;

use nndesk_infrastructure::platform::clipboard_files::{
    CF_HDROP_FORMAT_ID, CF_UNICODETEXT_FORMAT_ID, ClipboardFileFallback, ClipboardFormatEnumStep,
    ClipboardFormatEnumStop, HRESULT_CLIPBRD_E_BAD_DATA, HRESULT_CLIPBRD_E_CANT_OPEN,
    HRESULT_DV_E_DVASPECT, HRESULT_DV_E_FORMATETC, HRESULT_DV_E_LINDEX, HRESULT_DV_E_TYMED,
    HRESULT_RPC_E_CHANGED_MODE, MAX_CLIPBOARD_ENUM_FORMATS, MAX_PROBE_RESPONSE_BYTES,
    OleGetDataDisposition, PROBE_PIPE_PREFIX, classify_ole_getdata_hresult,
    decide_clipboard_file_fallback, encode_probe_paths_bounded,
    is_ole_data_object_format_name_utf16, probe_clipboard_formats_with, validate_probe_pipe_name,
};

/// 验证 UTF-16 `"DataObject"` 匹配遵循 Windows 原子表 ASCII 大小写不敏感契约，并拒绝空串、前缀相似与非 ASCII 输入。
#[test]
fn ole_data_object_format_name_matches_ascii_case_insensitively() {
    let to_utf16 = |s: &str| -> Vec<u16> { s.encode_utf16().collect() };
    assert!(is_ole_data_object_format_name_utf16(&to_utf16(
        "DataObject"
    )));
    assert!(is_ole_data_object_format_name_utf16(&to_utf16(
        "dataobject"
    )));
    assert!(is_ole_data_object_format_name_utf16(&to_utf16(
        "DATAOBJECT"
    )));
    assert!(!is_ole_data_object_format_name_utf16(&to_utf16("")));
    assert!(!is_ole_data_object_format_name_utf16(&to_utf16(
        "DataObjectAttributes"
    )));
    assert!(!is_ole_data_object_format_name_utf16(&to_utf16(
        "DataObjec"
    )));
    assert!(!is_ole_data_object_format_name_utf16(&[0x4E2D; 10]));
}

#[test]
fn validate_probe_pipe_name_enforces_exact_prefix_and_32_hex_chars() {
    let valid_lower = format!("{PROBE_PIPE_PREFIX}0123456789abcdef0123456789abcdef");
    let valid_upper = format!("{PROBE_PIPE_PREFIX}0123456789ABCDEF0123456789ABCDEF");
    assert!(validate_probe_pipe_name(&valid_lower));
    assert!(validate_probe_pipe_name(&valid_upper));

    let rejected = [
        "",
        r"C:\temp\a.json",
        "0123456789abcdef0123456789abcdef",
        r"\\.\pipe\other-0123456789abcdef0123456789abcdef",
        r"\\.\PIPE\nndesk-vclip-probe-0123456789abcdef0123456789abcdef",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcde",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdef0",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdeg",
        r"\\.\pipe\nndesk-vclip-probe-01234567-89ab-cdef-0123-456789abcdef",
        r"\\.\pipe\nndesk-vclip-probe-../0123456789abcdef0123456789abcde",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdef\extra",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdef ",
        "\\\\.\\pipe\\nndesk-vclip-probe-0123456789abcdef0123456789abcdef\n",
        "\\\\.\\pipe\\nndesk-vclip-probe-0123456789abcdef0123456789abcdef\r",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcde０",
        r"\\.\pipe\nndesk-vclip-probe-0123456789abcdef0123456789abcdeé",
        "\\\\.\\pipe\\nndesk-vclip-probe-0123456789abcdef0123456789abcde\0",
    ];
    for candidate in rejected {
        assert!(
            !validate_probe_pipe_name(candidate),
            "非法管道名必须被拒绝：{candidate:?}"
        );
    }
}

#[test]
fn classify_ole_getdata_hresult_distinguishes_confirmed_empty_from_retryable_errors() {
    let unsupported_codes = [
        HRESULT_DV_E_FORMATETC,
        HRESULT_DV_E_TYMED,
        HRESULT_DV_E_DVASPECT,
        HRESULT_DV_E_LINDEX,
    ];
    for code in unsupported_codes {
        assert_eq!(
            classify_ole_getdata_hresult(code, false),
            OleGetDataDisposition::EmptyConfirmed,
            "未宣告 CF_HDROP 且 HRESULT=0x{:08X} 时应确认为空",
            code as u32
        );
        assert_eq!(
            classify_ole_getdata_hresult(code, true),
            OleGetDataDisposition::RetryableError { hr_code: code },
            "系统已宣告 CF_HDROP 却返回 HRESULT=0x{:08X} 时必须报错重试",
            code as u32
        );
    }

    let always_retryable = [
        HRESULT_CLIPBRD_E_CANT_OPEN,
        HRESULT_CLIPBRD_E_BAD_DATA,
        HRESULT_RPC_E_CHANGED_MODE,
        0x8000_4005_u32 as i32,
        0x8007_0005_u32 as i32,
    ];
    for code in always_retryable {
        for hdrop_available in [false, true] {
            assert_eq!(
                classify_ole_getdata_hresult(code, hdrop_available),
                OleGetDataDisposition::RetryableError { hr_code: code },
                "HRESULT=0x{:08X} (avail={hdrop_available}) 必须判定为可重试错误",
                code as u32
            );
        }
    }
}

#[test]
fn encode_probe_paths_bounded_keeps_valid_json_within_limit() {
    assert_eq!(
        encode_probe_paths_bounded(&[], MAX_PROBE_RESPONSE_BYTES),
        b"[]"
    );
    assert!(encode_probe_paths_bounded(&[PathBuf::from("a")], 1).is_empty());
    assert_eq!(
        encode_probe_paths_bounded(&[PathBuf::from("long-path")], 2),
        b"[]"
    );

    let normal = vec![
        PathBuf::from(r#"C:\Users\Alice\Desktop\报告 "最终版"\a\n.pdf"#),
        PathBuf::from(r"D:\Projects\nndesk\README.md"),
    ];
    let encoded_normal = encode_probe_paths_bounded(&normal, MAX_PROBE_RESPONSE_BYTES);
    assert_eq!(
        serde_json::from_slice::<Vec<PathBuf>>(&encoded_normal).expect("valid normal json"),
        normal
    );

    // 精确边界：单条转义后 JSON 恰好占满预算时保留，少 1 字节时回退为空数组 `[]`。
    let escaped = vec![PathBuf::from("a\"\\中\n")];
    let exact_bytes = serde_json::to_vec(&escaped).expect("exact json").len();
    assert_eq!(
        serde_json::from_slice::<Vec<PathBuf>>(&encode_probe_paths_bounded(&escaped, exact_bytes))
            .expect("exact fit"),
        escaped
    );
    assert_eq!(encode_probe_paths_bounded(&escaped, exact_bytes - 1), b"[]");

    let long_segment = "a".repeat(220);
    let huge: Vec<PathBuf> = (0..2000)
        .map(|i| PathBuf::from(format!(r"C:\data\{long_segment}\file_{i:04}.bin")))
        .collect();
    let encoded_huge = encode_probe_paths_bounded(&huge, MAX_PROBE_RESPONSE_BYTES);
    assert!(encoded_huge.len() <= MAX_PROBE_RESPONSE_BYTES);
    let decoded: Vec<PathBuf> =
        serde_json::from_slice(&encoded_huge).expect("截断后仍必须是合法 JSON 数组");
    assert!(!decoded.is_empty());
    assert!(decoded.len() < huge.len());
    assert_eq!(decoded.as_slice(), &huge[..decoded.len()]);
}

#[test]
fn decide_clipboard_file_fallback_handles_mixed_and_plain_text_cases() {
    assert_eq!(
        decide_clipboard_file_fallback(true, false, true),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: true
        }
    );
    assert_eq!(
        decide_clipboard_file_fallback(true, true, true),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: true
        }
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, true, false),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: false
        }
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, true, true),
        ClipboardFileFallback::Skip
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, false, false),
        ClipboardFileFallback::Skip
    );
    assert_eq!(
        decide_clipboard_file_fallback(false, false, true),
        ClipboardFileFallback::Skip
    );
}

/// 将测试格式序列转化为 `EnumClipboardFormats` 回调所需的单步序列，并统计调用次数。
fn next_from_steps(
    steps: &[ClipboardFormatEnumStep],
    cursor: &mut usize,
) -> ClipboardFormatEnumStep {
    let idx = *cursor;
    *cursor += 1;
    steps
        .get(idx)
        .copied()
        .unwrap_or(ClipboardFormatEnumStep::End)
}

/// 向模拟 `GetClipboardFormatNameW` 缓冲写入 UTF-16 名称并按缓冲容量截断（模拟 Win32 `cchMaxCount - 1` 行为）。
fn write_simulated_format_name(buf: &mut [u16], name: &str) -> Option<usize> {
    if buf.is_empty() {
        return None;
    }
    let max_chars = buf.len() - 1;
    let units: Vec<u16> = name.encode_utf16().take(max_chars).collect();
    let len = units.len();
    buf[..len].copy_from_slice(&units);
    buf[len] = 0;
    Some(len)
}

/// 验证 `EnumClipboardFormats` 原始 `(format_id, last_error)` 三态分类，防止把非零错误码吞成正常结束。
#[test]
fn enum_step_from_raw_distinguishes_end_error_and_format() {
    assert_eq!(
        ClipboardFormatEnumStep::from_raw(0, 0),
        ClipboardFormatEnumStep::End
    );
    assert_eq!(
        ClipboardFormatEnumStep::from_raw(0, 5),
        ClipboardFormatEnumStep::Error { win32_err: 5 }
    );
    // Win32 契约仅在返回 0 时才检查 GetLastError；返回非零格式 ID 时必须忽略遗留线程错误码。
    assert_eq!(
        ClipboardFormatEnumStep::from_raw(CF_HDROP_FORMAT_ID, 5),
        ClipboardFormatEnumStep::Format(CF_HDROP_FORMAT_ID)
    );
}

/// 保证纯文本与已宣告 `CF_HDROP` 的高频快路径完全绕过注册与枚举，维持零额外系统调用开销。
#[test]
fn plain_text_and_hdrop_fast_paths_skip_register_and_enum() {
    for (hdrop_available, has_unicode_text) in [(false, true), (true, false), (true, true)] {
        let mut reg_calls = 0usize;
        let mut avail_calls = 0usize;
        let mut enum_calls = 0usize;
        let mut name_calls = 0usize;
        let outcome = probe_clipboard_formats_with(
            hdrop_available,
            has_unicode_text,
            MAX_CLIPBOARD_ENUM_FORMATS,
            || {
                reg_calls += 1;
                0xC123
            },
            |_| {
                avail_calls += 1;
                true
            },
            |_| {
                enum_calls += 1;
                ClipboardFormatEnumStep::End
            },
            |_, _| {
                name_calls += 1;
                None
            },
        )
        .expect("fast path must succeed");
        assert_eq!(outcome.stop, ClipboardFormatEnumStop::ShortCircuit);
        assert_eq!(outcome.hdrop_available, hdrop_available);
        assert_eq!(outcome.has_unicode_text, has_unicode_text);
        assert!(!outcome.has_data_object);
        assert_eq!(reg_calls, 0);
        assert_eq!(avail_calls, 0);
        assert_eq!(enum_calls, 0);
        assert_eq!(name_calls, 0);
    }
}

/// 验证跨用户服务下快查返回 false 时，枚举命中相同注册 ID 仍可进入探针而不必依赖名称查询。
#[test]
fn enum_matches_registered_id_when_fast_availability_check_misses() {
    const REGISTERED_ID: u32 = 0xC123;
    let steps = [
        ClipboardFormatEnumStep::Format(1),
        ClipboardFormatEnumStep::Format(REGISTERED_ID),
    ];
    let mut cursor = 0usize;
    let mut avail_calls = 0usize;
    let mut name_calls = 0usize;
    let outcome = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || REGISTERED_ID,
        |fmt| {
            avail_calls += 1;
            assert_eq!(fmt, REGISTERED_ID);
            false
        },
        |_| next_from_steps(&steps, &mut cursor),
        |_, _| {
            name_calls += 1;
            None
        },
    )
    .expect("enum match by registered id should succeed");
    assert_eq!(avail_calls, 1);
    assert_eq!(name_calls, 0);
    assert_eq!(outcome.stop, ClipboardFormatEnumStop::Exhausted);
    assert!(outcome.has_data_object);
    assert_eq!(
        decide_clipboard_file_fallback(
            outcome.hdrop_available,
            outcome.has_data_object,
            outcome.has_unicode_text
        ),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: false
        }
    );
}

/// 保证注册首次返回 `0` 时可凭格式名兜底匹配，且后续注册恢复有效 ID 时无永久负缓存。
#[test]
fn register_zero_falls_back_to_format_name_and_recovers_on_next_probe() {
    let mut reg_results = [0u32, 0xC456].into_iter();
    let steps = [ClipboardFormatEnumStep::Format(0xC456)];

    // 首次注册失败：必须通过 ASCII 大小写不敏感的名称匹配进入探针。
    let mut cursor = 0usize;
    let mut first_avail_calls = 0usize;
    let mut first_name_calls = 0usize;
    let first = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || reg_results.next().expect("first reg result"),
        |_| {
            first_avail_calls += 1;
            true
        },
        |_| next_from_steps(&steps, &mut cursor),
        |fmt, buf| {
            first_name_calls += 1;
            assert_eq!(fmt, 0xC456);
            write_simulated_format_name(buf, "dAtAoBjEcT")
        },
    )
    .expect("fallback by format name should succeed");
    assert_eq!(first_avail_calls, 0);
    assert_eq!(first_name_calls, 1);
    assert!(first.has_data_object);
    assert_eq!(first.stop, ClipboardFormatEnumStop::Exhausted);

    // 第二次注册恢复有效 ID：不得沿用上次 `0`，直接命中注册 ID 快查零枚举返回。
    let mut second_enum_calls = 0usize;
    let second = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || reg_results.next().expect("second reg result"),
        |fmt| fmt == 0xC456,
        |_| {
            second_enum_calls += 1;
            ClipboardFormatEnumStep::End
        },
        |_, _| None,
    )
    .expect("recovered registered id should short-circuit");
    assert_eq!(second_enum_calls, 0);
    assert!(second.has_data_object);
    assert_eq!(second.stop, ClipboardFormatEnumStop::ShortCircuit);
}

/// 保证第 65 项与第 4096 项的目标格式仍能被枚举识别，防止人为缩窄窗口导致延迟渲染文件漏检。
#[test]
fn enum_detects_target_formats_at_positions_65_and_4096() {
    for target_pos in [65usize, MAX_CLIPBOARD_ENUM_FORMATS] {
        let mut steps = Vec::with_capacity(target_pos);
        for i in 1..target_pos {
            steps.push(ClipboardFormatEnumStep::Format(0x1000 + i as u32));
        }
        steps.push(ClipboardFormatEnumStep::Format(0xC777));

        let mut cursor = 0usize;
        let outcome = probe_clipboard_formats_with(
            false,
            false,
            MAX_CLIPBOARD_ENUM_FORMATS,
            || 0,
            |_| false,
            |_| next_from_steps(&steps, &mut cursor),
            |fmt, buf| {
                if fmt == 0xC777 {
                    write_simulated_format_name(buf, "DataObject")
                } else {
                    None
                }
            },
        )
        .expect("deep position format should be detected");
        assert!(
            outcome.has_data_object,
            "第 {target_pos} 项的 DataObject 必须被识别"
        );
        let expected_stop = if target_pos == MAX_CLIPBOARD_ENUM_FORMATS {
            ClipboardFormatEnumStop::BudgetReached {
                scanned: MAX_CLIPBOARD_ENUM_FORMATS,
            }
        } else {
            ClipboardFormatEnumStop::Exhausted
        };
        assert_eq!(outcome.stop, expected_stop);
    }
}

/// 拒绝以 `"DataObject"` 开头的超长格式名与缓冲区截断边界，避免无关私有格式误触发跨会话探针。
#[test]
fn enum_rejects_data_object_prefix_and_truncation_boundary_names() {
    let overlong_70 = format!("DataObject{}", "x".repeat(60));
    let overlong_100 = format!("DataObject{}", "Z".repeat(90));
    let cases = [
        "DataObjectExtra",
        overlong_70.as_str(),
        overlong_100.as_str(),
        "DataObject\0",
    ];
    for name in cases {
        let steps = [ClipboardFormatEnumStep::Format(0xC800)];
        let mut cursor = 0usize;
        let outcome = probe_clipboard_formats_with(
            false,
            false,
            MAX_CLIPBOARD_ENUM_FORMATS,
            || 0,
            |_| false,
            |_| next_from_steps(&steps, &mut cursor),
            |_, buf| write_simulated_format_name(buf, name),
        )
        .expect("non-matching name must not error");
        assert!(
            !outcome.has_data_object,
            "格式名 {name:?} 不得误匹配为 OLE DataObject"
        );
    }

    // 显式验证回调直接返回等于缓冲上限（64 码元）时同样拒绝误匹配。
    let steps = [ClipboardFormatEnumStep::Format(0xC801)];
    let mut cursor = 0usize;
    let outcome = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || 0,
        |_| false,
        |_| next_from_steps(&steps, &mut cursor),
        |_, buf| {
            let units: Vec<u16> = overlong_100.encode_utf16().take(buf.len()).collect();
            buf[..units.len()].copy_from_slice(&units);
            Some(buf.len())
        },
    )
    .expect("full buffer boundary must not error");
    assert!(!outcome.has_data_object);
}

/// 保证 `DataObject` 与 `CF_UNICODETEXT` 以及 `CF_HDROP` 与 `CF_UNICODETEXT` 无论枚举顺序如何分流结果一致。
#[test]
fn enum_order_does_not_change_mixed_format_fallback_decision() {
    const DATA_OBJ_ID: u32 = 0xC200;

    // `DataObject` + `CF_UNICODETEXT` 两种顺序都必须继续扫描并最终按纯文本分支跳过探针。
    for order in [
        [DATA_OBJ_ID, CF_UNICODETEXT_FORMAT_ID],
        [CF_UNICODETEXT_FORMAT_ID, DATA_OBJ_ID],
    ] {
        let steps = order.map(ClipboardFormatEnumStep::Format);
        let mut cursor = 0usize;
        let outcome = probe_clipboard_formats_with(
            false,
            false,
            MAX_CLIPBOARD_ENUM_FORMATS,
            || DATA_OBJ_ID,
            |_| false,
            |_| next_from_steps(&steps, &mut cursor),
            |_, _| None,
        )
        .expect("mixed DataObject + text order should succeed");
        assert!(outcome.has_data_object);
        assert!(outcome.has_unicode_text);
        assert!(!outcome.hdrop_available);
        assert_eq!(outcome.stop, ClipboardFormatEnumStop::Exhausted);
        assert_eq!(
            decide_clipboard_file_fallback(
                outcome.hdrop_available,
                outcome.has_data_object,
                outcome.has_unicode_text
            ),
            ClipboardFileFallback::Skip,
            "顺序 {order:?} 的混合 DataObject + 文本分流必须一致"
        );
    }

    // `CF_HDROP` + `CF_UNICODETEXT` 两种顺序都必须优先文件。
    for order in [
        [CF_HDROP_FORMAT_ID, CF_UNICODETEXT_FORMAT_ID],
        [CF_UNICODETEXT_FORMAT_ID, CF_HDROP_FORMAT_ID],
    ] {
        let steps = order.map(ClipboardFormatEnumStep::Format);
        let mut cursor = 0usize;
        let outcome = probe_clipboard_formats_with(
            false,
            false,
            MAX_CLIPBOARD_ENUM_FORMATS,
            || 0,
            |_| false,
            |_| next_from_steps(&steps, &mut cursor),
            |_, _| None,
        )
        .expect("mixed CF_HDROP + text order should succeed");
        assert!(outcome.hdrop_available);
        assert_eq!(outcome.stop, ClipboardFormatEnumStop::ShortCircuit);
        assert_eq!(
            decide_clipboard_file_fallback(
                outcome.hdrop_available,
                outcome.has_data_object,
                outcome.has_unicode_text
            ),
            ClipboardFileFallback::ProbeOrOle {
                hdrop_available: true
            },
            "顺序 {order:?} 的混合 CF_HDROP + 文本必须优先文件"
        );
    }
}

/// 验证枚举中途发生 Win32 错误（含已见部分非 `CF_HDROP` 格式时）必须上抛错误；命中 `CF_HDROP` 后立即短路不受后续错误影响。
#[test]
fn enum_propagates_win32_error_unless_hdrop_was_already_confirmed() {
    let error_cases = [
        vec![ClipboardFormatEnumStep::Error { win32_err: 5 }],
        vec![
            ClipboardFormatEnumStep::Format(CF_UNICODETEXT_FORMAT_ID),
            ClipboardFormatEnumStep::Error { win32_err: 1418 },
        ],
        vec![
            ClipboardFormatEnumStep::Format(0xC200),
            ClipboardFormatEnumStep::Error { win32_err: 87 },
        ],
    ];
    for steps in error_cases {
        let expected_err = match steps.last().copied() {
            Some(ClipboardFormatEnumStep::Error { win32_err }) => win32_err,
            _ => unreachable!(),
        };
        let mut cursor = 0usize;
        let err = probe_clipboard_formats_with(
            false,
            false,
            MAX_CLIPBOARD_ENUM_FORMATS,
            || 0xC200,
            |_| false,
            |_| next_from_steps(&steps, &mut cursor),
            |_, _| None,
        )
        .expect_err("mid-enum Win32 error must propagate");
        assert_eq!(err, expected_err);
    }

    // 命中 `CF_HDROP` 后应立即短路，绝不再调用后续可能报错的 `EnumClipboardFormats`。
    let steps = [
        ClipboardFormatEnumStep::Format(CF_HDROP_FORMAT_ID),
        ClipboardFormatEnumStep::Error { win32_err: 5 },
    ];
    let mut cursor = 0usize;
    let outcome = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || 0,
        |_| false,
        |_| next_from_steps(&steps, &mut cursor),
        |_, _| None,
    )
    .expect("confirmed CF_HDROP must short-circuit before trailing error");
    assert_eq!(cursor, 1);
    assert!(outcome.hdrop_available);
    assert_eq!(outcome.stop, ClipboardFormatEnumStop::ShortCircuit);
}

/// 核验 4096 项预算上限的三种边界：无目标格式安全受限收尾、已见 `DataObject` 保留证据、第 4096 项 `CF_HDROP` 文件优先短路。
#[test]
fn enum_budget_limit_handles_empty_data_object_and_hdrop_boundaries() {
    // 1. 4096 项全为无关格式：返回 BudgetReached 与安全受限结果，不无限重试。
    let mut cursor = 0usize;
    let empty = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || 0,
        |_| false,
        |_| {
            cursor += 1;
            ClipboardFormatEnumStep::Format(0x1000 + cursor as u32)
        },
        |_, _| None,
    )
    .expect("budget reached without evidence returns bounded ok");
    assert_eq!(
        empty.stop,
        ClipboardFormatEnumStop::BudgetReached {
            scanned: MAX_CLIPBOARD_ENUM_FORMATS
        }
    );
    assert!(!empty.hdrop_available);
    assert!(!empty.has_unicode_text);
    assert!(!empty.has_data_object);

    // 2. 前 4096 项内已见 `DataObject`，第 4096 项仍未耗尽：按既有证据进入探针。
    let mut cursor = 0usize;
    let with_data_obj = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || 0xC300,
        |_| false,
        |_| {
            cursor += 1;
            if cursor == 10 {
                ClipboardFormatEnumStep::Format(0xC300)
            } else {
                ClipboardFormatEnumStep::Format(0x1000 + cursor as u32)
            }
        },
        |_, _| None,
    )
    .expect("budget reached with DataObject keeps evidence");
    assert_eq!(
        with_data_obj.stop,
        ClipboardFormatEnumStop::BudgetReached {
            scanned: MAX_CLIPBOARD_ENUM_FORMATS
        }
    );
    assert!(with_data_obj.has_data_object);
    assert_eq!(
        decide_clipboard_file_fallback(
            with_data_obj.hdrop_available,
            with_data_obj.has_data_object,
            with_data_obj.has_unicode_text
        ),
        ClipboardFileFallback::ProbeOrOle {
            hdrop_available: false
        }
    );

    // 3. 第 4096 项恰好为 `CF_HDROP`：立即短路并返回文件优先结果。
    let mut cursor = 0usize;
    let with_hdrop = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || 0,
        |_| false,
        |_| {
            cursor += 1;
            if cursor == MAX_CLIPBOARD_ENUM_FORMATS {
                ClipboardFormatEnumStep::Format(CF_HDROP_FORMAT_ID)
            } else {
                ClipboardFormatEnumStep::Format(0x1000 + cursor as u32)
            }
        },
        |_, _| None,
    )
    .expect("hdrop at slot 4096 should short-circuit");
    assert_eq!(with_hdrop.stop, ClipboardFormatEnumStop::ShortCircuit);
    assert!(with_hdrop.hdrop_available);
}

/// 保证单个注册格式 `GetClipboardFormatNameW` 失败（返回 `None` 或 `Some(0)`）仅跳过该项并继续扫描后续格式；
/// 同时验证非 `0xC000..=0xFFFF` 范围内的格式号不会误触发名称查询。
#[test]
fn format_name_failure_skips_item_and_continues_scanning() {
    let steps = [
        ClipboardFormatEnumStep::Format(0xBFFF),
        ClipboardFormatEnumStep::Format(0xC100),
        ClipboardFormatEnumStep::Format(0xC101),
        ClipboardFormatEnumStep::Format(0x1_0000),
        ClipboardFormatEnumStep::Format(0xC102),
    ];
    let mut cursor = 0usize;
    let mut queried_ids = Vec::new();
    let outcome = probe_clipboard_formats_with(
        false,
        false,
        MAX_CLIPBOARD_ENUM_FORMATS,
        || 0,
        |_| false,
        |_| next_from_steps(&steps, &mut cursor),
        |fmt, buf| {
            queried_ids.push(fmt);
            match fmt {
                0xC100 => None,
                0xC101 => Some(0),
                0xC102 => write_simulated_format_name(buf, "DataObject"),
                _ => None,
            }
        },
    )
    .expect("single name query failure must not abort scan");
    assert_eq!(queried_ids, vec![0xC100, 0xC101, 0xC102]);
    assert!(outcome.has_data_object);
    assert_eq!(outcome.stop, ClipboardFormatEnumStop::Exhausted);
}

#[cfg(windows)]
mod win_probe_tests {
    use std::{
        fs::OpenOptions,
        io::Write,
        path::PathBuf,
        process::{Child, Command},
        thread,
        time::{Duration, Instant},
    };

    use nndesk_infrastructure::platform::clipboard_files::{
        MAX_PROBE_RESPONSE_BYTES, is_clipboard_probe_eligible_for_test,
        run_probe_pipe_exchange_for_test,
    };

    const ENV_PIPE: &str = "NNDESK_VCLIP_TEST_PIPE";
    const ENV_SCENARIO: &str = "NNDESK_VCLIP_TEST_SCENARIO";

    /// 通过重入当前测试二进制执行受控管道客户端场景，避免依赖外部脚本解释器并保持毫秒级时延。
    fn spawn_pipe_child(pipe_name: &str, scenario: &str) -> Child {
        let exe = std::env::current_exe().expect("current test exe");
        Command::new(exe)
            .args([
                "--ignored",
                "--exact",
                "it::clipboard_files_probe::win_probe_tests::probe_pipe_child_entry",
            ])
            .env(ENV_PIPE, pipe_name)
            .env(ENV_SCENARIO, scenario)
            .spawn()
            .expect("spawn pipe child")
    }

    /// 供父测试按环境变量驱动的真实命名管道客户端入口。
    #[test]
    #[ignore = "仅供同文件命名管道端到端测试作为子进程入口调用"]
    fn probe_pipe_child_entry() {
        let scenario = std::env::var(ENV_SCENARIO).expect("scenario env");
        if scenario == "early_exit" {
            std::process::exit(3);
        }
        let pipe_name = std::env::var(ENV_PIPE).expect("pipe env");
        let mut pipe = OpenOptions::new()
            .write(true)
            .open(&pipe_name)
            .expect("open probe pipe");
        match scenario.as_str() {
            "chunked_ok" => {
                let paths = expected_chunked_paths();
                let payload = serde_json::to_vec(&paths).expect("serialize paths");
                assert!(payload.len() > 10 * 1024);
                for chunk in payload.chunks(1024) {
                    pipe.write_all(chunk).expect("write chunk");
                    pipe.flush().expect("flush chunk");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            "nonzero_exit" => {
                let payload = br#"["C:\\ok.txt"]"#;
                pipe.write_all(payload).expect("write payload");
                pipe.flush().expect("flush payload");
                drop(pipe);
                std::process::exit(7);
            }
            "empty" => {
                drop(pipe);
            }
            "fast_ok_exit" => {
                let payload = serde_json::to_vec(&[PathBuf::from(r"C:\fast\ok.txt")])
                    .expect("serialize fast payload");
                pipe.write_all(&payload).expect("write fast payload");
                pipe.flush().expect("flush fast payload");
                drop(pipe);
                std::process::exit(0);
            }
            "invalid_json" => {
                pipe.write_all(b"{not-json").expect("write invalid json");
                pipe.flush().expect("flush invalid json");
            }
            "oversized" => {
                let big = vec![b'a'; MAX_PROBE_RESPONSE_BYTES + 1];
                let _ = pipe.write_all(&big);
                let _ = pipe.flush();
            }
            other => panic!("未知测试场景：{other}"),
        }
    }

    fn expected_chunked_paths() -> Vec<PathBuf> {
        (0..220)
            .map(|i| {
                PathBuf::from(format!(
                    r"C:\Users\Tester\Documents\chunk_dir\item_{i:04}.dat"
                ))
            })
            .collect()
    }

    #[test]
    fn normal_process_is_not_eligible_for_user_token_probe_without_service_flag() {
        assert!(!is_clipboard_probe_eligible_for_test());
    }

    #[test]
    fn pipe_exchange_reads_chunked_valid_json() {
        let result = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "chunked_ok"))
        })
        .expect("chunked json should succeed");
        assert_eq!(result, expected_chunked_paths());
    }

    #[test]
    fn pipe_exchange_returns_fast_when_child_exits_before_connecting() {
        let start = Instant::now();
        let err = run_probe_pipe_exchange_for_test("", Duration::from_millis(2500), |pipe| {
            Ok(spawn_pipe_child(pipe, "early_exit"))
        })
        .expect_err("early exit child must fail");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(1200),
            "子进程提前退出不应等满 2500ms，实际耗时 {elapsed:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("连接管道前已退出"),
            "错误原因不符合预期：{msg}"
        );
    }

    #[test]
    fn pipe_exchange_rejects_nonzero_exit_code() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "nonzero_exit"))
        })
        .expect_err("nonzero exit must fail");
        assert!(err.to_string().contains("退出码 7"), "错误原因：{err}");
    }

    #[test]
    fn pipe_exchange_rejects_empty_response() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "empty"))
        })
        .expect_err("empty response must fail");
        assert!(
            err.to_string().contains("未返回有效载荷"),
            "错误原因：{err}"
        );
    }

    #[test]
    fn pipe_exchange_rejects_invalid_json() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "invalid_json"))
        })
        .expect_err("invalid json must fail");
        assert!(err.to_string().contains("JSON"), "错误原因：{err}");
    }

    #[test]
    fn pipe_exchange_reads_fast_write_and_immediate_exit() {
        let result = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "fast_ok_exit"))
        })
        .expect("fast write and immediate exit should succeed");
        assert_eq!(result, vec![PathBuf::from(r"C:\fast\ok.txt")]);
    }

    #[test]
    fn pipe_exchange_rejects_oversized_response() {
        let err = run_probe_pipe_exchange_for_test("", Duration::from_secs(5), |pipe| {
            Ok(spawn_pipe_child(pipe, "oversized"))
        })
        .expect_err("oversized response must fail");
        assert!(err.to_string().contains("256 KiB"), "错误原因：{err}");
    }
}
