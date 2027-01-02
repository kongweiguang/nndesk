//! 纯标准库（跨平台无 `cfg(windows)`）HEVC / H.265 比特流语法解析器：
//! 复用 `annex_b` 起始码扫描，实现 RBSP 防竞争字节脱壳、VPS / SPS / PPS（含 Range Extension 4:4:4）
//! 与量化矩阵 `HevcScalingList` 解析，并重导出参数集仓库、短期参考帧集与 Slice Header 解析入口。
//!
//! @author kongweiguang

mod pps;

use nndesk_session_core::AppError;

use crate::codec::annex_b::iter_annex_b_nals;
pub use crate::codec::win_hevc_dpb::{
    HevcLongTermRef, HevcParamSetStore, HevcShortTermRps, HevcSliceHeader, parse_short_term_rps,
};
pub use pps::{HevcPps, HevcPpsRangeExt, HevcScalingList};

pub const NAL_IDR_W_RADL: u8 = 19;
pub const NAL_IDR_N_LP: u8 = 20;
pub const NAL_CRA_NUT: u8 = 21;
pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_EOS: u8 = 36;

/// 构造带上下文描述的 HEVC 语法解析 `AppError::Media` 错误。
pub(crate) fn syntax_err(msg: impl Into<String>) -> AppError {
    AppError::Media(msg.into())
}

/// 按 `(值, 位偏移)` 列表将多个布尔或小整数字段打包为 DXVA 32 位位域。
pub(crate) fn pack_bits(pairs: &[(u32, u8)]) -> u32 {
    pairs.iter().fold(0, |acc, &(v, shift)| acc | (v << shift))
}

/// 提取 2 字节 HEVC NAL 头中的 `nal_unit_type`（校验 `forbidden_zero_bit == 0`）。
pub const fn hevc_nal_type(nal: &[u8]) -> Option<u8> {
    if nal.len() < 2 || (nal[0] & 0x80) != 0 {
        None
    } else {
        Some((nal[0] >> 1) & 0x3F)
    }
}

/// 判断 HEVC NAL 类型是否为 IRAP 关键接入帧（`16..=23`）。
pub const fn is_hevc_irap(t: u8) -> bool {
    t >= 16 && t <= 23
}

/// 判断 HEVC NAL 类型是否为 IDR 关键帧（`19 | 20`）。
pub const fn is_hevc_idr(t: u8) -> bool {
    t == NAL_IDR_W_RADL || t == NAL_IDR_N_LP
}

/// 判断 HEVC NAL 类型是否为已定义 VCL Slice（`0..=9` 或 `16..=21`）。
pub const fn is_hevc_vcl_slice(t: u8) -> bool {
    t <= 9 || (t >= 16 && t <= 21)
}

/// 复用 `annex_b::iter_annex_b_nals` 扫描起始码并剥离每个 NAL 尾部的 `trailing_zero_8bits`。
pub fn split_hevc_annex_b_nals(annex_b: &[u8]) -> Vec<&[u8]> {
    iter_annex_b_nals(annex_b)
        .into_iter()
        .filter_map(|n| {
            let end = n.body.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            (end >= 2).then(|| &n.body[..end])
        })
        .collect()
}

/// 剥离 HEVC RBSP 防竞争字节 `0x03`（`00 00 03 -> 00 00`），上限 `max_bytes`。
pub fn unescape_rbsp(payload: &[u8], max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len().min(max_bytes));
    let mut zeros = 0u32;
    for &b in payload {
        if out.len() >= max_bytes {
            break;
        }
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// 大端位序 RBSP 位流读取器（支持定长无符号整数及 `ue(v)` / `se(v)` 指数哥伦布解码）。
pub struct BitReader<'a> {
    buf: &'a [u8],
    pub pos: usize,
}

impl<'a> BitReader<'a> {
    /// 创建指向已脱壳 RBSP 缓冲区的位读取器。
    pub const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// 读取 1 bit 布尔标志。
    pub fn flag(&mut self) -> Result<bool, AppError> {
        Ok(self.bits(1)? != 0)
    }

    /// 读取 `n`（`0..=32`）位无符号整数。
    pub fn bits(&mut self, n: u32) -> Result<u32, AppError> {
        let mut v = 0u32;
        for _ in 0..n {
            let Some(&b) = self.buf.get(self.pos >> 3) else {
                return Err(syntax_err("RBSP 截断"));
            };
            v = (v << 1) | u32::from((b >> (7 - (self.pos & 7))) & 1);
            self.pos += 1;
        }
        Ok(v)
    }

    /// 跳过 `n` 个比特并校验缓冲区边界。
    pub fn skip(&mut self, n: usize) -> Result<(), AppError> {
        let next = self
            .pos
            .checked_add(n)
            .ok_or_else(|| syntax_err("位溢出"))?;
        (next <= self.buf.len().saturating_mul(8))
            .then(|| self.pos = next)
            .ok_or_else(|| syntax_err("RBSP 越界"))
    }

    /// 解码不超过 `max` 的无符号指数哥伦布码 `ue(v)`（不限上界传 `u32::MAX`）。
    pub fn ue_max(&mut self, max: u32) -> Result<u32, AppError> {
        let mut zeros = 0u32;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err(syntax_err("ue 前导零超限"));
            }
        }
        let v = if zeros == 0 {
            0
        } else {
            ((1u64 << zeros) - 1 + u64::from(self.bits(zeros)?)).min(u64::from(u32::MAX)) as u32
        };
        (v <= max).then_some(v).ok_or_else(|| syntax_err("ue 超限"))
    }

    /// 解码位于 `[min, max]` 闭区间内的有符号指数哥伦布码 `se(v)`。
    pub fn se_range(&mut self, min: i32, max: i32) -> Result<i32, AppError> {
        let k = i64::from(self.ue_max(u32::MAX)?);
        let v = (if (k & 1) == 1 { (k + 1) / 2 } else { -(k / 2) }) as i32;
        (v >= min && v <= max)
            .then_some(v)
            .ok_or_else(|| syntax_err("se 超限"))
    }

    /// 读取 1 位开关标志，若置位则跳过指定定长位数与若干 `ue(v)` 语法元素。
    fn skip_if_flag(&mut self, bits: usize, ues: usize) -> Result<bool, AppError> {
        let on = self.flag()?;
        if on {
            self.skip(bits)?;
            for _ in 0..ues {
                let _ = self.ue_max(u32::MAX)?;
            }
        }
        Ok(on)
    }
}

/// HEVC 视频参数集 `VPS` 摘要。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcVps {
    pub id: u8,
    pub max_sub_layers_minus1: u8,
    pub profile_idc: u8,
}

impl HevcVps {
    /// 解析完整 VPS NAL（含 2 字节 NAL 头）。
    pub fn parse(nal: &[u8]) -> Result<Self, AppError> {
        let rb = unescape_rbsp(nal.get(2..).ok_or_else(|| syntax_err("VPS 过短"))?, 512);
        let mut r = BitReader::new(&rb);
        let id = r.bits(4)? as u8;
        r.skip(8)?;
        let max_sub = r.bits(3)? as u8;
        if max_sub > 6 {
            return Err(syntax_err("VPS max_sub 非法"));
        }
        r.skip(17)?;
        Ok(Self {
            id,
            max_sub_layers_minus1: max_sub,
            profile_idc: parse_ptl(&mut r, max_sub as usize)?,
        })
    }
}

/// SPS Range Extension（RExt 4:4:4 扩展，7.3.2.2.2）9 个语法标志位（bit 0..=8 按语法顺序存放）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HevcSpsRangeExt {
    pub sps_flags: u16,
}

impl HevcSpsRangeExt {
    /// 按语法顺序读取 9 个 `sps_range_extension()` 标志位。
    pub fn parse(r: &mut BitReader<'_>) -> Result<Self, AppError> {
        let mut sps_flags = 0u16;
        for bit in 0..9 {
            sps_flags |= u16::from(r.flag()?) << bit;
        }
        Ok(Self { sps_flags })
    }

    /// 判断指定语法位（`0..=8`）是否置位（6=`high_precision_offsets`, 7=`persistent_rice_adaptation`）。
    pub const fn bit(self, idx: u8) -> bool {
        ((self.sps_flags >> idx) & 1) != 0
    }

    /// 转换为 `dxva.h` `DXVA_PicParams_HEVC_Rext::dwRangeExtensionFlags` 低 9 位（精确对调 bit 6 与 bit 7）。
    pub const fn to_dxva_low9_flags(self) -> u16 {
        let keep = self.sps_flags & 0b1_0011_1111;
        keep | (((self.sps_flags >> 7) & 1) << 6) | (((self.sps_flags >> 6) & 1) << 7)
    }
}

/// HEVC 序列参数集 `SPS`（含一致性裁剪窗口、预打包 `sps_tool_flags` 与 RExt 4:4:4 扩展）。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HevcSps {
    pub id: u8,
    pub vps_id: u8,
    pub profile_idc: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane: bool,
    pub coded_width: u32,
    pub coded_height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub log2_max_poc_lsb: u8,
    pub max_dec_pic_buffering: u8,
    pub max_num_reorder: u8,
    /// `[log2_min_cb, log2_diff_max_min_cb, log2_min_tb, log2_diff_max_min_tb, max_th_inter, max_th_intra]`。
    pub cb_tb_hierarchy: [u8; 6],
    pub scaling_list: Option<HevcScalingList>,
    pub st_rps: Vec<HevcShortTermRps>,
    pub lt_ref_pics: Vec<(u32, bool)>,
    pub sps_tool_flags: u32,
    pub range_ext: Option<HevcSpsRangeExt>,
}

impl HevcSps {
    /// 解析完整 SPS NAL（含 2 字节 NAL 头）。
    pub fn parse(nal: &[u8]) -> Result<Self, AppError> {
        let rb = unescape_rbsp(
            nal.get(2..).ok_or_else(|| syntax_err("SPS 过短"))?,
            usize::MAX,
        );
        let (mut r, mut s) = (
            BitReader::new(&rb),
            Self {
                max_dec_pic_buffering: 1,
                ..Default::default()
            },
        );
        s.vps_id = r.bits(4)? as u8;
        let max_sub = r.bits(3)? as usize;
        if max_sub > 6 {
            return Err(syntax_err("SPS max_sub 非法"));
        }
        r.skip(1)?;
        (s.profile_idc, s.id, s.chroma_format_idc) = (
            parse_ptl(&mut r, max_sub)?,
            r.ue_max(15)? as u8,
            r.ue_max(3)? as u8,
        );
        s.separate_colour_plane = s.chroma_format_idc == 3 && r.flag()?;
        (s.coded_width, s.coded_height) = (r.ue_max(16888)?, r.ue_max(16888)?);
        (s.display_width, s.display_height) = (s.coded_width, s.coded_height);
        if r.flag()? {
            let (cw_u, ch_u) = (
                r.ue_max(16888)? + r.ue_max(16888)?,
                r.ue_max(16888)? + r.ue_max(16888)?,
            );
            let (sw, sh) = (
                1 + u32::from(matches!(s.chroma_format_idc, 1 | 2)),
                1 + u32::from(s.chroma_format_idc == 1),
            );
            if sw * cw_u < s.coded_width && sh * ch_u < s.coded_height {
                (s.display_width, s.display_height) =
                    (s.coded_width - sw * cw_u, s.coded_height - sh * ch_u);
            }
        }
        (s.bit_depth_luma, s.bit_depth_chroma) = (r.ue_max(8)? as u8 + 8, r.ue_max(8)? as u8 + 8);
        s.log2_max_poc_lsb = r.ue_max(12)? as u8 + 4;
        for _ in (if r.flag()? { 0 } else { max_sub })..=max_sub {
            (s.max_dec_pic_buffering, s.max_num_reorder) =
                (r.ue_max(15)? as u8 + 1, r.ue_max(15)? as u8);
            let _ = r.ue_max(u32::MAX)?;
        }
        s.cb_tb_hierarchy = [
            r.ue_max(3)? as u8 + 3,
            r.ue_max(3)? as u8,
            r.ue_max(3)? as u8 + 2,
            r.ue_max(3)? as u8,
            r.ue_max(4)? as u8,
            r.ue_max(4)? as u8,
        ];
        let sl_on = r.flag()?;
        if sl_on && r.flag()? {
            s.scaling_list = Some(HevcScalingList::parse(&mut r)?);
        }
        let (amp, sao, pcm_on) = (r.flag()?, r.flag()?, r.flag()?);
        let pcm_bits = if pcm_on {
            pack_bits(&[
                (r.bits(4)?, 4),
                (r.bits(4)?, 8),
                (r.ue_max(2)?, 12),
                (r.ue_max(3)?, 14),
                (u32::from(r.flag()?), 16),
            ])
        } else {
            0
        };
        for i in 0..r.ue_max(64)? as usize {
            s.st_rps
                .push(parse_short_term_rps(&mut r, i, &s.st_rps, false)?.0);
        }
        let lt_on = r.flag()?;
        if lt_on {
            for _ in 0..r.ue_max(32)? {
                s.lt_ref_pics
                    .push((r.bits(u32::from(s.log2_max_poc_lsb))?, r.flag()?));
            }
        }
        let (tmvp, strong) = (r.flag()?, r.flag()?);
        s.sps_tool_flags = pcm_bits
            | pack_bits(&[
                (u32::from(sl_on), 0),
                (u32::from(amp), 1),
                (u32::from(sao), 2),
                (u32::from(pcm_on), 3),
                (u32::from(lt_on), 17),
                (u32::from(tmvp), 18),
                (u32::from(strong), 19),
            ]);
        if r.flag()? {
            skip_vui(&mut r, max_sub)?;
        }
        if r.flag()? {
            let rext = r.flag()?;
            r.skip(7)?;
            if rext {
                s.range_ext = Some(HevcSpsRangeExt::parse(&mut r)?);
            }
        }
        let align_mask = (1u32 << s.cb_tb_hierarchy[0]) - 1;
        if s.coded_width == 0
            || s.coded_height == 0
            || ((s.coded_width | s.coded_height) & align_mask) != 0
        {
            return Err(syntax_err("非法 HEVC SPS 图像尺寸"));
        }
        Ok(s)
    }

    /// 是否启用 `scaling_list_enabled_flag`。
    pub const fn scaling_list_enabled(&self) -> bool {
        (self.sps_tool_flags & 1) != 0
    }

    /// 是否存在长期参考帧 `long_term_ref_pics_present_flag`。
    pub const fn long_term_refs_present(&self) -> bool {
        ((self.sps_tool_flags >> 17) & 1) != 0
    }

    /// 返回按 CTB 向上取整的图像宽高 `(width_in_ctbs, height_in_ctbs)`。
    pub const fn size_in_ctbs(&self) -> (u32, u32) {
        let shift = (self.cb_tb_hierarchy[0] + self.cb_tb_hierarchy[1]) as u32;
        let m = (1u32 << shift) - 1;
        (
            (self.coded_width + m) >> shift,
            (self.coded_height + m) >> shift,
        )
    }
}

/// 解析 HEVC `profile_tier_level`（7.3.3）并返回 `general_profile_idc`。
pub(crate) fn parse_ptl(r: &mut BitReader<'_>, max_sub: usize) -> Result<u8, AppError> {
    r.skip(3)?;
    let profile = r.bits(5)? as u8;
    r.skip(88)?;
    let mut sub = [(false, false); 8];
    for slot in sub.iter_mut().take(max_sub) {
        *slot = (r.flag()?, r.flag()?);
    }
    if max_sub > 0 {
        r.skip(2 * (8 - max_sub))?;
    }
    for &(pp, lp) in sub.iter().take(max_sub) {
        r.skip((if pp { 88 } else { 0 }) + (if lp { 8 } else { 0 }))?;
    }
    Ok(profile)
}

/// 按 ITU-T H.265 E.2.1 完整跳过 `vui_parameters` 以便准确定位后续 `sps_extension_flag`。
fn skip_vui(r: &mut BitReader<'_>, max_sub: usize) -> Result<(), AppError> {
    if r.flag()? && r.bits(8)? == 255 {
        r.skip(32)?;
    }
    r.skip_if_flag(1, 0)?;
    if r.skip_if_flag(4, 0)? {
        r.skip_if_flag(24, 0)?;
    }
    r.skip_if_flag(0, 2)?;
    r.skip(3)?;
    r.skip_if_flag(0, 4)?;
    if r.skip_if_flag(64, 0)? {
        r.skip_if_flag(0, 1)?;
        if r.flag()? {
            let (nal_hrd, vcl_hrd) = (r.flag()?, r.flag()?);
            let sub_pic = (nal_hrd || vcl_hrd) && {
                let sp = r.flag()?;
                r.skip(if sp { 46 } else { 23 })?;
                sp
            };
            for _ in 0..=max_sub {
                let low = if r.flag()? || r.flag()? {
                    r.ue_max(u32::MAX).map(|_| false)?
                } else {
                    r.flag()?
                };
                let cpb = if low { 0 } else { r.ue_max(31)? as usize };
                for _ in 0..(usize::from(nal_hrd) + usize::from(vcl_hrd)) * (cpb + 1) {
                    for _ in 0..if sub_pic { 4 } else { 2 } {
                        let _ = r.ue_max(u32::MAX)?;
                    }
                    r.skip(1)?;
                }
            }
        }
    }
    r.skip_if_flag(3, 5).map(|_| ())
}
