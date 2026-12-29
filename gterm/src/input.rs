//! cpui 输入事件 → 终端字节序列。
//!
//! 这一层是「xterm.js 干的活」里最琐碎的部分：键位、修饰键、应用光标键模式、
//! bracketed paste、IME 上屏、鼠标上报（SGR / 传统 X10）。
//! PoC 阶段自己实现；将来要上 kitty 键盘协议之类，可以换成 `terminput`。

use cpui::{Key, KeyCode, Mods, Shortcut};
use rio_vt::crosswords::Mode;

/// 一次事件批次的编码结果
#[derive(Debug, Default, PartialEq)]
pub struct Encoded {
    /// 要写进 PTY 的字节
    pub bytes: Vec<u8>,
    /// 本帧上屏/键入的文本次数
    pub ime_commits: u64,
}

fn command(mods: Mods) -> bool {
    if cfg!(target_os = "macos") {
        mods.cmd
    } else {
        mods.ctrl
    }
}

/// 应用自己的快捷键（不发送给 PTY）
pub fn is_app_shortcut(shortcut: Shortcut) -> bool {
    let m = shortcut.mods;
    match shortcut.key {
        KeyCode::Named(Key::Tab) => m.ctrl || m.cmd,
        KeyCode::Char(c) => {
            let c = c.to_ascii_lowercase();
            let cmd = command(m);
            if cmd
                && m.shift
                && !m.alt
                && matches!(c, 't' | 'w' | 'n' | 'p' | 'b' | 'c' | 'r' | 'd' | 'e' | 'k')
            {
                return true;
            }
            if cmd && !m.alt && matches!(c, '=' | '+' | '-' | '0') {
                return true;
            }
            false
        }
        _ => false,
    }
}

/// Ctrl+Shift+C（或平台等价键）以及 Ctrl+Insert：复制选区，而不是发 SIGINT
pub fn is_copy_shortcut(shortcut: Shortcut) -> bool {
    let m = shortcut.mods;
    if command(m)
        && m.shift
        && !m.alt
        && matches!(shortcut.key, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c'))
    {
        return true;
    }
    !cfg!(target_os = "macos")
        && m.ctrl
        && !m.shift
        && !m.alt
        && matches!(shortcut.key, KeyCode::Named(Key::Insert))
}

/// cpui 处理粘贴的快捷键（文本已由框架放进 `text`）
pub fn is_paste_shortcut(shortcut: Shortcut) -> bool {
    match shortcut.key {
        KeyCode::Char(c) => {
            c.eq_ignore_ascii_case(&'v') && command(shortcut.mods) && !shortcut.mods.alt
        }
        KeyCode::Named(Key::Insert) => {
            !cfg!(target_os = "macos") && shortcut.mods.shift && !shortcut.mods.ctrl
        }
        _ => false,
    }
}

/// 无 Shift 的 Command/Ctrl+C：有选区时用于复制，无选区时仍是中断信号
pub fn is_plain_c_copy(shortcut: Shortcut) -> bool {
    let m = shortcut.mods;
    command(m)
        && !m.shift
        && !m.alt
        && matches!(shortcut.key, KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c'))
}

/// Shift+PageUp/PageDown/Home/End：滚回浏览
pub fn is_scroll_shortcut(shortcut: Shortcut) -> bool {
    shortcut.mods.shift
        && !shortcut.mods.ctrl
        && !shortcut.mods.alt
        && matches!(
            shortcut.key,
            KeyCode::Named(Key::PageUp | Key::PageDown | Key::Home | Key::End)
        )
}

/// 无 Ctrl/Alt/Cmd 的 Tab：终端聚焦时由应用取走写入 PTY；带修饰键的 Tab 留给标签切换。
pub fn is_plain_tab(shortcut: Shortcut) -> bool {
    shortcut.key == KeyCode::Named(Key::Tab)
        && !shortcut.mods.ctrl
        && !shortcut.mods.cmd
        && !shortcut.mods.alt
}

/// Ctrl/Cmd+Tab 切到下（或上）一个标签；其它 Tab 不切
pub fn tab_switch_step(shortcut: Shortcut) -> Option<i32> {
    let m = shortcut.mods;
    if shortcut.key == KeyCode::Named(Key::Tab) && command(m) {
        Some(if m.shift { -1 } else { 1 })
    } else {
        None
    }
}

/// 把一帧的 cpui 键盘/IME/粘贴输入编码成终端输入。
///
/// `shortcuts` 是 `ui.input().shortcuts` 的原始按键列表；`text` 是当前已上屏/键入/粘贴的
/// 文本（来自 `Ime::text()`）；`pasted` 区分剪贴板粘贴以套 bracketed paste。
pub fn encode_input(
    shortcuts: &[Shortcut],
    text: &str,
    pasted: bool,
    mode: Mode,
    has_selection: bool,
) -> Encoded {
    let app_cursor = mode.contains(Mode::APP_CURSOR);
    let bracketed_paste = mode.contains(Mode::BRACKETED_PASTE);
    let mut out = Encoded::default();

    // Alt+字符由快捷键列表按 ESC 前缀编码，避免与 event.text 重复发送
    let alt_char = shortcuts
        .iter()
        .any(|s| s.mods.alt && !s.mods.ctrl && matches!(s.key, KeyCode::Char(_)));

    if !text.is_empty() {
        if pasted {
            if bracketed_paste {
                out.bytes.extend_from_slice(b"\x1b[200~");
                out.bytes.extend_from_slice(text.as_bytes());
                out.bytes.extend_from_slice(b"\x1b[201~");
            } else {
                out.bytes.extend_from_slice(text.as_bytes());
            }
        } else if !alt_char {
            out.bytes.extend_from_slice(text.as_bytes());
            out.ime_commits += 1;
        }
    }

    for shortcut in shortcuts {
        let shortcut = *shortcut;
        if is_copy_shortcut(shortcut) {
            if has_selection {
                continue;
            }
            if let KeyCode::Char(c) = shortcut.key {
                if let Some(byte) = control_char(c, false) {
                    out.bytes.push(byte);
                }
            }
            continue;
        }
        if is_paste_shortcut(shortcut)
            || is_app_shortcut(shortcut)
            || (has_selection && is_plain_c_copy(shortcut))
            || is_scroll_shortcut(shortcut)
        {
            continue;
        }
        if let Some(bytes) = shortcut_bytes(shortcut, app_cursor) {
            out.bytes.extend_from_slice(&bytes);
        }
    }

    out
}

fn csi_modifier(mods: Mods) -> u8 {
    1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl || mods.cmd)
}

/// 单个快捷键 → 字节序列；可打印字符在无修饰键时返回 None（交给 text，避免重复）
pub fn shortcut_bytes(shortcut: Shortcut, app_cursor: bool) -> Option<Vec<u8>> {
    let m = shortcut.mods;
    let meta = m.ctrl || m.cmd;

    // 任意修饰键 + 方向/Home/End/翻页/F 键：xterm 的 CSI 1;<mod> 编码
    if meta || m.shift || m.alt {
        if let KeyCode::Named(key) = shortcut.key {
            if let Some(seq) = modified_named(key, m, app_cursor) {
                return Some(seq);
            }
        }
    }

    if let KeyCode::Char(c) = shortcut.key {
        if m.alt {
            let mut out = vec![0x1b];
            if meta {
                if let Some(byte) = control_char(c, m.shift) {
                    out.push(byte);
                }
            } else {
                let c = if m.shift { c.to_ascii_uppercase() } else { c };
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            return Some(out);
        }
        if meta {
            return control_char(c, m.shift).map(|byte| vec![byte]);
        }
        // 普通字符 / Shift+字符：由 text 携带
        return None;
    }

    if let KeyCode::Named(key) = shortcut.key {
        if m.alt {
            if let Some(seq) = plain_named(key, app_cursor) {
                let mut out = vec![0x1b];
                out.extend_from_slice(&seq);
                return Some(out);
            }
            return None;
        }
        if meta {
            return match key {
                Key::Enter => Some(b"\n".to_vec()),
                Key::Space => Some(vec![0]),
                Key::Backspace => Some(vec![8]),
                Key::Escape => Some(vec![0x1b]),
                Key::Tab => Some(b"\t".to_vec()),
                _ => None,
            };
        }
        // 无 Ctrl/Alt（可能有 Shift）：Shift+Space 的文本由框架产生，跳过避免重复
        if key == Key::Space {
            return None;
        }
        return plain_named(key, app_cursor);
    }
    None
}

fn control_char(c: char, shift: bool) -> Option<u8> {
    let lower = c.to_ascii_lowercase();
    if lower.is_ascii_lowercase() {
        return Some(lower as u8 - b'a' + 1);
    }
    match lower {
        '[' => Some(0x1b),
        '\\' => Some(0x1c),
        ']' => Some(0x1d),
        '^' => Some(0x1e),
        '_' => Some(0x1f),
        '@' | ' ' | '2' | '~' => Some(0),
        '3' => Some(0x1b),
        '4' => Some(0x1c),
        '5' => Some(0x1d),
        '6' => Some(0x1e),
        '7' => Some(0x1f),
        '8' => Some(0x7f),
        '?' if shift => Some(0x7f),
        _ => None,
    }
}

fn modified_named(key: Key, mods: Mods, app_cursor: bool) -> Option<Vec<u8>> {
    let any = mods.shift || mods.alt || mods.ctrl || mods.cmd;
    if !any {
        return None;
    }
    let p = csi_modifier(mods);
    let letter = match key {
        Key::Up => Some('A'),
        Key::Down => Some('B'),
        Key::Right => Some('C'),
        Key::Left => Some('D'),
        Key::Home => Some('H'),
        Key::End => Some('F'),
        _ => None,
    };
    if let Some(c) = letter {
        return Some(format!("\x1b[1;{p}{c}").into_bytes());
    }
    let tilde = match key {
        Key::Insert => Some(2),
        Key::Delete => Some(3),
        Key::PageUp => Some(5),
        Key::PageDown => Some(6),
        Key::F5 => Some(15),
        Key::F6 => Some(17),
        Key::F7 => Some(18),
        Key::F8 => Some(19),
        Key::F9 => Some(20),
        Key::F10 => Some(21),
        Key::F11 => Some(23),
        Key::F12 => Some(24),
        _ => None,
    };
    if let Some(code) = tilde {
        return Some(format!("\x1b[{code};{p}~").into_bytes());
    }
    let ss3 = match key {
        Key::F1 => Some('P'),
        Key::F2 => Some('Q'),
        Key::F3 => Some('R'),
        Key::F4 => Some('S'),
        _ => None,
    };
    if let Some(c) = ss3 {
        return Some(format!("\x1b[1;{p}{c}").into_bytes());
    }
    let _ = app_cursor;
    None
}

fn plain_named(key: Key, app_cursor: bool) -> Option<Vec<u8>> {
    let seq =
        |normal: &str, app: &str| Some(if app_cursor { app } else { normal }.as_bytes().to_vec());
    match key {
        Key::Enter => Some(b"\r".to_vec()),
        Key::Backspace => Some(vec![0x7f]),
        Key::Tab => Some(b"\t".to_vec()),
        Key::Escape => Some(vec![0x1b]),
        Key::Up => seq("\x1b[A", "\x1bOA"),
        Key::Down => seq("\x1b[B", "\x1bOB"),
        Key::Right => seq("\x1b[C", "\x1bOC"),
        Key::Left => seq("\x1b[D", "\x1bOD"),
        Key::Home => seq("\x1b[H", "\x1bOH"),
        Key::End => seq("\x1b[F", "\x1bOF"),
        Key::PageUp => Some(b"\x1b[5~".to_vec()),
        Key::PageDown => Some(b"\x1b[6~".to_vec()),
        Key::Delete => Some(b"\x1b[3~".to_vec()),
        Key::Insert => Some(b"\x1b[2~".to_vec()),
        Key::F1 => Some(b"\x1bOP".to_vec()),
        Key::F2 => Some(b"\x1bOQ".to_vec()),
        Key::F3 => Some(b"\x1bOR".to_vec()),
        Key::F4 => Some(b"\x1bOS".to_vec()),
        Key::F5 => Some(b"\x1b[15~".to_vec()),
        Key::F6 => Some(b"\x1b[17~".to_vec()),
        Key::F7 => Some(b"\x1b[18~".to_vec()),
        Key::F8 => Some(b"\x1b[19~".to_vec()),
        Key::F9 => Some(b"\x1b[20~".to_vec()),
        Key::F10 => Some(b"\x1b[21~".to_vec()),
        Key::F11 => Some(b"\x1b[23~".to_vec()),
        Key::F12 => Some(b"\x1b[24~".to_vec()),
        _ => None,
    }
}

/// 鼠标事件类型
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Primary,
    Middle,
    Secondary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEvent {
    Press(MouseButton),
    Release(MouseButton),
    /// 拖拽（按住键移动）
    Drag(MouseButton),
    /// 无按键移动
    Move,
    WheelUp,
    WheelDown,
}

/// 鼠标上报编码。`col` / `row` 是 0 基的单元格坐标。
///
/// - SGR（`?1006`）：`ESC [ < btn ; col+1 ; row+1 M/m`
/// - 传统 X10：`ESC [ M` + 三个字节（坐标 +33，超过 223 会被截断——传统协议本身
///   就有这个限制，只有 SGR 能表达大坐标）
pub fn encode_mouse(event: MouseEvent, col: usize, row: usize, sgr: bool) -> Option<Vec<u8>> {
    let (mut code, release) = match event {
        MouseEvent::Press(MouseButton::Primary) => (0u16, false),
        MouseEvent::Press(MouseButton::Middle) => (1, false),
        MouseEvent::Press(MouseButton::Secondary) => (2, false),
        MouseEvent::Release(MouseButton::Primary) => (0, true),
        MouseEvent::Release(MouseButton::Middle) => (1, true),
        MouseEvent::Release(MouseButton::Secondary) => (2, true),
        MouseEvent::Drag(MouseButton::Primary) => (32, false),
        MouseEvent::Drag(MouseButton::Middle) => (1 + 32, false),
        MouseEvent::Drag(MouseButton::Secondary) => (2 + 32, false),
        MouseEvent::Move => (3 + 32, false),
        MouseEvent::WheelUp => (64, false),
        MouseEvent::WheelDown => (65, false),
    };

    if sgr {
        let final_byte = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{};{};{}{}", code, col + 1, row + 1, final_byte).into_bytes());
    }

    if release {
        code = 3;
    }
    let mut out = Vec::with_capacity(6);
    out.extend_from_slice(b"\x1b[M");
    out.push(32u8.saturating_add(code.min(223) as u8));
    out.push(32u8.saturating_add((col + 1).min(223) as u8));
    out.push(32u8.saturating_add((row + 1).min(223) as u8));
    Some(out)
}

/// 该终端是否要求上报鼠标（vim/tmux 等程序会打开）
pub fn mouse_reporting(mode: Mode) -> bool {
    mode.intersects(Mode::MOUSE_MODE)
}

/// 是否要求上报拖拽、普通移动
pub fn mouse_wants_motion(mode: Mode) -> bool {
    mode.intersects(Mode::MOUSE_MOTION | Mode::MOUSE_DRAG)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_char(c: char) -> Shortcut {
        Shortcut::new(c)
    }
    fn ctrl(c: char) -> Shortcut {
        Shortcut::new(c).ctrl()
    }
    fn named(key: Key) -> Shortcut {
        Shortcut::new(key)
    }

    #[test]
    fn ime_text_and_enter_land_in_pty_bytes() {
        let shortcuts = [named(Key::Enter)];
        let encoded = encode_input(&shortcuts, "echo 中文", false, Mode::NONE, false);
        assert_eq!(encoded.bytes, "echo 中文\r".as_bytes());
        assert_eq!(encoded.ime_commits, 1);
    }

    #[test]
    fn app_cursor_mode_switches_arrow_encoding() {
        let up = [named(Key::Up)];
        assert_eq!(
            encode_input(&up, "", false, Mode::NONE, false).bytes,
            b"\x1b[A"
        );
        assert_eq!(
            encode_input(&up, "", false, Mode::APP_CURSOR, false).bytes,
            b"\x1bOA"
        );
    }

    #[test]
    fn bracketed_paste_only_when_mode_set() {
        assert_eq!(
            encode_input(&[ctrl('v')], "a\nb", true, Mode::BRACKETED_PASTE, false).bytes,
            b"\x1b[200~a\nb\x1b[201~"
        );
        assert_eq!(
            encode_input(&[ctrl('v')], "a\nb", true, Mode::NONE, false).bytes,
            b"a\nb"
        );
    }

    #[test]
    fn ctrl_letters_become_control_bytes() {
        assert_eq!(
            encode_input(&[ctrl('c')], "", false, Mode::NONE, false).bytes,
            vec![3]
        );
        assert_eq!(
            encode_input(&[ctrl('d')], "", false, Mode::NONE, false).bytes,
            vec![4]
        );
        assert_eq!(
            encode_input(&[ctrl('z')], "", false, Mode::NONE, false).bytes,
            vec![26]
        );
    }

    #[test]
    fn ctrl_shift_c_is_copy_not_sigint() {
        let copy = Shortcut::new('c').ctrl().shift();
        assert!(is_copy_shortcut(copy));
        assert!(encode_input(&[copy], "", false, Mode::NONE, true)
            .bytes
            .is_empty());
        assert_eq!(
            encode_input(&[copy], "", false, Mode::NONE, false).bytes,
            vec![0x03]
        );
        #[cfg(not(target_os = "macos"))]
        {
            let ctrl_insert = Shortcut::new(Key::Insert).ctrl();
            assert!(is_copy_shortcut(ctrl_insert));
            assert!(encode_input(&[ctrl_insert], "", false, Mode::NONE, true)
                .bytes
                .is_empty());
        }
    }

    #[test]
    fn printable_keys_are_not_double_sent() {
        assert_eq!(
            encode_input(&[plain_char('a')], "a", false, Mode::NONE, false).bytes,
            b"a"
        );
    }

    #[test]
    fn alt_letter_sends_escape_prefix() {
        let alt_a = Shortcut::new('a').alt();
        assert_eq!(
            encode_input(&[alt_a], "a", false, Mode::NONE, false).bytes,
            b"\x1ba"
        );
    }

    #[test]
    fn modified_arrows_use_csi_modifier() {
        let shift_up = Shortcut::new(Key::Up).shift();
        assert_eq!(
            encode_input(&[shift_up], "", false, Mode::NONE, false).bytes,
            b"\x1b[1;2A"
        );
        let ctrl_left = Shortcut::new(Key::Left).ctrl();
        assert_eq!(
            encode_input(&[ctrl_left], "", false, Mode::NONE, false).bytes,
            b"\x1b[1;5D"
        );
    }

    #[test]
    fn sgr_mouse_encoding_is_one_based() {
        let bytes = encode_mouse(MouseEvent::Press(MouseButton::Primary), 4, 9, true).unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "\x1b[<0;5;10M");
        let release = encode_mouse(MouseEvent::Release(MouseButton::Primary), 4, 9, true).unwrap();
        assert_eq!(String::from_utf8(release).unwrap(), "\x1b[<0;5;10m");
        let wheel = encode_mouse(MouseEvent::WheelUp, 0, 0, true).unwrap();
        assert_eq!(String::from_utf8(wheel).unwrap(), "\x1b[<64;1;1M");
    }

    #[test]
    fn legacy_mouse_encoding_uses_release_code_3() {
        let press = encode_mouse(MouseEvent::Press(MouseButton::Secondary), 0, 0, false).unwrap();
        assert_eq!(press, vec![0x1b, b'[', b'M', 32 + 2, 33, 33]);
        let release =
            encode_mouse(MouseEvent::Release(MouseButton::Secondary), 0, 0, false).unwrap();
        assert_eq!(release, vec![0x1b, b'[', b'M', 32 + 3, 33, 33]);
    }

    #[test]
    fn mouse_reporting_flag_follows_terminal_mode() {
        assert!(!mouse_reporting(Mode::NONE));
        assert!(mouse_reporting(Mode::MOUSE_REPORT_CLICK));
        assert!(mouse_reporting(Mode::SGR_MOUSE | Mode::MOUSE_MOTION));
        assert!(mouse_wants_motion(Mode::MOUSE_MOTION));
        assert!(!mouse_wants_motion(Mode::MOUSE_REPORT_CLICK));
    }

    #[test]
    fn ctrl_c_copies_when_selection_exists_else_sigint() {
        let ctrl_c = Shortcut::new('c').ctrl();
        assert!(is_plain_c_copy(ctrl_c));
        assert!(encode_input(&[ctrl_c], "", false, Mode::NONE, true)
            .bytes
            .is_empty());
        assert_eq!(
            encode_input(&[ctrl_c], "", false, Mode::NONE, false).bytes,
            vec![3]
        );
    }

    #[test]
    fn ctrl_tab_switches_tabs_and_shift_reverses() {
        assert_eq!(tab_switch_step(Shortcut::new(Key::Tab).ctrl()), Some(1));
        assert_eq!(
            tab_switch_step(Shortcut::new(Key::Tab).ctrl().shift()),
            Some(-1)
        );
        assert_eq!(tab_switch_step(named(Key::Tab)), None);
        assert_eq!(tab_switch_step(Shortcut::new(Key::Tab).shift()), None);
        assert_eq!(tab_switch_step(Shortcut::new(Key::Tab).alt()), None);
    }

    #[test]
    fn only_unmodified_tab_is_taken_for_the_pty() {
        assert!(is_plain_tab(named(Key::Tab)));
        assert!(is_plain_tab(Shortcut::new(Key::Tab).shift()));
        assert!(!is_plain_tab(Shortcut::new(Key::Tab).ctrl()));
        assert!(!is_plain_tab(Shortcut::new(Key::Tab).ctrl().shift()));
        assert!(!is_plain_tab(Shortcut::new(Key::Tab).alt()));
    }

    #[test]
    fn app_shortcuts_are_not_sent_to_pty() {
        for key in ['t', 'w', 'n', 'p', 'b', 'd', 'e', 'k'] {
            let shortcut = Shortcut::new(key).ctrl().shift();
            assert!(is_app_shortcut(shortcut), "Ctrl+Shift+{key} 应被应用拦截");
            assert!(
                encode_input(&[shortcut], "", false, Mode::NONE, false)
                    .bytes
                    .is_empty(),
                "Ctrl+Shift+{key} 不应写入 PTY"
            );
        }
    }
}
