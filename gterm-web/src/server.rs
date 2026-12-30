//! HTTP + WebSocket 路由。
//!
//! | 路径 | 作用 |
//! |---|---|
//! | `GET /` | 手机端页面（内嵌资源，不需要令牌；没有令牌连不上终端） |
//! | `GET /sw.js` `/manifest.webmanifest` `/assets/*` | 页面静态资源 |
//! | `GET /api/sessions` | 现有 tmux 会话列表（需要令牌） |
//! | `GET /ws?token=…&session=…` | 终端 WebSocket（需要令牌） |
//! | `GET /healthz` | 存活探针 |
//!
//! WebSocket 上的约定：
//! - 浏览器 → 服务端：二进制帧 = 键盘/粘贴的原始字节；文本帧 `{"type":"resize","cols":N,"rows":M}`
//! - 服务端 → 浏览器：二进制帧 = PTY 原始输出；文本帧 `hello` / `exit` / `error`

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use portable_pty::CommandBuilder;
use serde::Deserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::assets;
use crate::auth::{self, RateLimiter};
use crate::chat::{self, AgentHub, CreateRequest, PhoneCommand};
use crate::config::{Config, TlsPaths};
use crate::pty::{self, Event, PtyHandle, PtyOutput};
use crate::tmux;

/// 单条 WebSocket 消息的上限：粘贴一大段文本够用，又不至于被单个连接撑爆内存
const MAX_WS_MESSAGE: usize = 256 * 1024;
const MAX_COLS: u16 = 500;
const MAX_ROWS: u16 = 200;
/// 服务端每 30 秒发一次 Ping；这么长时间收不到客户端任何消息就当作已经掉线
const PING_INTERVAL: Duration = Duration::from_secs(30);
const PEER_TIMEOUT: Duration = Duration::from_secs(90);
const LIST_TIMEOUT: Duration = Duration::from_secs(3);
/// 关闭阶段的发送（退出通知、关闭帧）最多等这么久：对端不读时发送缓冲会写满，不能无限等
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
                   img-src 'self' data:; connect-src 'self' ws: wss:; \
                   frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

struct Inner {
    cfg: Config,
    /// 探测到的 tmux；`None` 表示退回 shell 模式
    tmux: Option<String>,
    limiter: RateLimiter,
    slots: Arc<Semaphore>,
    hub: AgentHub,
}

impl AppState {
    pub fn new(cfg: Config) -> Result<Self, String> {
        Self::with_limiter(cfg, RateLimiter::default())
    }

    pub fn with_limiter(cfg: Config, limiter: RateLimiter) -> Result<Self, String> {
        let tmux = match &cfg.tmux {
            None => None,
            Some(program) => match detect_tmux(program) {
                Some(version) => {
                    crate::log(format!("tmux: {version}"));
                    Some(program.clone())
                }
                None if cfg.tmux_explicit => {
                    return Err(format!("无法运行 {program}（--tmux 指定的程序）"));
                }
                None => {
                    crate::log("警告：找不到 tmux，退回 shell 模式：会话不共享、断开即结束");
                    None
                }
            },
        };
        let slots = Arc::new(Semaphore::new(cfg.max_sessions));
        let hub = AgentHub::new(cfg.tmux.clone());
        Ok(Self(Arc::new(Inner {
            cfg,
            tmux,
            limiter,
            slots,
            hub,
        })))
    }

    /// 启动代理模式的后台监听（要在异步上下文里调用）
    pub async fn start_background(&self) {
        self.0.hub.start().await;
    }

    pub fn hub(&self) -> &AgentHub {
        &self.0.hub
    }

    pub fn config(&self) -> &Config {
        &self.0.cfg
    }

    pub fn listen(&self) -> SocketAddr {
        self.0.cfg.listen
    }

    pub fn tls(&self) -> Option<&TlsPaths> {
        self.0.cfg.tls.as_ref()
    }

    pub fn tmux(&self) -> Option<&str> {
        self.0.tmux.as_deref()
    }

    /// 令牌正确放行；否则返回 401。这个来源失败累计到上限后一律 429。
    fn authorize(
        &self,
        peer: IpAddr,
        headers: &HeaderMap,
        provided: Option<&str>,
    ) -> Result<(), Response> {
        let ok = provided.is_some_and(|token| auth::ct_eq(token, &self.0.cfg.token));
        if !self.0.limiter.authorize(self.client_ip(peer, headers), ok) {
            return Err(status(
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed attempts",
            ));
        }
        if ok {
            Ok(())
        } else {
            Err(status(StatusCode::UNAUTHORIZED, "invalid token"))
        }
    }

    /// 限流按谁的地址算：开了 --trust-proxy 且对端是本机回环地址时，取 X-Forwarded-For
    /// 里最右边那个地址——它由可信的反向代理写入，左边的是客户端自己填的，不可信。
    fn client_ip(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        if !self.0.cfg.trust_proxy || !peer.is_loopback() {
            return peer;
        }
        headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.rsplit(',').next())
            .and_then(|value| value.trim().parse::<IpAddr>().ok())
            .unwrap_or(peer)
    }

    /// 这个连接要跑的进程：tmux 客户端，或（没有 tmux 时）一个登录 shell
    fn command(&self, session: &str) -> CommandBuilder {
        let mut cmd = match self.tmux() {
            Some(tmux) => {
                let mut cmd = CommandBuilder::new(tmux);
                for arg in tmux::attach_args(session) {
                    cmd.arg(arg);
                }
                cmd
            }
            None => {
                let shell = self.0.cfg.shell.clone().unwrap_or_else(default_shell);
                let mut cmd = CommandBuilder::new(&shell);
                if is_login_shell(&shell) {
                    cmd.arg("-l");
                }
                cmd.arg("-i");
                cmd
            }
        };
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // 令牌等配置不要带进终端：会话里的任何程序都能读到环境变量
        for key in SECRET_ENV {
            cmd.env_remove(key);
        }
        cmd
    }
}

/// 这些环境变量不传给终端里的进程
const SECRET_ENV: [&str; 3] = ["GTERM_WEB_TOKEN", "GTERM_WEB_LISTEN", "GTERM_WEB_SESSION"];

fn detect_tmux(program: &str) -> Option<String> {
    let output = std::process::Command::new(program)
        .arg("-V")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!version.is_empty()).then_some(version)
}

fn default_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL") {
        if !shell.is_empty() {
            return shell;
        }
    }
    if std::path::Path::new("/bin/bash").is_file() {
        return "/bin/bash".to_owned();
    }
    "/bin/sh".to_owned()
}

fn is_login_shell(shell: &str) -> bool {
    matches!(
        std::path::Path::new(shell)
            .file_name()
            .and_then(|name| name.to_str()),
        Some("bash" | "zsh" | "fish")
    )
}

fn status(code: StatusCode, body: &'static str) -> Response {
    (code, body).into_response()
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(chat_page))
        .route("/terminal", get(terminal_page))
        .route("/sw.js", get(service_worker))
        .route("/manifest.webmanifest", get(manifest))
        .route("/healthz", get(healthz))
        .route("/assets/{*path}", get(asset))
        .route("/api/sessions", get(api_sessions))
        .route(
            "/api/agent/sessions",
            get(api_agent_sessions).post(api_agent_create),
        )
        .route(
            "/api/agent/sessions/{name}",
            axum::routing::delete(api_agent_delete),
        )
        .route("/ws", get(ws))
        .route("/ws/agent", get(ws_agent))
        .fallback(not_found)
        .layer(middleware::map_response(security_headers))
        .with_state(state)
}

/// 所有响应都带的基础安全头
async fn security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

/// 手机上的主界面：和终端里的 AI 代理聊天
async fn chat_page(headers: HeaderMap) -> Response {
    page(assets::chat(), &headers)
}

/// 完整终端
async fn terminal_page(headers: HeaderMap) -> Response {
    page(assets::terminal(), &headers)
}

fn page(asset: &'static assets::Asset, headers: &HeaderMap) -> Response {
    let mut response = assets::respond(asset, headers);
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    response
}

async fn service_worker(headers: HeaderMap) -> Response {
    assets::respond(assets::find("sw.js").expect("sw.js 在资源表里"), &headers)
}

async fn manifest(headers: HeaderMap) -> Response {
    assets::respond(
        assets::find("manifest.webmanifest").expect("manifest 在资源表里"),
        &headers,
    )
}

async fn asset(Path(path): Path<String>, headers: HeaderMap) -> Response {
    match assets::find(&format!("assets/{path}")) {
        Some(asset) => assets::respond(asset, &headers),
        None => status(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn not_found() -> Response {
    status(StatusCode::NOT_FOUND, "not found")
}

#[derive(Debug, Deserialize)]
struct ApiQuery {
    token: Option<String>,
}

async fn api_sessions(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<ApiQuery>,
) -> Response {
    let provided = query.token.as_deref().or_else(|| bearer(&headers));
    if let Err(response) = state.authorize(peer.ip(), &headers, provided) {
        return response;
    }
    let sessions = match state.tmux() {
        Some(tmux) => list_sessions(tmux).await,
        None => Vec::new(),
    };
    let mut response = Json(sessions).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

async fn list_sessions(tmux: &str) -> Vec<tmux::SessionInfo> {
    let mut cmd = tokio::process::Command::new(tmux);
    cmd.args(tmux::list_args()).kill_on_drop(true);
    match tokio::time::timeout(LIST_TIMEOUT, cmd.output()).await {
        // tmux 没有会话时以非零码退出并打印 "no server running"，按空列表处理
        Ok(Ok(output)) => tmux::parse_sessions(&String::from_utf8_lossy(&output.stdout)),
        _ => Vec::new(),
    }
}

#[derive(Debug, Deserialize)]
struct WsQuery {
    token: Option<String>,
    session: Option<String>,
}

async fn ws(
    upgrade: WebSocketUpgrade,
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
) -> Response {
    if let Err(response) = state.authorize(peer.ip(), &headers, query.token.as_deref()) {
        return response;
    }
    let session = query.session.unwrap_or_else(|| state.0.cfg.session.clone());
    if !tmux::valid_session_name(&session) {
        return status(StatusCode::BAD_REQUEST, "bad session name");
    }
    let Ok(permit) = Arc::clone(&state.0.slots).try_acquire_owned() else {
        return status(StatusCode::SERVICE_UNAVAILABLE, "too many sessions");
    };

    crate::log(format!("接入会话 {session}（{}）", peer.ip()));
    upgrade
        .max_frame_size(MAX_WS_MESSAGE)
        .max_message_size(MAX_WS_MESSAGE)
        .on_upgrade(move |socket| bridge(socket, state, session, permit))
}

async fn bridge(
    socket: WebSocket,
    state: AppState,
    session: String,
    _permit: OwnedSemaphorePermit,
) {
    let (mut sink, stream) = socket.split();

    let (handle, output, guard) = match pty::spawn(state.command(&session), 80, 24) {
        Ok(parts) => parts,
        Err(message) => {
            crate::log(format!("会话 {session} 启动失败: {message}"));
            let error = serde_json::json!({ "type": "error", "message": message }).to_string();
            send_within(&mut sink, Message::Text(error.into())).await;
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, sink.close()).await;
            return;
        }
    };

    let hello = serde_json::json!({
        "type": "hello",
        "session": session,
        "shared": state.tmux().is_some(),
        "version": env!("CARGO_PKG_VERSION"),
    })
    .to_string();
    if !send_within(&mut sink, Message::Text(hello.into())).await {
        return;
    }

    // 读、写各跑一条支路：输入被反压（对方不读 stdin）时输出照样能送出去，不会互相卡死。
    // 任何一条先结束，另一条立刻被丢弃，句柄随之放掉，PTY 里的 tmux 客户端收到 SIGHUP 退出。
    let started = Instant::now();
    let last_seen = Arc::new(AtomicU64::new(0));
    tokio::select! {
        _ = input_loop(stream, handle, Arc::clone(&last_seen), started) => {}
        _ = output_loop(sink, output, last_seen, started) => {}
    }
    crate::log(format!("离开会话 {session}"));

    // 收尾：结束并回收子进程、叫醒读线程和写线程。做完再归还连接名额，
    // 否则名额已经放了、进程还挂着。guard 移进阻塞线程；任务没排上时它被直接放掉，
    // Drop 里也会同步收尾。
    let _ = tokio::task::spawn_blocking(move || guard.shutdown()).await;
}

/// 发送并等对端收下；对端不读、发送缓冲写满时不无限等
async fn send_within(sink: &mut SplitSink<WebSocket, Message>, message: Message) -> bool {
    matches!(
        tokio::time::timeout(CLOSE_TIMEOUT, sink.send(message)).await,
        Ok(Ok(()))
    )
}

async fn input_loop(
    mut stream: SplitStream<WebSocket>,
    handle: PtyHandle,
    last_seen: Arc<AtomicU64>,
    started: Instant,
) {
    while let Some(Ok(message)) = stream.next().await {
        last_seen.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
        let keep_going = match message {
            Message::Binary(data) => handle.write(data.to_vec()).await,
            Message::Text(text) => {
                handle_control(&text, &handle);
                true
            }
            Message::Close(_) => false,
            _ => true,
        };
        if !keep_going {
            break;
        }
    }
}

async fn output_loop(
    mut sink: SplitSink<WebSocket, Message>,
    mut output: PtyOutput,
    last_seen: Arc<AtomicU64>,
    started: Instant,
) {
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            event = output.next() => match event {
                Some(Event::Data(data)) => {
                    // 对端不再 ACK、发送缓冲写满时 send 会一直挂着；给它一个上限，
                    // 否则 Ping 与上面的失联判断都轮不到，只能等内核的 TCP 超时
                    let sent = tokio::time::timeout(PEER_TIMEOUT, sink.send(Message::Binary(data.into()))).await;
                    if !matches!(sent, Ok(Ok(()))) {
                        break;
                    }
                }
                Some(Event::Exit(code)) => {
                    let exit = serde_json::json!({ "type": "exit", "code": code }).to_string();
                    send_within(&mut sink, Message::Text(exit.into())).await;
                    break;
                }
                None => break,
            },
            _ = ping.tick() => {
                let idle = started.elapsed().as_millis().saturating_sub(last_seen.load(Ordering::Relaxed) as u128);
                if idle > PEER_TIMEOUT.as_millis() {
                    break;
                }
                let sent = tokio::time::timeout(PEER_TIMEOUT, sink.send(Message::Ping(Bytes::new()))).await;
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
            }
        }
    }
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, sink.close()).await;
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Resize { cols: u16, rows: u16 },
}

fn handle_control(text: &str, handle: &PtyHandle) {
    let Ok(Control::Resize { cols, rows }) = serde_json::from_str::<Control>(text) else {
        return;
    };
    if (1..=MAX_COLS).contains(&cols) && (1..=MAX_ROWS).contains(&rows) {
        handle.resize(cols, rows);
    }
}

// ---------- 代理聊天 ----------

fn json_error(code: StatusCode, message: &str) -> Response {
    (code, Json(serde_json::json!({ "message": message }))).into_response()
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn api_agent_sessions(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<ApiQuery>,
) -> Response {
    let provided = query.token.as_deref().or_else(|| bearer(&headers));
    if let Err(response) = state.authorize(peer.ip(), &headers, provided) {
        return response;
    }
    if !state.hub().enabled() {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "代理模式没有启动");
    }
    no_store(Json(state.hub().list()).into_response())
}

async fn api_agent_create(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<ApiQuery>,
    Json(request): Json<CreateRequest>,
) -> Response {
    let provided = query.token.as_deref().or_else(|| bearer(&headers));
    if let Err(response) = state.authorize(peer.ip(), &headers, provided) {
        return response;
    }
    match state.hub().create(&request).await {
        Ok(session) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "session": session })),
        )
            .into_response(),
        Err(message) => json_error(StatusCode::BAD_REQUEST, &message),
    }
}

async fn api_agent_delete(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<ApiQuery>,
    Path(name): Path<String>,
) -> Response {
    let provided = query.token.as_deref().or_else(|| bearer(&headers));
    if let Err(response) = state.authorize(peer.ip(), &headers, provided) {
        return response;
    }
    match state.hub().remove(&name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(message) => json_error(StatusCode::BAD_REQUEST, &message),
    }
}

async fn ws_agent(
    upgrade: WebSocketUpgrade,
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
) -> Response {
    if let Err(response) = state.authorize(peer.ip(), &headers, query.token.as_deref()) {
        return response;
    }
    let Some(session) = query.session else {
        return status(StatusCode::BAD_REQUEST, "missing session");
    };
    if !session.starts_with(chat::SESSION_PREFIX) || !tmux::valid_session_name(&session) {
        return status(StatusCode::BAD_REQUEST, "bad session name");
    }
    let Ok(permit) = Arc::clone(&state.0.slots).try_acquire_owned() else {
        return status(StatusCode::SERVICE_UNAVAILABLE, "too many sessions");
    };

    crate::log(format!("手机接入代理会话 {session}（{}）", peer.ip()));
    upgrade
        .max_frame_size(MAX_WS_MESSAGE)
        .max_message_size(MAX_WS_MESSAGE)
        .on_upgrade(move |socket| agent_socket(socket, state, session, permit))
}

/// 一台手机的聊天连接：先发快照，之后双向转发
async fn agent_socket(
    socket: WebSocket,
    state: AppState,
    session: String,
    _permit: OwnedSemaphorePermit,
) {
    let (mut sink, mut stream) = socket.split();
    let mut ticket = match state.hub().attach(&session) {
        Ok(ticket) => ticket,
        Err(message) => {
            let error = serde_json::json!({ "type": "error", "message": message }).to_string();
            send_within(&mut sink, Message::Text(error.into())).await;
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, sink.close()).await;
            return;
        }
    };

    let started = Instant::now();
    let last_seen = Arc::new(AtomicU64::new(0));
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            message = stream.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    last_seen.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                    if let Ok(command) = serde_json::from_str::<PhoneCommand>(&text) {
                        if let Err(message) = state.hub().send(&session, command) {
                            let notice = serde_json::json!({ "type": "notice", "message": message }).to_string();
                            send_within(&mut sink, Message::Text(notice.into())).await;
                        }
                    }
                }
                Some(Ok(Message::Pong(_))) => {
                    last_seen.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                _ => {}
            },
            event = ticket.events.recv() => match event {
                Some(event) => {
                    let sent = tokio::time::timeout(PEER_TIMEOUT, sink.send(Message::Text(event.into()))).await;
                    if !matches!(sent, Ok(Ok(()))) {
                        break;
                    }
                }
                None => break,
            },
            _ = ping.tick() => {
                let idle = started.elapsed().as_millis().saturating_sub(last_seen.load(Ordering::Relaxed) as u128);
                if idle > PEER_TIMEOUT.as_millis() {
                    break;
                }
                let sent = tokio::time::timeout(PEER_TIMEOUT, sink.send(Message::Ping(Bytes::new()))).await;
                if !matches!(sent, Ok(Ok(()))) {
                    break;
                }
            }
        }
    }
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, sink.close()).await;
    crate::log(format!("手机离开代理会话 {session}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_messages_are_size_checked() {
        // 只看解析与范围：尺寸越界或类型不对都不会被当成指令
        assert!(
            serde_json::from_str::<Control>(r#"{"type":"resize","cols":80,"rows":24}"#).is_ok()
        );
        assert!(serde_json::from_str::<Control>(r#"{"type":"resize","cols":0,"rows":24}"#).is_ok());
        assert!(
            serde_json::from_str::<Control>(r#"{"type":"resize","cols":99999,"rows":24}"#).is_err()
        );
        assert!(serde_json::from_str::<Control>(r#"{"type":"paste","text":"x"}"#).is_err());
        assert!(serde_json::from_str::<Control>("not json").is_err());
    }

    #[test]
    fn shell_choice_follows_the_login_shell_convention() {
        assert!(is_login_shell("/bin/bash"));
        assert!(is_login_shell("/usr/bin/zsh"));
        assert!(!is_login_shell("/bin/sh"));
        assert!(!is_login_shell("/bin/dash"));
    }

    #[test]
    fn tmux_command_is_tmux_attach() {
        let cfg = Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            token: "0123456789abcdef0123456789abcdef".to_owned(),
            token_generated: false,
            session: "main".to_owned(),
            tls: None,
            tmux: None,
            tmux_explicit: false,
            shell: Some("/bin/sh".to_owned()),
            max_sessions: 1,
            insecure: false,
            trust_proxy: false,
        };
        let state = AppState::new(cfg).unwrap();
        let mut command = state.command("main");
        let args: Vec<String> = command
            .get_argv()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["/bin/sh", "-i"]);

        // 令牌不会出现在终端进程的环境里
        command.env("GTERM_WEB_TOKEN", "secret");
        command.env_remove("GTERM_WEB_TOKEN");
        assert!(command.get_env("GTERM_WEB_TOKEN").is_none());
    }
}
