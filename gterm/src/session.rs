//! 一个终端会话：PTY + rio-vt 终端状态 + 读取线程。

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use rio_vt::ansi::CursorShape;
use rio_vt::config::colors::{AnsiColor, ColorRgb, NamedColor};
use rio_vt::crosswords::grid::Scroll;
use rio_vt::crosswords::{Crosswords, CrosswordsSize};
use rio_vt::event::{EventListener, RioEvent, WindowId};
use rio_vt::performer::handler::Processor;
use cpui::Waker;
use rio_vt::selection::Selection;

use crate::cmdwatch::{self, CommandTrack};
use crate::config::{expand_tilde, Connection, Settings};
use crate::theme::{self, Palette};

pub use crate::cmdwatch::{CommandStatus, FinishedCommand};

/// 写回 PTY 的共享句柄。Crosswords 先于 PTY writer 创建，由 open_pty 填入。
type PtyWriter = Arc<Mutex<Option<Box<dyn Write + Send>>>>;

fn write_to_pty(writer: &PtyWriter, bytes: &[u8]) -> std::io::Result<()> {
    let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
    let Some(handle) = guard.as_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "PTY 尚未就绪",
        ));
    };
    handle.write_all(bytes)?;
    handle.flush()
}

/// rio-vt 事件监听：把终端查询响应（DA1、OSC 11、键盘协议、终端版本等）写回 PTY。
///
/// 用 `VoidListener` 会吞掉这些响应，fish 4.x 会因此等待 DA1 应答 10 秒才显示提示符。
pub struct SessionListener {
    writer: PtyWriter,
    palette: Arc<Mutex<Palette>>,
}

impl SessionListener {
    fn reply(&self, text: &str) {
        if !text.is_empty() {
            let _ = write_to_pty(&self.writer, text.as_bytes());
        }
    }

    fn color_rgb(&self, index: usize) -> ColorRgb {
        let palette = *self.palette.lock().unwrap_or_else(|e| e.into_inner());
        let color = match index {
            i if i == NamedColor::Foreground as usize => palette.fg,
            i if i == NamedColor::Background as usize => palette.bg,
            i if i == NamedColor::Cursor as usize => palette.cursor,
            0..=255 => theme::ansi_color(AnsiColor::Indexed(index as u8), palette.fg, &palette),
            _ => palette.fg,
        };
        ColorRgb {
            r: (color.r.clamp(0.0, 1.0) * 255.0).round() as u8,
            g: (color.g.clamp(0.0, 1.0) * 255.0).round() as u8,
            b: (color.b.clamp(0.0, 1.0) * 255.0).round() as u8,
        }
    }
}

impl EventListener for SessionListener {
    fn send_event(&self, event: RioEvent, _id: WindowId) {
        match event {
            RioEvent::PtyWrite(_, text) => self.reply(&text),
            RioEvent::ColorRequest(_, index, formatter) => {
                let reply = formatter(self.color_rgb(index));
                self.reply(&reply);
            }
            _ => {}
        }
    }
}

/// rio-vt 的终端状态（读取线程写、UI 线程读）
pub struct TermState {
    pub term: Crosswords<SessionListener>,
    pub parser: Processor,
}

/// 会话类型
#[derive(Debug, Clone)]
pub enum SessionKind {
    Local,
    Ssh(Connection),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Running,
    Exited(i32),
    Failed(String),
}

/// 每个会话自己的视图状态（选区、滚动跟随）
#[derive(Default)]
pub struct ViewState {
    pub selecting: bool,
    /// 正在拖拽滚动条
    pub scrollbar_drag: bool,
    /// 选区内容被自动复制的时刻，用于提示
    pub copied_at: Option<Instant>,
    pub copied_text: Option<String>,
    /// 鼠标上报模式下上一次上报的单元格，避免重绘时重复上报移动
    pub hover_cell: Option<(usize, usize)>,
    pub last_click_at: Option<Instant>,
    pub last_click_count: u32,
    pub ctx_menu: Option<(f32, f32)>,
}

/// 统计与节流用的计数
#[derive(Default)]
pub struct Counters {
    pub rx: AtomicU64,
    pub tx: AtomicU64,
    pub ime_commits: AtomicU64,
    pub ime_preedit: AtomicU64,
}

/// PTY 侧句柄
struct Io {
    writer: PtyWriter,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

pub struct Session {
    pub id: u64,
    pub kind: SessionKind,
    pub custom_title: Option<String>,
    pub state: Arc<Mutex<TermState>>,
    pub status: SessionStatus,
    pub counters: Arc<Counters>,
    pub preedit: Option<String>,
    pub view: ViewState,
    pub cols: usize,
    pub rows: usize,
    pub command: Arc<Mutex<CommandTrack>>,
    alive: Arc<AtomicBool>,
    writer: PtyWriter,
    palette: Arc<Mutex<Palette>>,
    io: Option<Io>,
}

impl Session {
    pub fn spawn_local(
        id: u64,
        cols: usize,
        rows: usize,
        settings: &Settings,
        waker: &Waker,
    ) -> Self {
        Self::spawn(id, SessionKind::Local, cols, rows, settings, waker)
    }

    pub fn spawn_ssh(
        id: u64,
        connection: Connection,
        cols: usize,
        rows: usize,
        settings: &Settings,
        waker: &Waker,
    ) -> Self {
        Self::spawn(id, SessionKind::Ssh(connection), cols, rows, settings, waker)
    }

    fn spawn(
        id: u64,
        kind: SessionKind,
        cols: usize,
        rows: usize,
        settings: &Settings,
        waker: &Waker,
    ) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);

        let writer: PtyWriter = Arc::new(Mutex::new(None));
        let palette = Arc::new(Mutex::new(theme::palette(&settings.theme)));
        let listener = SessionListener {
            writer: writer.clone(),
            palette: palette.clone(),
        };
        let size = CrosswordsSize::new(cols, rows);
        let term = Crosswords::new(
            size,
            CursorShape::Block,
            listener,
            WindowId::from(id),
            0,
            settings.scrollback,
        );
        let state = Arc::new(Mutex::new(TermState {
            term,
            parser: Processor::default(),
        }));
        let counters = Arc::new(Counters::default());
        let alive = Arc::new(AtomicBool::new(true));

        let mut common = Session {
            id,
            kind: kind.clone(),
            custom_title: None,
            state,
            status: SessionStatus::Running,
            counters,
            preedit: None,
            view: ViewState::default(),
            cols,
            rows,
            command: Arc::new(Mutex::new(CommandTrack::default())),
            alive,
            writer,
            palette,
            io: None,
        };

        match Self::open_pty(&kind, cols, rows, settings, &common, waker) {
            Ok(io) => common.io = Some(io),
            Err(error) => {
                common.status = SessionStatus::Failed(error);
                common.alive.store(false, Ordering::Relaxed);
            }
        }
        common
    }

    fn open_pty(
        kind: &SessionKind,
        cols: usize,
        rows: usize,
        settings: &Settings,
        session: &Session,
        waker: &Waker,
    ) -> Result<Io, String> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows as u16,
                cols: cols as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("openpty 失败: {e}"))?;

        let command = build_command(kind, settings)?;
        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| format!("启动失败: {e}"))?;
        // 必须释放从端，否则子进程退出后读端拿不到 EOF
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("clone reader 失败: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("take writer 失败: {e}"))?;
        {
            let mut slot = session.writer.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(writer);
        }

        // 读取线程：PTY 字节 → rio-vt 解析 → 请求重绘
        {
            let state = session.state.clone();
            let counters = session.counters.clone();
            let alive = session.alive.clone();
            let command = session.command.clone();
            let waker = waker.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            counters.rx.fetch_add(n as u64, Ordering::Relaxed);
                            let output = cmdwatch::process_pty_output(&buf[..n], &command);
                            if !output.is_empty() {
                                if let Ok(mut guard) = state.lock() {
                                    let TermState { term, parser } = &mut *guard;
                                    parser.advance(term, &output);
                                }
                            }
                            waker.wake();
                        }
                        Err(error) => {
                            eprintln!("[gterm] PTY 读取结束: {error}");
                            break;
                        }
                    }
                }
                let tail = cmdwatch::take_osc_tail(&command);
                if !tail.is_empty() {
                    if let Ok(mut guard) = state.lock() {
                        let TermState { term, parser } = &mut *guard;
                        parser.advance(term, &tail);
                    }
                }
                alive.store(false, Ordering::Relaxed);
                waker.wake();
            });
        }

        Ok(Io {
            writer: session.writer.clone(),
            master: pair.master,
            child,
        })
    }

    pub fn is_running(&self) -> bool {
        self.status == SessionStatus::Running
    }

    /// UI 线程读终端状态
    pub fn with_term<R>(&self, f: impl FnOnce(&Crosswords<SessionListener>) -> R) -> R {
        let guard = self.state.lock().expect("terminal state poisoned");
        f(&guard.term)
    }

    pub fn with_term_mut<R>(&self, f: impl FnOnce(&mut Crosswords<SessionListener>) -> R) -> R {
        let mut guard = self.state.lock().expect("terminal state poisoned");
        f(&mut guard.term)
    }

    /// 主题切换后更新终端查询（OSC 10/11/12、OSC 4）应答使用的配色
    pub fn set_palette(&self, palette: Palette) {
        let mut guard = self.palette.lock().unwrap_or_else(|e| e.into_inner());
        *guard = palette;
    }

    /// 写入键盘/鼠标产生的字节
    pub fn write(&mut self, bytes: &[u8]) {
        if !self.is_running() || bytes.is_empty() {
            return;
        }
        if let Some(io) = self.io.as_mut() {
            match write_to_pty(&io.writer, bytes) {
                Ok(()) => {
                    self.counters
                        .tx
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                }
                Err(error) => {
                    eprintln!("[gterm] 写入 PTY 失败: {error}");
                    self.status = SessionStatus::Failed(error.to_string());
                }
            }
        }
    }

    /// 尺寸联动：终端网格 + 内核 winsize（触发 SIGWINCH）
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.with_term_mut(|term| term.resize(CrosswordsSize::new(cols, rows)));
        if let Some(io) = self.io.as_mut() {
            let _ = io.master.resize(PtySize {
                rows: rows as u16,
                cols: cols as u16,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }

    /// 轮询子进程状态（每帧调一次很便宜，但没必要）
    pub fn poll(&mut self) {
        if !self.is_running() {
            return;
        }
        if let Some(io) = self.io.as_mut() {
            match io.child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.exit_code() as i32;
                    self.status = SessionStatus::Exited(code);
                    self.alive.store(false, Ordering::Relaxed);
                }
                Ok(None) => {}
                Err(error) => {
                    self.status = SessionStatus::Failed(error.to_string());
                }
            }
        }
        if self.is_running() && matches!(self.kind, SessionKind::Local) {
            if let Some(pid) = self.io.as_ref().and_then(|io| io.child.process_id()) {
                cmdwatch::poll_foreground(pid, &self.command);
            }
        }
    }

    pub fn command_snapshot(&self) -> (CommandStatus, Option<i32>, u64) {
        self.command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    pub fn take_finished_commands(&self) -> Vec<FinishedCommand> {
        self.command
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_finished()
    }

    pub fn scroll(&mut self, delta: i32) {
        if delta == 0 {
            return;
        }
        self.with_term_mut(|term| term.scroll_display(Scroll::Delta(delta)));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.with_term_mut(|term| term.scroll_display(Scroll::Bottom));
    }

    pub fn scroll_to_top(&mut self) {
        self.with_term_mut(|term| term.scroll_display(Scroll::Top));
    }

    pub fn display_offset(&self) -> usize {
        self.with_term(|term| term.display_offset())
    }

    pub fn history_size(&self) -> usize {
        self.with_term(|term| term.history_size())
    }

    pub fn set_selection(&self, selection: Option<Selection>) {
        self.with_term_mut(|term| term.selection = selection);
    }

    /// 取当前选区文本
    pub fn selection_text(&self) -> Option<String> {
        self.with_term(|term| term.selection_to_string())
    }

    /// 标签标题：重命名 > 当前目录名 > 程序设置的标题 > 连接名
    pub fn title(&self) -> String {
        if let Some(title) = self.custom_title.as_ref().filter(|t| !t.trim().is_empty()) {
            return title.clone();
        }
        let (program_title, cwd) =
            self.with_term(|term| (term.title.clone(), term.current_directory.clone()));
        if let Some(cwd) = cwd {
            if let Some(name) = path_display_name(&cwd) {
                return name;
            }
        }
        if !program_title.trim().is_empty() {
            return program_title;
        }
        match &self.kind {
            SessionKind::Local => "本地终端".to_owned(),
            SessionKind::Ssh(connection) => connection.name.clone(),
        }
    }

    /// 状态栏用的完整位置描述
    pub fn location(&self) -> String {
        let cwd = self.with_term(|term| term.current_directory.clone());
        match (&self.kind, cwd) {
            (SessionKind::Local, Some(path)) => shorten_home(&path.to_string_lossy()),
            (SessionKind::Local, None) => "本地".to_owned(),
            (SessionKind::Ssh(connection), _) => format!(
                "{}@{}:{}",
                connection.user, connection.host, connection.port
            ),
        }
    }

    pub fn close(&mut self) {
        if let Some(io) = self.io.as_mut() {
            let _ = io.child.kill();
        }
        self.io = None;
        {
            let mut slot = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            *slot = None;
        }
        self.alive.store(false, Ordering::Relaxed);
        if self.status == SessionStatus::Running {
            self.status = SessionStatus::Exited(0);
        }
    }
}

fn build_command(kind: &SessionKind, settings: &Settings) -> Result<CommandBuilder, String> {
    let mut command = match kind {
        SessionKind::Local => {
            let shell = settings
                .shell
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| std::env::var("SHELL").ok())
                .unwrap_or_else(|| "/bin/bash".to_owned());
            let expanded = expand_tilde(&shell);
            let shell_name = std::path::Path::new(&expanded)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let mut command = CommandBuilder::new(&expanded);
            let integration = if cfg!(target_os = "linux") {
                cmdwatch::shell_integration_for(shell_name)
            } else {
                None
            };
            match (shell_name, integration) {
                ("bash", Some(integration)) => {
                    command.arg("--rcfile");
                    command.arg(integration.bash_rc_path);
                    command.arg("-i");
                }
                ("zsh", Some(integration)) => {
                    command.arg("-l");
                    command.arg("-i");
                    command.env("ZDOTDIR", integration.zsh_dir);
                }
                _ if shell.ends_with("bash") || shell.ends_with("zsh") => {
                    command.arg("-l");
                    command.arg("-i");
                }
                _ => {}
            }
            command
        }
        SessionKind::Ssh(connection) => {
            connection.validate()?;
            let mut command = CommandBuilder::new("ssh");
            command.arg("-t");
            if connection.port != 22 {
                command.arg("-p");
                command.arg(connection.port.to_string());
            }
            if connection.auth_type == "key" {
                if let Some(key) = connection.expanded_key_path() {
                    command.arg("-i");
                    command.arg(key);
                }
            }
            command.arg("-o");
            command.arg("ServerAliveInterval=30");
            command.arg("-o");
            command.arg("StrictHostKeyChecking=accept-new");
            command.arg(connection.target());
            command
        }
    };

    if let Ok(home) = std::env::var("HOME") {
        command.cwd(home);
    }
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    if std::env::var("LANG").is_err() {
        command.env("LANG", "zh_CN.UTF-8");
    }
    Ok(command)
}

fn path_display_name(path: &std::path::Path) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let text = path.to_string_lossy();
    if text == home {
        return Some("~".to_owned());
    }
    if let Some(rest) = text.strip_prefix(&format!("{home}/")) {
        // 只显示最后一级，和 Electron 版 tab 标题一致
        return Some(
            rest.rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("~")
                .to_owned(),
        );
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .or_else(|| Some(text.into_owned()))
}

fn shorten_home(text: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) if text.starts_with(&home) => format!("~{}", &text[home.len()..]),
        _ => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_command_carries_port_and_key() {
        let mut connection = Connection::new("测试", "example.com", "andy");
        connection.port = 2222;
        connection.auth_type = "key".into();
        connection.key_path = Some("~/.ssh/id_ed25519".into());
        let command = build_command(&SessionKind::Ssh(connection), &Settings::default()).unwrap();
        let argv = command.get_argv();
        let args: Vec<String> = argv
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"-t".to_owned()));
        assert!(args.contains(&"-p".to_owned()));
        assert!(args.contains(&"2222".to_owned()));
        assert!(args.contains(&"-i".to_owned()));
        assert!(args.iter().any(|a| a.ends_with("id_ed25519")));
        assert!(args.contains(&"andy@example.com".to_owned()));
    }

    #[test]
    fn ssh_requires_valid_connection() {
        let mut connection = Connection::new("测试", "example.com", "");
        connection.auth_type = "key".into();
        assert!(build_command(&SessionKind::Ssh(connection), &Settings::default()).is_err());
    }

    #[test]
    fn local_command_sets_term_env() {
        let command = build_command(&SessionKind::Local, &Settings::default()).unwrap();
        let term = command
            .get_env("TERM")
            .map(|v| v.to_string_lossy().into_owned());
        assert_eq!(term.as_deref(), Some("xterm-256color"));
        let colorterm = command
            .get_env("COLORTERM")
            .map(|v| v.to_string_lossy().into_owned());
        assert_eq!(colorterm.as_deref(), Some("truecolor"));
    }

    #[test]
    fn local_bash_and_zsh_get_integration_hooks() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let mut settings = Settings::default();
        settings.shell = Some("/bin/bash".into());
        let bash = build_command(&SessionKind::Local, &settings).unwrap();
        let bash_args: Vec<String> = bash
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(bash_args.windows(2).any(|w| w[0] == "--rcfile"));

        settings.shell = Some("/usr/bin/zsh".into());
        let zsh = build_command(&SessionKind::Local, &settings).unwrap();
        assert!(zsh.get_env("ZDOTDIR").is_some());
    }

    #[test]
    fn title_prefers_home_shortcut() {
        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(
                path_display_name(std::path::Path::new(&home)).as_deref(),
                Some("~")
            );
            assert_eq!(
                path_display_name(std::path::Path::new(&format!("{home}/work/demo"))).as_deref(),
                Some("demo")
            );
        }
    }

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn listener_with_capture() -> (SessionListener, Arc<Mutex<Vec<u8>>>) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let writer: PtyWriter = Arc::new(Mutex::new(Some(Box::new(SharedBuf(captured.clone())))));
        let listener = SessionListener {
            writer,
            palette: Arc::new(Mutex::new(theme::palette("gterm-dark"))),
        };
        (listener, captured)
    }

    #[test]
    fn terminal_queries_are_answered_through_listener() {
        let (listener, captured) = listener_with_capture();
        let mut term = Crosswords::new(
            CrosswordsSize::new(20, 5),
            CursorShape::Block,
            listener,
            WindowId::from(1),
            0,
            100,
        );
        let mut parser = Processor::default();
        // fish 启动时会查询 DA1（无应答会阻塞 10 秒）、OSC 11 背景色、键盘协议与终端版本
        parser.advance(
            &mut term,
            b"\x1b[0c\x1b]11;?\x1b\\\x1b[?u\x1b[>0q",
        );
        let out = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(
            out.contains("\x1b[?62;4;6;22;52c"),
            "缺少 DA1 应答: {out:?}"
        );
        assert!(
            out.contains("\x1b]11;rgb:1b1b/1b1b/1f1f\x1b\\"),
            "OSC 11 背景色应答不对: {out:?}"
        );
        assert!(out.contains("\x1b[?0u"), "缺少键盘协议应答: {out:?}");
        assert!(out.contains("\x1bP>|Rio"), "缺少终端版本应答: {out:?}");
    }

    #[test]
    fn palette_is_used_for_color_query_replies() {
        let (listener, captured) = listener_with_capture();
        let palette = Arc::new(Mutex::new(theme::palette("solarized-dark")));
        let listener = SessionListener {
            palette: palette.clone(),
            ..listener
        };
        let mut term = Crosswords::new(
            CrosswordsSize::new(20, 5),
            CursorShape::Block,
            listener,
            WindowId::from(1),
            0,
            100,
        );
        let mut parser = Processor::default();
        parser.advance(&mut term, b"\x1b]11;?\x1b\\");
        let out = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(out.contains("\x1b]11;rgb:0000/2b2b/3636\x1b\\"), "{out:?}");
    }
}
