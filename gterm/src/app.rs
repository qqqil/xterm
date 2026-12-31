//! 应用外壳：标签栏、分页布局、连接侧边栏、弹窗、状态栏、快捷键（cpui 版）。
//!
//! 约定：面板函数把用户意图收集成 `Action`，最后统一在 `apply_actions` 里改状态。

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use cpui::{App, Color, CursorIcon, Font, Key, KeyCode, Rect, Shortcut, Sizing, Ui, Window};
use rio_vt::selection::{Selection, SelectionType};

use crate::clipboard;
use crate::cmdwatch;
use crate::config::{self, Connection, Settings};
use crate::input::{self, MouseButton, MouseEvent};
use crate::layout::{Layout, SplitDir};
use crate::session::{CommandStatus, Session, SessionKind, SessionStatus};
use crate::theme::{self, Palette};

const DLG_CONN: &str = "gterm-connection";
const DLG_SETTINGS: &str = "gterm-settings";
const DLG_CONFIRM: &str = "gterm-confirm";
const DLG_RENAME: &str = "gterm-rename";

/// 连接表单（新建/编辑共用）
#[derive(Clone)]
struct ConnectionForm {
    editing_id: Option<String>,
    draft: Connection,
    error: Option<String>,
}

enum Dialog {
    Connection(ConnectionForm),
    Settings {
        draft: Settings,
    },
    Confirm {
        title: String,
        message: String,
        action: ConfirmAction,
    },
    Rename {
        id: u64,
        value: String,
    },
}

#[derive(Clone)]
enum ConfirmAction {
    ClosePane(u64),
    CloseTab(u64),
    Reconnect(u64),
    DeleteConnection(String),
    Quit,
}

#[derive(Clone)]
pub enum Action {
    OpenLocal,
    OpenSsh(Connection),
    Activate(u64),
    ClosePane(u64),
    ForceClosePane(u64),
    CloseTab(u64),
    ForceCloseTab(u64),
    SplitActive(SplitDir),
    RequestReconnect(u64),
    Reconnect(u64),
    BeginRename(u64),
    CommitRename(u64, String),
    NewConnection,
    EditConnection(Connection),
    SaveConnection(Connection),
    DeleteConnection(String),
    CommitDeleteConnection(String),
    OpenSettings,
    SaveSettings(Settings),
    ToggleSidebar,
    Zoom(f32),
    CopyText(String),
    AutoCopy(String),
    Quit,
}

/// 标签栏上一个标签要显示的内容
struct TabSummary {
    short: String,
    running: usize,
    ssh: bool,
    cmd_status: CommandStatus,
    cmd_code: Option<i32>,
    tip: String,
}

/// 一个标签：内含一棵分页布局树
struct Tab {
    id: u64,
    layout: Layout,
    active_pane: Option<u64>,
    custom_title: Option<String>,
}

impl Tab {
    fn first_pane(&self) -> Option<u64> {
        self.active_pane.or_else(|| self.layout.first_leaf())
    }
}

pub struct Gterm {
    settings: Settings,
    palette: Palette,
    connections: Vec<Connection>,
    sessions: Vec<Session>,
    tabs: Vec<Tab>,
    active: Option<u64>,
    next_id: u64,
    sidebar_open: bool,
    sidebar_width: f32,
    search: String,
    dialog: Option<Dialog>,
    pending_toast: Option<String>,
    loaded_fonts: Vec<String>,
    last_poll: f64,
    confirmed_quit: bool,
    dev: crate::dev::DevHarness,
    probe: bool,
    initialized: bool,
    /// 请求把键盘焦点交给某个分页（下一次渲染时执行）
    focus_pane: Option<u64>,
    /// 当前真正持有键盘焦点的分页
    focused_pane: Option<u64>,
    /// 每个分页上一帧的区域尺寸（逻辑像素），用于新分页取一半大小
    pane_sizes: HashMap<u64, (f32, f32)>,
    cursor_on: bool,
    scale: f32,
    /// 主题或字号每变一次加一
    settings_rev: u64,
    /// 标签栏摘要：标签或会话有增删、状态变化、命令状态变化、标题/目录变化时重算
    tab_summaries: HashMap<u64, TabSummary>,
    summaries_stale: bool,
    summaries_cmd_seq: u64,
    summaries_title_seq: u64,
    /// 每条连接的小写搜索串，与 `connections` 下标对齐
    conn_search: Vec<String>,
    /// 已处理到的命令结束序号
    finished_seen: u64,
    /// 终端区域（标签栏与状态栏之间）的尺寸，上一帧量到的
    area_size: Option<(f32, f32)>,
    /// 本帧的单元格度量
    cell_metrics: Option<crate::view::CellMetrics>,
    waker: Option<cpui::Waker>,
    notifications: Option<cpui_notify::Notifications>,
    notify_unavailable: bool,
}

impl Gterm {
    pub fn new(
        settings: Settings,
        loaded_fonts: Vec<String>,
        dev: crate::dev::DevHarness,
        probe: bool,
    ) -> Self {
        let palette = theme::palette(&settings.theme);
        let mut connections = config::load_connections();
        if probe && connections.is_empty() {
            connections = crate::dev::demo_connections();
            eprintln!(
                "[gterm] 演示模式：注入 {} 条示例连接（未写盘）",
                connections.len()
            );
        }
        let conn_search = connections.iter().map(connection_haystack).collect();
        Self {
            settings,
            palette,
            connections,
            conn_search,
            sessions: Vec::new(),
            tabs: Vec::new(),
            active: None,
            next_id: 0,
            sidebar_open: true,
            sidebar_width: 248.0,
            search: String::new(),
            dialog: None,
            pending_toast: None,
            loaded_fonts,
            last_poll: 0.0,
            confirmed_quit: false,
            dev,
            probe,
            initialized: false,
            focus_pane: None,
            focused_pane: None,
            pane_sizes: HashMap::new(),
            cursor_on: true,
            scale: 1.0,
            settings_rev: 0,
            tab_summaries: HashMap::new(),
            summaries_stale: true,
            summaries_cmd_seq: 0,
            summaries_title_seq: 0,
            finished_seen: 0,
            area_size: None,
            cell_metrics: None,
            waker: None,
            notifications: None,
            notify_unavailable: false,
        }
    }

    /* ---------------------------- 会话 / 标签 ---------------------------- */

    fn waker(&self) -> cpui::Waker {
        self.waker
            .clone()
            .unwrap_or_else(|| cpui::Waker::new(|| {}))
    }

    fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn open_local(&mut self) {
        self.spawn_tab(SessionKind::Local);
    }

    fn open_ssh(&mut self, connection: Connection) {
        self.spawn_tab(SessionKind::Ssh(connection));
    }

    /// 新建标签（内含一个本地/SSH 分页）
    fn spawn_tab(&mut self, kind: SessionKind) {
        let area = self.area_size;
        let session = self.new_session(kind, area);
        let session_id = session.id;
        let failed = matches!(&session.status, SessionStatus::Failed(_));
        if let SessionStatus::Failed(error) = &session.status {
            self.pending_toast = Some(format!("启动失败: {error}"));
        }
        let _ = failed;
        self.sessions.push(session);
        let tab_id = self.alloc_id();
        self.tabs.push(Tab {
            id: tab_id,
            layout: Layout::leaf(session_id),
            active_pane: Some(session_id),
            custom_title: None,
        });
        self.active = Some(tab_id);
        self.focus_pane = Some(session_id);
        self.focused_pane = None;
    }

    /// 创建会话对象（不推入 sessions）；`area` 是它将占据的区域（逻辑像素），用来定初始网格
    fn new_session(&mut self, kind: SessionKind, area: Option<(f32, f32)>) -> Session {
        let id = self.alloc_id();
        let (cols, rows) = match (area, self.cell_metrics) {
            (Some(area), Some(cm)) => grid_size_for(area, &cm),
            _ => FALLBACK_GRID,
        };
        let waker = self.waker();
        match &kind {
            SessionKind::Local => Session::spawn_local(id, cols, rows, &self.settings, &waker),
            SessionKind::Ssh(connection) => {
                Session::spawn_ssh(id, connection.clone(), cols, rows, &self.settings, &waker)
            }
        }
    }

    fn session_index(&self, id: u64) -> Option<usize> {
        self.sessions.iter().position(|s| s.id == id)
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn active_tab_index(&self) -> Option<usize> {
        self.active.and_then(|id| self.tab_index(id))
    }

    fn active_pane_id(&self) -> Option<u64> {
        let index = self.active_tab_index()?;
        self.tabs[index].first_pane()
    }

    fn active_session_index(&self) -> Option<usize> {
        self.active_pane_id().and_then(|id| self.session_index(id))
    }

    fn tab_containing(&self, session_id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.layout.contains(session_id))
    }

    fn tab_title(&self, tab_id: u64) -> String {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            return "终端".to_owned();
        };
        if let Some(title) = tab.custom_title.as_ref().filter(|t| !t.trim().is_empty()) {
            return title.clone();
        }
        tab.first_pane()
            .and_then(|pane| self.sessions.iter().find(|s| s.id == pane))
            .map(|s| s.title())
            .unwrap_or_else(|| "终端".to_owned())
    }

    fn tab_running_count(&self, tab_id: u64) -> usize {
        let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) else {
            return 0;
        };
        let mut leaves = Vec::new();
        tab.layout.leaves(&mut leaves);
        leaves
            .iter()
            .filter_map(|id| self.sessions.iter().find(|s| s.id == *id))
            .filter(|s| s.is_running())
            .count()
    }

    fn running_count(&self) -> usize {
        self.sessions.iter().filter(|s| s.is_running()).count()
    }

    fn connection_running(&self, connection_id: &str) -> bool {
        self.sessions.iter().any(|s| {
            matches!(&s.kind, SessionKind::Ssh(c) if c.id == connection_id) && s.is_running()
        })
    }

    /// 标签栏要显示的东西：标题、运行数、是否 SSH、命令圆点与提示。内容没变就不重算。
    fn refresh_tab_summaries(&mut self) {
        let cmd_seq = cmdwatch::current_seq();
        let title_seq = crate::session::title_seq();
        if !self.summaries_stale
            && cmd_seq == self.summaries_cmd_seq
            && title_seq == self.summaries_title_seq
        {
            return;
        }
        self.summaries_stale = false;
        self.summaries_cmd_seq = cmd_seq;
        self.summaries_title_seq = title_seq;
        self.tab_summaries.clear();
        for tab in &self.tabs {
            let mut leaves = Vec::new();
            tab.layout.leaves(&mut leaves);
            let mut snapshots = Vec::with_capacity(leaves.len());
            let mut running = 0;
            for leaf in &leaves {
                if let Some(session) = self.sessions.iter().find(|s| s.id == *leaf) {
                    if session.is_running() {
                        running += 1;
                    }
                    snapshots.push(session.command_snapshot());
                }
            }
            let (cmd_status, cmd_code) = summarize_commands(&snapshots);
            let lead = tab
                .first_pane()
                .and_then(|pane| self.sessions.iter().find(|s| s.id == pane));
            let full = match tab.custom_title.as_ref().filter(|t| !t.trim().is_empty()) {
                Some(title) => title.clone(),
                None => lead
                    .map(Session::title)
                    .unwrap_or_else(|| "终端".to_owned()),
            };
            let ssh = lead.is_some_and(|s| matches!(s.kind, SessionKind::Ssh(_)));
            let tip = format!(
                "{full}\n{} · {}\n双击重命名 · 中键关闭标签",
                if ssh { "SSH" } else { "本地" },
                command_tip(cmd_status, cmd_code)
            );
            self.tab_summaries.insert(
                tab.id,
                TabSummary {
                    short: short_title(&full),
                    running,
                    ssh,
                    cmd_status,
                    cmd_code,
                    tip,
                },
            );
        }
    }

    fn rebuild_conn_search(&mut self) {
        self.conn_search = self.connections.iter().map(connection_haystack).collect();
    }

    fn flush_command_notifications(&mut self) {
        let seq = cmdwatch::finished_seq();
        if seq == self.finished_seen {
            return;
        }
        self.finished_seen = seq;
        let enabled = self.settings.notify_command;
        let min_ms = (self.settings.notify_min_duration as u64).saturating_mul(1000);
        let mut notes = Vec::new();

        for session in &self.sessions {
            let finished = session.take_finished_commands();
            if !enabled || !session.is_running() {
                continue;
            }
            for done in finished {
                if done.duration_ms < min_ms {
                    continue;
                }
                let title = match done.exit_code {
                    Some(code) if code != 0 => format!("命令执行失败（退出码 {code}）"),
                    _ => "命令运行结束".to_owned(),
                };
                let body = format!(
                    "{}\n耗时 {}",
                    done.command,
                    format_command_duration(done.duration_ms)
                );
                notes.push((session.id, title, body));
            }
        }

        if let Some(notifications) = self.notifications.as_ref() {
            for (session_id, title, body) in notes {
                let notification = cpui_notify::Notification::new(title).body(body);
                if let Err(error) =
                    notifications.send(format!("session-{session_id}"), notification)
                {
                    eprintln!("[gterm] 发送系统通知失败: {error}");
                }
            }
        }
    }

    fn neighbor_tab(&self, step: i32) -> u64 {
        if self.tabs.is_empty() {
            return 0;
        }
        let current = self.active_tab_index().unwrap_or(0) as i32;
        let count = self.tabs.len() as i32;
        let next = ((current + step) % count + count) % count;
        self.tabs[next as usize].id
    }

    fn fallback_tab_after_remove(&self, removed_index: usize) -> Option<u64> {
        self.tabs
            .get(removed_index.saturating_sub(1))
            .or_else(|| self.tabs.first())
            .map(|t| t.id)
    }

    fn focus_active_pane(&mut self) {
        self.focused_pane = None;
        self.focus_pane = self.active_pane_id();
    }

    /// 关闭单个分页；若是标签内最后一个分页则连同标签关闭
    fn close_pane(&mut self, session_id: u64) {
        let belongs_to_active = self.active_tab_index().is_some()
            && self.active_tab_index() == self.tab_containing(session_id);
        if let Some(index) = self.session_index(session_id) {
            self.sessions[index].close();
            self.sessions.remove(index);
        }
        self.pane_sizes.remove(&session_id);
        if self.focused_pane == Some(session_id) {
            self.focused_pane = None;
        }

        let mut closed_tab: Option<(usize, u64)> = None;
        let mut tab_remains = false;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            if !tab.layout.contains(session_id) {
                continue;
            }
            let layout = std::mem::replace(&mut tab.layout, Layout::Leaf(0));
            let (new_layout, _) = layout.remove(session_id);
            match new_layout {
                Some(layout) => {
                    tab.layout = layout;
                    let next_active = tab.layout.first_leaf();
                    if tab.active_pane == Some(session_id) || tab.active_pane.is_none() {
                        tab.active_pane = next_active;
                    }
                    tab_remains = true;
                }
                None => {
                    closed_tab = Some((index, tab.id));
                }
            }
            break;
        }

        if let Some((index, tab_id)) = closed_tab {
            self.tabs.remove(index);
            if self.active == Some(tab_id) {
                self.active = self.fallback_tab_after_remove(index);
            }
            if self.tabs.is_empty() {
                self.active = None;
                self.focus_pane = None;
                self.focused_pane = None;
            } else if belongs_to_active || self.active == Some(tab_id) {
                self.focus_active_pane();
            }
        } else if tab_remains && belongs_to_active {
            // 若关掉的是当前标签的活动分页，焦点移到新的活动分页
            self.focus_active_pane();
        }
        if self.tabs.is_empty() {
            self.active = None;
            self.focus_pane = None;
            self.focused_pane = None;
        }
    }

    /// 关闭整个标签（所有分页）
    fn close_tab(&mut self, tab_id: u64) {
        let Some(index) = self.tab_index(tab_id) else {
            return;
        };
        let mut leaves = Vec::new();
        self.tabs[index].layout.leaves(&mut leaves);
        for pane in &leaves {
            if let Some(session_index) = self.session_index(*pane) {
                self.sessions[session_index].close();
                self.sessions.remove(session_index);
            }
            self.pane_sizes.remove(pane);
            if self.focused_pane == Some(*pane) {
                self.focused_pane = None;
            }
        }
        self.tabs.remove(index);
        if self.active == Some(tab_id) {
            self.active = self.fallback_tab_after_remove(index);
        }
        if self.tabs.is_empty() {
            self.active = None;
            self.focus_pane = None;
            self.focused_pane = None;
        } else {
            self.focus_active_pane();
        }
    }

    fn reconnect(&mut self, id: u64) {
        let Some(index) = self.session_index(id) else {
            return;
        };
        let kind = self.sessions[index].kind.clone();
        let (cols, rows) = (self.sessions[index].cols, self.sessions[index].rows);
        self.sessions[index].close();
        let waker = self.waker();
        let session = match &kind {
            SessionKind::Local => Session::spawn_local(id, cols, rows, &self.settings, &waker),
            SessionKind::Ssh(connection) => {
                Session::spawn_ssh(id, connection.clone(), cols, rows, &self.settings, &waker)
            }
        };
        if let SessionStatus::Failed(error) = &session.status {
            self.pending_toast = Some(format!("重连失败: {error}"));
        }
        self.sessions[index] = session;
        if let Some(tab_index) = self.tab_containing(id) {
            self.active = Some(self.tabs[tab_index].id);
            self.tabs[tab_index].active_pane = Some(id);
        }
        self.focus_pane = Some(id);
        self.focused_pane = None;
    }

    /// 在当前活动分页右侧/下方切出新分页（同类型终端）
    fn split_active(&mut self, dir: SplitDir) {
        let Some(tab_index) = self.active_tab_index() else {
            self.open_local();
            return;
        };
        let Some(target) = self.tabs[tab_index].first_pane() else {
            self.open_local();
            return;
        };
        let Some(session_index) = self.session_index(target) else {
            return;
        };
        let kind = self.sessions[session_index].kind.clone();
        let (w, h) = self
            .pane_sizes
            .get(&target)
            .copied()
            .unwrap_or((800.0, 600.0));
        let (half, area) = match dir {
            SplitDir::LeftRight => {
                let half = ((w - 5.0) * 0.5).max(80.0);
                (half, (half, h))
            }
            SplitDir::TopBottom => {
                let half = ((h - 5.0) * 0.5).max(80.0);
                (half, (w, half))
            }
        };
        let session = self.new_session(kind, Some(area));
        let new_id = session.id;
        if let SessionStatus::Failed(error) = &session.status {
            self.pending_toast = Some(format!("启动失败: {error}"));
        }
        self.sessions.push(session);

        let inserted = self.tabs[tab_index].layout.split(target, new_id, dir, half);
        if !inserted {
            // 理论上不会发生；回滚会话
            if let Some(index) = self.session_index(new_id) {
                self.sessions[index].close();
                self.sessions.remove(index);
            }
            return;
        }
        self.tabs[tab_index].active_pane = Some(new_id);
        self.focus_pane = Some(new_id);
        self.focused_pane = None;
    }

    /* ---------------------------- 动作 ---------------------------- */

    fn apply_actions(&mut self, ui: &mut Ui<'_>, actions: Vec<Action>) -> bool {
        let acted = !actions.is_empty();
        for action in actions {
            match action {
                Action::OpenLocal => self.open_local(),
                Action::OpenSsh(connection) => self.open_ssh(connection),
                Action::Activate(tab_id) => {
                    if let Some(index) = self.tab_index(tab_id) {
                        self.active = Some(tab_id);
                        if self.tabs[index].active_pane.is_none() {
                            self.tabs[index].active_pane = self.tabs[index].layout.first_leaf();
                        }
                        self.focus_active_pane();
                    }
                }
                Action::ClosePane(id) => {
                    let running = self
                        .session_index(id)
                        .map(|i| self.sessions[i].is_running())
                        .unwrap_or(false);
                    if running {
                        self.dialog = Some(Dialog::Confirm {
                            title: "关闭分页".to_owned(),
                            message: "该分页仍在运行，确定要关闭吗？".to_owned(),
                            action: ConfirmAction::ClosePane(id),
                        });
                    } else {
                        self.close_pane(id);
                    }
                }
                Action::ForceClosePane(id) => self.close_pane(id),
                Action::CloseTab(tab_id) => {
                    let running = self.tab_running_count(tab_id);
                    if running > 0 {
                        self.dialog = Some(Dialog::Confirm {
                            title: "关闭标签".to_owned(),
                            message: format!("该标签还有 {running} 个终端在运行，确定关闭吗？"),
                            action: ConfirmAction::CloseTab(tab_id),
                        });
                    } else {
                        self.close_tab(tab_id);
                    }
                }
                Action::ForceCloseTab(tab_id) => self.close_tab(tab_id),
                Action::SplitActive(dir) => self.split_active(dir),
                Action::RequestReconnect(id) => {
                    let running = self
                        .session_index(id)
                        .map(|i| self.sessions[i].is_running())
                        .unwrap_or(false);
                    if running {
                        self.dialog = Some(Dialog::Confirm {
                            title: "重新连接".to_owned(),
                            message: "该分页仍在运行，重新连接会终止当前进程，确定吗？".to_owned(),
                            action: ConfirmAction::Reconnect(id),
                        });
                    } else {
                        self.reconnect(id);
                    }
                }
                Action::Reconnect(id) => self.reconnect(id),
                Action::BeginRename(tab_id) => {
                    if self.tab_index(tab_id).is_some() {
                        let value = self.tab_title(tab_id);
                        self.dialog = Some(Dialog::Rename { id: tab_id, value });
                    }
                }
                Action::CommitRename(tab_id, value) => {
                    if let Some(index) = self.tab_index(tab_id) {
                        let trimmed = value.trim().to_owned();
                        self.tabs[index].custom_title = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed)
                        };
                    }
                }
                Action::NewConnection => {
                    self.dialog = Some(Dialog::Connection(ConnectionForm {
                        editing_id: None,
                        draft: Connection::new("", "", ""),
                        error: None,
                    }));
                }
                Action::EditConnection(connection) => {
                    self.dialog = Some(Dialog::Connection(ConnectionForm {
                        editing_id: Some(connection.id.clone()),
                        draft: connection,
                        error: None,
                    }));
                }
                Action::SaveConnection(connection) => {
                    let list = self.upsert(connection);
                    match config::save_connections(&list) {
                        Ok(()) => self.pending_toast = Some("连接已保存".to_owned()),
                        Err(error) => self.pending_toast = Some(error),
                    }
                }
                Action::DeleteConnection(id) => {
                    let name = self
                        .connections
                        .iter()
                        .find(|c| c.id == id)
                        .map(|c| c.name.clone())
                        .unwrap_or_default();
                    self.dialog = Some(Dialog::Confirm {
                        title: "删除连接".to_owned(),
                        message: format!("确定删除连接「{name}」吗？"),
                        action: ConfirmAction::DeleteConnection(id),
                    });
                }
                Action::CommitDeleteConnection(id) => {
                    self.connections.retain(|c| c.id != id);
                    self.rebuild_conn_search();
                    match config::save_connections(&self.connections) {
                        Ok(()) => self.pending_toast = Some("连接已删除".to_owned()),
                        Err(error) => self.pending_toast = Some(error),
                    }
                }
                Action::OpenSettings => {
                    self.dialog = Some(Dialog::Settings {
                        draft: self.settings.clone(),
                    });
                }
                Action::SaveSettings(settings) => {
                    let font_changed = settings.font_path != self.settings.font_path;
                    self.settings = settings;
                    self.settings_rev += 1;
                    self.palette = theme::palette(&self.settings.theme);
                    match config::save_settings(&self.settings) {
                        Ok(()) => {
                            self.pending_toast = Some(if font_changed {
                                "设置已保存；字体文件改动需重启生效".to_owned()
                            } else {
                                "设置已保存".to_owned()
                            });
                        }
                        Err(error) => self.pending_toast = Some(error),
                    }
                }
                Action::ToggleSidebar => self.sidebar_open = !self.sidebar_open,
                Action::Zoom(delta) => {
                    self.settings.zoom(delta);
                    self.settings_rev += 1;
                    let _ = config::save_settings(&self.settings);
                }
                Action::CopyText(text) => {
                    let chars = text.chars().count();
                    clipboard::copy_to_wayland(&text);
                    ui.copy_text(text);
                    self.pending_toast = Some(format!("已复制 {chars} 个字符"));
                }
                Action::AutoCopy(text) => {
                    clipboard::copy_to_wayland(&text);
                    ui.copy_text(text);
                }
                Action::Quit => {
                    self.confirmed_quit = true;
                    ui.quit();
                }
            }
        }
        acted
    }

    /// 保存连接并返回新列表（新建时分配 id）
    fn upsert(&mut self, mut connection: Connection) -> Vec<Connection> {
        if connection.id.trim().is_empty() {
            connection.id = config::now_id();
        }
        match self.connections.iter().position(|c| c.id == connection.id) {
            Some(index) => self.connections[index] = connection,
            None => self.connections.push(connection),
        }
        self.rebuild_conn_search();
        self.connections.clone()
    }

    fn drain_term_events(&mut self, ui: &mut Ui<'_>) {
        use crate::session::PendingTermEvent;
        use rio_vt::config::colors::ColorRgb;
        use rio_vt::event::WindowSize;

        let palette = self.palette;
        let font_size = self.settings.font_size;
        let scale = ui.scale_factor();
        for idx in 0..self.sessions.len() {
            for ev in self.sessions[idx].take_term_events() {
                match ev {
                    PendingTermEvent::CopyText(text) => {
                        if osc52_write_allowed(&self.settings, &text) {
                            clipboard::copy_to_wayland(&text);
                            ui.copy_text(text);
                        } else if text.len() > OSC52_MAX_BYTES {
                            self.pending_toast = Some(format!(
                                "OSC 52 内容超过 {} KiB，已忽略",
                                OSC52_MAX_BYTES / 1024
                            ));
                        }
                    }
                    PendingTermEvent::LoadClipboard(formatter) => {
                        if self.settings.osc52_read {
                            let text =
                                clipboard::paste_text(|| ui.clipboard_text()).unwrap_or_default();
                            let reply = formatter(&text);
                            self.sessions[idx].write(reply.as_bytes());
                        }
                    }
                    PendingTermEvent::ColorRequest(index, formatter) => {
                        let color = match index {
                            0 => palette.fg,
                            1 => palette.bg,
                            _ => palette.cursor,
                        };
                        let reply = formatter(ColorRgb {
                            r: (color.r * 255.0).round() as u8,
                            g: (color.g * 255.0).round() as u8,
                            b: (color.b * 255.0).round() as u8,
                        });
                        self.sessions[idx].write(reply.as_bytes());
                    }
                    PendingTermEvent::TextAreaSizeRequest(formatter) => {
                        let cm =
                            crate::view::measure(ui.font_system(), Font::mono(font_size), scale);
                        let s = &self.sessions[idx];
                        let ws = WindowSize {
                            rows: s.rows as u16,
                            cols: s.cols as u16,
                            width: (s.cols as f32 * cm.cell_w) as u16,
                            height: (s.rows as f32 * cm.row_h) as u16,
                        };
                        let reply = formatter(ws);
                        self.sessions[idx].write(reply.as_bytes());
                    }
                }
            }
        }
    }

    /* ---------------------------- 快捷键 ---------------------------- */

    fn handle_shortcuts(&mut self, ui: &Ui<'_>) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.dialog.is_some() {
            return actions;
        }
        if ui.shortcut_pressed(Shortcut::command('t').shift()) {
            actions.push(Action::OpenLocal);
        }
        if ui.shortcut_pressed(Shortcut::command('w').shift()) {
            if let Some(tab_id) = self.active {
                actions.push(Action::CloseTab(tab_id));
            }
        }
        if ui.shortcut_pressed(Shortcut::command('k').shift()) {
            if let Some(pane) = self.active_pane_id() {
                actions.push(Action::ClosePane(pane));
            }
        }
        if ui.shortcut_pressed(Shortcut::command('r').shift()) {
            if let Some(pane) = self.active_pane_id() {
                actions.push(Action::RequestReconnect(pane));
            }
        }
        if ui.shortcut_pressed(Shortcut::command('d').shift()) {
            actions.push(Action::SplitActive(SplitDir::LeftRight));
        }
        if ui.shortcut_pressed(Shortcut::command('e').shift()) {
            actions.push(Action::SplitActive(SplitDir::TopBottom));
        }
        if ui.shortcut_pressed(Shortcut::command('n').shift()) {
            actions.push(Action::NewConnection);
        }
        if ui.shortcut_pressed(Shortcut::command('p').shift()) {
            actions.push(Action::OpenSettings);
        }
        if ui.shortcut_pressed(Shortcut::command('b').shift()) {
            actions.push(Action::ToggleSidebar);
        }
        if ui.shortcut_pressed(Shortcut::command('='))
            || ui.shortcut_pressed(Shortcut::command('=').shift())
            || ui.shortcut_pressed(Shortcut::command('+'))
        {
            actions.push(Action::Zoom(1.0));
        }
        if ui.shortcut_pressed(Shortcut::command('-')) {
            actions.push(Action::Zoom(-1.0));
        }
        if ui.shortcut_pressed(Shortcut::command('0')) {
            let default = Settings::default().font_size;
            actions.push(Action::Zoom(default - self.settings.font_size));
        }
        actions
    }

    /* ---------------------------- 面板 ---------------------------- */

    fn tab_bar(&self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        ui.row()
            .w_fill()
            .h(36)
            .px(0)
            .gap(0)
            .items_center()
            .children(|ui| {
                ui.scroll().flex_row().w_fill().gap(2).children(|ui| {
                    for tab in &self.tabs {
                        let id = tab.id;
                        let active = self.active == Some(id);
                        let Some(summary) = self.tab_summaries.get(&id) else {
                            continue;
                        };
                        let running = summary.running > 0;
                        let ssh = summary.ssh;
                        let title = summary.short.clone();
                        let tip = summary.tip.clone();
                        let dot_color = match (summary.cmd_status, summary.cmd_code) {
                            (CommandStatus::Working, _) => Color::hex(0xfacc15),
                            (CommandStatus::Done, _) => Color::hex(0x30d158),
                            (CommandStatus::Error, _) => Color::hex(0xff453a),
                            (CommandStatus::Idle, _) => self.palette.chrome_dim.alpha(0.45),
                        };
                        let base_theme = ui.theme();
                        let ssh_color = self.palette.ansi[13];
                        let tab_theme = if ssh {
                            let mut theme = base_theme;
                            theme.accent = ssh_color;
                            theme.accent_hover = ssh_color.mix(base_theme.foreground, 0.15);
                            theme.accent_active = ssh_color.mix(self.palette.bg, 0.2);
                            theme.accent_foreground = self.palette.bg;
                            theme.foreground = ssh_color;
                            theme.border_strong = ssh_color;
                            theme
                        } else {
                            base_theme
                        };
                        ui.key(id, |ui| {
                            ui.row().gap(4).items_center().px(4).children(|ui| {
                                ui.text("●").text_size(10).text_color(dot_color);
                                let resp = ui.with_theme(tab_theme, |ui| {
                                    let button =
                                        ui.button(format!(" {title} ")).small().tooltip(&tip);
                                    let button = if active {
                                        button.primary()
                                    } else if running {
                                        button.ghost()
                                    } else {
                                        button.outline()
                                    };
                                    button.response()
                                });
                                if resp.clicked() {
                                    actions.push(Action::Activate(id));
                                }
                                if resp.double_clicked() {
                                    actions.push(Action::BeginRename(id));
                                }
                                if resp.middle_clicked() {
                                    actions.push(Action::CloseTab(id));
                                }
                                if ui
                                    .button("×")
                                    .small()
                                    .ghost()
                                    .tooltip("关闭标签 (Ctrl+Shift+W)")
                                    .clicked()
                                {
                                    actions.push(Action::CloseTab(id));
                                }
                            });
                        });
                    }
                });
            });
    }

    fn sidebar(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        let palette = self.palette;
        ui.column()
            .w_fill()
            .h_fill()
            .p(8)
            .gap(6)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text("连接");
                        if ui
                            .button("隐藏")
                            .small()
                            .ghost()
                            .tooltip("Ctrl+Shift+B")
                            .clicked()
                        {
                            actions.push(Action::ToggleSidebar);
                        }
                    });
                ui.row().w_fill().gap(6).children(|ui| {
                    if ui.button("+ 新建连接").small().primary().clicked() {
                        actions.push(Action::NewConnection);
                    }
                    if ui
                        .button("本地终端")
                        .small()
                        .outline()
                        .tooltip("新建本地终端 (Ctrl+Shift+T)")
                        .clicked()
                    {
                        actions.push(Action::OpenLocal);
                    }
                });
                ui.text_input(&mut self.search).placeholder("搜索连接…");
                let query = self.search.trim().to_lowercase();
                let mut shown = 0usize;
                ui.scroll().w_fill().h_fill().children(|ui| {
                    if self.connections.is_empty() {
                        ui.text("还没有连接。点「新建连接」添加，或把现有 xterm 的 connections.json 放进 ~/.config/gterm/。")
                            .text_sm()
                            .muted();
                    }
                    for (index, connection) in self.connections.iter().enumerate() {
                        let haystack = self
                            .conn_search
                            .get(index)
                            .map(String::as_str)
                            .unwrap_or_default();
                        if !query.is_empty() && !haystack.contains(&query) {
                            continue;
                        }
                        shown += 1;
                        let running = self.connection_running(&connection.id);
                        let connection_id = connection.id.clone();
                        ui.key(&connection_id, |ui| {
                            ui.column()
                                .w_fill()
                                .p(6)
                                .gap(4)
                                .bg_muted()
                                .rounded(6)
                                .children(|ui| {
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        ui.text(if running { "●" } else { "○" }).text_color(
                                            if running {
                                                palette.ansi[10]
                                            } else {
                                                palette.chrome_dim
                                            },
                                        );
                                        ui.column().w_fill().gap(1).children(|ui| {
                                            ui.text(&connection.name);
                                            ui.text(format!(
                                                "{}@{}:{}",
                                                connection.user, connection.host, connection.port
                                            ))
                                            .text_sm()
                                            .muted();
                                        });
                                    });
                                    ui.row().w_fill().gap(4).justify_end().children(|ui| {
                                        if ui.button("连接").small().primary().clicked() {
                                            actions.push(Action::OpenSsh(connection.clone()));
                                        }
                                        if ui.button("编辑").small().clicked() {
                                            actions.push(Action::EditConnection(connection.clone()));
                                        }
                                        if ui.button("删除").small().danger().clicked() {
                                            actions.push(Action::DeleteConnection(
                                                connection.id.clone(),
                                            ));
                                        }
                                    });
                                });
                        });
                    }
                    if self.connections.is_empty() {
                        // 空状态提示已在上方
                    } else if shown == 0 {
                        ui.text("没有匹配的连接").text_sm().muted();
                    }
                });
            });
    }

    fn terminal_area(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        if self.tabs.is_empty() {
            ui.column().fill().center().gap(8).children(|ui| {
                ui.heading("没有打开的终端");
                ui.text("Ctrl+Shift+T 新建本地终端").muted();
            });
            self.focused_pane = None;
            return;
        }
        let Some(tab_index) = self.active_tab_index() else {
            return;
        };
        // 暂时取出布局树，避免与 self 其他字段的借用冲突
        let mut layout = std::mem::replace(&mut self.tabs[tab_index].layout, Layout::Leaf(0));
        let mut active_pane = self.tabs[tab_index].active_pane;
        if active_pane.is_none() || !layout.contains(active_pane.unwrap_or(0)) {
            active_pane = layout.first_leaf();
        }
        let single_pane = layout.leaf_count() == 1;

        let area_rect;
        {
            let mut ctx = PaneCtx {
                sessions: &mut self.sessions,
                settings: &self.settings,
                palette: self.palette,
                scale: self.scale,
                actions,
                focus_pane: &mut self.focus_pane,
                focused_pane: &mut self.focused_pane,
                active_pane: &mut active_pane,
                pane_sizes: &mut self.pane_sizes,
                single_pane,
                any_focused: false,
                dialog_open: self.dialog.is_some(),
                cursor_on: self.cursor_on,
                settings_rev: self.settings_rev,
            };
            // 包一层容器只是为了量终端区域：分页可能是"进程已退出"面板，不能用分页自己的矩形推算
            let (_, response) = ui.column().fill().children_with_response(|ui| {
                render_layout(ui, &mut layout, &mut ctx);
            });
            area_rect = response.rect();
            if !ctx.any_focused {
                *ctx.focused_pane = None;
            }
        }

        self.tabs[tab_index].layout = layout;
        self.tabs[tab_index].active_pane = active_pane;
        let size = (area_rect.w, area_rect.h);
        if size.0 > 0.0 && size.1 > 0.0 {
            if let Some(prev) = self.area_size.filter(|p| p.0 > 0.0 && p.1 > 0.0) {
                let (fx, fy) = (size.0 / prev.0, size.1 / prev.1);
                if (fx - 1.0).abs() > 0.005 || (fy - 1.0).abs() > 0.005 {
                    // 区域尺寸变了（窗口缩放、侧栏开关）：各标签的切分按比例跟着变
                    for tab in &mut self.tabs {
                        tab.layout.rescale(fx, fy);
                    }
                }
            }
            self.area_size = Some(size);
        }
    }

    fn status_bar(&self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        ui.row()
            .w_fill()
            .h(28)
            .px(8)
            .gap(8)
            .items_center()
            .children(|ui| {
                match self.active_session_index().map(|i| &self.sessions[i]) {
                    Some(session) => {
                        ui.text(session.location()).text_sm().muted();
                        ui.vertical_separator();
                        ui.text(format!("{}x{}", session.cols, session.rows))
                            .text_sm()
                            .muted();
                        ui.vertical_separator();
                        let ime = session.counters.ime_commits.load(Ordering::Relaxed);
                        ui.text(format!("↑{} | IME {}", session.history_size(), ime))
                            .text_sm()
                            .muted();
                    }
                    None => {
                        ui.text("就绪").text_sm().muted();
                    }
                }
                ui.spacer();
                if ui
                    .button("左右分页")
                    .small()
                    .ghost()
                    .tooltip("在右侧分出新分页 (Ctrl+Shift+D)")
                    .clicked()
                {
                    actions.push(Action::SplitActive(SplitDir::LeftRight));
                }
                if ui
                    .button("上下分页")
                    .small()
                    .ghost()
                    .tooltip("在下方分出新分页 (Ctrl+Shift+E)")
                    .clicked()
                {
                    actions.push(Action::SplitActive(SplitDir::TopBottom));
                }
                ui.text(format!("字号 {:.0}", self.settings.font_size))
                    .text_sm()
                    .muted();
                if ui
                    .button("A−")
                    .small()
                    .ghost()
                    .tooltip("缩小字号 (Ctrl+-)")
                    .clicked()
                {
                    actions.push(Action::Zoom(-1.0));
                }
                if ui
                    .button("A+")
                    .small()
                    .ghost()
                    .tooltip("放大字号 (Ctrl+=)")
                    .clicked()
                {
                    actions.push(Action::Zoom(1.0));
                }
                if ui
                    .button(if self.sidebar_open {
                        "收起侧栏"
                    } else {
                        "展开侧栏"
                    })
                    .small()
                    .ghost()
                    .clicked()
                {
                    actions.push(Action::ToggleSidebar);
                }
                if ui.button("设置").small().ghost().clicked() {
                    actions.push(Action::OpenSettings);
                }
            });
    }

    /* ---------------------------- 弹窗 ---------------------------- */

    fn dialogs(&mut self, ui: &mut Ui<'_>, actions: &mut Vec<Action>) {
        let loaded_fonts = self.loaded_fonts.join("、");
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let mut close = false;
        match dialog {
            Dialog::Connection(form) => {
                if !ui.is_dialog_open(DLG_CONN) {
                    ui.open_dialog(DLG_CONN);
                }
                let title = if form.editing_id.is_some() {
                    "编辑连接"
                } else {
                    "新建连接"
                };
                ui.dialog(DLG_CONN).title(title).children(|ui| {
                    ui.column().w(380).gap(8).children(|ui| {
                        ui.field("名称").children(|ui| {
                            ui.text_input(&mut form.draft.name).w_fill();
                        });
                        ui.field("主机").children(|ui| {
                            ui.text_input(&mut form.draft.host)
                                .placeholder("10.0.0.5 或 example.com");
                        });
                        ui.field("端口").children(|ui| {
                            ui.number_input(&mut form.draft.port, 1..=65535);
                        });
                        ui.field("用户名").children(|ui| {
                            ui.text_input(&mut form.draft.user);
                        });
                        ui.field("认证").children(|ui| {
                            let options = [
                                ("password".to_owned(), "密码（交给 ssh 交互输入）"),
                                ("key".to_owned(), "密钥文件"),
                            ];
                            ui.select(&mut form.draft.auth_type, &options);
                        });
                        if form.draft.auth_type == "key" {
                            ui.field("密钥路径").children(|ui| {
                                let mut key = form.draft.key_path.clone().unwrap_or_default();
                                if ui
                                    .text_input(&mut key)
                                    .placeholder("~/.ssh/id_ed25519")
                                    .changed()
                                {
                                    form.draft.key_path = Some(key);
                                }
                            });
                        }
                        if let Some(error) = &form.error {
                            ui.text(error).text_color(Color::hex(0xff6b6b));
                        }
                        ui.row().w_fill().gap(8).justify_end().children(|ui| {
                            if ui.button("保存").primary().clicked() {
                                match form.draft.validate() {
                                    Ok(()) => {
                                        actions.push(Action::SaveConnection(form.draft.clone()));
                                        ui.close_dialog(DLG_CONN);
                                        close = true;
                                    }
                                    Err(error) => form.error = Some(error),
                                }
                            }
                            if ui.button("取消").clicked() {
                                ui.close_dialog(DLG_CONN);
                                close = true;
                            }
                        });
                    });
                });
                if ui.dialog_dismissed(DLG_CONN) {
                    close = true;
                }
            }
            Dialog::Settings { draft } => {
                if !ui.is_dialog_open(DLG_SETTINGS) {
                    ui.open_dialog(DLG_SETTINGS);
                }
                ui.dialog(DLG_SETTINGS).title("设置").children(|ui| {
                    ui.column().w(400).gap(8).children(|ui| {
                        ui.field("字号").children(|ui| {
                            let mut size = draft.font_size;
                            if ui.slider(&mut size, config::FONT_MIN..=config::FONT_MAX).changed() {
                                draft.set_font_size(size);
                            }
                        });
                        ui.field("回滚行数").children(|ui| {
                            ui.number_input(&mut draft.scrollback, 100..=200_000);
                        });
                        ui.field("主题").children(|ui| {
                            let mut index = theme::THEMES
                                .iter()
                                .position(|(id, _)| *id == draft.theme)
                                .unwrap_or(0);
                            let options: Vec<(usize, &str)> = theme::THEMES
                                .iter()
                                .enumerate()
                                .map(|(i, (_, name))| (i, *name))
                                .collect();
                            if ui.select(&mut index, &options).changed() {
                                draft.theme = theme::THEMES[index].0.to_owned();
                            }
                        });
                        ui.field("Shell").children(|ui| {
                            let mut shell = draft.shell.clone().unwrap_or_default();
                            if ui
                                .text_input(&mut shell)
                                .placeholder("留空使用 $SHELL")
                                .changed()
                            {
                                draft.shell = if shell.trim().is_empty() {
                                    None
                                } else {
                                    Some(shell)
                                };
                            }
                        });
                        ui.field("字体文件").children(|ui| {
                            let mut font = draft.font_path.clone().unwrap_or_default();
                            if ui
                                .text_input(&mut font)
                                .placeholder("留空使用系统等宽字体栈")
                                .changed()
                            {
                                draft.font_path = if font.trim().is_empty() {
                                    None
                                } else {
                                    Some(font)
                                };
                            }
                        });
                        ui.checkbox(&mut draft.cursor_blink, "光标闪烁");
                        ui.checkbox(&mut draft.auto_copy_on_select, "选中即复制");
                        ui.checkbox(
                            &mut draft.right_click_paste,
                            "右键直接粘贴（Shift+右键打开菜单）",
                        );
                        ui.checkbox(&mut draft.notify_command, "命令结束后弹出系统通知");
                        ui.field("通知最短时长（秒）").children(|ui| {
                            ui.number_input(&mut draft.notify_min_duration, 0..=3600);
                        });
                        ui.checkbox(&mut draft.osc52_write, "允许程序写入剪贴板（OSC 52）");
                        ui.checkbox(
                            &mut draft.osc52_read,
                            "允许程序读取剪贴板（OSC 52，默认关闭）",
                        );
                        ui.text("标签圆点：黄=运行中，绿=完成，红=出错；短于最短时长的命令不通知（0 表示都通知）。")
                            .text_sm()
                            .muted();
                        ui.text(format!("已加载字体：{loaded_fonts}"))
                            .text_sm()
                            .muted();
                        ui.text("主题、字号与通知设置保存后立即生效；字体文件、Shell 与回滚行数新开终端生效（字体文件需重启）。")
                            .text_sm()
                            .muted();
                        ui.row().w_fill().gap(8).justify_end().children(|ui| {
                            if ui.button("保存").primary().clicked() {
                                actions.push(Action::SaveSettings(draft.clone()));
                                ui.close_dialog(DLG_SETTINGS);
                                close = true;
                            }
                            if ui.button("取消").clicked() {
                                ui.close_dialog(DLG_SETTINGS);
                                close = true;
                            }
                        });
                    });
                });
                if ui.dialog_dismissed(DLG_SETTINGS) {
                    close = true;
                }
            }
            Dialog::Confirm {
                title,
                message,
                action,
            } => {
                if !ui.is_dialog_open(DLG_CONFIRM) {
                    ui.open_dialog(DLG_CONFIRM);
                }
                let title = title.clone();
                let message = message.clone();
                let action = action.clone();
                let danger = matches!(
                    action,
                    ConfirmAction::Quit | ConfirmAction::DeleteConnection(_)
                );
                let dialog = ui
                    .alert_dialog(DLG_CONFIRM, title)
                    .description(message)
                    .cancel("取消")
                    .confirm("确定");
                let confirmed = if danger {
                    dialog.danger().confirmed()
                } else {
                    dialog.confirmed()
                };
                if confirmed {
                    actions.push(match action {
                        ConfirmAction::ClosePane(id) => Action::ForceClosePane(id),
                        ConfirmAction::CloseTab(id) => Action::ForceCloseTab(id),
                        ConfirmAction::DeleteConnection(id) => Action::CommitDeleteConnection(id),
                        ConfirmAction::Reconnect(id) => Action::Reconnect(id),
                        ConfirmAction::Quit => Action::Quit,
                    });
                    close = true;
                } else if ui.dialog_dismissed(DLG_CONFIRM) {
                    close = true;
                }
            }
            Dialog::Rename { id, value } => {
                if !ui.is_dialog_open(DLG_RENAME) {
                    ui.open_dialog(DLG_RENAME);
                }
                let id = *id;
                let mut submit = false;
                ui.dialog(DLG_RENAME).title("重命名标签").children(|ui| {
                    ui.column().w(320).gap(8).children(|ui| {
                        let resp = ui
                            .text_input(&mut *value)
                            .autofocus()
                            .placeholder("留空恢复自动标题")
                            .response();
                        if resp.submitted() {
                            submit = true;
                        }
                        ui.row().w_fill().gap(8).justify_end().children(|ui| {
                            if ui.button("确定").primary().clicked() {
                                submit = true;
                            }
                            if ui.button("取消").clicked() {
                                close = true;
                            }
                        });
                    });
                });
                if submit {
                    actions.push(Action::CommitRename(id, value.clone()));
                    ui.close_dialog(DLG_RENAME);
                    close = true;
                } else if ui.dialog_dismissed(DLG_RENAME) {
                    close = true;
                }
            }
        }
        if close {
            self.dialog = None;
            self.focus_active_pane();
        }
    }
}

/* ---------------------------- 分页渲染 ---------------------------- */

/// 一次指针事件之后，选区拖拽与滚动条拖拽是否还应保持。
///
/// 松开必须清掉两者；按键状态丢失（既没按下也没松开，例如在窗口外松开且没收到事件）也要清掉，
/// 否则滚动条会一直跟着鼠标走。
fn drag_flags_after(
    pressed: bool,
    down: bool,
    released: bool,
    selecting: bool,
    scrollbar_drag: bool,
) -> (bool, bool) {
    if released || (!pressed && !down) {
        (false, false)
    } else {
        (selecting, scrollbar_drag)
    }
}

/// 标签栏圆点的提示文字
fn command_tip(status: CommandStatus, code: Option<i32>) -> String {
    match (status, code) {
        (CommandStatus::Working, _) => "命令正在运行".to_owned(),
        (CommandStatus::Done, _) => "命令已完成".to_owned(),
        (CommandStatus::Error, Some(code)) => format!("命令执行失败（退出码 {code}）"),
        (CommandStatus::Error, None) => "命令出错".to_owned(),
        (CommandStatus::Idle, _) => "终端就绪".to_owned(),
    }
}

/// 一个标签内各分页的命令状态 → 标签圆点：任何分页在运行就是运行中，否则取序号最新的那次结果
fn summarize_commands(
    snapshots: &[(CommandStatus, Option<i32>, u64)],
) -> (CommandStatus, Option<i32>) {
    let mut latest: Option<(u64, CommandStatus, Option<i32>)> = None;
    let mut any_working = false;
    for &(status, code, seq) in snapshots {
        if status == CommandStatus::Working {
            any_working = true;
        }
        if status != CommandStatus::Idle && latest.map(|l| seq > l.0).unwrap_or(true) {
            latest = Some((seq, status, code));
        }
    }
    if any_working {
        return (CommandStatus::Working, None);
    }
    match latest {
        Some((_, status, code)) => (status, code),
        None => (CommandStatus::Idle, None),
    }
}

fn connection_haystack(connection: &Connection) -> String {
    format!(
        "{} {} {} {}",
        connection.name, connection.host, connection.user, connection.port
    )
    .to_lowercase()
}

/// OSC 52 写入剪贴板的大小上限
const OSC52_MAX_BYTES: usize = 1 << 20;

/// OSC 52 写入是否放行：开关打开且不超过上限
fn osc52_write_allowed(settings: &Settings, text: &str) -> bool {
    settings.osc52_write && text.len() <= OSC52_MAX_BYTES
}

/// 复制快捷键是否由终端分页处理：弹窗打开时让给输入框，不抢。
fn handles_copy_shortcut(
    dialog_open: bool,
    area_focused: bool,
    is_active_pane: bool,
    copy_key_pressed: bool,
) -> bool {
    !dialog_open && copy_key_pressed && (area_focused || is_active_pane)
}

struct PaneCtx<'a> {
    sessions: &'a mut Vec<Session>,
    settings: &'a Settings,
    palette: Palette,
    scale: f32,
    actions: &'a mut Vec<Action>,
    focus_pane: &'a mut Option<u64>,
    focused_pane: &'a mut Option<u64>,
    active_pane: &'a mut Option<u64>,
    pane_sizes: &'a mut HashMap<u64, (f32, f32)>,
    single_pane: bool,
    any_focused: bool,
    dialog_open: bool,
    cursor_on: bool,
    settings_rev: u64,
}

fn render_layout(ui: &mut Ui<'_>, node: &mut Layout, ctx: &mut PaneCtx<'_>) {
    match node {
        Layout::Leaf(id) => render_pane(ui, *id, ctx),
        Layout::Split {
            dir,
            size,
            first,
            second,
        } => {
            let res = ui.resizable(size).min(80).min_rest(80);
            let res = if *dir == SplitDir::TopBottom {
                res.vertical()
            } else {
                res
            };
            let rest = res.first(|ui| render_layout(ui, first, ctx));
            rest.second(|ui| render_layout(ui, second, ctx));
        }
    }
}

fn render_pane(ui: &mut Ui<'_>, session_id: u64, ctx: &mut PaneCtx<'_>) {
    let Some(index) = ctx.sessions.iter().position(|s| s.id == session_id) else {
        return;
    };

    if !ctx.sessions[index].is_running() {
        let (title, detail) = match &ctx.sessions[index].status {
            SessionStatus::Exited(code) => ("进程已退出".to_owned(), format!("退出码 {code}")),
            SessionStatus::Failed(error) => ("启动失败".to_owned(), error.clone()),
            SessionStatus::Running => (String::new(), String::new()),
        };
        let close_label = if ctx.single_pane {
            "关闭标签"
        } else {
            "关闭分页"
        };
        let mut reconnect = false;
        let mut close = false;
        let palette = ctx.palette;
        ui.column().fill().center().gap(10).children(|ui| {
            let _ = palette;
            ui.heading(&title);
            ui.text(crate::view::truncate(&detail, 52)).muted();
            ui.row().gap(8).children(|ui| {
                if ui.button("重新连接").primary().clicked() {
                    reconnect = true;
                }
                if ui.button(close_label).outline().clicked() {
                    close = true;
                }
            });
        });
        if reconnect {
            ctx.actions.push(Action::Reconnect(session_id));
        }
        if close {
            ctx.actions.push(Action::ClosePane(session_id));
        }
        if *ctx.focused_pane == Some(session_id) {
            *ctx.focused_pane = None;
        }
        return;
    }

    let settings = ctx.settings;
    let palette = ctx.palette;
    let font = Font::mono(settings.font_size);
    let cm = crate::view::measure(ui.font_system(), font, ctx.scale);
    let focus_requested = *ctx.focus_pane == Some(session_id);
    if focus_requested {
        *ctx.focus_pane = None;
    }

    let mut copy_out: Option<String> = None;
    let mut auto_copy_out: Option<String> = None;
    let session = &mut ctx.sessions[index];

    // 内容没变就不重绘：cpui 的 custom_area 只在 revision、位置变化或别处重画到这里时才重画。
    // revision 取自本帧处理输入之前；处理中若又变了，touch()/request_repaint 会补一帧。
    let revision = crate::view::PaneRevision {
        content: session.paint_revision(),
        cursor_on: ctx.cursor_on,
        preedit: session.view.preedit_rev,
        settings: ctx.settings_rev,
        scale_bits: ctx.scale.to_bits(),
        fonts: ui.font_system().revision(),
    }
    .value();

    let area = ui
        .custom_area(session_id as u32, Sizing::FILL, Sizing::FILL)
        .revision(revision)
        .opaque()
        .ime()
        .track_pointer()
        .aria_label("终端分页")
        .response();
    let rect = area.rect();
    if std::env::var_os("GTERM_DEBUG_PTR").is_some() {
        let inp = ui.input();
        if inp.pressed || inp.released || inp.down {
            eprintln!("[ptr] pointer={:?} down={} pressed={} released={} area.rect={:?} area.hovered={} scale={}", inp.pointer, inp.down, inp.pressed, inp.released, rect, area.hovered(), ui.scale_factor());
        }
    }
    let mut cols = session.cols;
    let mut rows = session.rows;
    if rect.w > 1.0 && rect.h > 1.0 {
        ctx.pane_sizes.insert(session_id, (rect.w, rect.h));
        cols = ((rect.w / cm.cell_w).floor() as usize).max(2);
        rows = ((rect.h / cm.row_h).floor() as usize).max(1);
        session.resize(cols, rows);
    }
    if focus_requested && !area.focused() {
        ui.focus(&area);
    }
    let focused_now = area.focused() || focus_requested;
    if focused_now {
        ctx.any_focused = true;
        *ctx.focused_pane = Some(session_id);
        *ctx.active_pane = Some(session_id);
    }

    let snap = session.with_term(crate::view::snapshot);
    // 只有真的按了复制键的那一帧才物化选区文本；平时只问「有没有选区」
    let any_copy_key = ui
        .input()
        .shortcuts
        .iter()
        .any(|s| input::is_copy_shortcut(*s) || input::is_plain_c_copy(*s));
    let has_sel = any_copy_key && session.selection_text().is_some_and(|t| !t.is_empty());
    let has_range = session.has_selection_range();

    // ---- IME / 键盘 ----
    let ime_data = ui
        .ime_on(&area)
        .map(|ime| (ime.text().to_owned(), ime.pasted(), ime.preedit().to_owned()));
    if let Some((mut text, pasted, preedit)) = ime_data {
        if pasted {
            // cpui 的 Ctrl+V 读的是 X11 剪贴板；Wayland 会话下改用 Wayland 剪贴板内容
            if let Some(wayland) = clipboard::wayland_text() {
                text = wayland;
            }
        }
        let enc = input::encode_input(&ui.input().shortcuts, &text, pasted, snap.mode, has_sel);
        if !enc.bytes.is_empty() {
            session.write(&enc.bytes);
        }
        if enc.ime_commits > 0 {
            session
                .counters
                .ime_commits
                .fetch_add(enc.ime_commits, Ordering::Relaxed);
        }
        let new_preedit = if preedit.is_empty() {
            None
        } else {
            Some(preedit)
        };
        if session.preedit != new_preedit {
            if new_preedit.is_some() {
                session.counters.ime_preedit.fetch_add(1, Ordering::Relaxed);
            }
            session.preedit = new_preedit;
            session.view.preedit_rev += 1;
            // revision 在处理输入之前算好，这里变了要补一帧才会重绘
            ui.request_repaint();
        }
        for shortcut in &ui.input().shortcuts {
            if input::is_scroll_shortcut(*shortcut) {
                match shortcut.key {
                    KeyCode::Named(Key::PageUp) => session.scroll(rows as i32),
                    KeyCode::Named(Key::PageDown) => session.scroll(-(rows as i32)),
                    KeyCode::Named(Key::Home) => session.scroll_to_top(),
                    KeyCode::Named(Key::End) => session.scroll_to_bottom(),
                    _ => {}
                }
            }
        }
        let cursor_row = cursor_screen_row(snap.cursor.row.0, snap.offset, rows) as f32;
        let cursor_col = snap.cursor.col.0 as f32;
        ui.set_ime_caret(
            &area,
            Rect::new(
                cursor_col * cm.cell_w,
                cursor_row * cm.row_h,
                cm.cell_w,
                cm.row_h,
            ),
        );
    } else if session.preedit.take().is_some() {
        // 焦点离开分页：组字串不该留在屏幕上
        session.view.preedit_rev += 1;
        ui.request_repaint();
    }

    // 复制快捷键不依赖 IME 焦点：选完文字后点过工具栏/标签栏也能复制当前活动分页的选区；
    // 弹窗打开时让给输入框，不抢。
    if handles_copy_shortcut(
        ctx.dialog_open,
        area.focused(),
        *ctx.active_pane == Some(session_id),
        any_copy_key,
    ) {
        if let Some(text) = session.selection_text().filter(|t| !t.is_empty()) {
            copy_out = Some(text);
        }
    }

    // ---- 鼠标 ----
    let (
        pointer,
        primary_pressed,
        primary_released,
        primary_down,
        shift,
        command,
        wheel,
        scroll_clip,
    ) = {
        let inp = ui.input();
        (
            inp.pointer,
            inp.pressed,
            inp.released,
            inp.down,
            inp.shift,
            inp.command,
            inp.scroll,
            (inp.scroll.is_finite() && inp.scroll.abs() > 0.5),
        )
    };
    let inside = pointer
        .map(|(x, y)| x >= rect.x && x < rect.x + rect.w && y >= rect.y && y < rect.y + rect.h)
        .unwrap_or(false);
    if inside && primary_pressed && area.hovered() {
        *ctx.active_pane = Some(session_id);
        *ctx.focused_pane = Some(session_id);
        ctx.any_focused = true;
    }
    let scrollbar = crate::view::scrollbar_rect(rect);
    let reporting = input::mouse_reporting(snap.mode);
    let local_select = !reporting || shift;
    let sgr = snap.mode.contains(rio_vt::crosswords::Mode::SGR_MOUSE);
    if inside && local_select {
        ui.set_cursor(CursorIcon::Text);
    }
    // Ctrl+悬停时高亮链接/路径，Ctrl+点击打开
    let link_target = if inside && command && local_select {
        pointer.and_then(|pos| {
            let (col, row) = crate::view::cell_at(rect, &cm, pos, cols, rows);
            session.link_target_at(col, row)
        })
    } else {
        None
    };
    if link_target.is_some() && !session.view.scrollbar_drag {
        ui.set_cursor(CursorIcon::Pointer);
    }

    if let Some(pos) = pointer {
        let (col, row) = crate::view::cell_at(rect, &cm, pos, cols, rows);
        let active_ptr = inside || session.view.selecting || session.view.scrollbar_drag;
        let mut opened_link = false;
        if command && primary_pressed && inside && area.hovered() {
            if let Some(target) = link_target.as_ref() {
                crate::links::open(target);
                opened_link = true;
            }
        }
        if active_ptr && !opened_link {
            let (point, side) =
                crate::view::selection_point(rect, &cm, pos, snap.offset, cols, rows);
            if !local_select {
                let wants_motion = input::mouse_wants_motion(snap.mode);
                let cell = (col, row);
                let mut last = session.view.hover_cell;
                let mut send = |event: MouseEvent| {
                    if let Some(bytes) = input::encode_mouse(event, col, row, sgr) {
                        session.write(&bytes);
                    }
                };
                if primary_pressed && inside && area.hovered() {
                    send(MouseEvent::Press(MouseButton::Primary));
                    last = Some(cell);
                }
                if primary_released {
                    send(MouseEvent::Release(MouseButton::Primary));
                }
                if !primary_pressed && !primary_released && wants_motion {
                    if primary_down {
                        if last != Some(cell) {
                            send(MouseEvent::Drag(MouseButton::Primary));
                            last = Some(cell);
                        }
                    } else if last != Some(cell) {
                        send(MouseEvent::Move);
                        last = Some(cell);
                    }
                }
                session.view.hover_cell = last;
            } else if primary_pressed
                && inside
                && area.hovered()
                && scrollbar
                    .map(|s| {
                        pos.0 >= s.x - 6.0
                            && pos.0 <= s.x + s.w + 6.0
                            && pos.1 >= s.y
                            && pos.1 <= s.y + s.h
                    })
                    .unwrap_or(false)
            {
                session.view.scrollbar_drag = true;
                session.view.selecting = false;
            } else if primary_pressed && inside && area.hovered() {
                session.view.scrollbar_drag = false;
                if shift {
                    if let Some(mut selection) = session
                        .with_term(|t| t.selection.clone())
                        .filter(|s| s.ty == SelectionType::Simple)
                    {
                        selection.update(point, side);
                        session.set_selection(Some(selection));
                    } else {
                        session.set_selection(Some(Selection::new(
                            SelectionType::Simple,
                            point,
                            side,
                        )));
                    }
                    session.view.selecting = true;
                } else {
                    let now = std::time::Instant::now();
                    let count = match (session.view.last_click_at, session.view.last_click_count) {
                        (Some(at), n) if now.duration_since(at) <= Duration::from_millis(450) => {
                            if n >= 3 {
                                1
                            } else {
                                n + 1
                            }
                        }
                        _ => 1,
                    };
                    session.view.last_click_at = Some(now);
                    session.view.last_click_count = count;
                    let ty = match count {
                        2 => SelectionType::Semantic,
                        3 => SelectionType::Lines,
                        _ => SelectionType::Simple,
                    };
                    session.set_selection(Some(Selection::new(ty, point, side)));
                    session.view.selecting = true;
                }
            } else if primary_down && session.view.selecting {
                if let Some(mut selection) = session.with_term(|t| t.selection.clone()) {
                    selection.update(point, side);
                    session.set_selection(Some(selection));
                }
            }
        }
        if !inside {
            session.view.hover_cell = None;
        }

        if scroll_clip && inside && area.hovered() {
            let wheel_up = -wheel;
            if reporting && !shift {
                let event = if wheel_up > 0.0 {
                    MouseEvent::WheelUp
                } else {
                    MouseEvent::WheelDown
                };
                if let Some(bytes) = input::encode_mouse(event, col, row, sgr) {
                    session.write(&bytes);
                }
            } else {
                let lines = (wheel_up / 20.0).round() as i32;
                session.scroll(if lines == 0 {
                    wheel_up.signum() as i32
                } else {
                    lines
                });
            }
        }
    }

    // 松开或按键状态丢失时收尾。必须放在指针判断之外：在窗口外松开时没有指针位置，
    // 拖拽状态也要清掉，否则滚动条会一直跟着鼠标走。
    let (next_selecting, next_scrollbar) = drag_flags_after(
        primary_pressed,
        primary_down,
        primary_released,
        session.view.selecting,
        session.view.scrollbar_drag,
    );
    if primary_released {
        let was_selecting = session.view.selecting;
        let was_scrollbar = session.view.scrollbar_drag;
        let has_range =
            session.with_term(|t| t.selection.as_ref().and_then(|s| s.to_range(t)).is_some());
        if !has_range {
            session.set_selection(None);
        }
        if was_selecting && !was_scrollbar && settings.auto_copy_on_select {
            if let Some(text) = session.selection_text().filter(|t| !t.is_empty()) {
                session.view.copied_at = Some(std::time::Instant::now());
                session.view.copied_text = Some(text.clone());
                auto_copy_out = Some(text);
            }
        }
    }
    session.view.selecting = next_selecting;
    session.view.scrollbar_drag = next_scrollbar;

    if session.view.scrollbar_drag {
        if let (Some(pos), Some(track)) = (pointer, scrollbar) {
            let history = session.history_size();
            if history > 0 {
                let thumb_h = crate::view::thumb_height(track, rows, history);
                let travel = (track.h - thumb_h).max(1.0);
                let ratio = ((pos.1 - track.y) / travel).clamp(0.0, 1.0);
                let target = ((1.0 - ratio) * history as f32).round() as i32;
                let current = session.display_offset() as i32;
                session.scroll(target - current);
            }
        }
    }

    enum MenuPick {
        Copy,
        Paste,
        SelectAll,
        Clear,
    }
    let right_clicked = area.secondary_clicked();
    if right_clicked {
        *ctx.active_pane = Some(session_id);
        *ctx.focused_pane = Some(session_id);
        ctx.any_focused = true;
        ui.focus(&area);
        if settings.right_click_paste && !shift {
            session.view.ctx_menu = None;
            if let Some(text) = clipboard::paste_text(|| ui.clipboard_text())
                .filter(|t| !t.is_empty())
            {
                let bytes = input::encode_input(&[], &text, true, snap.mode, false).bytes;
                if !bytes.is_empty() {
                    session.write(&bytes);
                }
            }
        } else if let Some(pos) = pointer {
            session.view.ctx_menu = Some(pos);
        }
    }

    let mut dismiss_menu = false;
    let menu_pick: Option<MenuPick> = if let Some((mx, my)) = session.view.ctx_menu {
        let anchor = Rect::new(mx, my - 2.0, 1.0, 4.0);
        let (picked, menu_resp) = ui
            .overlay(cpui::Place::Below(anchor))
            .w(230)
            .p(6)
            .gap(2)
            .bg_surface()
            .bordered()
            .rounded_md()
            .shadow_lg()
            .children_with_response(|ui| {
                let b1 = ui
                    .menu_item("复制")
                    .shortcut(Shortcut::command('c').shift())
                    .disabled(!has_range)
                    .clicked();
                let b2 = ui
                    .menu_item("粘贴")
                    .shortcut(Shortcut::command('v'))
                    .clicked();
                ui.menu_separator();
                let b3 = ui.menu_item("全选").clicked();
                let b4 = ui.menu_item("清除选区").disabled(!has_range).clicked();
                if b1 {
                    return Some(MenuPick::Copy);
                }
                if b2 {
                    return Some(MenuPick::Paste);
                }
                if b3 {
                    return Some(MenuPick::SelectAll);
                }
                if b4 {
                    return Some(MenuPick::Clear);
                }
                None
            });
        let esc = ui.take_key(Key::Escape);
        let outside = {
            let inp = ui.input();
            let click = inp.pressed || (inp.secondary && !right_clicked);
            click
                && inp
                    .pointer
                    .map(|(px, py)| {
                        let r = menu_resp.rect();
                        !(px >= r.x && px < r.x + r.w && py >= r.y && py < r.y + r.h)
                    })
                    .unwrap_or(true)
        };
        if esc || outside {
            dismiss_menu = true;
            None
        } else {
            picked
        }
    } else {
        None
    };
    if dismiss_menu || menu_pick.is_some() {
        session.view.ctx_menu = None;
    }
    if menu_pick.is_some() {
        ui.focus(&area);
        *ctx.focused_pane = Some(session_id);
        ctx.any_focused = true;
    }
    match menu_pick {
        Some(MenuPick::Copy) => {
            if let Some(text) = session.selection_text().filter(|t| !t.is_empty()) {
                ctx.actions.push(Action::CopyText(text));
            }
        }
        Some(MenuPick::Paste) => {
            if let Some(text) = clipboard::paste_text(|| ui.clipboard_text())
                .filter(|t| !t.is_empty())
            {
                let bytes = input::encode_input(&[], &text, true, snap.mode, false).bytes;
                if !bytes.is_empty() {
                    session.write(&bytes);
                }
            }
        }
        Some(MenuPick::SelectAll) => {
            use rio_vt::crosswords::grid::Dimensions;
            use rio_vt::crosswords::pos::{Column, Pos, Side};
            let (top, bottom, last) = session.with_term(|t| {
                (
                    t.grid.topmost_line(),
                    t.grid.bottommost_line(),
                    t.grid.last_column(),
                )
            });
            let mut sel =
                Selection::new(SelectionType::Lines, Pos::new(top, Column(0)), Side::Left);
            sel.update(Pos::new(bottom, last), Side::Right);
            session.set_selection(Some(sel));
        }
        Some(MenuPick::Clear) => session.set_selection(None),
        None => {}
    }

    if let Some(text) = copy_out {
        ctx.actions.push(Action::CopyText(text));
    }
    if let Some(text) = auto_copy_out {
        ctx.actions.push(Action::AutoCopy(text));
    }
    let _ = palette;
}

impl App for Gterm {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let waker = ui.waker();
        self.waker = Some(waker.clone());
        for session in &self.sessions {
            session.frame_started();
        }
        if self.notifications.is_none() && !self.notify_unavailable {
            match cpui_notify::Notifications::new("gterm", waker.clone()) {
                Ok(notifications) => self.notifications = Some(notifications),
                Err(error) => {
                    self.notify_unavailable = true;
                    eprintln!("[gterm] 系统通知服务不可用: {error}");
                }
            }
        }
        self.scale = ui.scale_factor();
        self.cell_metrics = Some(crate::view::measure(
            ui.font_system(),
            Font::mono(self.settings.font_size),
            self.scale,
        ));
        ui.set_theme(theme::chrome_theme(&self.palette));

        if !self.initialized {
            self.initialized = true;
            self.open_local();
            if self.probe {
                let extra = std::env::var("GTERM_TABS")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1);
                for _ in 1..extra {
                    self.open_local();
                }
            }
        }

        // Tab 在 cpui 里默认用于切换焦点。终端聚焦时取走无修饰键的 Tab 写进 PTY；
        // 带 Ctrl 的 Tab 用来切标签，但同样要从 keys 里取走，否则 cpui 会遍历焦点
        // （切到"进程已退出"的分页时焦点会落到界面按钮上）。take_key 会连带删掉 Tab 快捷键，
        // 所以切标签要在这里先决定。
        let mut actions = Vec::new();
        if self.dialog.is_none() {
            let tab_shortcuts: Vec<Shortcut> = ui
                .input()
                .shortcuts
                .iter()
                .copied()
                .filter(|s| s.key == KeyCode::Named(Key::Tab))
                .collect();
            if !tab_shortcuts.is_empty() {
                let plain_tab = tab_shortcuts.iter().any(|s| input::is_plain_tab(*s));
                if plain_tab && self.focused_pane.is_none() {
                    // 焦点不在终端（侧栏搜索框等）：交给 cpui 遍历焦点
                } else {
                    ui.take_key(Key::Tab);
                    if plain_tab {
                        let shift = ui.input().shift;
                        if let Some(index) = self.focused_pane.and_then(|id| self.session_index(id))
                        {
                            if self.sessions[index].is_running() {
                                self.sessions[index].write(if shift { b"\x1b[Z" } else { b"\t" });
                            }
                        }
                    } else {
                        for shortcut in &tab_shortcuts {
                            if let Some(step) = input::tab_switch_step(*shortcut) {
                                actions.push(Action::Activate(self.neighbor_tab(step)));
                            }
                        }
                    }
                }
            }
        }

        let now = ui.elapsed().as_secs_f64();
        if now - self.last_poll > 0.25 {
            self.last_poll = now;
            for session in &mut self.sessions {
                session.poll();
            }
            // 进程退出、目录与标题变化都只在这里看得见
            self.summaries_stale = true;
        }

        // 系统通知点击：聚焦窗口并切回对应会话所在的标签与分页
        let clicked = self
            .notifications
            .as_ref()
            .map(|n| n.clicked())
            .unwrap_or_default();
        for key in clicked {
            let Some(session_id) = key
                .strip_prefix("session-")
                .and_then(|s| s.parse::<u64>().ok())
            else {
                continue;
            };
            if let Some(tab_idx) = self.tab_containing(session_id) {
                ui.focus_window();
                self.active = Some(self.tabs[tab_idx].id);
                self.tabs[tab_idx].active_pane = Some(session_id);
                self.focus_active_pane();
            }
        }

        self.flush_command_notifications();
        self.drain_term_events(ui);

        let running = self.sessions.iter().any(|s| s.is_running());
        if self.settings.cursor_blink && running {
            let half = 1.0f64 / 1.6;
            let phase = (now / half) as u64;
            self.cursor_on = phase.is_multiple_of(2);
            let next = (phase as f64 + 1.0) * half;
            ui.request_repaint_after(Duration::from_secs_f64((next - now).clamp(0.02, half)));
        } else {
            self.cursor_on = true;
        }

        actions.extend(self.handle_shortcuts(ui));
        self.refresh_tab_summaries();

        ui.column().fill().children(|ui| {
            if self.sidebar_open {
                let mut sidebar_width = self.sidebar_width;
                let rest = ui
                    .resizable(&mut sidebar_width)
                    .min(180)
                    .max(420)
                    .first(|ui| {
                        self.sidebar(ui, &mut actions);
                    });
                rest.second(|ui| {
                    ui.column().fill().children(|ui| {
                        if !self.tabs.is_empty() {
                            self.tab_bar(ui, &mut actions);
                        }
                        self.terminal_area(ui, &mut actions);
                    });
                });
                self.sidebar_width = sidebar_width;
            } else {
                if !self.tabs.is_empty() {
                    self.tab_bar(ui, &mut actions);
                }
                self.terminal_area(ui, &mut actions);
            }
            self.status_bar(ui, &mut actions);
        });

        self.dialogs(ui, &mut actions);
        let acted = self.apply_actions(ui, actions);
        if acted {
            self.summaries_stale = true;
        }
        if let Some(message) = self.pending_toast.take() {
            ui.toast(message);
        }
        if acted {
            ui.request_repaint();
        }

        self.dev.on_frame(ui, &mut self.sessions);
    }

    fn paint(&mut self, tag: u32, frame: &mut cpui::Frame<'_>, rect: Rect) {
        let id = u64::from(tag);
        let Some(session) = self.sessions.iter().find(|s| s.id == id) else {
            return;
        };
        if !session.is_running() {
            return;
        }
        crate::view::paint_terminal(
            frame,
            rect,
            session,
            &self.palette,
            &self.settings,
            self.cursor_on,
            self.scale,
        );
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        if self.confirmed_quit || self.running_count() == 0 || self.dev.enabled() {
            self.confirmed_quit = true;
            return true;
        }
        self.dialog = Some(Dialog::Confirm {
            title: "退出 gterm".to_owned(),
            message: format!("还有 {} 个终端在运行，确定退出吗？", self.running_count()),
            action: ConfirmAction::Quit,
        });
        if let Some(waker) = &self.waker {
            waker.wake();
        }
        self.focused_pane = None;
        false
    }
}

impl Drop for Gterm {
    fn drop(&mut self) {
        // 退出路径要同步收尾：close() 的后台线程会随进程一起消失
        Session::close_all(&mut self.sessions);
    }
}

fn format_command_duration(duration_ms: u64) -> String {
    let secs = duration_ms as f64 / 1000.0;
    if secs < 60.0 {
        return format!("{secs:.1} 秒");
    }
    let mins = duration_ms / 60_000;
    let rest = ((duration_ms % 60_000) as f64 / 1000.0).round() as u64;
    if rest > 0 {
        format!("{mins} 分 {rest} 秒")
    } else {
        format!("{mins} 分钟")
    }
}

/// 区域尺寸还没量过时的初始网格
const FALLBACK_GRID: (usize, usize) = (100, 30);

/// 按区域尺寸估算终端网格
fn grid_size_for(area: (f32, f32), cm: &crate::view::CellMetrics) -> (usize, usize) {
    (
        ((area.0 / cm.cell_w).floor() as usize).max(2),
        ((area.1 / cm.row_h).floor() as usize).max(1),
    )
}

/// 光标在屏幕上的行：滚回历史时网格行号要加上显示偏移
fn cursor_screen_row(cursor_row: i32, offset: usize, rows: usize) -> usize {
    (cursor_row + offset as i32).clamp(0, rows.saturating_sub(1) as i32) as usize
}

/// 一个字符在终端里占几格：CJK 全角与 emoji 占 2 格
fn char_cells(c: char) -> usize {
    let cp = c as u32;
    let wide = matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    );
    if wide {
        2
    } else {
        1
    }
}

/// 标签标题按显示宽度截断（上限 18 格），超宽时补省略号
fn short_title(title: &str) -> String {
    const MAX_CELLS: usize = 18;
    if title.chars().map(char_cells).sum::<usize>() <= MAX_CELLS {
        return title.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in title.chars() {
        let cells = char_cells(c);
        if used + cells > MAX_CELLS - 1 {
            break;
        }
        out.push(c);
        used += cells;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_size_follows_the_area_and_clamps_to_a_minimum() {
        let cm = crate::view::CellMetrics {
            cell_w: 10.0,
            row_h: 20.0,
            ascent: 15.0,
        };
        assert_eq!(grid_size_for((800.0, 600.0), &cm), (80, 30));
        assert_eq!(grid_size_for((805.0, 610.0), &cm), (80, 30));
        assert_eq!(grid_size_for((5.0, 5.0), &cm), (2, 1));
    }

    #[test]
    fn cursor_screen_row_adds_the_display_offset_and_clamps() {
        assert_eq!(cursor_screen_row(5, 0, 22), 5);
        assert_eq!(cursor_screen_row(5, 3, 22), 8);
        assert_eq!(cursor_screen_row(-3, 3, 22), 0);
        assert_eq!(cursor_screen_row(30, 0, 22), 21);
        assert_eq!(cursor_screen_row(0, 0, 1), 0);
    }

    #[test]
    fn short_title_truncates_by_display_width() {
        assert_eq!(short_title("short"), "short");
        assert_eq!(short_title(&"a".repeat(18)), "a".repeat(18));
        assert_eq!(short_title(&"a".repeat(19)), format!("{}…", "a".repeat(17)));
        // 16 个全角字符 = 32 格：按宽度截断，而不是按字符数
        let out = short_title("测试终端标题测试终端标题测试终端标题");
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().filter(|c| *c != '…').count(), 8);
        assert_eq!(short_title("中文abc"), "中文abc");
    }

    #[test]
    fn osc52_write_is_gated_by_the_switch_and_a_size_limit() {
        let mut settings = Settings::default();
        assert!(osc52_write_allowed(&settings, "hello"));
        settings.osc52_write = false;
        assert!(!osc52_write_allowed(&settings, "hello"));
        settings.osc52_write = true;
        assert!(!osc52_write_allowed(
            &settings,
            &"x".repeat(OSC52_MAX_BYTES + 1)
        ));
        assert!(osc52_write_allowed(&settings, &"x".repeat(OSC52_MAX_BYTES)));
    }

    #[test]
    fn tab_command_summary_prefers_running_then_latest() {
        assert_eq!(summarize_commands(&[]), (CommandStatus::Idle, None));
        assert_eq!(
            summarize_commands(&[
                (CommandStatus::Working, None, 1),
                (CommandStatus::Error, Some(2), 5),
            ]),
            (CommandStatus::Working, None)
        );
        assert_eq!(
            summarize_commands(&[
                (CommandStatus::Done, Some(0), 1),
                (CommandStatus::Error, Some(2), 5),
            ]),
            (CommandStatus::Error, Some(2))
        );
        assert_eq!(
            summarize_commands(&[
                (CommandStatus::Error, Some(2), 5),
                (CommandStatus::Done, Some(0), 1),
            ]),
            (CommandStatus::Error, Some(2))
        );
    }

    #[test]
    fn release_clears_drag_state_without_pointer_position() {
        assert_eq!(
            drag_flags_after(false, false, true, true, true),
            (false, false)
        );
    }

    #[test]
    fn lost_button_state_clears_drag_state() {
        assert_eq!(
            drag_flags_after(false, false, false, true, true),
            (false, false)
        );
    }

    #[test]
    fn drag_state_survives_while_the_button_is_held() {
        assert_eq!(
            drag_flags_after(false, true, false, true, false),
            (true, false)
        );
        assert_eq!(
            drag_flags_after(true, true, false, false, true),
            (false, true)
        );
    }

    #[test]
    fn copy_shortcut_is_ignored_while_a_dialog_is_open() {
        assert!(!handles_copy_shortcut(true, true, true, true));
    }

    #[test]
    fn copy_shortcut_needs_a_key_and_the_active_or_focused_pane() {
        assert!(!handles_copy_shortcut(false, true, true, false));
        assert!(handles_copy_shortcut(false, true, false, true));
        assert!(handles_copy_shortcut(false, false, true, true));
        assert!(!handles_copy_shortcut(false, false, false, true));
    }
}
