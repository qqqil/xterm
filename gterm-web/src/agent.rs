//! 代理桥：跑在 tmux 面板里，把 Claude Code 的流式 JSON 翻译成聊天事件。
//!
//! 进程关系：
//!
//!   手机 ──WebSocket──▶ gterm-web 主进程 ──Unix socket──▶ 本桥 ──管道──▶ claude
//!   电脑 gterm ──SSH──▶ tmux 面板 ◀──stdin/stdout── 本桥
//!
//! 面板里打印的是给人看的文字版对话，面板里敲的一行字也会作为用户消息发给代理。
//! 主进程重启后本桥会自己重连，并把最近的对话补发回去，所以会话不随主进程生死。
//!
//! Claude Code 那一侧用的是它的流式 JSON 模式（实测 2.1.72）：
//! - 标准输入：一行一个 JSON：用户消息、权限决定、打断；
//! - 标准输出：一行一个 JSON：init、assistant、tool_result、result、
//!   control_request（工具需要确认时），开了 --include-partial-messages 还有增量文本。

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::unistd::{pipe, read as fd_read, write as fd_write};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 对话记录的保留条数（主进程和手机重连时靠它补发）
const RING_CAP: usize = 500;
/// 单条文本、单个工具结果的长度上限：代理可以在服务器上读任意文件，不设上限等于给它一个泄密通道
const MAX_TEXT: usize = 64 * 1024;
const MAX_RESULT: usize = 16 * 1024;
const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);

/// 一块回复内容
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
}

/// 桥 → 主进程（也是主进程转发给手机的聊天事件）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Up {
    Hello {
        session: String,
        secret: String,
    },
    Ready {
        cwd: String,
        claude: String,
    },
    Snapshot {
        events: Vec<Up>,
    },
    Init {
        session_id: String,
        model: String,
        tools: Vec<String>,
        permission_mode: String,
    },
    User {
        text: String,
    },
    Delta {
        message_id: String,
        block: usize,
        text: String,
    },
    Assistant {
        message_id: String,
        blocks: Vec<Block>,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
    Permission {
        request_id: String,
        tool: String,
        input: Value,
        tool_use_id: String,
        description: Option<String>,
    },
    PermissionResolved {
        request_id: String,
        allow: bool,
    },
    TurnEnd {
        is_error: bool,
        result: String,
        cost_usd: Option<f64>,
        num_turns: Option<u64>,
        duration_ms: Option<u64>,
    },
    Error {
        message: String,
    },
    Exit {
        code: i32,
    },
}

impl Up {
    /// 握手与补发类的事件不进对话记录，也不转发给手机
    pub fn is_chat(&self) -> bool {
        !matches!(
            self,
            Up::Hello { .. } | Up::Ready { .. } | Up::Snapshot { .. }
        )
    }
}

/// 主进程 → 桥
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Down {
    Welcome,
    Reject {
        message: String,
    },
    User {
        text: String,
        echo: bool,
    },
    Permission {
        request_id: String,
        allow: bool,
        message: Option<String>,
    },
    Interrupt,
}

// ---------- Claude Code 的输出 → 聊天事件 ----------

/// 逐行翻译。增量文本事件本身不带消息 ID，要靠前面的 message_start 记下来。
#[derive(Debug, Default)]
pub struct Translator {
    message_id: String,
}

impl Translator {
    pub fn feed(&mut self, line: &Value) -> Vec<Up> {
        let mut out = Vec::new();
        match line.get("type").and_then(Value::as_str) {
            Some("system") if line.get("subtype").and_then(Value::as_str) == Some("init") => {
                out.push(Up::Init {
                    session_id: text(line, "session_id"),
                    model: text(line, "model"),
                    tools: line
                        .get("tools")
                        .and_then(Value::as_array)
                        .map(|tools| {
                            tools
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default(),
                    permission_mode: text(line, "permissionMode"),
                });
            }
            Some("user") => {
                // 开了 --replay-user-messages 时用户消息会被回显一次，那是我们自己发的
                if line.get("isReplay").and_then(Value::as_bool) == Some(true) {
                    return out;
                }
                for block in content(line) {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        out.push(Up::ToolResult {
                            tool_use_id: text(block, "tool_use_id"),
                            content: clip(flatten(block.get("content")), MAX_RESULT),
                            is_error: block
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        });
                    }
                }
            }
            Some("assistant") => {
                let mut blocks = Vec::new();
                for block in content(line) {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => blocks.push(Block::Text {
                            text: clip(text(block, "text"), MAX_TEXT),
                        }),
                        Some("tool_use") => blocks.push(Block::ToolUse {
                            id: text(block, "id"),
                            name: text(block, "name"),
                            input: block.get("input").cloned().unwrap_or(Value::Null),
                        }),
                        _ => {}
                    }
                }
                if !blocks.is_empty() {
                    out.push(Up::Assistant {
                        message_id: line
                            .get("message")
                            .and_then(|message| message.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        blocks,
                    });
                }
            }
            Some("stream_event") => {
                let event = line.get("event");
                let kind = event
                    .and_then(|event| event.get("type"))
                    .and_then(Value::as_str);
                if kind == Some("message_start") {
                    if let Some(id) = event
                        .and_then(|event| event.get("message"))
                        .and_then(|message| message.get("id"))
                        .and_then(Value::as_str)
                    {
                        self.message_id = id.to_owned();
                    }
                } else if kind == Some("content_block_delta") {
                    let delta = event.and_then(|event| event.get("delta"));
                    if delta
                        .and_then(|delta| delta.get("type"))
                        .and_then(Value::as_str)
                        == Some("text_delta")
                    {
                        let chunk = delta
                            .and_then(|delta| delta.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !chunk.is_empty() {
                            out.push(Up::Delta {
                                message_id: self.message_id.clone(),
                                block: event
                                    .and_then(|event| event.get("index"))
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0) as usize,
                                text: clip(chunk.to_owned(), MAX_TEXT),
                            });
                        }
                    }
                }
            }
            Some("result") => out.push(Up::TurnEnd {
                is_error: line
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                result: clip(text(line, "result"), MAX_TEXT),
                cost_usd: line.get("total_cost_usd").and_then(Value::as_f64),
                num_turns: line.get("num_turns").and_then(Value::as_u64),
                duration_ms: line.get("duration_ms").and_then(Value::as_u64),
            }),
            Some("control_request") => {
                let request = line.get("request");
                if request
                    .and_then(|request| request.get("subtype"))
                    .and_then(Value::as_str)
                    == Some("can_use_tool")
                {
                    out.push(Up::Permission {
                        request_id: text(line, "request_id"),
                        tool: text(request.unwrap_or(&Value::Null), "tool_name"),
                        input: request
                            .and_then(|request| request.get("input"))
                            .cloned()
                            .unwrap_or(Value::Null),
                        tool_use_id: text(request.unwrap_or(&Value::Null), "tool_use_id"),
                        description: request
                            .and_then(|request| request.get("description"))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    });
                }
            }
            _ => {}
        }
        out
    }
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn content(line: &Value) -> Vec<&Value> {
    line.get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
        .map(|blocks| blocks.iter().collect())
        .unwrap_or_default()
}

/// 工具结果的内容可能是字符串，也可能是块数组
fn flatten(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 按字符边界截断
fn clip(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut clipped = text[..end].to_owned();
    clipped.push_str("\n…（内容过长，已截断）");
    clipped
}

/// 工具调用的一行摘要，给面板和手机上的工具卡片用
pub fn summarize(name: &str, input: &Value) -> String {
    let field = match name {
        "Bash" => "command",
        "Read" | "Write" | "Edit" | "NotebookEdit" => "file_path",
        "Grep" | "Glob" => "pattern",
        "WebFetch" => "url",
        _ => "",
    };
    let summary = if field.is_empty() {
        input.to_string()
    } else {
        input
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    clip(summary.replace('\n', " "), 200)
}

// ---------- 桥本体 ----------

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub socket: PathBuf,
    pub session: String,
    pub secret: String,
    pub cwd: PathBuf,
    pub claude: String,
    pub permission_mode: Option<String>,
    pub model: Option<String>,
}

/// 解析 `gterm-web agent` 的参数
pub fn parse_args(args: &[String]) -> Result<BridgeConfig, String> {
    let mut socket = None;
    let mut session = None;
    let mut secret_file = None;
    let mut cwd = None;
    let mut claude = None;
    let mut permission_mode = None;
    let mut model = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = |what: &str| {
            args.next()
                .cloned()
                .ok_or_else(|| format!("选项 {what} 缺少参数"))
        };
        match arg.as_str() {
            "--socket" => socket = Some(PathBuf::from(value("--socket")?)),
            "--session" => session = Some(value("--session")?),
            "--secret-file" => secret_file = Some(PathBuf::from(value("--secret-file")?)),
            "--cwd" => cwd = Some(PathBuf::from(value("--cwd")?)),
            "--claude" => claude = Some(value("--claude")?),
            "--permission-mode" => permission_mode = Some(value("--permission-mode")?),
            "--model" => model = Some(value("--model")?),
            other => return Err(format!("未知选项 {other}")),
        }
    }
    let need = |what: &str, value: Option<String>| value.ok_or_else(|| format!("缺少 {what}"));
    let secret_file = need(
        "--secret-file",
        secret_file.map(|p| p.to_string_lossy().into_owned()),
    )?;
    let secret = std::fs::read_to_string(&secret_file)
        .map_err(|e| format!("无法读取 {secret_file}: {e}"))?
        .trim()
        .to_owned();
    if secret.is_empty() {
        return Err(format!("{secret_file} 里没有密钥"));
    }
    Ok(BridgeConfig {
        socket: PathBuf::from(need(
            "--socket",
            socket.map(|p| p.to_string_lossy().into_owned()),
        )?),
        session: need("--session", session)?,
        secret,
        cwd: cwd.unwrap_or_else(|| PathBuf::from(".")),
        claude: claude.unwrap_or_else(|| "claude".to_owned()),
        permission_mode,
        model,
    })
}

/// 发给主进程的事件队列：发一条就往唤醒管道里写一个字节
struct Outbox {
    tx: Sender<Up>,
    wake: OwnedFd,
}

impl Outbox {
    fn send(&self, event: Up) {
        if self.tx.send(event).is_ok() {
            let _ = fd_write(&self.wake, b"x");
        }
    }
}

struct Inner {
    cwd: String,
    stdin: Option<Sender<Vec<u8>>>,
    session_id: Option<String>,
    running: bool,
    pending: HashMap<String, Value>,
    ring: VecDeque<Up>,
}

pub struct Agent {
    cfg: BridgeConfig,
    out: Outbox,
    pane: Mutex<std::io::Stdout>,
    inner: Mutex<Inner>,
    /// 每拉起一次 claude 加一；旧进程留下的线程靠它识别自己已经过期
    generation: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Agent {
    fn line(&self, text: &str) {
        let mut pane = lock(&self.pane);
        let _ = writeln!(pane, "{text}");
        let _ = pane.flush();
    }

    /// 记进对话记录、发给主进程、打印到面板
    /// relay 为 false 时只记进记录、不发给主进程：手机发的用户消息主进程自己已经记过了
    fn record(&self, inner: &mut Inner, event: Up, relay: bool) {
        // 增量文本不进记录：完整内容在随后那条 assistant 里
        if event.is_chat() && !matches!(event, Up::Delta { .. }) {
            if inner.ring.len() == RING_CAP {
                inner.ring.pop_front();
            }
            inner.ring.push_back(event.clone());
        }
        self.print(&event);
        if relay {
            self.out.send(event);
        }
    }

    fn print(&self, event: &Up) {
        match event {
            Up::Init { model, tools, .. } => self.line(&format!(
                "── Claude Code · {model} · {} 个工具 ──",
                tools.len()
            )),
            Up::Delta { .. }
            | Up::User { .. }
            | Up::Hello { .. }
            | Up::Ready { .. }
            | Up::Snapshot { .. } => {}
            Up::Assistant { blocks, .. } => {
                for block in blocks {
                    match block {
                        Block::Text { text } => {
                            let text = text.trim_end();
                            if !text.is_empty() {
                                self.line(text);
                            }
                        }
                        Block::ToolUse { name, input, .. } => {
                            self.line(&format!("  [{name}] {}", summarize(name, input)))
                        }
                    }
                }
            }
            Up::ToolResult {
                content, is_error, ..
            } => {
                let mark = if *is_error { "✗" } else { "→" };
                for line in content.lines().take(8) {
                    self.line(&format!("  {mark} {line}"));
                }
                if content.lines().count() > 8 {
                    self.line("  …");
                }
            }
            Up::Permission { tool, input, .. } => self.line(&format!(
                "  ⏸ 等待确认：[{tool}] {}（在手机上允许或拒绝）",
                summarize(tool, input)
            )),
            Up::PermissionResolved { allow, .. } => self.line(if *allow {
                "  ✓ 已允许"
            } else {
                "  ✗ 已拒绝"
            }),
            Up::TurnEnd {
                is_error,
                result,
                cost_usd,
                num_turns,
                duration_ms,
            } => {
                if *is_error {
                    self.line(&format!("✗ {result}"));
                } else {
                    let turns = num_turns.map(|n| format!("{n} 轮")).unwrap_or_default();
                    let cost = cost_usd.map(|c| format!("${c:.4}")).unwrap_or_default();
                    let secs = duration_ms
                        .map(|ms| format!("{:.1}s", ms as f64 / 1000.0))
                        .unwrap_or_default();
                    self.line(&format!("✓ 完成 · {turns} · {cost} · {secs}"));
                }
            }
            Up::Error { message } => self.line(&format!("✗ {message}")),
            Up::Exit { code } => self.line(&format!(
                "── 代理进程退出（{code}）；下一条消息会带着会话记录重新拉起 ──"
            )),
        }
    }

    fn write_stdin(&self, inner: &Inner, value: &Value) {
        if let Some(stdin) = &inner.stdin {
            let mut line = serde_json::to_vec(value).unwrap_or_default();
            line.push(b'\n');
            let _ = stdin.send(line);
        }
    }

    /// claude 没在跑就拉起来（带着上次的会话 ID 续聊）
    fn ensure_started(self: &Arc<Self>, inner: &mut Inner) -> Result<(), String> {
        if inner.stdin.is_some() {
            return Ok(());
        }
        let mut command = Command::new(&self.cfg.claude);
        command.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--replay-user-messages",
        ]);
        if let Some(mode) = &self.cfg.permission_mode {
            command.args(["--permission-mode", mode]);
        }
        if let Some(model) = &self.cfg.model {
            command.args(["--model", model]);
        }
        if let Some(id) = &inner.session_id {
            command.args(["--resume", id]);
        }
        command
            .current_dir(&inner.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child: Child = command
            .spawn()
            .map_err(|e| format!("无法启动 {}: {e}", self.cfg.claude))?;
        let mut stdin = child.stdin.take().expect("stdin 是管道");
        let stdout = child.stdout.take().expect("stdout 是管道");

        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for line in rx {
                if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
                    break;
                }
            }
        });

        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let reader = Arc::clone(self);
        std::thread::spawn(move || reader.read_claude(generation, stdout));
        let waiter = Arc::clone(self);
        std::thread::spawn(move || {
            let code = child
                .wait()
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(-1);
            waiter.claude_exited(generation, code);
        });

        inner.stdin = Some(tx);
        inner.running = true;
        Ok(())
    }

    fn read_claude(self: Arc<Self>, generation: u64, stdout: std::process::ChildStdout) {
        let mut translator = Translator::default();
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            for event in translator.feed(&value) {
                let mut inner = lock(&self.inner);
                if generation != self.generation.load(Ordering::SeqCst) {
                    return;
                }
                match &event {
                    Up::Init { session_id, .. } => {
                        inner.session_id = Some(session_id.clone());
                        inner.running = true;
                    }
                    Up::Permission {
                        request_id, input, ..
                    } => {
                        inner.pending.insert(request_id.clone(), input.clone());
                    }
                    Up::TurnEnd { .. } => inner.running = false,
                    _ => {}
                }
                self.record(&mut inner, event, true);
            }
        }
    }

    fn claude_exited(&self, generation: u64, code: i32) {
        let mut inner = lock(&self.inner);
        if generation != self.generation.load(Ordering::SeqCst) {
            return;
        }
        inner.stdin = None;
        inner.running = false;
        inner.pending.clear();
        self.record(&mut inner, Up::Exit { code }, true);
    }

    /// 用户消息（来自手机或面板）。面板里敲的要转给主进程，手机发的它已经记过了。
    fn user(self: &Arc<Self>, text: String, echo: bool, from_pane: bool) {
        let mut inner = lock(&self.inner);
        if echo {
            self.line(&format!("> {text}"));
        }
        self.record(&mut inner, Up::User { text: text.clone() }, from_pane);
        if let Err(message) = self.ensure_started(&mut inner) {
            self.record(&mut inner, Up::Error { message }, true);
            return;
        }
        self.write_stdin(
            &inner,
            &json!({
                "type": "user",
                "message": { "role": "user", "content": [{ "type": "text", "text": text }] }
            }),
        );
    }

    fn respond(&self, request_id: String, allow: bool, message: Option<String>) {
        let mut inner = lock(&self.inner);
        let Some(input) = inner.pending.remove(&request_id) else {
            return;
        };
        let response = if allow {
            json!({ "behavior": "allow", "updatedInput": input })
        } else {
            json!({
                "behavior": "deny",
                "message": message.unwrap_or_else(|| "用户在手机上拒绝了这次工具调用".to_owned())
            })
        };
        self.write_stdin(
            &inner,
            &json!({
                "type": "control_response",
                "response": { "subtype": "success", "request_id": request_id, "response": response }
            }),
        );
        self.record(
            &mut inner,
            Up::PermissionResolved { request_id, allow },
            true,
        );
    }

    fn interrupt(&self) {
        let inner = lock(&self.inner);
        let mut request_id = [0u8; 16];
        let _ = getrandom::fill(&mut request_id);
        let request_id: String = request_id.iter().map(|b| format!("{b:02x}")).collect();
        self.write_stdin(
            &inner,
            &json!({ "type": "control_request", "request_id": request_id, "request": { "subtype": "interrupt" } }),
        );
    }

    fn on_down(self: &Arc<Self>, down: Down) {
        match down {
            Down::User { text, echo } => self.user(text, echo, false),
            Down::Permission {
                request_id,
                allow,
                message,
            } => self.respond(request_id, allow, message),
            Down::Interrupt => self.interrupt(),
            Down::Welcome | Down::Reject { .. } => {}
        }
    }
}

/// 读一行 JSON；EOF 返回 None
fn read_json<T: for<'de> Deserialize<'de>>(
    reader: &mut BufReader<UnixStream>,
) -> Result<Option<T>, String> {
    let mut bytes = Vec::new();
    match reader.read_until(b'\n', &mut bytes) {
        Ok(0) => Ok(None),
        Ok(_) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("消息不是预期的 JSON: {e}")),
        Err(e) => Err(format!("读取失败: {e}")),
    }
}

fn send_json(writer: &mut UnixStream, value: &impl Serialize) -> Result<(), String> {
    let mut line = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    line.push(b'\n');
    writer
        .write_all(&line)
        .and_then(|()| writer.flush())
        .map_err(|e| format!("发送失败: {e}"))
}

/// 桥的主循环：连主进程、收发；断了就重连。返回 Err 表示应当退出（被主进程拒绝）。
fn link_loop(agent: Arc<Agent>, out_rx: Receiver<Up>, wake: OwnedFd) -> Result<(), String> {
    loop {
        let stream = match UnixStream::connect(&agent.cfg.socket) {
            Ok(stream) => stream,
            Err(_) => {
                std::thread::sleep(RECONNECT_INTERVAL);
                continue;
            }
        };
        let mut writer = stream
            .try_clone()
            .map_err(|e| format!("无法复制 socket: {e}"))?;
        let mut reader = BufReader::new(stream);
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let hello = Up::Hello {
            session: agent.cfg.session.clone(),
            secret: agent.cfg.secret.clone(),
        };
        if send_json(&mut writer, &hello).is_err() {
            std::thread::sleep(RECONNECT_INTERVAL);
            continue;
        }
        match read_json::<Down>(&mut reader) {
            Ok(Some(Down::Welcome)) => {}
            Ok(Some(Down::Reject { message })) => return Err(message),
            _ => {
                std::thread::sleep(RECONNECT_INTERVAL);
                continue;
            }
        }
        reader
            .get_ref()
            .set_read_timeout(None)
            .map_err(|e| e.to_string())?;

        // 补发：先把手头攒着的事件清掉（它们都已经在记录里），再把整份记录发过去
        while out_rx.try_recv().is_ok() {}
        let (ready, snapshot) = {
            let inner = lock(&agent.inner);
            (
                Up::Ready {
                    cwd: inner.cwd.clone(),
                    claude: agent.cfg.claude.clone(),
                },
                Up::Snapshot {
                    events: inner.ring.iter().cloned().collect(),
                },
            )
        };
        if send_json(&mut writer, &ready).is_err() || send_json(&mut writer, &snapshot).is_err() {
            std::thread::sleep(RECONNECT_INTERVAL);
            continue;
        }

        let mut failed = false;
        while !failed {
            let mut fds = [
                PollFd::new(reader.get_ref().as_fd(), PollFlags::POLLIN),
                PollFd::new(wake.as_fd(), PollFlags::POLLIN),
            ];
            match poll(&mut fds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(format!("poll 失败: {e}")),
            }
            if fds[1].revents().is_some_and(|flags| !flags.is_empty()) {
                let mut drain = [0u8; 256];
                let _ = fd_read(wake.as_raw_fd(), &mut drain);
                while let Ok(event) = out_rx.try_recv() {
                    if send_json(&mut writer, &event).is_err() {
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                break;
            }
            if fds[0].revents().is_some_and(|flags| !flags.is_empty()) {
                match read_json::<Down>(&mut reader) {
                    Ok(Some(down)) => agent.on_down(down),
                    Ok(None) | Err(_) => break,
                }
            }
        }
        std::thread::sleep(RECONNECT_INTERVAL);
    }
}

/// 启动桥并阻塞到面板的 stdin 关闭（EOF）。返回进程退出码。
pub fn run(cfg: BridgeConfig) -> i32 {
    run_with(cfg, Box::new(BufReader::new(std::io::stdin())))
}

/// 同 run，但面板输入由调用方给（测试里用）
pub fn run_with(cfg: BridgeConfig, pane: Box<dyn BufRead + Send>) -> i32 {
    let (out_tx, out_rx) = mpsc::channel::<Up>();
    let (wake_read, wake_write) = match pipe() {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("gterm-web agent: 无法创建唤醒管道: {e}");
            return 1;
        }
    };
    let cwd = std::fs::canonicalize(&cfg.cwd)
        .unwrap_or_else(|_| cfg.cwd.clone())
        .to_string_lossy()
        .into_owned();
    let agent = Arc::new(Agent {
        out: Outbox {
            tx: out_tx,
            wake: wake_write,
        },
        pane: Mutex::new(std::io::stdout()),
        inner: Mutex::new(Inner {
            cwd,
            stdin: None,
            session_id: None,
            running: false,
            pending: HashMap::new(),
            ring: VecDeque::new(),
        }),
        generation: AtomicU64::new(0),
        cfg,
    });

    agent.line(&format!("── gterm-web 代理会话 {} ──", agent.cfg.session));
    agent.line("在手机上打开聊天界面，或直接在这里敲一行字回车发送。Ctrl+D 结束会话。");

    let linked = Arc::clone(&agent);
    let link = std::thread::spawn(move || link_loop(linked, out_rx, wake_read));

    // 面板里敲的每一行都是一条用户消息；面板关了（EOF）就从这里出来
    let (pane_done, pane_done_rx) = mpsc::channel::<()>();
    let typing = Arc::clone(&agent);
    std::thread::spawn(move || {
        for line in pane.lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if !line.is_empty() {
                typing.user(line.to_owned(), false, true);
            }
        }
        let _ = pane_done.send(());
    });

    // 等面板关闭，或者被主进程拒绝（握手失败）：后者要带着原因退出，面板随之关闭
    let mut code = 0;
    loop {
        match pane_done_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if link.is_finished() {
            if let Ok(Err(message)) = link.join() {
                eprintln!("gterm-web agent: {message}");
                code = 1;
            }
            break;
        }
    }

    // 结束 claude：关掉它的 stdin，它和它起的工具随之退出
    lock(&agent.inner).stdin = None;
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(lines: &[&str]) -> Vec<Up> {
        let mut translator = Translator::default();
        lines
            .iter()
            // 不是 JSON 的行在进翻译器之前就被桥丢掉了，这里照做
            .filter_map(|line| serde_json::from_str(line).ok())
            .flat_map(|line| translator.feed(&line))
            .collect()
    }

    #[test]
    fn init_and_result_become_events() {
        let events = feed(&[
            r#"{"type":"system","subtype":"init","session_id":"s1","model":"m","tools":["Bash","Read"],"permissionMode":"default"}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"num_turns":2,"result":"done","total_cost_usd":0.02,"duration_ms":1500}"#,
        ]);
        assert_eq!(
            events,
            vec![
                Up::Init {
                    session_id: "s1".into(),
                    model: "m".into(),
                    tools: vec!["Bash".into(), "Read".into()],
                    permission_mode: "default".into(),
                },
                Up::TurnEnd {
                    is_error: false,
                    result: "done".into(),
                    cost_usd: Some(0.02),
                    num_turns: Some(2),
                    duration_ms: Some(1500),
                },
            ]
        );
    }

    #[test]
    fn assistant_blocks_and_tool_results() {
        let events = feed(&[
            r#"{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"thinking","thinking":"…"},{"type":"text","text":"hi"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"hi"},{"type":"text","text":"there"}],"is_error":false}]}}"#,
        ]);
        assert_eq!(
            events,
            vec![
                Up::Assistant {
                    message_id: "m1".into(),
                    blocks: vec![
                        Block::Text { text: "hi".into() },
                        Block::ToolUse {
                            id: "t1".into(),
                            name: "Bash".into(),
                            input: json!({"command": "echo hi"})
                        },
                    ],
                },
                Up::ToolResult {
                    tool_use_id: "t1".into(),
                    content: "hi\nthere".into(),
                    is_error: false
                },
            ]
        );
    }

    #[test]
    fn replayed_user_messages_and_unknown_lines_are_dropped() {
        let events = feed(&[
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]},"isReplay":true}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#,
            r#"{"type":"system","subtype":"compact_boundary"}"#,
            "not json at all",
        ]);
        assert!(events.is_empty(), "{events:?}");
    }

    #[test]
    fn streaming_text_follows_the_message_start() {
        let events = feed(&[
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m9"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"he"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"llo"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{"}}}"#,
            r#"{"type":"stream_event","event":{"type":"message_stop"}}"#,
        ]);
        assert_eq!(
            events,
            vec![
                Up::Delta {
                    message_id: "m9".into(),
                    block: 1,
                    text: "he".into()
                },
                Up::Delta {
                    message_id: "m9".into(),
                    block: 1,
                    text: "llo".into()
                },
            ]
        );
    }

    #[test]
    fn permission_requests_are_translated_and_other_control_requests_ignored() {
        let events = feed(&[
            r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf x"},"tool_use_id":"t1","description":"Run a command"}}"#,
            r#"{"type":"control_request","request_id":"r2","request":{"subtype":"something_else"}}"#,
        ]);
        assert_eq!(
            events,
            vec![Up::Permission {
                request_id: "r1".into(),
                tool: "Bash".into(),
                input: json!({"command": "rm -rf x"}),
                tool_use_id: "t1".into(),
                description: Some("Run a command".into()),
            }]
        );
    }

    #[test]
    fn long_text_is_clipped_on_a_char_boundary() {
        assert_eq!(clip("abc".into(), 10), "abc");
        let clipped = clip("你好世界".repeat(100), 50);
        assert!(clipped.len() <= 50 + "\n…（内容过长，已截断）".len());
        assert!(clipped.starts_with("你好世界"));
        assert!(clipped.ends_with("已截断）"));
        assert_eq!(clip("abcdef".into(), 3), "abc\n…（内容过长，已截断）");
    }

    #[test]
    fn tool_summaries_are_one_liners() {
        assert_eq!(
            summarize("Bash", &json!({"command": "ls -la\nwhoami"})),
            "ls -la whoami"
        );
        assert_eq!(
            summarize("Read", &json!({"file_path": "/a/b.rs"})),
            "/a/b.rs"
        );
        assert!(summarize("Task", &json!({"prompt": "x"})).contains("prompt"));
    }

    #[test]
    fn bridge_arguments_are_required() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse_args(&args(&["--socket", "/s"])).is_err());
        let file =
            std::env::temp_dir().join(format!("gterm-web-agent-secret-{}", std::process::id()));
        std::fs::write(&file, " 0123456789abcdef0123456789abcdef\n").unwrap();
        let cfg = parse_args(&args(&[
            "--socket",
            "/run/sock",
            "--session",
            "agent-main",
            "--secret-file",
            file.to_str().unwrap(),
            "--permission-mode",
            "bypassPermissions",
        ]))
        .unwrap();
        assert_eq!(cfg.session, "agent-main");
        assert_eq!(cfg.secret, "0123456789abcdef0123456789abcdef");
        assert_eq!(cfg.claude, "claude");
        assert_eq!(cfg.permission_mode.as_deref(), Some("bypassPermissions"));
        assert!(parse_args(&args(&[
            "--socket",
            "/s",
            "--session",
            "x",
            "--secret-file",
            file.to_str().unwrap(),
            "--nope"
        ]))
        .is_err());
        let _ = std::fs::remove_file(&file);
    }
}
