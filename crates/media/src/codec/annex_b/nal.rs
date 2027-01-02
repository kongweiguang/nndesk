//! Annex-B 与 AVCC/HVCC 长度前缀 NAL 双向无损解析与转换辅助模块（拆离自 `annex_b.rs`）。
//!
//! @author kongweiguang

use nndesk_application::AppError;
use nndesk_domain::VideoCodecKind;

use super::{ANNEX_B_START_CODE, AnnexBNal, is_parameter_set_nal};

/// 将 Annex-B 字节流拆分为各个 NAL 单元视图（同时兼容 3 字节与 4 字节起始码）。
pub fn iter_annex_b_nals(data: &[u8]) -> Vec<AnnexBNal<'_>> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, 3));
                i += 3;
                continue;
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (start, sc_len) = starts[idx];
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if end > start + sc_len {
            nals.push(AnnexBNal {
                with_start_code: &data[start..end],
                body: &data[start + sc_len..end],
            });
        }
    }
    nals
}

/// 将 Annex-B 字节流转换为 4 字节大端长度前缀 AVCC/HVCC 并追加到 `out`。
pub fn annex_b_to_length_prefixed(
    annex_b: &[u8],
    strip_param_sets_for: Option<VideoCodecKind>,
    out: &mut Vec<u8>,
) -> Result<usize, AppError> {
    let orig_len = out.len();
    let mut written = 0usize;
    for nal in iter_annex_b_nals(annex_b) {
        if nal.body.is_empty() {
            continue;
        }
        if let Some(codec) = strip_param_sets_for
            && is_parameter_set_nal(codec, nal.body)
        {
            continue;
        }
        let Ok(len_u32) = u32::try_from(nal.body.len()) else {
            out.truncate(orig_len);
            return Err(AppError::Media(format!(
                "Annex-B NAL 长度 {} 溢出 AVCC 4 字节长度字段",
                nal.body.len()
            )));
        };
        out.extend_from_slice(&len_u32.to_be_bytes());
        out.extend_from_slice(nal.body);
        written += 1;
    }
    Ok(written)
}

/// 零拷贝解析 AVCC/HVCC 长度前缀字节流为裸 NAL 切片列表，严格防御截断与零长。
pub fn iter_length_prefixed_nals(
    avcc: &[u8],
    nal_length_size: usize,
) -> Result<Vec<&[u8]>, AppError> {
    validate_nal_length_size(nal_length_size)?;
    let mut nals = Vec::new();
    let mut offset = 0usize;
    while offset < avcc.len() {
        let Some(len_end) = offset.checked_add(nal_length_size) else {
            return Err(AppError::Media("AVCC/HVCC 长度偏移溢出".to_owned()));
        };
        if len_end > avcc.len() {
            return Err(AppError::Media(format!(
                "AVCC/HVCC 长度前缀截断：offset={offset}, need={nal_length_size}, total={}",
                avcc.len()
            )));
        }
        let nal_len = read_be_length(&avcc[offset..len_end]);
        offset = len_end;
        if nal_len == 0 {
            return Err(AppError::Media(format!(
                "AVCC/HVCC 包含非法零长度 NAL（offset={offset}）"
            )));
        }
        let Some(payload_end) = offset.checked_add(nal_len) else {
            return Err(AppError::Media("AVCC/HVCC NAL 载荷偏移溢出".to_owned()));
        };
        if payload_end > avcc.len() {
            return Err(AppError::Media(format!(
                "AVCC/HVCC NAL 载荷截断：declared={nal_len}, remaining={}",
                avcc.len() - offset
            )));
        }
        nals.push(&avcc[offset..payload_end]);
        offset = payload_end;
    }
    Ok(nals)
}

/// 将 AVCC/HVCC 无损转换为 4 字节起始码 Annex-B 并追加至 `out`；失败时原子回滚 `out`。
pub fn length_prefixed_to_annex_b(
    avcc: &[u8],
    nal_length_size: usize,
    out: &mut Vec<u8>,
) -> Result<usize, AppError> {
    let orig_len = out.len();
    let nals = match iter_length_prefixed_nals(avcc, nal_length_size) {
        Ok(list) => list,
        Err(err) => {
            out.truncate(orig_len);
            return Err(err);
        }
    };
    let additional: usize = nals
        .iter()
        .map(|nal| ANNEX_B_START_CODE.len() + nal.len())
        .sum();
    out.reserve(additional);
    for nal in &nals {
        out.extend_from_slice(&ANNEX_B_START_CODE);
        out.extend_from_slice(nal);
    }
    Ok(nals.len())
}

/// 将 VideoToolbox 输出的参数集列表（仅在 `is_idr` 时前置）与 AVCC/HVCC 载荷封装为 Annex-B。
pub fn append_vt_sample_to_annex_b(
    param_sets: &[&[u8]],
    avcc: &[u8],
    nal_length_size: usize,
    is_idr: bool,
    out: &mut Vec<u8>,
) -> Result<usize, AppError> {
    let orig_len = out.len();
    if is_idr {
        for ps in param_sets {
            if ps.is_empty() {
                out.truncate(orig_len);
                return Err(AppError::Media("VideoToolbox 参数集为空".to_owned()));
            }
            out.extend_from_slice(&ANNEX_B_START_CODE);
            out.extend_from_slice(ps);
        }
    }
    match length_prefixed_to_annex_b(avcc, nal_length_size, out) {
        Ok(count) => Ok(count),
        Err(err) => {
            out.truncate(orig_len);
            Err(err)
        }
    }
}

/// 校验 AVCC/HVCC NAL 长度字段字节宽度（ISO/IEC 14496-15 仅允许 1、2 或 4 字节）。
fn validate_nal_length_size(nal_length_size: usize) -> Result<(), AppError> {
    if matches!(nal_length_size, 1 | 2 | 4) {
        Ok(())
    } else {
        Err(AppError::Media(format!(
            "不支持的 AVCC/HVCC NAL 长度字段宽度：{nal_length_size}（仅支持 1/2/4）"
        )))
    }
}

/// 以大端字节序读取 1/2/4 字节长度字段。
fn read_be_length(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .fold(0usize, |acc, &b| (acc << 8) | usize::from(b))
}

/// 更新单个参数集槽位，统一标准化为 4 字节起始码存储，并返回裸载荷是否发生实质变更。
pub(super) fn update_cached_nal(slot: &mut Option<Vec<u8>>, body: &[u8]) -> bool {
    if slot
        .as_deref()
        .is_some_and(|existing| strip_leading_start_code(existing) == body)
    {
        return false;
    }
    let mut normalized = Vec::with_capacity(ANNEX_B_START_CODE.len() + body.len());
    normalized.extend_from_slice(&ANNEX_B_START_CODE);
    normalized.extend_from_slice(body);
    *slot = Some(normalized);
    true
}

/// 剥离单条缓存参数集前缀的 3 字节或 4 字节 Annex-B 起始码，返回裸 NAL 载荷。
pub(super) fn strip_leading_start_code(bytes: &[u8]) -> &[u8] {
    if bytes.starts_with(&ANNEX_B_START_CODE) {
        &bytes[4..]
    } else if bytes.starts_with(&[0x00, 0x00, 0x01]) {
        &bytes[3..]
    } else {
        bytes
    }
}
