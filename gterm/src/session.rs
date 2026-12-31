//! 一个终端会话：PTY + rio-vt 终端状态 + 读取线程。

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpui::Waker;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use rio_vt::ansi::CursorShape;
use rio_vt::clipboard::ClipboardType;
use rio_vt::config::colors::ColorRgb;
use rio_vt::crosswords::grid::Scroll;
use rio_vt::crosswords::{Crosswords, CrosswordsSize};
use rio_vt::event::{EventListener, RioEvent, WindowId, WindowSize};
use rio_vt::performer::handler::Processor;
use rio_vt::selection::Selection;

use crate::cmdwatch::{self, CommandTrack};
use crate::config::{expand_tilde, Connection, Settings};

pub use crate::cmdwatch::{CommandStatus, FinishedCommand};

/// 需要在 UI 线程用剪贴板/调色板处理的 rio-vt 请求（OSC 52 读写、OSC 10/11 颜色查询、CSI 14t 尺寸查询）
pub enum PendingTermEvent {
    CopyText(String),
    LoadClipboard(Arc<dyn Fn(&str) -> String + Sync + Send>),
    ColorRequest(usize, Arc<dyn Fn(ColorRgb) -> String + Sync + Send>),
    TextAreaSizeRequest(Arc<dyn Fn(WindowSize) -> String + Sync + Send>),
}

/// rio-vt 事件接收器：PTY 协议应答直接写回 PTY，剪贴板/颜色/尺寸请求排队给 UI 线程
#[derive(Clone)]
pub struct SessionListener {
    writer: Sender<Vec<u8>>,
    pending: Arc<Mutex<Vec<PendingTermEvent>>>,
    waker: Waker,
    /// 已有一次唤醒在等下一帧
    wake_pending: Arc<AtomicBool>,
}

impl SessionListener {
    fn write_pty(&self, bytes: &[u8]) {
        // 交给写线程：PTY 写满时不能把正持有状态锁的读线程卡住
        let _ = self.writer.send(bytes.to_vec());
    }

    fn push_ui(&self, ev: PendingTermEvent) {
        if let Ok(mut q) = self.pending.lock() {
            q.push(ev);
        }
        request_frame(&self.waker, &self.wake_pending);
    }
}

static TITLE_SEQ: AtomicU64 = AtomicU64::new(1);

/// 任何会话的标题或当前目录每变一次加一：标签栏据此判断要不要重算摘要
pub fn title_seq() -> u64 {
    TITLE_SEQ.load(Ordering::Relaxed)
}

/// 标题或当前目录与上次记录的不同；不同则更新记录
fn title_changed(
    term: &Crosswords<SessionListener>,
    last: &mut (String, Option<std::path::PathBuf>),
) -> bool {
    if term.title == last.0 && term.current_directory == last.1 {
        return false;
    }
    last.0 = term.title.clone();
    last.1 = term.current_directory.clone();
    true
}

/// 请求下一帧；同一帧内的多次请求只唤醒一次，UI 线程开始一帧时清掉标记。
fn request_frame(waker: &Waker, wake_pending: &AtomicBool) {
    if !wake_pending.swap(true, Ordering::AcqRel) {
        waker.wake();
    }
}

impl EventListener for SessionListener {
    fn send_event(&self, event: RioEvent, _id: WindowId) {
        match event {
            RioEvent::PtyWrite(_, text) => self.write_pty(text.as_bytes()),
            RioEvent::ClipboardStore(ClipboardType::Clipboard | ClipboardType::Selection, text) => {
                self.push_ui(PendingTermEvent::CopyText(text));
            }
            RioEvent::ClipboardLoad(_, _, formatter) => {
                self.push_ui(PendingTermEvent::LoadClipboard(formatter));
            }
            RioEvent::ColorRequest(_, index, formatter) => {
                self.push_ui(PendingTermEvent::ColorRequest(index, formatter));
            }
            RioEvent::TextAreaSizeRequest(_, formatter) => {
                self.push_ui(PendingTermEvent::TextAreaSizeRequest(formatter));
            }
            _ => {}
        }
    }

    fn send_event_with_high_priority(&self, event: RioEvent, id: WindowId) {
        self.send_event(event, id);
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
    /// IME 预编辑串每变一次加一
    pub preedit_rev: u64,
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
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

pub struct Session {
    pub id: u64,
    pub kind: SessionKind,
    pub custom_title: Option<String>,
    pub state: Arc<Mutex<TermState>>,
    writer: Sender<Vec<u8>>,
    /// 写线程最近一次失败的原因，交给 poll 转成会话状态
    write_error: Arc<Mutex<Option<String>>>,
    term_events: Arc<Mutex<Vec<PendingTermEvent>>>,
    pub status: SessionStatus,
    pub counters: Arc<Counters>,
    pub preedit: Option<String>,
    pub view: ViewState,
    pub cols: usize,
    pub rows: usize,
    pub command: Arc<Mutex<CommandTrack>>,
    alive: Arc<AtomicBool>,
    /// 读线程在解析时 panic 过：会话已不可用，交给重连面板
    reader_failed: Arc<AtomicBool>,
    /// 终端内容、滚动位置、选区、尺寸每变一次加一：分页据此判断是否需要重绘
    paint_rev: Arc<AtomicU64>,
    /// 已有一次唤醒在等下一帧
    wake_pending: Arc<AtomicBool>,
    waker: Waker,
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
        Self::spawn(
            id,
            SessionKind::Ssh(connection),
            cols,
            rows,
            settings,
            waker,
        )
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

        let size = CrosswordsSize::new(cols, rows);
        let (writer, writer_rx) = mpsc::channel();
        let write_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let term_events: Arc<Mutex<Vec<PendingTermEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let paint_rev = Arc::new(AtomicU64::new(0));
        let wake_pending = Arc::new(AtomicBool::new(false));
        let listener = SessionListener {
            writer: writer.clone(),
            pending: term_events.clone(),
            waker: waker.clone(),
            wake_pending: wake_pending.clone(),
        };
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
        let reader_failed = Arc::new(AtomicBool::new(false));

        let mut common = Session {
            id,
            kind: kind.clone(),
            custom_title: None,
            state,
            writer: writer.clone(),
            write_error,
            term_events,
            status: SessionStatus::Running,
            counters,
            preedit: None,
            view: ViewState::default(),
            cols,
            rows,
            command: Arc::new(Mutex::new(CommandTrack::default())),
            alive,
            reader_failed,
            paint_rev,
            wake_pending,
            waker: waker.clone(),
            io: None,
        };

        match Self::open_pty(&kind, cols, rows, settings, &common, waker, writer_rx) {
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
        writer_rx: Receiver<Vec<u8>>,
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
            let write_error = session.write_error.clone();
            spawn_writer(writer, writer_rx, move |message| {
                eprintln!("[gterm] 写入 PTY 失败: {message}");
                if let Ok(mut slot) = write_error.lock() {
                    *slot = Some(message);
                }
            })
            .map_err(|e| format!("启动写入线程失败: {e}"))?;
        }

        // 读取线程：PTY 字节 → rio-vt 解析 → 请求重绘
        {
            let state = session.state.clone();
            let counters = session.counters.clone();
            let alive = session.alive.clone();
            let reader_failed = session.reader_failed.clone();
            let paint_rev = session.paint_rev.clone();
            let wake_pending = session.wake_pending.clone();
            let command = session.command.clone();
            let waker = waker.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                let mut last_title = (String::new(), None);
                // 解析器 panic 不该让 UI 线程跟着崩：标记会话失败，交给重连面板处理
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                counters.rx.fetch_add(n as u64, Ordering::Relaxed);
                                let output = cmdwatch::process_pty_output(&buf[..n], &command);
                                if !output.is_empty() {
                                    let mut guard = lock_state(&state);
                                    let TermState { term, parser } = &mut *guard;
                                    parser.advance(term, &output);
                                    if title_changed(term, &mut last_title) {
                                        TITLE_SEQ.fetch_add(1, Ordering::Relaxed);
                                    }
                                    paint_rev.fetch_add(1, Ordering::Relaxed);
                                }
                                request_frame(&waker, &wake_pending);
                            }
                            Err(error) => {
                                eprintln!("[gterm] PTY 读取结束: {error}");
                                break;
                            }
                        }
                    }
                    let tail = cmdwatch::take_osc_tail(&command);
                    if !tail.is_empty() {
                        let mut guard = lock_state(&state);
                        let TermState { term, parser } = &mut *guard;
                        parser.advance(term, &tail);
                        paint_rev.fetch_add(1, Ordering::Relaxed);
                    }
                }));
                if outcome.is_err() {
                    eprintln!("[gterm] PTY 读取线程异常退出");
                    reader_failed.store(true, Ordering::Relaxed);
                }
                alive.store(false, Ordering::Relaxed);
                request_frame(&waker, &wake_pending);
            });
        }

        // 前台进程组轮询要读 /proc：放到后台线程，不占 UI 线程
        #[cfg(target_os = "linux")]
        if matches!(kind, SessionKind::Local) {
            if let Some(pid) = child.process_id() {
                let command = session.command.clone();
                let alive = session.alive.clone();
                let waker = waker.clone();
                let wake_pending = session.wake_pending.clone();
                std::thread::spawn(move || {
                    while alive.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(250));
                        if !alive.load(Ordering::Relaxed) {
                            break;
                        }
                        if cmdwatch::poll_foreground(pid, &command) {
                            request_frame(&waker, &wake_pending);
                        }
                    }
                });
            }
        }

        Ok(Io {
            master: pair.master,
            child,
        })
    }

    pub fn is_running(&self) -> bool {
        self.status == SessionStatus::Running
    }

    /// UI 线程读终端状态
    pub fn with_term<R>(&self, f: impl FnOnce(&Crosswords<SessionListener>) -> R) -> R {
        f(&lock_state(&self.state).term)
    }

    pub fn with_term_mut<R>(&self, f: impl FnOnce(&mut Crosswords<SessionListener>) -> R) -> R {
        let mut guard = lock_state(&self.state);
        f(&mut guard.term)
    }

    /// 是否有非空选区（不物化选区文本）
    pub fn has_selection_range(&self) -> bool {
        self.with_term(crate::view::has_selection_range)
    }

    /// 终端内容、滚动位置、选区或尺寸变了：下一帧必须重绘
    fn touch(&self) {
        self.paint_rev.fetch_add(1, Ordering::Relaxed);
        request_frame(&self.waker, &self.wake_pending);
    }

    pub fn paint_revision(&self) -> u64 {
        self.paint_rev.load(Ordering::Relaxed)
    }

    /// UI 线程开始一帧：清掉唤醒标记，之后的输出会重新请求一帧
    pub fn frame_started(&self) {
        self.wake_pending.store(false, Ordering::Release);
    }

    pub fn take_term_events(&self) -> Vec<PendingTermEvent> {
        self.term_events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    /// 写入键盘/鼠标产生的字节：交给写线程，不阻塞 UI 线程
    pub fn write(&mut self, bytes: &[u8]) {
        if !self.is_running() || bytes.is_empty() {
            return;
        }
        if self.writer.send(bytes.to_vec()).is_ok() {
            self.counters
                .tx
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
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
        self.touch();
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
        if self.reader_failed.load(Ordering::Relaxed) {
            // 读线程已死：子进程再写会堵在 PTY 上，直接结束它
            if let Some(io) = self.io.take() {
                terminate(io.child, true);
            }
            self.status = SessionStatus::Failed("终端解析线程异常退出".to_owned());
            self.alive.store(false, Ordering::Relaxed);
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
        if self.is_running() {
            let write_error = self
                .write_error
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(error) = write_error {
                self.status = SessionStatus::Failed(format!("写入 PTY 失败: {error}"));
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
        self.touch();
    }

    pub fn scroll_to_bottom(&mut self) {
        self.with_term_mut(|term| term.scroll_display(Scroll::Bottom));
        self.touch();
    }

    pub fn scroll_to_top(&mut self) {
        self.with_term_mut(|term| term.scroll_display(Scroll::Top));
        self.touch();
    }

    pub fn display_offset(&self) -> usize {
        self.with_term(|term| term.display_offset())
    }

    pub fn history_size(&self) -> usize {
        self.with_term(|term| term.history_size())
    }

    pub fn set_selection(&self, selection: Option<Selection>) {
        self.with_term_mut(|term| term.selection = selection);
        self.touch();
    }

    /// 取当前选区文本
    pub fn selection_text(&self) -> Option<String> {
        self.with_term(|term| term.selection_to_string())
    }

    /// 可见行 `row` 第 `col` 列上的 URL 或路径（点击打开）
    pub fn link_target_at(&self, col: usize, row: usize) -> Option<crate::links::Target> {
        self.with_term(|term| {
            let line = rio_vt::crosswords::pos::Line(row as i32 - term.display_offset() as i32);
            let cells = &term.grid[line];
            let chars: Vec<char> = cells.inner.iter().map(|square| square.c()).collect();
            crate::links::find_target(&chars, col, term.current_directory.as_deref())
        })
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
        if let Some(io) = self.io.take() {
            terminate(io.child, self.status == SessionStatus::Running);
        }
        self.alive.store(false, Ordering::Relaxed);
        if self.status == SessionStatus::Running {
            self.status = SessionStatus::Exited(0);
        }
    }

    /// 退出进程前同步收尾所有会话：每个会话一个线程发 SIGHUP、宽限期后 SIGKILL 并回收，
    /// 全部 join 完才返回（总时长不超过宽限期）。后台线程会随进程一起消失，
    /// 所以退出路径不能用 close() 的异步收尾，否则忽略 SIGHUP 的子进程会变成孤儿。
    pub fn close_all(sessions: &mut [Session]) {
        let mut handles = Vec::new();
        for session in sessions.iter_mut() {
            session.alive.store(false, Ordering::Relaxed);
            if session.status == SessionStatus::Running {
                session.status = SessionStatus::Exited(0);
            }
            if let Some(io) = session.io.take() {
                handles.push(std::thread::spawn(move || terminate_now(io.child, true)));
            }
        }
        for handle in handles {
            let _ = handle.join();
        }
    }
}

/// 专用写线程：PTY 写入可能阻塞（子进程不读 stdin、缓冲写满），不能占 UI 线程或读线程。
/// 发送端全部关闭后线程排空队列并退出。
fn spawn_writer(
    mut writer: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
    on_error: impl Fn(String) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("gterm-pty-write".to_owned())
        .spawn(move || {
            for chunk in rx {
                if let Err(error) = writer.write_all(&chunk).and_then(|()| writer.flush()) {
                    on_error(error.to_string());
                }
            }
        })
}

/// 关闭宽限期：SIGHUP 之后等这么久，还没退出就 SIGKILL
const CLOSE_GRACE: Duration = Duration::from_millis(300);

/// 结束子进程：运行中的会话先给进程组发 SIGHUP（shell 存历史、终端程序恢复终端状态），
/// 宽限期后还在就 SIGKILL，全部在后台线程里做，close() 不阻塞 UI 线程。
/// （portable-pty 的 Child::kill 在 unix 上是给子进程发 SIGHUP 后同步等 200ms 再 SIGKILL。）
/// 信号只发给 shell 自己的进程组（它是会话首领，pgid == pid）；拿不到进程组时退回 Child::kill。
#[cfg(unix)]
fn terminate(child: Box<dyn Child + Send + Sync>, graceful: bool) {
    std::thread::spawn(move || terminate_now(child, graceful));
}

#[cfg(not(unix))]
fn terminate(child: Box<dyn Child + Send + Sync>, graceful: bool) {
    terminate_now(child, graceful);
}

/// 同步收尾一个子进程：SIGHUP → 宽限期内轮询 → 还在就 SIGKILL → 回收
#[cfg(unix)]
fn terminate_now(mut child: Box<dyn Child + Send + Sync>, graceful: bool) {
    let pgid = match child.process_id() {
        Some(pid) if graceful && process_group_of(pid) == Some(pid as i32) => pid as libc::pid_t,
        _ => {
            // 退回 portable-pty 的 kill：已退出的子进程会立即返回
            let _ = child.kill();
            return;
        }
    };
    // SAFETY: killpg 只向进程组发信号，不解引用任何指针
    unsafe { libc::killpg(pgid, libc::SIGHUP) };
    let deadline = Instant::now() + CLOSE_GRACE;
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    // 收尸：不让已结束的子进程留成僵尸
    let _ = child.wait();
}

#[cfg(not(unix))]
fn terminate_now(mut child: Box<dyn Child + Send + Sync>, _graceful: bool) {
    let _ = child.kill();
}

/// /proc/<pid>/stat 里的进程组 id
#[cfg(target_os = "linux")]
fn process_group_of(pid: u32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close_paren = stat.rfind(')')?;
    let fields: Vec<&str> = stat[close_paren + 1..].split_whitespace().collect();
    fields.get(2)?.parse::<i32>().ok()
}

/// 其它 unix 没有 /proc：直接问 libc
#[cfg(all(unix, not(target_os = "linux")))]
fn process_group_of(pid: u32) -> Option<i32> {
    // SAFETY: getpgid 只查询进程组，不解引用任何指针
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    (pgid >= 0).then_some(pgid)
}

/// 取终端状态锁。读线程在持锁时 panic 过（锁被标记为中毒）也继续用，免得 UI 线程跟着崩。
fn lock_state(state: &Mutex<TermState>) -> std::sync::MutexGuard<'_, TermState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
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
impl Session {
    /// 子进程 pid
    pub fn process_id(&self) -> Option<u32> {
        self.io.as_ref().and_then(|io| io.child.process_id())
    }
}

/// 测试用监听器：PTY 应答进 channel，剪贴板/颜色请求进 pending。
#[cfg(test)]
type TestListener = (
    SessionListener,
    Receiver<Vec<u8>>,
    Arc<Mutex<Vec<PendingTermEvent>>>,
);

#[cfg(test)]
pub(crate) fn test_listener() -> TestListener {
    let (writer, replies) = mpsc::channel();
    let pending = Arc::new(Mutex::new(Vec::new()));
    let listener = SessionListener {
        writer,
        pending: pending.clone(),
        waker: Waker::new(|| {}),
        wake_pending: Arc::new(AtomicBool::new(false)),
    };
    (listener, replies, pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::mpsc;
    use std::sync::Condvar;
    use std::time::Duration;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique() -> u64 {
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    }

    fn wait_until(path: &std::path::Path, timeout: Duration, message: &str) {
        let deadline = Instant::now() + timeout;
        while !path.exists() {
            assert!(Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// 一直卡到被放行的写入端：模拟不读 stdin 的子进程
    struct BlockingWriter {
        gate: Arc<(Mutex<bool>, Condvar)>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl io::Write for BlockingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let (lock, cvar) = &*self.gate;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cvar.wait(open).unwrap();
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn title_revision_tracks_title_and_cwd_changes() {
        let (listener, _replies, _pending) = test_listener();
        let mut term = Crosswords::new(
            CrosswordsSize::new(10, 3),
            CursorShape::Block,
            listener,
            WindowId::from(1),
            0,
            10,
        );
        // 新终端的标题为空、目录未知：与初始记录一致，不算变化
        let mut last = (String::new(), None);
        assert!(!title_changed(&term, &mut last));
        term.title = "vim".to_owned();
        assert!(title_changed(&term, &mut last));
        assert!(!title_changed(&term, &mut last));
        term.current_directory = Some(std::path::PathBuf::from("/tmp"));
        assert!(title_changed(&term, &mut last));
        assert!(!title_changed(&term, &mut last));
    }

    #[test]
    fn close_all_kills_a_shell_that_ignores_sighup_before_returning() {
        let dir = std::env::temp_dir().join(format!(
            "gterm-closeall-{}-{}",
            std::process::id(),
            unique()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ready = dir.join("ready");

        let settings = Settings {
            shell: Some("/bin/sh".to_owned()),
            ..Default::default()
        };
        let mut session = Session::spawn_local(1, 80, 24, &settings, &Waker::new(|| {}));
        assert!(session.is_running(), "无法启动 /bin/sh");
        let pid = session.process_id().expect("应有子进程 pid");

        // 忽略 SIGHUP 并 exec 成 sleep：退出前必须同步把它结束并回收
        let command = format!(
            "trap '' HUP; : > {}; exec sleep 5\n",
            crate::cmdwatch::shell_quote(&ready.to_string_lossy()),
        );
        session.write(command.as_bytes());
        wait_until(&ready, Duration::from_secs(5), "shell 没有执行到 trap");

        Session::close_all(std::slice::from_mut(&mut session));
        assert!(!process_alive(pid), "退出前应已结束忽略 SIGHUP 的子进程");
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "子进程应已回收"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pty_writes_queue_without_blocking_the_caller() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let written = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let on_error = {
            let errors = errors.clone();
            move |message: String| errors.lock().unwrap().push(message)
        };
        let (tx, rx) = mpsc::channel();
        let writer_thread = spawn_writer(
            Box::new(BlockingWriter {
                gate: gate.clone(),
                written: written.clone(),
            }),
            rx,
            on_error,
        )
        .unwrap();

        // 写入端还卡着：发送不能阻塞，顺序要保持
        tx.send(b"first".to_vec()).unwrap();
        tx.send(b"second".to_vec()).unwrap();

        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        drop(tx);
        writer_thread.join().unwrap();

        assert_eq!(written.lock().unwrap().as_slice(), b"firstsecond");
        assert!(errors.lock().unwrap().is_empty());
    }

    fn process_alive(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(close_paren) = stat.rfind(')') else {
            return false;
        };
        !matches!(
            stat[close_paren + 1..].split_whitespace().next(),
            Some("Z") | Some("X")
        )
    }

    #[test]
    fn close_returns_immediately_even_if_the_shell_ignores_sighup() {
        let dir =
            std::env::temp_dir().join(format!("gterm-close-{}-{}", std::process::id(), unique()));
        std::fs::create_dir_all(&dir).unwrap();
        let ready = dir.join("ready");

        let settings = Settings {
            shell: Some("/bin/sh".to_owned()),
            ..Default::default()
        };
        let mut session = Session::spawn_local(1, 80, 24, &settings, &Waker::new(|| {}));
        assert!(session.is_running(), "无法启动 /bin/sh");
        let pid = session.process_id().expect("应有子进程 pid");

        // 忽略 SIGHUP：关闭不能等它，宽限期后由后台线程 SIGKILL
        let command = format!(
            "trap '' HUP; : > {}; exec sleep 5\n",
            crate::cmdwatch::shell_quote(&ready.to_string_lossy()),
        );
        session.write(command.as_bytes());
        wait_until(&ready, Duration::from_secs(5), "shell 没有执行到 trap");

        let started = Instant::now();
        session.close();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "close() 阻塞了 {elapsed:?}"
        );

        // 宽限期后 shell 必须真的结束（不存在或已成僵尸）
        let deadline = Instant::now() + Duration::from_secs(3);
        while process_alive(pid) {
            assert!(Instant::now() < deadline, "宽限期后 shell 仍在运行");
            std::thread::sleep(Duration::from_millis(25));
        }
        // 子进程要被收尸，不能留成僵尸
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
        let deadline = Instant::now() + Duration::from_secs(1);
        while proc_dir.exists() {
            assert!(
                Instant::now() < deadline,
                "关闭后子进程没有被收尸（{} 仍在）",
                proc_dir.display()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listener_forwards_pty_replies_and_queues_clipboard_requests() {
        let (listener, replies, pending) = test_listener();
        let wid = WindowId::from(1);

        listener.send_event(RioEvent::PtyWrite(0, "\x1b[?62;4;6;22;52c".to_owned()), wid);
        assert_eq!(replies.try_recv().unwrap(), b"\x1b[?62;4;6;22;52c");

        listener.send_event(
            RioEvent::ClipboardStore(ClipboardType::Clipboard, "copied".to_owned()),
            wid,
        );
        listener.send_event(
            RioEvent::ClipboardLoad(
                0,
                ClipboardType::Clipboard,
                Arc::new(|text| format!("osc52-reply:{text}")),
            ),
            wid,
        );

        let mut events = pending.lock().unwrap();
        assert!(matches!(&events[0], PendingTermEvent::CopyText(t) if t == "copied"));
        match &events[1] {
            PendingTermEvent::LoadClipboard(f) => {
                assert_eq!(f("clip"), "osc52-reply:clip");
            }
            _ => panic!("expected LoadClipboard"),
        }
        events.clear();
    }

    #[test]
    fn wake_is_coalesced_until_the_next_frame() {
        let pending = Arc::new(Mutex::new(Vec::new()));
        let wakes = Arc::new(AtomicU64::new(0));
        let counter = wakes.clone();
        let wake_pending = Arc::new(AtomicBool::new(false));
        let listener = SessionListener {
            writer: mpsc::channel().0,
            pending,
            waker: Waker::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            }),
            wake_pending: wake_pending.clone(),
        };

        listener.push_ui(PendingTermEvent::CopyText("a".to_owned()));
        listener.push_ui(PendingTermEvent::CopyText("b".to_owned()));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        // 下一帧开始时清掉标记，之后的输出要重新唤醒
        wake_pending.store(false, Ordering::Release);
        listener.push_ui(PendingTermEvent::CopyText("c".to_owned()));
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn poisoned_terminal_state_is_still_readable() {
        let (listener, _replies, _pending) = test_listener();
        let state = Arc::new(Mutex::new(TermState {
            term: Crosswords::new(
                CrosswordsSize::new(10, 3),
                CursorShape::Block,
                listener,
                WindowId::from(1),
                0,
                10,
            ),
            parser: Processor::default(),
        }));
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.lock().unwrap();
            panic!("模拟读线程在持锁时 panic");
        }));
        std::panic::set_hook(previous);
        assert!(poisoned.is_err());
        assert!(state.is_poisoned());

        assert_eq!(lock_state(&state).term.history_size(), 0);
    }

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
        let mut settings = Settings {
            shell: Some("/bin/bash".into()),
            ..Default::default()
        };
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
}
