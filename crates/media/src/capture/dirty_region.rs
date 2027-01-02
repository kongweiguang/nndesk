//! 栈上内联脏矩形 / 移动矩形（`InlineDirtyRects`、`DirtyRegion`）与两级稀疏缓存行 SIMD 指纹比对。
//!
//! 设计原因与性能目标（P2：消除 1.99–3.98 GB/s 整屏 `memcmp` 浪费）：
//! 1. **零堆分配内联脏区**：稳态每帧最多 16 个脏矩形直接驻留栈上数组 `[DirtyRect; 16]`，
//!    超过 16 个自动折叠为联合包围盒（`overflow = true`），全程 **0 heap alloc**；
//! 2. **两级稀疏指纹 + 脏包围盒局部校验**：
//!    - Stage 1：在脏包围盒（或无元数据时的整帧）内以 64B 缓存行步长抽样 `u64` 字（扫描 `< 1/32` 字节），
//!      动态画面命中首个差异立即短路返回 `false`；
//!    - Stage 2：仅当稀疏指纹完全一致时，严格限制在脏包围盒行/列范围内做精确 `memcmp`，
//!      打字输入仅校验 ~200×40 局部区域而非 33.18 MB 整帧。
//!
//! @author kongweiguang

use nndesk_session_core::ports::media::{CapturedFrame, DirtyRect, PixelFormat};

/// 栈上内联脏矩形槽位上限。
pub const INLINE_DIRTY_RECT_CAP: usize = 16;

/// 栈上内联脏矩形集合（稳态 0 堆分配；超限自动并入联合包围盒）。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InlineDirtyRects {
    items: [DirtyRect; INLINE_DIRTY_RECT_CAP],
    len: usize,
    overflowed: bool,
    bbox: Option<DirtyRect>,
}

impl Default for InlineDirtyRects {
    fn default() -> Self {
        Self::new()
    }
}

impl InlineDirtyRects {
    /// 构造空内联脏矩形集合。
    pub const fn new() -> Self {
        const ZERO: DirtyRect = DirtyRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        Self {
            items: [ZERO; INLINE_DIRTY_RECT_CAP],
            len: 0,
            overflowed: false,
            bbox: None,
        }
    }

    /// 清空全部矩形。
    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
        self.overflowed = false;
        self.bbox = None;
    }

    /// 追加单个有效脏矩形并同步维护联合包围盒；超过 16 个时不分配堆内存，转为包围盒覆盖。
    #[inline]
    pub fn push(&mut self, rect: DirtyRect) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.bbox = Some(match self.bbox {
            Some(cur) => union_rect(cur, rect),
            None => rect,
        });
        if self.len < INLINE_DIRTY_RECT_CAP {
            self.items[self.len] = rect;
            self.len += 1;
        } else {
            self.overflowed = true;
        }
    }

    /// 返回当前已记录的脏矩形切片。
    #[inline]
    pub fn as_slice(&self) -> &[DirtyRect] {
        &self.items[..self.len]
    }

    /// 返回是否为空。
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.bbox.is_none()
    }

    /// 返回是否发生超过 16 个矩形的包围盒折叠。
    #[inline]
    pub const fn is_overflowed(&self) -> bool {
        self.overflowed
    }

    /// 返回所有已记录矩形的联合包围盒（O(1)）。
    #[inline]
    pub const fn bounding_box(&self) -> Option<DirtyRect> {
        self.bbox
    }
}

/// 单帧完整硬件损坏元数据（含内联脏区与窗口滚动移动目标矩形）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DirtyRegion {
    /// 本帧是否由具备硬件损坏元数据的后端（DXGI / SCK / PipeWire）提供权威结果。
    pub has_metadata: bool,
    /// 直接像素重绘的脏矩形（栈上内联）。
    pub dirty: InlineDirtyRects,
    /// 窗口平移/滚动的目标矩形（栈上内联）。
    pub moves: InlineDirtyRects,
}

impl DirtyRegion {
    /// 构造表示“后端无硬件脏区元数据”的保守标记（必须走像素比对）。
    pub const fn unknown() -> Self {
        Self {
            has_metadata: false,
            dirty: InlineDirtyRects::new(),
            moves: InlineDirtyRects::new(),
        }
    }

    /// 当后端权威报告本帧 0 脏区且 0 移动区时返回 `true`，供调用方 O(1) `< 1 µs` 判定静帧。
    #[inline]
    pub const fn is_authoritatively_clean(&self) -> bool {
        self.has_metadata && self.dirty.is_empty() && self.moves.is_empty()
    }

    /// 返回脏区与移动区合并后的联合包围盒。
    #[inline]
    pub fn combined_bounding_box(&self) -> Option<DirtyRect> {
        match (self.dirty.bounding_box(), self.moves.bounding_box()) {
            (Some(a), Some(b)) => Some(union_rect(a, b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

/// 计算两个非空矩形的最小联合包围盒。
#[inline]
pub fn union_rect(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.x.saturating_add(a.width).max(b.x.saturating_add(b.width));
    let y1 =
        a.y.saturating_add(a.height)
            .max(b.y.saturating_add(b.height));
    DirtyRect {
        x: x0,
        y: y0,
        width: x1.saturating_sub(x0),
        height: y1.saturating_sub(y0),
    }
}

/// 计算切片中全部脏矩形并按 `(width, height)` 裁剪后的联合包围盒。
pub fn compute_bounding_box(rects: &[DirtyRect], max_w: u32, max_h: u32) -> Option<DirtyRect> {
    if rects.is_empty() || max_w == 0 || max_h == 0 {
        return None;
    }
    let mut acc: Option<DirtyRect> = None;
    for &r in rects {
        let x0 = r.x.min(max_w);
        let y0 = r.y.min(max_h);
        let x1 = r.x.saturating_add(r.width).min(max_w);
        let y1 = r.y.saturating_add(r.height).min(max_h);
        if x1 > x0 && y1 > y0 {
            let clipped = DirtyRect {
                x: x0,
                y: y0,
                width: x1 - x0,
                height: y1 - y0,
            };
            acc = Some(match acc {
                Some(cur) => union_rect(cur, clipped),
                None => clipped,
            });
        }
    }
    acc
}

/// 计算两帧字节区域（限制在 `[x_byte..x_byte + span_bytes]` 与 `y0..y1`）是否完全相等：
/// - Stage 1：稀疏 64 字节步长（行步长自动按高度取 `>= 1/32`）`u64` 抽样快速判定，动态画面 `< 3%` 内存读取即短路；
/// - Stage 2：仅当稀疏抽样全部命中一致时，才对该包围盒执行精确逐行切片比对。
#[inline]
#[allow(clippy::too_many_arguments)]
fn plane_region_identical(
    prev: &[u8],
    prev_stride: usize,
    curr: &[u8],
    curr_stride: usize,
    x_byte: usize,
    span_bytes: usize,
    y0: usize,
    y1: usize,
) -> bool {
    if span_bytes == 0 || y1 <= y0 {
        return true;
    }
    if prev_stride < x_byte.saturating_add(span_bytes)
        || curr_stride < x_byte.saturating_add(span_bytes)
    {
        return false;
    }
    let last_row = y1 - 1;
    let Some(p_end) = last_row
        .checked_mul(prev_stride)
        .and_then(|v| v.checked_add(x_byte))
        .and_then(|v| v.checked_add(span_bytes))
    else {
        return false;
    };
    let Some(c_end) = last_row
        .checked_mul(curr_stride)
        .and_then(|v| v.checked_add(x_byte))
        .and_then(|v| v.checked_add(span_bytes))
    else {
        return false;
    };
    if prev.len() < p_end || curr.len() < c_end {
        return false;
    }

    // Stage 1: 稀疏缓存行快速抽样（大区域仅扫 ~1/32 行，每 64B 抽样一个 u64 字）。
    let rows = y1 - y0;
    if rows >= 64 && span_bytes >= 256 {
        let row_step = (rows / 32).max(1);
        let mut r = y0;
        while r < y1 {
            let p_row = &prev[r * prev_stride + x_byte..r * prev_stride + x_byte + span_bytes];
            let c_row = &curr[r * curr_stride + x_byte..r * curr_stride + x_byte + span_bytes];
            let mut off = 0usize;
            while off + 8 <= span_bytes {
                let pv = u64::from_ne_bytes([
                    p_row[off],
                    p_row[off + 1],
                    p_row[off + 2],
                    p_row[off + 3],
                    p_row[off + 4],
                    p_row[off + 5],
                    p_row[off + 6],
                    p_row[off + 7],
                ]);
                let cv = u64::from_ne_bytes([
                    c_row[off],
                    c_row[off + 1],
                    c_row[off + 2],
                    c_row[off + 3],
                    c_row[off + 4],
                    c_row[off + 5],
                    c_row[off + 6],
                    c_row[off + 7],
                ]);
                if pv != cv {
                    return false;
                }
                off += 64;
            }
            r += row_step;
        }
    }

    // Stage 2: 精确校验包围盒内有效行（交由标准库 SIMD memcmp 加速）。
    for r in y0..y1 {
        let p_start = r * prev_stride + x_byte;
        let c_start = r * curr_stride + x_byte;
        if prev[p_start..p_start + span_bytes] != curr[c_start..c_start + span_bytes] {
            return false;
        }
    }
    true
}

/// 基于两级稀疏缓存行指纹 + 硬件脏矩形包围盒的高速帧等价判定（100% 精确、零误判）。
pub fn frames_visually_identical_fast(prev: &CapturedFrame, curr: &CapturedFrame) -> bool {
    if prev.display_id != curr.display_id
        || prev.width != curr.width
        || prev.height != curr.height
        || prev.pixel_format != curr.pixel_format
        || prev.width == 0
        || prev.height == 0
    {
        return false;
    }
    let w = prev.width as usize;
    let h = prev.height as usize;
    let bbox = compute_bounding_box(&curr.dirty_rects, prev.width, prev.height);
    let (x0, y0, bw, bh) = match bbox {
        Some(r) => (
            r.x as usize,
            r.y as usize,
            r.width as usize,
            r.height as usize,
        ),
        None => (0, 0, w, h),
    };
    let y1 = y0 + bh;

    match prev.pixel_format {
        PixelFormat::Bgra8 => plane_region_identical(
            &prev.data,
            prev.stride as usize,
            &curr.data,
            curr.stride as usize,
            x0.saturating_mul(4),
            bw.saturating_mul(4),
            y0,
            y1,
        ),
        PixelFormat::Nv12 => {
            let p_uv = (prev.stride as usize).checked_mul(h);
            let c_uv = (curr.stride as usize).checked_mul(h);
            let (Some(p_uv_off), Some(c_uv_off)) = (p_uv, c_uv) else {
                return false;
            };
            let uv_x = (x0 / 2) * 2;
            let uv_span = ((x0 + bw).div_ceil(2) * 2).saturating_sub(uv_x);
            let uv_y0 = y0 / 2;
            let uv_y1 = y1.div_ceil(2);
            plane_region_identical(
                &prev.data,
                prev.stride as usize,
                &curr.data,
                curr.stride as usize,
                x0,
                bw,
                y0,
                y1,
            ) && plane_region_identical(
                prev.data.get(p_uv_off..).unwrap_or(&[]),
                prev.stride as usize,
                curr.data.get(c_uv_off..).unwrap_or(&[]),
                curr.stride as usize,
                uv_x,
                uv_span,
                uv_y0,
                uv_y1,
            )
        }
        PixelFormat::I420 => {
            let uv_w = w.div_ceil(2);
            let uv_h = h.div_ceil(2);
            let (Some(y_len), Some(uv_len)) = (w.checked_mul(h), uv_w.checked_mul(uv_h)) else {
                return false;
            };
            let uv_x0 = x0 / 2;
            let uv_span = (x0 + bw).div_ceil(2).saturating_sub(uv_x0);
            let uv_y0 = y0 / 2;
            let uv_y1 = y1.div_ceil(2);
            let Some(v_off) = y_len.checked_add(uv_len) else {
                return false;
            };
            plane_region_identical(&prev.data, w, &curr.data, w, x0, bw, y0, y1)
                && plane_region_identical(
                    prev.data.get(y_len..).unwrap_or(&[]),
                    uv_w,
                    curr.data.get(y_len..).unwrap_or(&[]),
                    uv_w,
                    uv_x0,
                    uv_span,
                    uv_y0,
                    uv_y1,
                )
                && plane_region_identical(
                    prev.data.get(v_off..).unwrap_or(&[]),
                    uv_w,
                    curr.data.get(v_off..).unwrap_or(&[]),
                    uv_w,
                    uv_x0,
                    uv_span,
                    uv_y0,
                    uv_y1,
                )
        }
        PixelFormat::P010 | PixelFormat::Yuv444 => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_bgra_frame(w: u32, h: u32, fill: u8, dirty_rects: Vec<DirtyRect>) -> CapturedFrame {
        let stride = w * 4;
        CapturedFrame {
            display_id: 0,
            width: w,
            height: h,
            stride,
            pixel_format: PixelFormat::Bgra8,
            capture_timestamp_us: 1,
            dirty_rects,
            data: vec![fill; (stride * h) as usize],
            cursor: None,
        }
    }

    #[test]
    fn inline_dirty_rects_folds_overflow_into_bounding_box() {
        let mut rects = InlineDirtyRects::new();
        for i in 0..24u32 {
            rects.push(DirtyRect {
                x: i * 10,
                y: i * 5,
                width: 8,
                height: 4,
            });
        }
        assert!(rects.is_overflowed());
        assert_eq!(rects.as_slice().len(), INLINE_DIRTY_RECT_CAP);
        assert_eq!(
            rects.bounding_box(),
            Some(DirtyRect {
                x: 0,
                y: 0,
                width: 238,
                height: 119,
            })
        );
    }

    #[test]
    fn dirty_region_authoritatively_clean_requires_metadata() {
        let unknown = DirtyRegion::unknown();
        assert!(!unknown.is_authoritatively_clean());

        let clean = DirtyRegion {
            has_metadata: true,
            dirty: InlineDirtyRects::new(),
            moves: InlineDirtyRects::new(),
        };
        assert!(clean.is_authoritatively_clean());
    }

    #[test]
    fn fast_compare_detects_single_pixel_change_and_accepts_identical() {
        let prev = mk_bgra_frame(1920, 1080, 42, Vec::new());
        let mut curr = prev.clone();
        assert!(frames_visually_identical_fast(&prev, &curr));

        // 改动位于 1200,700 处并携带精确脏矩形包围盒。
        let idx = (700 * 1920 + 1200) * 4;
        curr.data[idx] = 99;
        curr.dirty_rects = vec![DirtyRect {
            x: 1200,
            y: 700,
            width: 1,
            height: 1,
        }];
        assert!(!frames_visually_identical_fast(&prev, &curr));
    }
}
