//! 一个终端会话：PTY 里跑 tmux 客户端（或 shell）。
//!
//! 读线程把 PTY 输出塞进有上限的通道（浏览器读得慢时自然反压到 PTY，不会无限吃内存），
//! 写线程把输入写回 PTY；所有句柄都放掉时给子进程发 SIGHUP（必要时 SIGKILL）——
//! tmux 客户端退出后会话本身仍然留在服务器上。

use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use tokio::sync::mpsc;

const READ_CHUNK: usize = 8 * 1024;
const CHANNEL_DEPTH: usize = 32;
/// PTY 读到 EOF 后最多等这么久让子进程把退出码交出来
const EXIT_POLL_TRIES: usize = 10;
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug)]
pub enum Event {
    Data(Vec<u8>),
    /// 子进程已退出；`signal` 终止或未知时为 -1
    Exit(i32),
}

/// 最后一个句柄放掉时负责收尾
struct Guard {
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: Mutex<Option<Box<dyn Child + Send + Sync>>>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let child = lock(&self.child).take();
        // portable-pty 的 kill 会先发 SIGHUP、等 200ms、再 SIGKILL 并回收，不能占着调用线程
        let _ = std::thread::Builder::new()
            .name("pty-close".into())
            .spawn(move || {
                if let Some(mut child) = child {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 可以克隆的会话句柄：写输入、改尺寸。放掉最后一个句柄就会结束子进程。
#[derive(Clone)]
pub struct PtyHandle {
    guard: Arc<Guard>,
    input: mpsc::Sender<Vec<u8>>,
}

impl PtyHandle {
    /// 输入交给写线程；写线程已经退出（PTY 没了）时返回 false
    pub async fn write(&self, data: Vec<u8>) -> bool {
        self.input.send(data).await.is_ok()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = lock(&self.guard.master).resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }
}

/// 会话输出流：先给出所有 `Data`，最后是 `Exit`
pub struct PtyOutput {
    rx: mpsc::Receiver<Event>,
}

impl PtyOutput {
    pub async fn next(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
}

pub fn spawn(
    command: CommandBuilder,
    cols: u16,
    rows: u16,
) -> Result<(PtyHandle, PtyOutput), String> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("无法创建 PTY: {e}"))?;
    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|e| format!("无法启动终端进程: {e}"))?;
    drop(pair.slave);

    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("无法读取 PTY: {e}"))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| format!("无法写入 PTY: {e}"))?;

    let guard = Arc::new(Guard {
        master: Mutex::new(pair.master),
        child: Mutex::new(Some(child)),
    });
    let (out_tx, out_rx) = mpsc::channel(CHANNEL_DEPTH);
    let (in_tx, in_rx) = mpsc::channel(CHANNEL_DEPTH);

    let reader_guard = Arc::clone(&guard);
    thread("pty-read", move || read_loop(reader, out_tx, reader_guard))?;
    thread("pty-write", move || write_loop(writer, in_rx))?;

    Ok((
        PtyHandle {
            guard,
            input: in_tx,
        },
        PtyOutput { rx: out_rx },
    ))
}

fn thread(name: &str, body: impl FnOnce() + Send + 'static) -> Result<(), String> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .map(|_| ())
        .map_err(|e| format!("无法启动 {name} 线程: {e}"))
}

fn read_loop(mut reader: Box<dyn Read + Send>, tx: mpsc::Sender<Event>, guard: Arc<Guard>) {
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.blocking_send(Event::Data(buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    // 输出已经读完，再报退出：这样最后一段输出不会被退出事件抢在前面
    let _ = tx.blocking_send(Event::Exit(exit_code(&guard)));
}

fn exit_code(guard: &Guard) -> i32 {
    for _ in 0..EXIT_POLL_TRIES {
        let mut slot = lock(&guard.child);
        let Some(child) = slot.as_mut() else {
            return -1;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.signal().is_some() {
                    -1
                } else {
                    status.exit_code() as i32
                };
            }
            Ok(None) => {}
            Err(_) => return -1,
        }
        drop(slot);
        std::thread::sleep(EXIT_POLL_INTERVAL);
    }
    -1
}

fn write_loop(mut writer: Box<dyn Write + Send>, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(data) = rx.blocking_recv() {
        if writer.write_all(&data).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(10);

    fn shell() -> CommandBuilder {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.env("TERM", "xterm-256color");
        cmd
    }

    /// 读到包含 `needle` 的输出为止（UTF-8 文本）
    async fn read_until(output: &mut PtyOutput, needle: &str) -> String {
        let mut seen = Vec::new();
        timeout(WAIT, async {
            while let Some(event) = output.next().await {
                match event {
                    Event::Data(data) => {
                        seen.extend_from_slice(&data);
                        if String::from_utf8_lossy(&seen).contains(needle) {
                            return;
                        }
                    }
                    Event::Exit(code) => panic!(
                        "子进程提前退出（{code}），已读到: {}",
                        String::from_utf8_lossy(&seen)
                    ),
                }
            }
            panic!("输出流结束，已读到: {}", String::from_utf8_lossy(&seen));
        })
        .await
        .expect("10 秒内应当看到期望的输出");
        String::from_utf8_lossy(&seen).into_owned()
    }

    #[tokio::test]
    async fn echoes_input_back() {
        let (handle, mut output) = spawn(shell(), 80, 24).unwrap();
        assert!(handle.write(b"echo gterm-web-pty-ok\n".to_vec()).await);
        read_until(&mut output, "gterm-web-pty-ok").await;
    }

    #[tokio::test]
    async fn resize_reaches_the_process() {
        let (handle, mut output) = spawn(shell(), 80, 24).unwrap();
        handle.resize(120, 40);
        // 等 SIGWINCH 生效再问
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(handle.write(b"stty size < /dev/tty\n".to_vec()).await);
        let seen = read_until(&mut output, "40 120").await;
        assert!(seen.contains("40 120"), "{seen}");
    }

    #[tokio::test]
    async fn exit_is_reported_after_the_last_output() {
        let (handle, mut output) = spawn(shell(), 80, 24).unwrap();
        assert!(handle.write(b"echo tail-marker; exit 7\n".to_vec()).await);
        let mut seen = Vec::new();
        let code = timeout(WAIT, async {
            loop {
                match output.next().await {
                    Some(Event::Data(data)) => seen.extend_from_slice(&data),
                    Some(Event::Exit(code)) => return code,
                    None => panic!("输出流意外结束"),
                }
            }
        })
        .await
        .expect("10 秒内应当收到退出事件");
        assert_eq!(code, 7);
        assert!(
            String::from_utf8_lossy(&seen).contains("tail-marker"),
            "退出前的输出必须先送到"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropping_the_handles_ends_the_child() {
        // pid 写进文件，等一个不会出现在输入回显里的标记（done:42）再读
        let pid_file =
            std::env::temp_dir().join(format!("gterm-web-pty-{}-drop.pid", std::process::id()));
        let _ = std::fs::remove_file(&pid_file);
        let (handle, mut output) = spawn(shell(), 80, 24).unwrap();
        let script = format!("echo $$ > {}; echo done:$((6*7))\n", pid_file.display());
        assert!(handle.write(script.into_bytes()).await);
        read_until(&mut output, "done:42").await;
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = std::fs::remove_file(&pid_file);
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());

        drop(handle);
        drop(output);

        // 收尾在后台线程里做：SIGHUP → 200ms → SIGKILL → 回收
        let gone = timeout(Duration::from_secs(5), async {
            while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(gone.is_ok(), "子进程 {pid} 应当已经退出并被回收");
    }
}
