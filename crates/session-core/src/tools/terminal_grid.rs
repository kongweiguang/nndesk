//! 纯 Rust 零平台依赖终端屏幕字符网格引擎（基于 `vte`），供 `nndesk-ui` 原生 GPUI 终端视图直接渲染。
//!
//! @author kongweiguang

use std::collections::VecDeque;

use vte::Parser;

use crate::tools::terminal_ansi::GridPerformer;

/// 默认最大滚屏回溯历史行数。
pub const DEFAULT_SCROLLBACK_LINES: usize = 2_000;

/// 终端单元格前景或背景颜色语义，支持默认色、16 色 ANSI、256 色调色板与 24-bit TrueColor。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum TerminalColor {
    #[default]
    Default,
    /// 标准 0..=15 ANSI 颜色索引。
    Ansi(u8),
    /// 0..=255 xterm 256 色调色板索引。
    Indexed(u8),
    /// 24-bit RGB 真彩。
    Rgb(u8, u8, u8),
}

impl TerminalColor {
    /// 将 xterm 256 色索引（16..=255）映射为精确 `(R, G, B)`，0..=15 交由 UI 主题按深浅色板渲染。
    pub const fn indexed_to_rgb(index: u8) -> Option<(u8, u8, u8)> {
        if index < 16 {
            return None;
        }
        if index < 232 {
            let idx = index - 16;
            let r_i = idx / 36;
            let g_i = (idx % 36) / 6;
            let b_i = idx % 6;
            let r = if r_i == 0 { 0 } else { 55 + r_i * 40 };
            let g = if g_i == 0 { 0 } else { 55 + g_i * 40 };
            let b = if b_i == 0 { 0 } else { 55 + b_i * 40 };
            Some((r, g, b))
        } else {
            let gray = 8 + (index - 232) * 10;
            Some((gray, gray, gray))
        }
    }
}

/// 终端单元格样式属性标志位。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct TerminalCellFlags {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
    pub strikethrough: bool,
    /// 当前格承载占 2 列的东亚宽字符主字形。
    pub wide: bool,
    /// 紧随宽字符右侧的占位副格（渲染时跳过绘制字符，仅参与背景与选区计算）。
    pub wide_spacer: bool,
}

/// 终端屏幕单个网格单元状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TerminalCell {
    pub ch: char,
    pub fg: TerminalColor,
    pub bg: TerminalColor,
    pub flags: TerminalCellFlags,
}

impl Default for TerminalCell {
    fn default() -> Self {
        Self::blank()
    }
}

impl TerminalCell {
    /// 返回空白默认样式单元格。
    pub const fn blank() -> Self {
        Self {
            ch: ' ',
            fg: TerminalColor::Default,
            bg: TerminalColor::Default,
            flags: TerminalCellFlags {
                bold: false,
                dim: false,
                italic: false,
                underline: false,
                inverse: false,
                strikethrough: false,
                wide: false,
                wide_spacer: false,
            },
        }
    }

    /// 以指定背景色构造擦除空白格（BCE 语义）。
    pub const fn blank_with_bg(bg: TerminalColor) -> Self {
        let mut cell = Self::blank();
        cell.bg = bg;
        cell
    }
}

/// 当前视口光标位置与可见性快照。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalCursor {
    pub row: u16,
    pub col: u16,
    pub visible: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ScreenBuffer {
    pub rows: usize,
    pub cols: usize,
    pub lines: Vec<Vec<TerminalCell>>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub saved_cursor: (usize, usize),
    pub wrap_pending: bool,
    pub scroll_top: usize,
    pub scroll_bottom: usize,
}

impl ScreenBuffer {
    /// 构造指定行列尺寸的空白屏幕缓冲。
    pub fn new(rows: usize, cols: usize) -> Self {
        let r = rows.max(1);
        let c = cols.max(2);
        Self {
            rows: r,
            cols: c,
            lines: vec![vec![TerminalCell::blank(); c]; r],
            cursor_row: 0,
            cursor_col: 0,
            saved_cursor: (0, 0),
            wrap_pending: false,
            scroll_top: 0,
            scroll_bottom: r - 1,
        }
    }

    /// 调整屏幕缓冲尺寸并钳制光标与滚动边界；当列宽收缩截断右边界上的双宽字符时自动清理残格。
    pub fn resize(&mut self, rows: usize, cols: usize) {
        let r = rows.max(1);
        let c = cols.max(2);
        for row in &mut self.lines {
            resize_row_cells(row, c);
        }
        self.lines.resize_with(r, || vec![TerminalCell::blank(); c]);
        self.rows = r;
        self.cols = c;
        self.cursor_row = self.cursor_row.min(r - 1);
        self.cursor_col = self.cursor_col.min(c - 1);
        self.saved_cursor.0 = self.saved_cursor.0.min(r - 1);
        self.saved_cursor.1 = self.saved_cursor.1.min(c - 1);
        self.scroll_top = 0;
        self.scroll_bottom = r - 1;
        self.wrap_pending = false;
    }
}

/// 调整单行单元格宽度，若新右边缘恰好停在失去 `wide_spacer` 的宽字符主格上则清空为空格。
fn resize_row_cells(row: &mut Vec<TerminalCell>, cols: usize) {
    let shrunk = cols < row.len();
    row.resize(cols, TerminalCell::blank());
    if shrunk && cols > 0 && row[cols - 1].flags.wide {
        row[cols - 1] = TerminalCell::blank_with_bg(row[cols - 1].bg);
    }
}

pub(crate) struct TerminalGridState {
    pub primary: ScreenBuffer,
    pub alt: ScreenBuffer,
    pub using_alt: bool,
    pub scrollback: VecDeque<Vec<TerminalCell>>,
    pub max_scrollback: usize,
    pub scroll_offset: usize,
    pub pen_fg: TerminalColor,
    pub pen_bg: TerminalColor,
    pub pen_flags: TerminalCellFlags,
    pub cursor_visible: bool,
    pub title: Option<String>,
}

impl TerminalGridState {
    pub fn active_buf(&self) -> &ScreenBuffer {
        if self.using_alt {
            &self.alt
        } else {
            &self.primary
        }
    }

    pub fn active_buf_mut(&mut self) -> &mut ScreenBuffer {
        if self.using_alt {
            &mut self.alt
        } else {
            &mut self.primary
        }
    }
}

/// 纯内存有状态终端屏幕网格模型：内部持有 `vte::Parser`，流式消费任意分片 UTF-8 / ANSI 转义字节流。
pub struct TerminalScreenGrid {
    parser: Parser,
    state: TerminalGridState,
}

impl TerminalScreenGrid {
    /// 创建指定初始行列尺寸与滚屏回溯容量的终端网格。
    pub fn new(rows: u16, cols: u16, max_scrollback: usize) -> Self {
        let r = usize::from(rows.max(1));
        let c = usize::from(cols.max(2));
        Self {
            parser: Parser::new(),
            state: TerminalGridState {
                primary: ScreenBuffer::new(r, c),
                alt: ScreenBuffer::new(r, c),
                using_alt: false,
                scrollback: VecDeque::new(),
                max_scrollback,
                scroll_offset: 0,
                pen_fg: TerminalColor::Default,
                pen_bg: TerminalColor::Default,
                pen_flags: TerminalCellFlags::default(),
                cursor_visible: true,
                title: None,
            },
        }
    }

    /// 流式喂入 PTY 输出字节块（自动跨包拼接半截 UTF-8 字符与未完结 CSI/OSC 控制序列）。
    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        let mut performer = GridPerformer {
            state: &mut self.state,
        };
        self.parser.advance(&mut performer, bytes);
    }

    /// 调整终端视口行列尺寸，同步缩放主屏幕与备用屏幕缓冲；
    /// 当主屏幕高度缩小时自动将顶部行推入 `scrollback`，保护底部活动提示符行不被截断（兼容重连两阶段 resize）。
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let r = usize::from(rows.max(1));
        let c = usize::from(cols.max(2));
        if r < self.state.primary.rows && self.state.primary.cursor_row >= r {
            let max_shift = self.state.primary.rows - r;
            let needed_shift = (self.state.primary.cursor_row + 1 - r).min(max_shift);
            for _ in 0..needed_shift {
                let mut popped = self.state.primary.lines.remove(0);
                resize_row_cells(&mut popped, c);
                if self.state.max_scrollback > 0 {
                    if self.state.scrollback.len() >= self.state.max_scrollback {
                        self.state.scrollback.pop_front();
                    }
                    self.state.scrollback.push_back(popped);
                }
            }
            self.state.primary.rows -= needed_shift;
            self.state.primary.cursor_row =
                self.state.primary.cursor_row.saturating_sub(needed_shift);
            self.state.primary.saved_cursor.0 = self
                .state
                .primary
                .saved_cursor
                .0
                .saturating_sub(needed_shift);
        }
        self.state.primary.resize(r, c);
        self.state.alt.resize(r, c);
        self.state.scroll_offset = self.state.scroll_offset.min(self.scrollback_len());
    }

    /// 返回当前视口行数。
    pub fn rows(&self) -> u16 {
        self.state.active_buf().rows as u16
    }

    /// 返回当前视口列数。
    pub fn cols(&self) -> u16 {
        self.state.active_buf().cols as u16
    }

    /// 返回当前是否处于全屏应用（如 `vim`/`htop`）备用屏幕模式。
    pub fn is_alternate_screen(&self) -> bool {
        self.state.using_alt
    }

    /// 返回主屏幕当前已累积的滚屏历史总行数（备用屏幕下返回 0）。
    pub fn scrollback_len(&self) -> usize {
        if self.state.using_alt {
            0
        } else {
            self.state.scrollback.len()
        }
    }

    /// 返回当前向上翻阅滚屏历史的偏移行数（`0` 表示紧贴最新底部）。
    pub fn scroll_offset(&self) -> usize {
        if self.state.using_alt {
            0
        } else {
            self.state.scroll_offset.min(self.state.scrollback.len())
        }
    }

    /// 设置滚屏偏移行数（自动钳制在 `0..=scrollback_len()` 区间）。
    pub fn set_scroll_offset(&mut self, offset: usize) {
        self.state.scroll_offset = offset.min(self.scrollback_len());
    }

    /// 按行增量滚动视口（正数向上翻看历史，负数向下回到最新输出）。
    pub fn scroll_by(&mut self, delta_lines: i32) {
        let current = self.scroll_offset() as i64;
        let next = (current + i64::from(delta_lines)).clamp(0, self.scrollback_len() as i64);
        self.state.scroll_offset = next as usize;
    }

    /// 返回最新 OSC 0/2 设置的终端标题（若存在）。
    pub fn title(&self) -> Option<&str> {
        self.state.title.as_deref()
    }

    /// 返回当前光标状态；当用户向上翻阅历史滚屏时自动隐藏光标以免错位闪烁。
    pub fn cursor(&self) -> TerminalCursor {
        let buf = self.state.active_buf();
        TerminalCursor {
            row: buf.cursor_row as u16,
            col: buf.cursor_col as u16,
            visible: self.state.cursor_visible && self.scroll_offset() == 0,
        }
    }

    /// 按当前滚屏位置读取视口第 `viewport_row` 行（`0..rows`）的单元格切片，零分配直接渲染。
    pub fn visible_row(&self, viewport_row: u16) -> Option<&[TerminalCell]> {
        let row_idx = usize::from(viewport_row);
        let buf = self.state.active_buf();
        if row_idx >= buf.rows {
            return None;
        }
        let offset = self.scroll_offset();
        if offset == 0 || self.state.using_alt {
            return buf.lines.get(row_idx).map(Vec::as_slice);
        }
        let sb_len = self.state.scrollback.len();
        let start_in_total = sb_len.saturating_sub(offset);
        let target = start_in_total + row_idx;
        if target < sb_len {
            self.state.scrollback.get(target).map(Vec::as_slice)
        } else {
            buf.lines.get(target - sb_len).map(Vec::as_slice)
        }
    }

    /// 提取视口内任意起止坐标（自动归一化先后顺序）之间的纯文本选区内容，用于鼠标拖拽复制。
    pub fn extract_selection_text(
        &self,
        start_row: u16,
        start_col: u16,
        end_row: u16,
        end_col: u16,
    ) -> String {
        let ((r0, c0), (r1, c1)) = if (start_row, start_col) <= (end_row, end_col) {
            ((start_row, start_col), (end_row, end_col))
        } else {
            ((end_row, end_col), (start_row, start_col))
        };
        let max_row = r1.min(self.rows().saturating_sub(1));
        let mut lines_out = Vec::new();
        for r in r0..=max_row {
            let Some(cells) = self.visible_row(r) else {
                continue;
            };
            if cells.is_empty() {
                continue;
            }
            let from_c = if r == r0 { usize::from(c0) } else { 0 };
            let to_c = if r == r1 {
                usize::from(c1).min(cells.len() - 1)
            } else {
                cells.len() - 1
            };
            if from_c > to_c || from_c >= cells.len() {
                lines_out.push(String::new());
                continue;
            }
            let mut line = String::new();
            for cell in &cells[from_c..=to_c] {
                if !cell.flags.wide_spacer {
                    line.push(cell.ch);
                }
            }
            lines_out.push(line.trim_end_matches(' ').to_owned());
        }
        lines_out.join("\n")
    }

    /// 清空主屏幕历史滚屏缓冲。
    pub fn clear_scrollback(&mut self) {
        self.state.scrollback.clear();
        self.state.scroll_offset = 0;
    }

    /// 完全重置终端解析器、屏幕内容与画笔属性（对应 `ESC c` RIS）。
    pub fn reset(&mut self) {
        let rows = self.rows();
        let cols = self.cols();
        let max_sb = self.state.max_scrollback;
        *self = Self::new(rows, cols, max_sb);
    }
}

/// 判断 Unicode 码点在等宽终端中是否占据 2 列宽度（覆盖 CJK 统一表意文字、全角符号与常用 Emoji）。
pub(crate) fn char_display_width(ch: char) -> usize {
    let u = ch as u32;
    if u < 0x1100 {
        return 1;
    }
    let is_wide = matches!(
        u,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD
    );
    if is_wide { 2 } else { 1 }
}
