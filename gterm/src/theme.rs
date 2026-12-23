//! 配色与字体。

use cpui::{Color, FontSet, FontSpec, Theme};
use rio_vt::config::colors::{AnsiColor, ColorRgb, NamedColor};

use crate::config::Settings;

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::hex(((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// 主题 id（调试与测试用）
    #[allow(dead_code)]
    pub id: &'static str,
    pub bg: Color,
    pub fg: Color,
    pub cursor: Color,
    pub selection: Color,
    pub ansi: [Color; 16],
    pub chrome_bg: Color,
    pub chrome_fg: Color,
    pub chrome_dim: Color,
    pub accent: Color,
    pub border: Color,
}

pub const THEMES: &[(&str, &str)] = &[
    ("gterm-dark", "gterm 深色"),
    ("solarized-dark", "Solarized Dark"),
    ("gruvbox-dark", "Gruvbox Dark"),
];

pub fn palette(id: &str) -> Palette {
    match id {
        "solarized-dark" => Palette {
            id: "solarized-dark",
            bg: rgb(0x00, 0x2b, 0x36),
            fg: rgb(0x83, 0x94, 0x96),
            cursor: rgb(0x93, 0xa1, 0xa1),
            selection: rgb(0x0a, 0x3d, 0x4a),
            ansi: [
                rgb(0x07, 0x36, 0x42),
                rgb(0xdc, 0x32, 0x2f),
                rgb(0x85, 0x99, 0x00),
                rgb(0xb5, 0x89, 0x00),
                rgb(0x26, 0x8b, 0xd2),
                rgb(0xd3, 0x36, 0x82),
                rgb(0x2a, 0xa1, 0x98),
                rgb(0xee, 0xe8, 0xd5),
                rgb(0x00, 0x2b, 0x36),
                rgb(0xcb, 0x4b, 0x16),
                rgb(0x58, 0x6e, 0x75),
                rgb(0x65, 0x7b, 0x83),
                rgb(0x83, 0x94, 0x96),
                rgb(0x6c, 0x71, 0xc4),
                rgb(0x93, 0xa1, 0xa1),
                rgb(0xfd, 0xf6, 0xe3),
            ],
            chrome_bg: rgb(0x00, 0x24, 0x2d),
            chrome_fg: rgb(0x93, 0xa1, 0xa1),
            chrome_dim: rgb(0x58, 0x6e, 0x75),
            accent: rgb(0x26, 0x8b, 0xd2),
            border: rgb(0x0a, 0x3d, 0x4a),
        },
        "gruvbox-dark" => Palette {
            id: "gruvbox-dark",
            bg: rgb(0x28, 0x28, 0x28),
            fg: rgb(0xeb, 0xdb, 0xb2),
            cursor: rgb(0xfe, 0x80, 0x19),
            selection: rgb(0x50, 0x49, 0x45),
            ansi: [
                rgb(0x28, 0x28, 0x28),
                rgb(0xcc, 0x24, 0x1d),
                rgb(0x98, 0x97, 0x1a),
                rgb(0xd7, 0x99, 0x21),
                rgb(0x45, 0x85, 0x88),
                rgb(0xb1, 0x62, 0x86),
                rgb(0x68, 0x9d, 0x6a),
                rgb(0xa8, 0x99, 0x84),
                rgb(0x92, 0x83, 0x74),
                rgb(0xfb, 0x49, 0x34),
                rgb(0xb8, 0xbb, 0x26),
                rgb(0xfa, 0xbd, 0x2f),
                rgb(0x83, 0xa5, 0x98),
                rgb(0xd3, 0x86, 0x9b),
                rgb(0x8e, 0xc0, 0x7c),
                rgb(0xeb, 0xdb, 0xb2),
            ],
            chrome_bg: rgb(0x1d, 0x20, 0x21),
            chrome_fg: rgb(0xd5, 0xc4, 0xa1),
            chrome_dim: rgb(0x92, 0x83, 0x74),
            accent: rgb(0xfa, 0xbd, 0x2f),
            border: rgb(0x3c, 0x38, 0x36),
        },
        // 默认：gterm-dark
        _ => Palette {
            id: "gterm-dark",
            bg: rgb(0x1b, 0x1b, 0x1f),
            fg: rgb(0xd8, 0xd8, 0xd8),
            cursor: rgb(0xc8, 0xc8, 0xc8),
            selection: rgb(0x33, 0x44, 0x55),
            ansi: [
                rgb(0x1b, 0x1b, 0x1f),
                rgb(0xcc, 0x40, 0x43),
                rgb(0x4c, 0xaf, 0x50),
                rgb(0xc0, 0xa3, 0x6b),
                rgb(0x34, 0x8a, 0xdd),
                rgb(0xa8, 0x5f, 0xd0),
                rgb(0x22, 0xa5, 0xa5),
                rgb(0xc8, 0xc8, 0xc8),
                rgb(0x6b, 0x6b, 0x74),
                rgb(0xff, 0x6b, 0x6b),
                rgb(0x8c, 0xd8, 0x7c),
                rgb(0xff, 0xd7, 0x66),
                rgb(0x74, 0xb8, 0xff),
                rgb(0xd4, 0x9a, 0xff),
                rgb(0x5c, 0xd8, 0xd8),
                rgb(0xff, 0xff, 0xff),
            ],
            chrome_bg: rgb(0x23, 0x23, 0x29),
            chrome_fg: rgb(0xc8, 0xc8, 0xc8),
            chrome_dim: rgb(0x8a, 0x8a, 0x94),
            accent: rgb(0x74, 0xb8, 0xff),
            border: rgb(0x35, 0x35, 0x3d),
        },
    }
}

/// rio-vt 的 AnsiColor → cpui 颜色
pub fn ansi_color(color: AnsiColor, default: Color, palette: &Palette) -> Color {
    match color {
        AnsiColor::Named(named) => match named {
            NamedColor::Black => palette.ansi[0],
            NamedColor::Red => palette.ansi[1],
            NamedColor::Green => palette.ansi[2],
            NamedColor::Yellow => palette.ansi[3],
            NamedColor::Blue => palette.ansi[4],
            NamedColor::Magenta => palette.ansi[5],
            NamedColor::Cyan => palette.ansi[6],
            NamedColor::White => palette.ansi[7],
            NamedColor::LightBlack => palette.ansi[8],
            NamedColor::LightRed => palette.ansi[9],
            NamedColor::LightGreen => palette.ansi[10],
            NamedColor::LightYellow => palette.ansi[11],
            NamedColor::LightBlue => palette.ansi[12],
            NamedColor::LightMagenta => palette.ansi[13],
            NamedColor::LightCyan => palette.ansi[14],
            NamedColor::LightWhite => palette.ansi[15],
            // Foreground / Background / Cursor / Dim* 之类：用默认色兜底
            _ => default,
        },
        AnsiColor::Spec(ColorRgb { r, g, b }) => rgb(r, g, b),
        AnsiColor::Indexed(index) => {
            if (index as usize) < 16 {
                palette.ansi[index as usize]
            } else if index >= 232 {
                let v = 8 + (index - 232) * 10;
                rgb(v, v, v)
            } else {
                let i = index - 16;
                let steps = [0u8, 95, 135, 175, 215, 255];
                rgb(
                    steps[(i / 36) as usize],
                    steps[((i % 36) / 6) as usize],
                    steps[(i % 6) as usize],
                )
            }
        }
    }
}

/// 由终端配色派生 cpui 的界面主题，让侧栏/标签栏/弹窗继承同一套色板。
pub fn chrome_theme(palette: &Palette) -> Theme {
    let mut theme = Theme::dark().with_font_size(13.0);
    theme.background = palette.chrome_bg;
    theme.foreground = palette.chrome_fg;
    theme.surface = palette.chrome_bg;
    theme.muted = palette.border.mix(palette.chrome_bg, 0.55);
    theme.muted_foreground = palette.chrome_dim;
    theme.border = palette.border;
    theme.border_strong = palette.chrome_dim;
    theme.accent = palette.accent;
    theme.accent_hover = palette.accent.mix(palette.chrome_fg, 0.15);
    theme.accent_active = palette.accent.mix(palette.bg, 0.2);
    theme.accent_foreground = palette.bg;
    theme.ring = palette.accent.alpha(0.28);
    theme.selection = palette.accent.alpha(0.22);
    theme
}

/// 构建等宽字体栈：自定义字体文件 > 常见系统等宽字体；CJK 由 fontconfig 回退。
pub fn build_fonts(settings: &Settings) -> (FontSet, Vec<String>) {
    let mut set = FontSet::default();
    let mut loaded = Vec::new();
    let mut mono = Vec::new();
    if let Some(path) = settings.font_path.as_ref().filter(|p| !p.trim().is_empty()) {
        let expanded = crate::config::expand_tilde(path);
        if std::path::Path::new(&expanded).is_file() {
            mono.push(FontSpec::Path(expanded.clone().into()));
            loaded.push(format!("自定义 {expanded}"));
        } else {
            eprintln!("[theme] 自定义字体 {expanded} 不存在");
        }
    }
    for name in [
        "JetBrains Mono",
        "JetBrainsMono Nerd Font Mono",
        "MesloLGL Nerd Font Mono",
        "FantasqueSansM Nerd Font Mono",
        "Noto Sans Mono",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "monospace",
    ] {
        mono.push(FontSpec::Name(name.to_owned()));
    }
    set.mono = mono;
    set.cjk_language = Some("zh-CN".to_owned());
    if loaded.is_empty() {
        loaded.push("系统等宽字体栈 + CPUI 内置回退".to_owned());
    }
    (set, loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_is_reachable_by_id() {
        for (id, _) in THEMES {
            let p = palette(id);
            assert_eq!(p.id, *id);
        }
    }

    #[test]
    fn unknown_theme_falls_back_to_default() {
        assert_eq!(palette("nope").id, "gterm-dark");
    }

    #[test]
    fn indexed_colors_cover_cube_and_grayscale() {
        let p = palette("gterm-dark");
        assert_eq!(ansi_color(AnsiColor::Indexed(1), p.fg, &p), p.ansi[1]);
        assert_eq!(ansi_color(AnsiColor::Indexed(16), p.fg, &p), rgb(0, 0, 0));
        assert_eq!(
            ansi_color(AnsiColor::Indexed(255), p.fg, &p),
            rgb(238, 238, 238)
        );
        assert_eq!(
            ansi_color(AnsiColor::Spec(ColorRgb { r: 1, g: 2, b: 3 }), p.fg, &p),
            rgb(1, 2, 3)
        );
    }
}
