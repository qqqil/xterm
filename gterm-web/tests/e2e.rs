//! 端到端：起一个真实服务，用 WebSocket / HTTP 客户端连上去，
//! 核对鉴权、路由、tmux 参数、PTY 往返、退出与清理。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gterm_web::auth::RateLimiter;
use gterm_web::config::Config;
use gterm_web::server::{self, AppState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const WAIT: Duration = Duration::from_secs(10);

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn config(tmux: Option<&str>, shell: Option<&str>) -> Config {
    Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.to_owned(),
        token_generated: false,
        session: "main".to_owned(),
        tls: None,
        tmux: tmux.map(str::to_owned),
        tmux_explicit: tmux.is_some(),
        shell: shell.map(str::to_owned),
        max_sessions: 4,
        insecure: false,
        trust_proxy: false,
    }
}

fn shell_state() -> AppState {
    AppState::new(config(None, Some("/bin/sh"))).unwrap()
}

async fn start(state: AppState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let app = server::router(state).into_make_service_with_connect_info::<SocketAddr>();
    let task = tokio::spawn(async move {
        axum_server::from_tcp(listener)
            .unwrap()
            .serve(app)
            .await
            .unwrap();
    });
    (addr, task)
}

async fn connect(addr: SocketAddr, query: &str) -> Result<Ws, WsError> {
    tokio_tungstenite::connect_async(format!("ws://{addr}/ws?{query}"))
        .await
        .map(|(ws, _)| ws)
}

fn http_status(error: WsError) -> u16 {
    match error {
        WsError::Http(response) => response.status().as_u16(),
        other => panic!("期望 HTTP 拒绝，得到 {other:?}"),
    }
}

// ---------- 简易 HTTP 客户端 ----------

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn http(addr: SocketAddr, request: &str) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("响应里应当有头部结束标记");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    if headers
        .iter()
        .any(|(key, value)| key == "transfer-encoding" && value.contains("chunked"))
    {
        body = decode_chunked(&body);
    }
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn decode_chunked(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("分块长度行");
        let size =
            usize::from_str_radix(std::str::from_utf8(&body[..end]).unwrap().trim(), 16).unwrap();
        body = &body[end + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
    out
}

async fn get(addr: SocketAddr, path: &str) -> HttpResponse {
    http(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"),
    )
    .await
}

// ---------- WebSocket 读取 ----------

/// 读到输出里出现 `needle` 为止，返回全部输出
async fn read_until(ws: &mut Ws, needle: &str) -> String {
    let mut seen = Vec::new();
    let result = tokio::time::timeout(WAIT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Binary(data))) => {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&seen).contains(needle) {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => panic!("WebSocket 出错: {e}"),
                None => panic!("连接提前结束"),
            }
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "10 秒内没有看到 {needle:?}，已读到:\n{}",
        String::from_utf8_lossy(&seen)
    );
    String::from_utf8_lossy(&seen).into_owned()
}

/// 下一个文本帧（控制消息）
async fn next_json(ws: &mut Ws) -> serde_json::Value {
    tokio::time::timeout(WAIT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    return serde_json::from_str(&text).expect("文本帧是 JSON")
                }
                Some(Ok(_)) => {}
                other => panic!("期望文本帧，得到 {other:?}"),
            }
        }
    })
    .await
    .expect("10 秒内应当收到文本帧")
}

async fn send(ws: &mut Ws, text: &str) {
    ws.send(Message::Binary(text.as_bytes().to_vec().into()))
        .await
        .unwrap();
}

// ---------- 假的 tmux ----------

struct FakeTmux {
    dir: PathBuf,
    program: String,
}

impl FakeTmux {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gterm-web-e2e-{}-{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("tmux");
        std::fs::write(
            &program,
            "#!/bin/sh\n\
             case \"$1\" in\n\
             \x20 -V) echo 'tmux 3.5-fake'; exit 0 ;;\n\
             \x20 list-sessions) printf 'main\\t2\\t1\\nwork\\t1\\t0\\n'; exit 0 ;;\n\
             esac\n\
             echo \"fake-tmux: $*\"\n\
             exec /bin/sh\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = program.to_str().unwrap().to_owned();
        Self { dir, program }
    }
}

impl Drop for FakeTmux {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ---------- 终端往返 ----------

#[tokio::test]
async fn shell_session_round_trip() {
    let (addr, server) = start(shell_state()).await;
    let mut ws = connect(addr, &format!("token={TOKEN}")).await.unwrap();

    let hello = next_json(&mut ws).await;
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["session"], "main");
    assert_eq!(
        hello["shared"], false,
        "没有 tmux 时应当明确告诉客户端不共享"
    );

    ws.send(Message::Text(
        r#"{"type":"resize","cols":100,"rows":30}"#.into(),
    ))
    .await
    .unwrap();
    send(&mut ws, "echo e2e-round-trip\n").await;
    read_until(&mut ws, "e2e-round-trip").await;

    server.abort();
}

#[tokio::test]
async fn resize_reaches_the_process() {
    let (addr, server) = start(shell_state()).await;
    let mut ws = connect(addr, &format!("token={TOKEN}")).await.unwrap();
    next_json(&mut ws).await;

    ws.send(Message::Text(
        r#"{"type":"resize","cols":120,"rows":40}"#.into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    send(&mut ws, "stty size < /dev/tty\n").await;
    let seen = read_until(&mut ws, "40 120").await;
    assert!(seen.contains("40 120"), "{seen}");

    // 越界或不是数字的尺寸被忽略，不能把 PTY 弄成 0 列
    ws.send(Message::Text(
        r#"{"type":"resize","cols":0,"rows":0}"#.into(),
    ))
    .await
    .unwrap();
    ws.send(Message::Text(
        r#"{"type":"resize","cols":-5,"rows":99999}"#.into(),
    ))
    .await
    .unwrap();
    ws.send(Message::Text("garbage".into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    send(&mut ws, "stty size < /dev/tty\n").await;
    let seen = read_until(&mut ws, "40 120").await;
    assert!(seen.contains("40 120"), "{seen}");

    server.abort();
}

#[tokio::test]
async fn exit_is_announced_then_the_socket_closes() {
    let (addr, server) = start(shell_state()).await;
    let mut ws = connect(addr, &format!("token={TOKEN}")).await.unwrap();
    next_json(&mut ws).await;

    send(&mut ws, "echo tail-before-exit; exit 3\n").await;
    let mut seen = Vec::new();
    let exit = tokio::time::timeout(WAIT, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Binary(data))) => seen.extend_from_slice(&data),
                Some(Ok(Message::Text(text))) => {
                    return serde_json::from_str::<serde_json::Value>(&text).unwrap()
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => panic!("期望退出消息，得到 {other:?}"),
            }
        }
    })
    .await
    .expect("10 秒内应当收到退出消息");

    assert_eq!(exit["type"], "exit");
    assert_eq!(exit["code"], 3);
    assert!(
        String::from_utf8_lossy(&seen).contains("tail-before-exit"),
        "退出前的输出必须先送到"
    );

    // 之后服务端关闭连接
    let closed = tokio::time::timeout(WAIT, async {
        loop {
            match ws.next().await {
                None | Some(Ok(Message::Close(_))) | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "退出后连接应当关闭");

    server.abort();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn closing_the_socket_ends_the_child() {
    let (addr, server) = start(shell_state()).await;
    let mut ws = connect(addr, &format!("token={TOKEN}")).await.unwrap();
    next_json(&mut ws).await;

    // pid 写进文件，等一个不会出现在输入回显里的标记（done:42）再读
    let pid_file =
        std::env::temp_dir().join(format!("gterm-web-e2e-{}-close.pid", std::process::id()));
    let _ = std::fs::remove_file(&pid_file);
    send(
        &mut ws,
        &format!("echo $$ > {}; echo done:$((6*7))\n", pid_file.display()),
    )
    .await;
    read_until(&mut ws, "done:42").await;
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = std::fs::remove_file(&pid_file);
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());

    drop(ws);

    let gone = tokio::time::timeout(Duration::from_secs(5), async {
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "浏览器断开后，PTY 里的进程 {pid} 应当退出并被回收"
    );

    server.abort();
}

/// 回归：会话停在不产生输出的程序上（raw 模式、不回显的 cat）时断开连接，
/// 子进程必须被回收，而且它的 stdin 里不能被注入任何字节。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn closing_the_socket_against_a_silent_raw_program() {
    let (addr, server) = start(shell_state()).await;
    let mut ws = connect(addr, &format!("token={TOKEN}")).await.unwrap();
    next_json(&mut ws).await;

    let dir = std::env::temp_dir().join(format!("gterm-web-e2e-{}-raw", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("pid");
    let log = dir.join("stdin.log");
    send(
        &mut ws,
        &format!(
            "stty raw -echo; echo $$ > {}; echo ready:$((6*7)); exec cat > {}\n",
            pid_file.display(),
            log.display()
        ),
    )
    .await;
    read_until(&mut ws, "ready:42").await;
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());

    drop(ws);

    let gone = tokio::time::timeout(Duration::from_secs(5), async {
        while std::path::Path::new(&format!("/proc/{pid}")).exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        gone.is_ok(),
        "断开后，raw 模式里静默的进程 {pid} 应当退出并被回收"
    );
    // cat 收到的 stdin 只有我们主动写的（这里什么都没写）：断开时不能注入回车和 Ctrl-D
    assert_eq!(
        std::fs::read(&log).unwrap_or_default(),
        b"",
        "断开时不能往会话里注入字节"
    );
    let _ = std::fs::remove_dir_all(&dir);

    server.abort();
}

// ---------- tmux ----------

#[tokio::test]
async fn tmux_attach_arguments() {
    let tmux = FakeTmux::new("attach");
    let (addr, server) = start(AppState::new(config(Some(&tmux.program), None)).unwrap()).await;
    let mut ws = connect(addr, &format!("token={TOKEN}&session=work"))
        .await
        .unwrap();

    let hello = next_json(&mut ws).await;
    assert_eq!(hello["session"], "work");
    assert_eq!(hello["shared"], true);

    let seen = read_until(&mut ws, "new-session -A -s work").await;
    assert!(
        seen.contains("fake-tmux: -u new-session -A -s work"),
        "{seen}"
    );

    server.abort();
}

#[tokio::test]
async fn session_list_is_served_as_json() {
    let tmux = FakeTmux::new("list");
    let (addr, server) = start(AppState::new(config(Some(&tmux.program), None)).unwrap()).await;

    assert_eq!(get(addr, "/api/sessions").await.status, 401);
    assert_eq!(get(addr, "/api/sessions?token=wrong").await.status, 401);

    let listed = get(addr, &format!("/api/sessions?token={TOKEN}")).await;
    assert_eq!(listed.status, 200);
    assert_eq!(listed.header("content-type"), Some("application/json"));
    assert_eq!(listed.header("cache-control"), Some("no-store"));
    let sessions: serde_json::Value = serde_json::from_slice(&listed.body).unwrap();
    assert_eq!(
        sessions,
        serde_json::json!([
            { "name": "main", "windows": 2, "attached": 1 },
            { "name": "work", "windows": 1, "attached": 0 },
        ])
    );

    // 也接受 Authorization: Bearer
    let bearer = http(
        addr,
        &format!("GET /api/sessions HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(bearer.status, 200);

    server.abort();
}

// ---------- 鉴权 ----------

/// 开了 --trust-proxy：限流按 X-Forwarded-For 里最右边那个地址算（它由 nginx 写入）
#[tokio::test]
async fn rate_limit_follows_the_forwarded_address_when_trusted() {
    let mut cfg = config(None, Some("/bin/sh"));
    cfg.trust_proxy = true;
    let limiter = RateLimiter::new(2, Duration::from_secs(60));
    let (addr, server) = start(AppState::with_limiter(cfg, limiter).unwrap()).await;

    let attempt = |xff: &str| {
        let request = format!(
            "GET /api/sessions?token=wrong HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {xff}\r\nConnection: close\r\n\r\n"
        );
        async move { http(addr, &request).await.status }
    };
    // 左边的地址是客户端自己填的，不被信任；同一个真实来源（最右边）连续失败后被拒
    assert_eq!(attempt("203.0.113.1, 198.51.100.7").await, 401);
    assert_eq!(attempt("203.0.113.2, 198.51.100.7").await, 401);
    assert_eq!(attempt("203.0.113.3, 198.51.100.7").await, 429);
    // 换一个真实来源不受影响
    assert_eq!(attempt("203.0.113.1, 198.51.100.8").await, 401);
    // 不带 X-Forwarded-For 时按对端地址（本机回环）算
    assert_eq!(get(addr, "/api/sessions?token=wrong").await.status, 401);

    server.abort();
}

/// 没开 --trust-proxy：X-Forwarded-For 一律不信，全部按对端地址算
#[tokio::test]
async fn forwarded_address_is_ignored_by_default() {
    let limiter = RateLimiter::new(2, Duration::from_secs(60));
    let cfg = config(None, Some("/bin/sh"));
    let (addr, server) = start(AppState::with_limiter(cfg, limiter).unwrap()).await;

    for xff in ["203.0.113.1", "203.0.113.2", "203.0.113.3"] {
        let request = format!(
            "GET /api/sessions?token=wrong HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {xff}\r\nConnection: close\r\n\r\n"
        );
        let expected = if xff == "203.0.113.3" { 429 } else { 401 };
        assert_eq!(http(addr, &request).await.status, expected, "{xff}");
    }

    server.abort();
}

#[tokio::test]
async fn websocket_requires_the_token() {
    let (addr, server) = start(shell_state()).await;

    assert_eq!(http_status(connect(addr, "").await.unwrap_err()), 401);
    assert_eq!(
        http_status(connect(addr, "token=wrong").await.unwrap_err()),
        401
    );
    assert_eq!(
        http_status(connect(addr, &format!("token={TOKEN}x")).await.unwrap_err()),
        401
    );
    assert_eq!(
        http_status(
            connect(addr, &format!("token={}", &TOKEN[..TOKEN.len() - 1]))
                .await
                .unwrap_err()
        ),
        401
    );

    // 正确的令牌能连上
    let mut ws = connect(addr, &format!("token={TOKEN}")).await.unwrap();
    assert_eq!(next_json(&mut ws).await["type"], "hello");

    server.abort();
}

#[tokio::test]
async fn repeated_failures_get_rate_limited() {
    let limiter = RateLimiter::new(3, Duration::from_secs(60));
    let state = AppState::with_limiter(config(None, Some("/bin/sh")), limiter).unwrap();
    let (addr, server) = start(state).await;

    for _ in 0..3 {
        assert_eq!(
            http_status(connect(addr, "token=wrong").await.unwrap_err()),
            401
        );
    }
    // 失败到上限后，即使拿着正确的令牌也要等窗口过去
    assert_eq!(
        http_status(connect(addr, &format!("token={TOKEN}")).await.unwrap_err()),
        429
    );
    assert_eq!(
        get(addr, &format!("/api/sessions?token={TOKEN}"))
            .await
            .status,
        429
    );

    server.abort();
}

#[tokio::test]
async fn invalid_session_names_are_rejected() {
    let (addr, server) = start(shell_state()).await;
    for session in ["bad.name", "-x", "a%20b", "a/b", ""] {
        let query = format!("token={TOKEN}&session={session}");
        let status = http_status(connect(addr, &query).await.unwrap_err());
        assert!(
            status == 400,
            "会话名 {session:?} 应当被拒绝，实际 {status}"
        );
    }
    // 合法名字放行
    let mut ws = connect(addr, &format!("token={TOKEN}&session=dev_2"))
        .await
        .unwrap();
    assert_eq!(next_json(&mut ws).await["session"], "dev_2");

    server.abort();
}

#[tokio::test]
async fn session_limit_is_enforced_and_released() {
    let mut cfg = config(None, Some("/bin/sh"));
    cfg.max_sessions = 1;
    let (addr, server) = start(AppState::new(cfg).unwrap()).await;

    let first = connect(addr, &format!("token={TOKEN}")).await;
    assert!(first.is_ok());
    assert_eq!(
        http_status(connect(addr, &format!("token={TOKEN}")).await.unwrap_err()),
        503
    );

    drop(first);
    // 断开后名额要还回来（服务端回收需要一点时间）
    let mut third = None;
    for _ in 0..40 {
        match connect(addr, &format!("token={TOKEN}")).await {
            Ok(ws) => {
                third = Some(ws);
                break;
            }
            Err(e) => {
                assert_eq!(http_status(e), 503);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert!(third.is_some(), "名额应当在断开后释放");

    server.abort();
}

// ---------- 静态资源 ----------

#[tokio::test]
async fn page_and_assets_are_served() {
    let (addr, server) = start(shell_state()).await;

    let chat = get(addr, "/").await;
    assert_eq!(chat.status, 200);
    assert_eq!(
        chat.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(chat.text().contains("<title>gterm · 代理</title>"));
    assert!(chat.text().contains("/assets/chat.js"));

    let index = get(addr, "/terminal").await;
    assert_eq!(index.status, 200);
    assert_eq!(
        index.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(index.text().contains("<title>gterm</title>"));
    for page in [&chat, &index] {
        assert!(page.header("content-security-policy").is_some());
        assert_eq!(page.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(page.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(page.header("x-frame-options"), Some("DENY"));
    }

    for (path, content_type, min_size) in [
        ("/assets/chat.js", "text/javascript; charset=utf-8", 10_000),
        ("/assets/chat.css", "text/css; charset=utf-8", 2_000),
        ("/assets/app.js", "text/javascript; charset=utf-8", 5_000),
        ("/assets/style.css", "text/css; charset=utf-8", 2_000),
        (
            "/assets/vendor/xterm.js",
            "text/javascript; charset=utf-8",
            400_000,
        ),
        ("/assets/vendor/xterm.css", "text/css; charset=utf-8", 2_000),
        (
            "/assets/vendor/addon-fit.js",
            "text/javascript; charset=utf-8",
            500,
        ),
        ("/sw.js", "text/javascript; charset=utf-8", 500),
        ("/manifest.webmanifest", "application/manifest+json", 100),
        ("/assets/icon-192.png", "image/png", 1_000),
        ("/assets/icon-512.png", "image/png", 5_000),
    ] {
        let response = get(addr, path).await;
        assert_eq!(response.status, 200, "{path}");
        assert_eq!(
            response.header("content-type"),
            Some(content_type),
            "{path}"
        );
        assert!(
            response.body.len() >= min_size,
            "{path} 只有 {} 字节",
            response.body.len()
        );
    }

    assert_eq!(get(addr, "/healthz").await.status, 200);
    assert_eq!(get(addr, "/assets/nope.js").await.status, 404);
    assert_eq!(get(addr, "/assets/..%2FCargo.toml").await.status, 404);
    assert_eq!(
        get(addr, "/assets/vendor/..%2F..%2FCargo.toml")
            .await
            .status,
        404
    );
    assert_eq!(get(addr, "/nope").await.status, 404);

    server.abort();
}

#[tokio::test]
async fn assets_revalidate_with_etag() {
    let (addr, server) = start(shell_state()).await;

    let first = get(addr, "/assets/app.js").await;
    let etag = first.header("etag").expect("应当带 ETag").to_owned();
    assert_eq!(first.header("cache-control"), Some("no-cache"));

    let cached = http(
        addr,
        &format!("GET /assets/app.js HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(cached.status, 304);
    assert!(cached.body.is_empty());

    server.abort();
}
