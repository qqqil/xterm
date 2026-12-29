//! 终端网格绘制：直接把 rio-vt 的网格画到 cpui 的 `Frame` 上。
//!
//! 这里不再维护任何「行形状缓存」——cpui 的渲染器自带字形缓存、损伤区域与文字
//! 排版，网格只需要按单元格调用 `Frame::cell_char` 和矩形填充。

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::session::SessionListener;
use cpui::{Color, Font, FontSystem, Frame, Metrics, Rect};
use rio_vt::ansi::CursorShape;
use rio_vt::crosswords::pos::{Column, Line, Pos, Side};
use rio_vt::crosswords::style::StyleFlags;
use rio_vt::crosswords::{Crosswords, Mode};
use rio_vt::selection::SelectionRange;

use crate::config::Settings;
use crate::session::Session;
use crate::theme::{ansi_color, Palette};

/// 决定分页内容是否需要重绘的全部输入；内容不变时 `value()` 给出同一个值。
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct PaneRevision {
    /// 终端内容、滚动位置、选区、尺寸的版本号
    pub content: u64,
    /// 光标闪烁相位
    pub cursor_on: bool,
    /// IME 预编辑串版本号
    pub preedit: u64,
    /// 主题与字号版本号
    pub settings: u64,
    /// 缩放系数的位模式
    pub scale_bits: u32,
    /// 字体系统版本号（回退字体加载后会变）
    pub fonts: u64,
}

impl PaneRevision {
    pub fn value(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

/// 终端网格的度量（逻辑像素）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellMetrics {
    pub cell_w: f32,
    pub row_h: f32,
    pub ascent: f32,
}

impl CellMetrics {
    fn from_metrics(m: Metrics, font_size: f32) -> Self {
        let cell_w = m.cell.max(1.0);
        let row_h = (m.ascent + m.descent).ceil().max(font_size).max(1.0);
        Self {
            cell_w,
            row_h,
            ascent: m.ascent,
        }
    }
}

/// 在 `ui` 阶段测量网格尺寸（与绘制时的 `Frame::metrics` 结果一致）
pub fn measure(fonts: &FontSystem, font: Font, scale: f32) -> CellMetrics {
    let m = fonts.metrics(font).on_pixel_grid(scale);
    CellMetrics::from_metrics(m, font.size)
}

#[derive(Clone, Copy)]
struct CellInfo {
    fg: Color,
    bg: Color,
    ch: char,
    wide: bool,
    spacer: bool,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
}

/// 一次绘制需要的网格快照（锁内收集，锁外绘制）
struct GridSnapshot {
    count: usize,
    offset: usize,
    history: usize,
    cursor: Pos,
    cursor_shape: CursorShape,
}

thread_local! {
    /// 复用的单元格快照缓冲，避免每帧分配
    static SCRATCH: RefCell<Vec<CellInfo>> = const { RefCell::new(Vec::new()) };
}

static PAINTS: AtomicU64 = AtomicU64::new(0);

/// 终端网格被实际重绘的次数（开发统计用：与帧数对比可以看出省了多少次重绘）
pub fn paint_count() -> u64 {
    PAINTS.load(Ordering::Relaxed)
}

/// 锁内收集：把可见网格拍成快照，之后的绘制不再碰终端状态
fn collect_grid(
    term: &Crosswords<SessionListener>,
    cells: &mut Vec<CellInfo>,
    cols: usize,
    rows: usize,
    palette: &Palette,
) -> GridSnapshot {
    let visible = term.visible_rows();
    let offset = term.display_offset();
    let range: Option<SelectionRange> = term.selection.as_ref().and_then(|s| s.to_range(term));
    let count = visible.len().min(rows);
    cells.reserve(count * cols);
    for (row_index, row) in visible.iter().enumerate().take(count) {
        let line = Line(row_index as i32 - offset as i32);
        for col in 0..cols {
            let square = row.inner.get(col).copied().unwrap_or_default();
            let style = term.grid.style_of(&square);
            let inverse = style.flags.contains(StyleFlags::INVERSE);
            let mut fg = ansi_color(style.fg, palette.fg, palette);
            let mut bg = ansi_color(style.bg, palette.bg, palette);
            if inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            if range
                .map(|r| r.contains(Pos::new(line, Column(col))))
                .unwrap_or(false)
            {
                bg = palette.selection;
            }
            cells.push(CellInfo {
                fg,
                bg,
                ch: square.c(),
                wide: square.is_wide(),
                spacer: square.is_spacer(),
                bold: style.flags.contains(StyleFlags::BOLD),
                italic: style.flags.contains(StyleFlags::ITALIC),
                underline: style.flags.intersects(StyleFlags::ALL_UNDERLINES),
                strikeout: style.flags.contains(StyleFlags::STRIKEOUT),
            });
        }
    }
    GridSnapshot {
        count,
        offset,
        history: term.history_size(),
        cursor: term.grid.cursor.pos,
        cursor_shape: term.cursor_shape,
    }
}

/// 绘制当前活动终端的可见网格、光标、滚动条与 IME 预编辑串。
///
/// `rect` 是自定义区域的窗口逻辑坐标；`cursor_on` 由 `ui` 阶段按闪烁相位算好。
#[allow(clippy::too_many_arguments)]
pub fn paint_terminal(
    frame: &mut Frame<'_>,
    rect: Rect,
    session: &Session,
    palette: &Palette,
    settings: &Settings,
    cursor_on: bool,
    scale: f32,
) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let font = Font::mono(settings.font_size);
    let metrics = frame.metrics(font).on_pixel_grid(scale);
    let cm = CellMetrics::from_metrics(metrics, font.size);
    let cols = session.cols;
    let rows = session.rows;

    PAINTS.fetch_add(1, Ordering::Relaxed);
    frame.rect(rect, palette.bg);

    SCRATCH.with(|scratch| {
        let mut cells = scratch.borrow_mut();
        cells.clear();
        // 锁内只收集快照：读线程解析输出也要这把锁，不能在绘制期间一直占着
        let snap = session.with_term(|term| collect_grid(term, &mut cells, cols, rows, palette));

        for (row_index, row) in cells.chunks(cols).take(snap.count).enumerate() {
            let y = rect.y + row_index as f32 * cm.row_h;
            let baseline = y + cm.ascent;

            // 背景：连续同色合并成一个矩形
            let mut start = 0usize;
            for col in 1..=cols {
                if col == cols || row[col].bg != row[start].bg {
                    let bg = row[start].bg;
                    if bg != palette.bg {
                        let x = rect.x + start as f32 * cm.cell_w;
                        frame.rect_clipped(
                            Rect::new(x, y, (col - start) as f32 * cm.cell_w, cm.row_h),
                            0.0,
                            bg,
                            rect,
                        );
                    }
                    start = col;
                }
            }

            // 文本：逐格交给 cell_char（宽字符占 2 格，盒绘/块元素自动贴合像素网格）
            for (col, info) in row.iter().enumerate() {
                if info.spacer || info.ch == '\0' || info.ch == ' ' || info.ch.is_control() {
                    continue;
                }
                let mut glyph_font = font;
                if info.bold {
                    glyph_font = glyph_font.bold();
                }
                if info.italic {
                    glyph_font = glyph_font.italic();
                }
                let span = if info.wide { 2 } else { 1 };
                let x = rect.x + col as f32 * cm.cell_w;
                frame.cell_char(
                    glyph_font,
                    (x, baseline),
                    cm.cell_w,
                    span,
                    info.ch,
                    info.fg,
                    rect,
                );
            }

            // 下划线 / 删除线：按连续段合并
            for kind in [Decoration::Underline, Decoration::Strikeout] {
                let mut start: Option<usize> = None;
                for col in 0..=cols {
                    let active = col < cols
                        && match kind {
                            Decoration::Underline => row[col].underline,
                            Decoration::Strikeout => row[col].strikeout,
                        };
                    match (start, active) {
                        (None, true) => start = Some(col),
                        (Some(from), false) => {
                            let dy = match kind {
                                Decoration::Underline => cm.row_h - 2.0,
                                Decoration::Strikeout => cm.row_h * 0.5,
                            };
                            frame.rect_clipped(
                                Rect::new(
                                    rect.x + from as f32 * cm.cell_w,
                                    y + dy,
                                    (col - from) as f32 * cm.cell_w,
                                    1.0,
                                ),
                                0.0,
                                row[from].fg,
                                rect,
                            );
                            start = None;
                        }
                        _ => {}
                    }
                }
            }
        }

        // 光标
        if snap.offset == 0 && cursor_on {
            let cursor_row = snap.cursor.row.0;
            let cursor_col = snap.cursor.col.0;
            if cursor_row >= 0 && (cursor_row as usize) < rows && cursor_col < cols {
                let cell_rect = Rect::new(
                    rect.x + cursor_col as f32 * cm.cell_w,
                    rect.y + cursor_row as f32 * cm.row_h,
                    cm.cell_w,
                    cm.row_h,
                );
                match snap.cursor_shape {
                    CursorShape::Block => {
                        frame.rect_clipped(cell_rect, 0.0, palette.cursor.alpha(0.6), rect);
                    }
                    CursorShape::Underline | CursorShape::Beam => {
                        let h = if snap.cursor_shape == CursorShape::Underline {
                            2.0
                        } else {
                            cm.cell_w * 0.15
                        };
                        let w = if snap.cursor_shape == CursorShape::Beam {
                            cm.cell_w * 0.15
                        } else {
                            cm.cell_w
                        };
                        let bar =
                            Rect::new(cell_rect.x, cell_rect.y + (cm.row_h - h).max(0.0), w, h);
                        frame.rect_clipped(bar, 0.0, palette.cursor, rect);
                    }
                    _ => {
                        frame.rect_clipped(cell_rect, 0.0, palette.cursor.alpha(0.6), rect);
                    }
                }
            }
        }

        // 滚动条
        if let Some(track) = scrollbar_rect(rect) {
            let history = snap.history;
            if history > 0 {
                let thumb_h = thumb_height(track, rows, history);
                let travel = (track.h - thumb_h).max(1.0);
                let ratio = 1.0 - (snap.offset as f32 / history as f32).clamp(0.0, 1.0);
                let thumb = Rect::new(track.x, track.y + travel * ratio, track.w, thumb_h);
                frame.rounded(track, 2.0, palette.chrome_dim.alpha(0.25));
                frame.rounded(thumb, 2.0, palette.chrome_dim.alpha(0.8));
            }
        }
    });

    // IME 预编辑串
    if let Some(preedit) = session.preedit.as_ref().filter(|p| !p.is_empty()) {
        let width = (preedit.chars().count() as f32 + 2.0) * cm.cell_w;
        let box_rect = Rect::new(
            rect.x + 4.0,
            rect.y + rect.h - cm.row_h - 4.0,
            width.min(rect.w),
            cm.row_h,
        );
        frame.rounded(box_rect, 3.0, palette.chrome_bg);
        frame.rect_clipped(
            Rect::new(box_rect.x, box_rect.y, box_rect.w, 1.0),
            0.0,
            palette.accent,
            rect,
        );
        frame.rect_clipped(
            Rect::new(box_rect.x, box_rect.y + box_rect.h - 1.0, box_rect.w, 1.0),
            0.0,
            palette.accent,
            rect,
        );
        frame.rect_clipped(
            Rect::new(box_rect.x, box_rect.y, 1.0, box_rect.h),
            0.0,
            palette.accent,
            rect,
        );
        frame.rect_clipped(
            Rect::new(box_rect.x + box_rect.w - 1.0, box_rect.y, 1.0, box_rect.h),
            0.0,
            palette.accent,
            rect,
        );
        frame.text(
            font,
            (box_rect.x + cm.cell_w * 0.5, box_rect.y + cm.ascent),
            preedit,
            palette.chrome_fg,
            rect,
        );
    }
}

#[derive(Clone, Copy)]
enum Decoration {
    Underline,
    Strikeout,
}

/// 窗口坐标 → 网格单元格（标题栏/状态栏之外的区域坐标）
pub fn cell_at(
    area: Rect,
    cm: &CellMetrics,
    position: (f32, f32),
    cols: usize,
    rows: usize,
) -> (usize, usize) {
    let col = ((position.0 - area.x) / cm.cell_w).floor();
    let row = ((position.1 - area.y) / cm.row_h).floor();
    let col = col.clamp(0.0, cols.saturating_sub(1) as f32) as usize;
    let row = row.clamp(0.0, rows.saturating_sub(1) as f32) as usize;
    (col, row)
}

/// 选区端点：返回 (列, 行, 所在半格)
pub fn selection_point(
    area: Rect,
    cm: &CellMetrics,
    position: (f32, f32),
    offset: usize,
    cols: usize,
    rows: usize,
) -> (Pos, Side) {
    let (col, row) = cell_at(area, cm, position, cols, rows);
    let point = Pos::new(Line(row as i32 - offset as i32), Column(col));
    let side = if position.0 - (area.x + col as f32 * cm.cell_w) < cm.cell_w / 2.0 {
        Side::Left
    } else {
        Side::Right
    };
    (point, side)
}

pub fn scrollbar_rect(area: Rect) -> Option<Rect> {
    if area.w < 60.0 {
        return None;
    }
    Some(Rect::new(area.x + area.w - 8.0, area.y, 6.0, area.h))
}

pub fn thumb_height(track: Rect, rows: usize, history: usize) -> f32 {
    let total = (rows + history).max(1) as f32;
    (track.h * rows as f32 / total).max(24.0)
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// 从终端状态读取一些绘制/交互需要的快照
pub struct TermSnapshot {
    pub mode: Mode,
    pub offset: usize,
    pub cursor: Pos,
}

/// 是否有非空选区：只看选区范围，不物化选区文本
pub fn has_selection_range(term: &Crosswords<SessionListener>) -> bool {
    term.selection
        .as_ref()
        .and_then(|s| s.to_range(term))
        .is_some()
}

pub fn snapshot(term: &Crosswords<SessionListener>) -> TermSnapshot {
    TermSnapshot {
        mode: term.mode(),
        offset: term.display_offset(),
        cursor: term.grid.cursor.pos,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term() -> Crosswords<SessionListener> {
        use rio_vt::crosswords::CrosswordsSize;
        use rio_vt::event::WindowId;
        let (listener, _replies, _pending) = crate::session::test_listener();
        Crosswords::new(
            CrosswordsSize::new(10, 3),
            CursorShape::Block,
            listener,
            WindowId::from(1),
            0,
            10,
        )
    }

    #[test]
    fn has_selection_range_is_false_without_or_with_an_empty_selection() {
        use rio_vt::selection::{Selection, SelectionType};
        let mut term = term();
        assert!(!has_selection_range(&term));
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Pos::new(Line(0), Column(1)),
            Side::Left,
        ));
        assert!(!has_selection_range(&term));
    }

    #[test]
    fn has_selection_range_is_true_after_a_drag() {
        use rio_vt::selection::{Selection, SelectionType};
        let mut term = term();
        let mut selection = Selection::new(
            SelectionType::Simple,
            Pos::new(Line(0), Column(1)),
            Side::Left,
        );
        selection.update(Pos::new(Line(0), Column(4)), Side::Right);
        term.selection = Some(selection);
        assert!(has_selection_range(&term));
    }

    fn revision() -> PaneRevision {
        PaneRevision {
            content: 7,
            cursor_on: true,
            preedit: 1,
            settings: 2,
            scale_bits: 1.0f32.to_bits(),
            fonts: 3,
        }
    }

    #[test]
    fn pane_revision_is_stable_when_nothing_changed() {
        let rev = revision();
        assert_eq!(rev.value(), rev.value());
        assert_eq!(rev.value(), revision().value());
    }

    #[test]
    fn pane_revision_changes_with_every_input() {
        let base = revision();
        let changed = [
            PaneRevision { content: 8, ..base },
            PaneRevision {
                cursor_on: false,
                ..base
            },
            PaneRevision { preedit: 2, ..base },
            PaneRevision {
                settings: 3,
                ..base
            },
            PaneRevision {
                scale_bits: 2.0f32.to_bits(),
                ..base
            },
            PaneRevision { fonts: 4, ..base },
        ];
        for rev in changed {
            assert_ne!(rev.value(), base.value());
        }
    }

    #[test]
    fn cell_at_clamps_to_grid() {
        let area = Rect::new(0.0, 0.0, 80.0, 40.0);
        let cm = CellMetrics {
            cell_w: 10.0,
            row_h: 20.0,
            ascent: 15.0,
        };
        assert_eq!(cell_at(area, &cm, (15.0, 25.0), 8, 2), (1, 1));
        assert_eq!(cell_at(area, &cm, (-5.0, -5.0), 8, 2), (0, 0));
        assert_eq!(cell_at(area, &cm, (999.0, 999.0), 8, 2), (7, 1));
    }

    #[test]
    fn thumb_height_respects_minimum() {
        let track = Rect::new(0.0, 0.0, 6.0, 100.0);
        assert_eq!(thumb_height(track, 10, 0), 100.0);
        assert_eq!(thumb_height(track, 10, 10), 50.0);
        assert_eq!(thumb_height(track, 1, 100_000), 24.0);
    }

    #[test]
    fn truncate_adds_ellipsis() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 5), "hello…");
    }
}
