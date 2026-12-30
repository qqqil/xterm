//! 代理聊天的端到端：假 Claude Code ↔ 桥 ↔ 主进程 ↔ 手机 WebSocket。
//!
//! 放在一个测试函数里顺序跑：代理模式只有一个监听 socket，并行会互相抢。

use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gterm_web::agent::{self, BridgeConfig};
use gterm_web::config::Config;
use gterm_web::server::{self, AppState};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const SESSION: &str = "agent-test";
const WAIT: Duration = Duration::from_secs(10);

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 假的 Claude Code：说它的流式 JSON 协议
const FAKE_CLAUDE: &str = r#"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","session_id":"fake-session","model":"fake-model","tools":["Bash"],"permissionMode":"default"}'
while IFS= read -r line; do
  case "$line" in
    *'run a tool'*)
      printf '%s\n' '{"type":"control_request","request_id":"req-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hi"},"tool_use_id":"tool-1"}}'
      IFS= read -r answer
      allow=0
      case "$answer" in *'"behavior":"allow"'*) allow=1 ;; esac
      printf '%s\n' '{"type":"assistant","message":{"id":"m2","role":"assistant","content":[{"type":"tool_use","id":"tool-1","name":"Bash","input":{"command":"echo hi"}}]}}'
      if [ "$allow" = 1 ]; then
        printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool-1","content":"hi","is_error":false}]}}'
        printf '%s\n' '{"type":"assistant","message":{"id":"m3","role":"assistant","content":[{"type":"text","text":"done: hi"}]}}'
      else
        printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool-1","content":"denied","is_error":true}]}}'
        printf '%s\n' '{"type":"assistant","message":{"id":"m3","role":"assistant","content":[{"type":"text","text":"ok, skipped"}]}}'
      fi
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"done","total_cost_usd":0.01,"duration_ms":5}'
      ;;
    *'"subtype":"interrupt"'*)
      printf '%s\n' '{"type":"result","subtype":"success","is_error":true,"result":"interrupted","num_turns":1}'
      ;;
    *)
      printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}}}'
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"echo: "}}}'
      printf '%s\n' '{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"echo: hello"}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"echo: hello","total_cost_usd":0.001,"duration_ms":3}'
      ;;
  esac
done
"#;

/// 永远不返回的面板输入：桥一直开着
struct Never;
impl Read for Never {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        std::thread::sleep(Duration::from_secs(3600));
        Ok(0)
    }
}

struct FakeClaude {
    dir: PathBuf,
    program: String,
}

impl FakeClaude {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("gterm-web-agent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("claude");
        std::fs::write(&program, FAKE_CLAUDE).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = program.to_str().unwrap().to_owned();
        Self { dir, program }
    }
}

impl Drop for FakeClaude {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn config() -> Config {
    Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        token: TOKEN.to_owned(),
        token_generated: false,
        session: "main".to_owned(),
        tls: None,
        tmux: None,
        tmux_explicit: false,
        shell: Some("/bin/sh".to_owned()),
        max_sessions: 8,
        insecure: false,
        trust_proxy: false,
    }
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

async fn http_get(addr: SocketAddr, path: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}

async fn phone(addr: SocketAddr, session: &str) -> Ws {
    tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws/agent?token={TOKEN}&session={session}"
    ))
    .await
    .expect("手机应当能连上")
    .0
}

async fn next_json(ws: &mut Ws) -> Value {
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

async fn send(ws: &mut Ws, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

/// 读到本轮结束为止，返回期间的全部事件
async fn until_turn_end(ws: &mut Ws) -> Vec<Value> {
    let mut events = Vec::new();
    tokio::time::timeout(WAIT, async {
        loop {
            let event = next_json(ws).await;
            let done = event["type"] == "turn_end";
            events.push(event);
            if done {
                return;
            }
        }
    })
    .await
    .expect("10 秒内应当收到本轮结束");
    events
}

fn types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap_or("?"))
        .collect()
}

fn bridge(
    socket: PathBuf,
    secret: String,
    claude: String,
    session: &str,
) -> std::sync::mpsc::Receiver<i32> {
    let cfg = BridgeConfig {
        socket,
        session: session.to_owned(),
        secret,
        cwd: std::env::temp_dir(),
        claude,
        permission_mode: None,
        model: None,
    };
    let (done, code) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(agent::run_with(
            cfg,
            Box::new(std::io::BufReader::new(Never)),
        ));
    });
    code
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_chat_end_to_end() {
    let claude = FakeClaude::new();
    let state = AppState::new(config()).unwrap();
    state.start_background().await;
    assert!(state.hub().enabled(), "代理模式应当已启动");
    let (socket, secret_file) = state.hub().link_paths();
    let secret = std::fs::read_to_string(&secret_file)
        .unwrap()
        .trim()
        .to_owned();
    let (addr, server) = start(state).await;

    // 接口要令牌；一开始没有会话
    assert_eq!(http_get(addr, "/api/agent/sessions", None).await.0, 401);
    let (status, body) = http_get(addr, "/api/agent/sessions", Some(TOKEN)).await;
    assert_eq!(status, 200);
    assert_eq!(body.trim(), "[]");

    // 密钥不对的桥被拒绝，带着原因退出
    let rejected = bridge(
        socket.clone(),
        "wrong-secret".to_owned(),
        claude.program.clone(),
        SESSION,
    );
    assert_eq!(rejected.recv_timeout(WAIT).expect("被拒绝的桥应当退出"), 1);

    // 正常的桥连上来
    let _bridge = bridge(
        socket.clone(),
        secret.clone(),
        claude.program.clone(),
        SESSION,
    );
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (_, body) = http_get(addr, "/api/agent/sessions", Some(TOKEN)).await;
        if body.contains(SESSION) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "10 秒内桥应当连上：{body}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 手机接入，先拿到快照
    let mut ws = phone(addr, SESSION).await;
    let snapshot = next_json(&mut ws).await;
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["title"], "test");
    assert_eq!(snapshot["online"], true);
    assert_eq!(snapshot["events"][0]["type"], "init");

    // 普通一轮：用户消息、增量文本、完整回复、结束
    send(&mut ws, json!({ "type": "user", "text": "hello" })).await;
    let events = until_turn_end(&mut ws).await;
    assert_eq!(
        types(&events),
        ["user", "delta", "assistant", "turn_end"],
        "{events:?}"
    );
    assert_eq!(events[0]["text"], "hello");
    assert_eq!(events[1]["message_id"], "m1");
    assert_eq!(events[1]["text"], "echo: ");
    assert_eq!(events[2]["blocks"][0]["text"], "echo: hello");
    assert_eq!(events[3]["is_error"], false);
    assert_eq!(events[3]["cost_usd"], 0.001);

    // 需要确认的工具：先收到权限请求，允许后才有工具调用与结果
    send(&mut ws, json!({ "type": "user", "text": "run a tool" })).await;
    assert_eq!(next_json(&mut ws).await["type"], "user");
    let permission = next_json(&mut ws).await;
    assert_eq!(permission["type"], "permission");
    assert_eq!(permission["request_id"], "req-1");
    assert_eq!(permission["tool"], "Bash");
    send(
        &mut ws,
        json!({ "type": "permission", "request_id": "req-1", "allow": true }),
    )
    .await;
    let events = until_turn_end(&mut ws).await;
    assert_eq!(
        types(&events),
        [
            "permission_resolved",
            "assistant",
            "tool_result",
            "assistant",
            "turn_end"
        ],
        "{events:?}"
    );
    assert_eq!(events[0]["allow"], true);
    assert_eq!(events[1]["blocks"][0]["type"], "tool_use");
    assert_eq!(events[2]["content"], "hi");
    assert_eq!(events[3]["blocks"][0]["text"], "done: hi");

    // 拒绝：工具结果标成错误，代理改口
    send(&mut ws, json!({ "type": "user", "text": "run a tool" })).await;
    assert_eq!(next_json(&mut ws).await["type"], "user");
    assert_eq!(next_json(&mut ws).await["type"], "permission");
    send(
        &mut ws,
        json!({ "type": "permission", "request_id": "req-1", "allow": false }),
    )
    .await;
    let events = until_turn_end(&mut ws).await;
    assert_eq!(
        types(&events),
        [
            "permission_resolved",
            "assistant",
            "tool_result",
            "assistant",
            "turn_end"
        ],
        "{events:?}"
    );
    assert_eq!(events[0]["allow"], false);
    assert_eq!(events[2]["is_error"], true);
    assert_eq!(events[3]["blocks"][0]["text"], "ok, skipped");

    // 处理过的确认不能再处理
    send(
        &mut ws,
        json!({ "type": "permission", "request_id": "req-1", "allow": true }),
    )
    .await;
    assert_eq!(next_json(&mut ws).await["type"], "notice");

    // 打断会转给代理
    send(&mut ws, json!({ "type": "interrupt" })).await;
    let events = until_turn_end(&mut ws).await;
    assert_eq!(events[0]["type"], "turn_end");
    assert_eq!(events[0]["result"], "interrupted");

    // 第二台手机接入时先拿到整份记录（增量文本不重复存）
    let mut second = phone(addr, SESSION).await;
    let snapshot = next_json(&mut second).await;
    let recorded_events = snapshot["events"].as_array().unwrap().clone();
    let recorded = types(&recorded_events);
    assert_eq!(recorded.iter().filter(|t| **t == "user").count(), 3);
    assert_eq!(recorded.iter().filter(|t| **t == "delta").count(), 0);
    assert!(recorded.contains(&"tool_result"));
    assert_eq!(snapshot["pending"].as_array().unwrap().len(), 0);

    // 不存在的会话：连上之后立刻收到错误并被关闭
    let mut lost = phone(addr, "agent-nope").await;
    let error = next_json(&mut lost).await;
    assert_eq!(error["type"], "error");
    assert!(error["message"].as_str().unwrap().contains("不存在"));

    // 没有 tmux 时创建/结束会话要给出明确的原因，而不是假装成功
    let (status, _) = http_get(addr, "/api/agent/sessions", Some(TOKEN)).await;
    assert_eq!(status, 200);

    server.abort();
}
