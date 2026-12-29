//! 终端网格绘制：直接把 rio-vt 的网格画到 cpui 的 `Frame` 上。
//!
//! 这里不再维护任何「行形状缓存」——cpui 的渲染器自带字形缓存、损伤区域与文字
//! 排版，网格只需要按单元格调用 `Frame::cell_char` 和矩形填充。

use cpui::{Color, Font, FontSystem, Frame, Metrics, Rect};
use rio_vt::ansi::CursorShape;
use rio_vt::crosswords::pos::{Column, Line, Pos, Side};
use rio_vt::crosswords::style::StyleFlags;
use rio_vt::crosswords::{Crosswords, Mode};
use rio_vt::event::EventListener;
use rio_vt::selection::SelectionRange;

use crate::config::Settings;
use crate::session::{Session, TermState};
use crate::theme::{ansi_color, Palette};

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

    frame.rect(rect, palette.bg);

    let state = session.state.clone();
    let Ok(guard) = state.lock() else {
        return;
    };
    let TermState { term, .. } = &*guard;
    let visible = term.visible_rows();
    let offset = term.display_offset();
    let range: Option<SelectionRange> = term
        .selection
        .as_ref()
        .and_then(|s| s.to_range(term));
    let cursor = term.grid.cursor.pos;
    let cursor_shape = term.cursor_shape;

    let mut scratch: Vec<CellInfo> = Vec::with_capacity(cols);
    let count = visible.len().min(rows);
    for row_index in 0..count {
        let row = &visible[row_index];
        let line = Line(row_index as i32 - offset as i32);
        let y = rect.y + row_index as f32 * cm.row_h;
        let baseline = y + cm.ascent;
        scratch.clear();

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
            scratch.push(CellInfo {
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

        // 背景：连续同色合并成一个矩形
        let mut start = 0usize;
        for col in 1..=cols {
            if col == cols || scratch[col].bg != scratch[start].bg {
                let bg = scratch[start].bg;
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
        for (col, info) in scratch.iter().enumerate() {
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
            let cells = if info.wide { 2 } else { 1 };
            let x = rect.x + col as f32 * cm.cell_w;
            frame.cell_char(
                glyph_font,
                (x, baseline),
                cm.cell_w,
                cells,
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
                        Decoration::Underline => scratch[col].underline,
                        Decoration::Strikeout => scratch[col].strikeout,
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
                            scratch[from].fg,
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
    if offset == 0 && cursor_on {
        let cursor_row = cursor.row.0;
        let cursor_col = cursor.col.0;
        if cursor_row >= 0 && (cursor_row as usize) < rows && cursor_col < cols {
            let cell_rect = Rect::new(
                rect.x + cursor_col as f32 * cm.cell_w,
                rect.y + cursor_row as f32 * cm.row_h,
                cm.cell_w,
                cm.row_h,
            );
            match cursor_shape {
                CursorShape::Block => {
                    frame.rect_clipped(cell_rect, 0.0, palette.cursor.alpha(0.6), rect);
                }
                CursorShape::Underline | CursorShape::Beam => {
                    let h = if cursor_shape == CursorShape::Underline {
                        2.0
                    } else {
                        cm.cell_w * 0.15
                    };
                    let w = if cursor_shape == CursorShape::Beam {
                        cm.cell_w * 0.15
                    } else {
                        cm.cell_w
                    };
                    let bar = Rect::new(
                        cell_rect.x,
                        cell_rect.y + (cm.row_h - h).max(0.0),
                        w,
                        h,
                    );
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
        let history = term.history_size();
        if history > 0 {
            let thumb_h = thumb_height(track, rows, history);
            let travel = (track.h - thumb_h).max(1.0);
            let ratio = 1.0 - (offset as f32 / history as f32).clamp(0.0, 1.0);
            let thumb = Rect::new(track.x, track.y + travel * ratio, track.w, thumb_h);
            frame.rounded(track, 2.0, palette.chrome_dim.alpha(0.25));
            frame.rounded(thumb, 2.0, palette.chrome_dim.alpha(0.8));
        }
    }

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
        frame.rect_clipped(Rect::new(box_rect.x, box_rect.y, box_rect.w, 1.0), 0.0, palette.accent, rect);
        frame.rect_clipped(
            Rect::new(box_rect.x, box_rect.y + box_rect.h - 1.0, box_rect.w, 1.0),
            0.0,
            palette.accent,
            rect,
        );
        frame.rect_clipped(Rect::new(box_rect.x, box_rect.y, 1.0, box_rect.h), 0.0, palette.accent, rect);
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

pub fn snapshot<L: EventListener>(term: &Crosswords<L>) -> TermSnapshot {
    TermSnapshot {
        mode: term.mode(),
        offset: term.display_offset(),
        cursor: term.grid.cursor.pos,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
