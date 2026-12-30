//! 主进程这一侧的代理会话：收桥的连接、存对话记录、转发给手机、创建和结束 tmux 会话。
//!
//!   手机 ──/ws/agent──▶ 本模块 ──Unix socket──▶ 桥（tmux 面板里）──▶ claude
//!
//! 桥连上来时先握手（会话名 + 链路密钥），之后每行一个 JSON（agent::Up）。
//! 本模块把事件存进每个会话的对话记录（环形缓冲），并原样转发给连着的手机；
//! 手机重连时先收到一份快照，所以锁屏回来能看到断开期间发生的事。

use std::collections::{HashMap, VecDeque};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::agent::{Down, Up};
use crate::auth;
use crate::tmux;

const RING_CAP: usize = 500;
const MAX_SESSIONS: usize = 8;
const MAX_PHONES: usize = 4;
/// 手机发的一条消息最长多少字节
const MAX_USER_TEXT: usize = 16 * 1024;
/// 代理会话在 tmux 里的名字都带这个前缀，和普通终端会话分开
pub const SESSION_PREFIX: &str = "agent-";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 手机发来的指令
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PhoneCommand {
    User { text: String },
    Permission { request_id: String, allow: bool },
    Interrupt,
}

#[derive(Debug, Deserialize)]
pub struct CreateRequest {
    pub name: String,
    pub cwd: String,
    #[serde(default)]
    pub auto_approve: bool,
}

#[derive(Debug, Serialize)]
pub struct SessionInfo {
    pub name: String,
    /// 去掉前缀后的名字，给界面看
    pub title: String,
    pub cwd: String,
    pub model: String,
    pub online: bool,
    pub running: bool,
    pub pending: usize,
    pub phones: usize,
}

struct SessionState {
    cwd: String,
    claude: String,
    model: String,
    link: Option<mpsc::UnboundedSender<Down>>,
    ring: VecDeque<Value>,
    /// 还没决定的工具确认：request_id → 事件
    pending: HashMap<String, Value>,
    running: bool,
}

pub struct AgentSession {
    name: String,
    state: Mutex<SessionState>,
    phones: Mutex<HashMap<u64, mpsc::UnboundedSender<String>>>,
}

impl AgentSession {
    fn title(&self) -> String {
        self.name
            .strip_prefix(SESSION_PREFIX)
            .unwrap_or(&self.name)
            .to_owned()
    }

    fn info(&self) -> SessionInfo {
        let state = lock(&self.state);
        SessionInfo {
            name: self.name.clone(),
            title: self.title(),
            cwd: state.cwd.clone(),
            model: state.model.clone(),
            online: state.link.is_some(),
            running: state.running,
            pending: state.pending.len(),
            phones: lock(&self.phones).len(),
        }
    }

    fn broadcast(&self, json: &str) {
        for phone in lock(&self.phones).values() {
            let _ = phone.send(json.to_owned());
        }
    }

    fn status_json(&self) -> String {
        let state = lock(&self.state);
        json!({ "type": "status", "online": state.link.is_some(), "running": state.running })
            .to_string()
    }

    /// 更新状态并记进对话记录
    fn remember(&self, state: &mut SessionState, event: &Up) {
        match event {
            Up::Ready { cwd, claude } => {
                state.cwd = cwd.clone();
                state.claude = claude.clone();
            }
            Up::Init { model, .. } => {
                state.model = model.clone();
                state.running = true;
            }
            Up::Permission { request_id, .. } => {
                state.pending.insert(
                    request_id.clone(),
                    serde_json::to_value(event).unwrap_or(Value::Null),
                );
            }
            Up::PermissionResolved { request_id, .. } => {
                state.pending.remove(request_id);
            }
            _ => {}
        }
        // 增量文本不进记录：完整内容在随后那条 assistant 里
        if event.is_chat() && !matches!(event, Up::Delta { .. }) {
            if state.ring.len() == RING_CAP {
                state.ring.pop_front();
            }
            state
                .ring
                .push_back(serde_json::to_value(event).unwrap_or(Value::Null));
        }
    }

    /// 桥发来一个事件
    fn on_up(&self, event: Up) {
        if matches!(event, Up::Hello { .. } | Up::Ready { .. }) {
            if let Up::Ready { cwd, claude } = &event {
                let mut state = lock(&self.state);
                state.cwd = cwd.clone();
                state.claude = claude.clone();
            }
            return;
        }
        let json = serde_json::to_string(&event).unwrap_or_default();
        {
            let mut state = lock(&self.state);
            if let Up::Snapshot { events } = &event {
                // 桥重连后补发的整份记录：替换掉本地这份
                state.ring.clear();
                state.pending.clear();
                state.running = false;
                for event in events {
                    self.remember(&mut state, event);
                }
            } else {
                self.remember(&mut state, &event);
                if matches!(event, Up::TurnEnd { .. } | Up::Exit { .. }) {
                    state.running = false;
                    state.pending.clear();
                }
            }
        }
        self.broadcast(&json);
    }

    fn link_gone(&self) {
        {
            let mut state = lock(&self.state);
            state.link = None;
            state.running = false;
            state.pending.clear();
        }
        self.broadcast(&self.status_json());
    }
}

/// 一台连着的手机：放掉它就注销
pub struct PhoneTicket {
    session: Arc<AgentSession>,
    id: u64,
    pub events: mpsc::UnboundedReceiver<String>,
}

impl Drop for PhoneTicket {
    fn drop(&mut self) {
        lock(&self.session.phones).remove(&self.id);
    }
}

struct HubInner {
    enabled: AtomicBool,
    socket: PathBuf,
    secret_file: PathBuf,
    secret: String,
    tmux: Option<String>,
    sessions: Mutex<HashMap<String, Arc<AgentSession>>>,
    next_phone: AtomicU64,
}

#[derive(Clone)]
pub struct AgentHub {
    inner: Arc<HubInner>,
}

/// 运行目录：放 socket 和链路密钥，只有服务用户自己能进
fn runtime_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/gterm-web-{}", nix::unistd::getuid())));
    let dir = base.join("gterm-web");
    std::fs::create_dir_all(&dir).map_err(|e| format!("无法创建 {}: {e}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("无法设置 {} 的权限: {e}", dir.display()))?;
    let owner = std::fs::metadata(&dir).map_err(|e| e.to_string())?.uid();
    if owner != nix::unistd::getuid().as_raw() {
        return Err(format!("{} 不属于当前用户（uid {owner}）", dir.display()));
    }
    Ok(dir)
}

fn load_or_create_secret(path: &Path) -> Result<String, String> {
    if path.exists() {
        let secret = std::fs::read_to_string(path)
            .map_err(|e| format!("无法读取 {}: {e}", path.display()))?;
        let secret = secret.trim().to_owned();
        if secret.len() >= 16 {
            return Ok(secret);
        }
        return Err(format!("{} 里的密钥太短", path.display()));
    }
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("无法生成链路密钥: {e}"))?;
    let secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("无法创建 {}: {e}", path.display()))?;
    file.write_all(secret.as_bytes())
        .map_err(|e| format!("无法写入 {}: {e}", path.display()))?;
    Ok(secret)
}

/// 给 sh -c 用的单引号转义
fn shell_quote(value: &Path) -> String {
    format!("'{}'", value.to_string_lossy().replace('\'', "'\\''"))
}

impl AgentHub {
    /// 准备运行目录和密钥。失败时代理模式不可用（enabled 为 false），终端模式不受影响。
    pub fn new(tmux: Option<String>) -> Self {
        let (socket, secret_file, secret) = match runtime_dir().and_then(|dir| {
            let secret_file = dir.join("link.secret");
            let secret = load_or_create_secret(&secret_file)?;
            Ok((dir.join("agent.sock"), secret_file, secret))
        }) {
            Ok(parts) => parts,
            Err(message) => {
                crate::log(format!("代理模式不可用：{message}"));
                (PathBuf::new(), PathBuf::new(), String::new())
            }
        };
        let enabled = !secret.is_empty();
        Self {
            inner: Arc::new(HubInner {
                enabled: AtomicBool::new(enabled),
                socket,
                secret_file,
                secret,
                tmux,
                sessions: Mutex::new(HashMap::new()),
                next_phone: AtomicU64::new(1),
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::SeqCst)
    }

    /// 桥要用的连接信息：socket 路径与密钥文件路径
    pub fn link_paths(&self) -> (PathBuf, PathBuf) {
        (self.inner.socket.clone(), self.inner.secret_file.clone())
    }

    /// 开始监听桥的连接。已有实例在监听时不抢它的 socket。
    pub async fn start(&self) {
        if !self.enabled() {
            return;
        }
        let inner = &self.inner;
        if UnixStream::connect(&inner.socket).await.is_ok() {
            crate::log(format!(
                "代理模式不可用：{} 已经有实例在监听",
                inner.socket.display()
            ));
            inner.enabled.store(false, Ordering::SeqCst);
            return;
        }
        let _ = std::fs::remove_file(&inner.socket);
        let listener = match UnixListener::bind(&inner.socket) {
            Ok(listener) => listener,
            Err(e) => {
                crate::log(format!(
                    "代理模式不可用：无法监听 {}: {e}",
                    inner.socket.display()
                ));
                inner.enabled.store(false, Ordering::SeqCst);
                return;
            }
        };
        crate::log(format!("代理模式已启动（{}）", inner.socket.display()));
        let hub = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hub = hub.clone();
                tokio::spawn(async move {
                    if let Err(message) = handle_link(stream, hub).await {
                        crate::log(format!("代理桥断开：{message}"));
                    }
                });
            }
        });
    }

    fn session(&self, name: &str) -> Option<Arc<AgentSession>> {
        lock(&self.inner.sessions).get(name).cloned()
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        let mut out: Vec<SessionInfo> = lock(&self.inner.sessions)
            .values()
            .map(|session| session.info())
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// 一台手机接入：先给它一份快照，之后的事件从 events 里取
    pub fn attach(&self, name: &str) -> Result<PhoneTicket, String> {
        let session = self
            .session(name)
            .ok_or_else(|| format!("会话 {name} 不存在"))?;
        let mut phones = lock(&session.phones);
        if phones.len() >= MAX_PHONES {
            return Err("这个会话连接的设备太多了".to_owned());
        }
        let (tx, events) = mpsc::unbounded_channel();
        let id = self.inner.next_phone.fetch_add(1, Ordering::Relaxed);
        // 快照在放进表之后立刻发：之后的事件都排在这条后面，顺序不会乱
        let snapshot = {
            let state = lock(&session.state);
            json!({
                "type": "snapshot",
                "session": session.name,
                "title": session.title(),
                "cwd": state.cwd,
                "model": state.model,
                "online": state.link.is_some(),
                "running": state.running,
                "events": state.ring,
                "pending": state.pending.values().collect::<Vec<_>>(),
            })
            .to_string()
        };
        let _ = tx.send(snapshot);
        phones.insert(id, tx);
        drop(phones);
        Ok(PhoneTicket {
            session,
            id,
            events,
        })
    }

    /// 把手机的指令转给桥
    pub fn send(&self, name: &str, command: PhoneCommand) -> Result<(), String> {
        let session = self
            .session(name)
            .ok_or_else(|| format!("会话 {name} 不存在"))?;
        let mut state = lock(&session.state);
        let link = state
            .link
            .clone()
            .ok_or_else(|| "会话当前不在线".to_owned())?;
        let down = match command {
            PhoneCommand::User { text } => {
                let text = text.trim().to_owned();
                if text.is_empty() {
                    return Err("消息是空的".to_owned());
                }
                if text.len() > MAX_USER_TEXT {
                    return Err(format!("消息太长（上限 {MAX_USER_TEXT} 字节）"));
                }
                // 先记进对话记录并让所有手机（包括发消息的这台）看到，再发给桥
                let event = Up::User { text: text.clone() };
                session.remember(&mut state, &event);
                let json = serde_json::to_string(&event).unwrap_or_default();
                drop(state);
                session.broadcast(&json);
                Down::User { text, echo: true }
            }
            PhoneCommand::Permission { request_id, allow } => {
                if !state.pending.contains_key(&request_id) {
                    return Err("这个确认已经处理过了".to_owned());
                }
                Down::Permission {
                    request_id,
                    allow,
                    message: None,
                }
            }
            PhoneCommand::Interrupt => Down::Interrupt,
        };
        link.send(down).map_err(|_| "会话已经断开".to_owned())
    }

    /// 新建代理会话：在 tmux 里起一个面板跑桥，桥会自己连回来
    pub async fn create(&self, request: &CreateRequest) -> Result<String, String> {
        if !self.enabled() {
            return Err("代理模式没有启动".to_owned());
        }
        let tmux = self
            .inner
            .tmux
            .clone()
            .ok_or_else(|| "服务器上没有 tmux".to_owned())?;
        let name = request.name.trim();
        if !tmux::valid_session_name(name) {
            return Err(format!("会话名 {name:?} 不合法：只能用字母、数字、下划线、连字符，最长 32 个字符，且不能以 - 开头"));
        }
        let cwd = Path::new(request.cwd.trim());
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(format!(
                "工作目录 {} 必须是服务器上已有的绝对路径",
                cwd.display()
            ));
        }
        let session = format!("{SESSION_PREFIX}{name}");
        {
            let sessions = lock(&self.inner.sessions);
            if sessions.len() >= MAX_SESSIONS {
                return Err(format!("代理会话最多 {MAX_SESSIONS} 个"));
            }
            if sessions.contains_key(&session) {
                return Err(format!("会话 {name} 已经存在"));
            }
        }
        let exact = format!("={session}");
        let exists = tokio::process::Command::new(&tmux)
            .args(["has-session", "-t", &exact])
            .status()
            .await
            .map(|status| status.success())
            .unwrap_or(false);
        if exists {
            return Err(format!("tmux 里已经有叫 {session} 的会话"));
        }
        let exe =
            std::env::current_exe().map_err(|e| format!("找不到 gterm-web 自己的路径: {e}"))?;
        let mut command = format!(
            "{} agent --socket {} --session {} --secret-file {}",
            shell_quote(&exe),
            shell_quote(&self.inner.socket),
            shell_quote(Path::new(&session)),
            shell_quote(&self.inner.secret_file)
        );
        if request.auto_approve {
            command.push_str(" --permission-mode bypassPermissions");
        }
        let output = tokio::process::Command::new(&tmux)
            .args([
                "new-session",
                "-d",
                "-s",
                &session,
                "-x",
                "100",
                "-y",
                "30",
                "-c",
            ])
            .arg(cwd)
            .arg(&command)
            .output()
            .await
            .map_err(|e| format!("无法运行 tmux: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "tmux 没能创建会话：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(session)
    }

    /// 结束代理会话：杀掉 tmux 会话，桥随之退出
    pub async fn remove(&self, name: &str) -> Result<(), String> {
        if !name.starts_with(SESSION_PREFIX) || !tmux::valid_session_name(name) {
            return Err("会话名不合法".to_owned());
        }
        let tmux = self
            .inner
            .tmux
            .clone()
            .ok_or_else(|| "服务器上没有 tmux".to_owned())?;
        let output = tokio::process::Command::new(&tmux)
            .args(["kill-session", "-t", &format!("={name}")])
            .output()
            .await
            .map_err(|e| format!("无法运行 tmux: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "tmux 没能结束会话：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }
}

async fn send_line(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    value: &impl Serialize,
) -> Result<(), String> {
    let mut line = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    line.push(b'\n');
    writer
        .write_all(&line)
        .await
        .map_err(|e| format!("发送失败: {e}"))
}

/// 握手没过：告诉对方原因，然后返回这个原因
async fn reject(writer: &mut tokio::net::unix::OwnedWriteHalf, message: &str) -> String {
    let _ = send_line(
        writer,
        &Down::Reject {
            message: message.to_owned(),
        },
    )
    .await;
    message.to_owned()
}

/// 一条桥的连接：握手、登记、收发
async fn handle_link(stream: UnixStream, hub: AgentHub) -> Result<(), String> {
    let (read_half, mut write_half) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();

    let first = lines
        .next_line()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "连接立刻就关了".to_owned())?;
    let Up::Hello { session, secret } =
        serde_json::from_str::<Up>(&first).map_err(|e| format!("握手不是预期的 JSON: {e}"))?
    else {
        return Err("第一条消息必须是 hello".to_owned());
    };
    if !auth::ct_eq(&secret, &hub.inner.secret) {
        return Err(reject(&mut write_half, "链路密钥不对").await);
    }
    if !session.starts_with(SESSION_PREFIX) || !tmux::valid_session_name(&session) {
        let message = format!("会话名 {session} 不合法");
        return Err(reject(&mut write_half, &message).await);
    }

    let session = {
        let mut sessions = lock(&hub.inner.sessions);
        Arc::clone(sessions.entry(session.clone()).or_insert_with(|| {
            Arc::new(AgentSession {
                name: session.clone(),
                state: Mutex::new(SessionState {
                    cwd: String::new(),
                    claude: String::new(),
                    model: String::new(),
                    link: None,
                    ring: VecDeque::new(),
                    pending: HashMap::new(),
                    running: false,
                }),
                phones: Mutex::new(HashMap::new()),
            })
        }))
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<Down>();
    lock(&session.state).link = Some(tx);
    send_line(&mut write_half, &Down::Welcome).await?;
    let writer = tokio::spawn(async move {
        while let Some(down) = rx.recv().await {
            if send_line(&mut write_half, &down).await.is_err() {
                break;
            }
        }
    });
    session.broadcast(&session.status_json());

    while let Ok(Some(line)) = lines.next_line().await {
        if let Ok(event) = serde_json::from_str::<Up>(&line) {
            session.on_up(event);
        }
    }

    writer.abort();
    session.link_gone();
    // 桥走了：会话没了就注销（期间若有新的桥顶上来的话，link 已经不是空的）
    lock(&hub.inner.sessions).retain(|_, current| {
        !Arc::ptr_eq(current, &session) || lock(&current.state).link.is_some()
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quoting_survives_quotes_and_spaces() {
        assert_eq!(shell_quote(Path::new("/a b/c")), "'/a b/c'");
        assert_eq!(shell_quote(Path::new("/it's")), "'/it'\\''s'");
    }

    #[test]
    fn phone_commands_are_tagged() {
        let command: PhoneCommand = serde_json::from_str(r#"{"type":"user","text":"hi"}"#).unwrap();
        assert!(matches!(command, PhoneCommand::User { text } if text == "hi"));
        let command: PhoneCommand =
            serde_json::from_str(r#"{"type":"permission","request_id":"r1","allow":false}"#)
                .unwrap();
        assert!(
            matches!(command, PhoneCommand::Permission { request_id, allow } if request_id == "r1" && !allow)
        );
        assert!(serde_json::from_str::<PhoneCommand>(r#"{"type":"exec","cmd":"rm"}"#).is_err());
    }

    #[test]
    fn session_titles_drop_the_prefix() {
        let session = AgentSession {
            name: "agent-main".to_owned(),
            state: Mutex::new(SessionState {
                cwd: String::new(),
                claude: String::new(),
                model: String::new(),
                link: None,
                ring: VecDeque::new(),
                pending: HashMap::new(),
                running: false,
            }),
            phones: Mutex::new(HashMap::new()),
        };
        assert_eq!(session.title(), "main");
    }
}
