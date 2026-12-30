//! 一个终端会话：PTY 里跑 tmux 客户端（或 shell）。
//!
//! 线程模型：
//! - 读线程：master fd 是非阻塞的，用 poll 同时等「PTY 有输出」和「要退出」；
//! - 写线程：同样用 poll 等「可写」和「要退出」；
//! - 所有者（PtyGuard）放掉或调用 shutdown 时，先结束并回收子进程，再叫醒两个线程。
//!
//! 这里没有用 portable-pty 自带的读写端，原因有两个（都实测过）：
//! - 它的 take_writer() 在 drop 时会往 PTY 里写一个换行加 Ctrl-D。tmux 客户端会把这当成按键
//!   转发进当前面板，shell 收到 EOF 就退出，最后一个面板关掉时整个 tmux 会话都没了。
//! - 它的读端是阻塞的。子进程不产生输出时（停在提示符的 tmux、vim、raw 模式的程序），
//!   读线程会一直卡在 read() 上，连接断开后子进程和线程都收不掉。
//!
//! 所以读写端都自己 dup master fd：dup 之后不经过 UnixMasterWriter，也就没有那段注入；
//! 收尾不依赖「读线程恰好醒来」，而是显式 kill 加唤醒。

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::unistd::{dup, pipe, write};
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
    /// 子进程已退出；被信号终止或未知时为 -1
    Exit(i32),
}

type ChildSlot = Arc<Mutex<Option<Box<dyn Child + Send + Sync>>>>;

/// 读、写线程共用的收尾入口
struct Core {
    master: Mutex<Box<dyn MasterPty + Send>>,
    child: ChildSlot,
    /// 两个唤醒管道的写端：往里写一个字节，对应线程的 poll 就会醒来退出
    wake: [OwnedFd; 2],
}

impl Core {
    /// 结束子进程并叫醒读、写线程。幂等，可以重复调用。
    ///
    /// 顺序是刻意的：先让子进程退出（SIGHUP，200ms 后 SIGKILL）并回收，再放掉其余句柄。
    /// 阻塞最多几百毫秒，调用方不要在异步上下文里直接调。
    fn shutdown(&self) {
        let child = lock(&self.child).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
        for wake in &self.wake {
            // 管道已满或读端已关都无所谓：线程要么已经醒了，要么已经退了
            let _ = write(wake, b"x");
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 可以克隆的会话句柄：写输入、改尺寸
#[derive(Clone)]
pub struct PtyHandle {
    core: Arc<Core>,
    input: mpsc::Sender<Vec<u8>>,
}

impl PtyHandle {
    /// 输入交给写线程；写线程已经退出（PTY 没了）时返回 false
    pub async fn write(&self, data: Vec<u8>) -> bool {
        self.input.send(data).await.is_ok()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = lock(&self.core.master).resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }
}

/// 会话输出流：先给出所有 Data，最后是 Exit
pub struct PtyOutput {
    rx: mpsc::Receiver<Event>,
}

impl PtyOutput {
    pub async fn next(&mut self) -> Option<Event> {
        self.rx.recv().await
    }
}

/// 会话的所有者：放掉它（或调用 shutdown）就结束子进程
pub struct PtyGuard {
    core: Arc<Core>,
}

impl PtyGuard {
    /// 结束子进程、叫醒读线程和写线程。幂等。
    pub fn shutdown(&self) {
        self.core.shutdown();
    }
}

impl Drop for PtyGuard {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

pub fn spawn(
    command: CommandBuilder,
    cols: u16,
    rows: u16,
) -> Result<(PtyHandle, PtyOutput, PtyGuard), String> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("无法创建 PTY: {e}"))?;

    // 读写端和唤醒管道先备好：这一步失败时还没有子进程，不用收尾
    let master_fd: RawFd = pair
        .master
        .as_raw_fd()
        .ok_or_else(|| "无法取得 PTY 主端 fd".to_owned())?;
    let reader = dup_file(master_fd)
        .and_then(nonblocking)
        .map_err(|e| format!("无法准备 PTY 读端: {e}"))?;
    let writer = dup_file(master_fd).map_err(|e| format!("无法准备 PTY 写端: {e}"))?;
    let (read_wake, read_wake_tx) = pipe().map_err(|e| format!("无法创建唤醒管道: {e}"))?;
    let (write_wake, write_wake_tx) = pipe().map_err(|e| format!("无法创建唤醒管道: {e}"))?;

    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|e| format!("无法启动终端进程: {e}"))?;
    drop(pair.slave);

    let child: ChildSlot = Arc::new(Mutex::new(Some(child)));
    let (out_tx, out_rx) = mpsc::channel(CHANNEL_DEPTH);
    let (in_tx, in_rx) = mpsc::channel(CHANNEL_DEPTH);

    let core = Arc::new(Core {
        master: Mutex::new(pair.master),
        child: Arc::clone(&child),
        wake: [read_wake_tx, write_wake_tx],
    });

    let reader_child = Arc::clone(&child);
    let started = thread("pty-read", move || {
        read_loop(reader, read_wake, out_tx, reader_child)
    })
    .and_then(|()| thread("pty-write", move || write_loop(writer, write_wake, in_rx)));
    if let Err(message) = started {
        // 线程起不来时子进程已经在跑（写线程失败时读线程也已经在等）：自己收掉
        core.shutdown();
        return Err(message);
    }

    Ok((
        PtyHandle {
            core: Arc::clone(&core),
            input: in_tx,
        },
        PtyOutput { rx: out_rx },
        PtyGuard { core },
    ))
}

/// 把 master fd 复制一份，换成 File
fn dup_file(fd: RawFd) -> nix::Result<File> {
    // SAFETY: dup() 返回的是刚分配的新描述符，归调用方所有；这里立即把它接管成 OwnedFd，
    // 之后不再按裸 fd 使用或关闭它。这是整个 crate 里唯一的 unsafe。
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(dup(fd)?) }))
}

/// 换成非阻塞的 File（flags 记在打开文件描述上，读、写、主端共用）
fn nonblocking(file: File) -> nix::Result<File> {
    let flags = OFlag::from_bits_truncate(fcntl(file.as_raw_fd(), FcntlArg::F_GETFL)?);
    fcntl(
        file.as_raw_fd(),
        FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK),
    )?;
    Ok(file)
}

fn thread(name: &str, body: impl FnOnce() + Send + 'static) -> Result<(), String> {
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body)
        .map(|_| ())
        .map_err(|e| format!("无法启动 {name} 线程: {e}"))
}

/// 等 fd 上出现 events；被唤醒管道叫醒、对端挂断或出错时返回 false
fn ready<F: AsFd>(fd: &F, events: PollFlags, wake: &OwnedFd) -> bool {
    let mut fds = [
        PollFd::new(fd.as_fd(), events),
        PollFd::new(wake.as_fd(), PollFlags::POLLIN),
    ];
    loop {
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) => break,
            Err(Errno::EINTR) => continue,
            Err(_) => return false,
        }
    }
    // 唤醒管道有动静（写了字节，或写端已关）：要退出了
    if fds[1].revents().is_some_and(|flags| !flags.is_empty()) {
        return false;
    }
    let revents = fds[0].revents().unwrap_or_else(PollFlags::empty);
    // 挂断或出错时也返回 false，让调用方去 read/write，由它拿到 EOF 或 EIO
    revents.contains(events)
        || !revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
}

fn read_loop(mut reader: File, wake: OwnedFd, tx: mpsc::Sender<Event>, child: ChildSlot) {
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        if !ready(&reader, PollFlags::POLLIN, &wake) {
            break;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.blocking_send(Event::Data(buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => break,
        }
    }
    // 输出已经读完，再报退出：这样最后一段输出不会被退出事件抢在前面
    let _ = tx.blocking_send(Event::Exit(exit_code(&child)));
}

fn exit_code(child: &ChildSlot) -> i32 {
    for _ in 0..EXIT_POLL_TRIES {
        let mut slot = lock(child);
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

fn write_loop(mut writer: File, wake: OwnedFd, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(data) = rx.blocking_recv() {
        let mut rest = data.as_slice();
        while !rest.is_empty() {
            if !ready(&writer, PollFlags::POLLOUT, &wake) {
                return;
            }
            match writer.write(rest) {
                Ok(0) => return,
                Ok(n) => rest = &rest[n..],
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(10);

    fn shell() -> CommandBuilder {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.env("TERM", "xterm-256color");
        cmd
    }

    /// sh -c 脚本：脚本里的 $$ 就是这个子进程的 pid
    fn script(text: &str) -> CommandBuilder {
        let mut cmd = shell();
        cmd.arg("-c");
        cmd.arg(text);
        cmd
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let result = timeout(WAIT, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(result.is_ok(), "10 秒内应当{what}");
    }

    fn pid_of(path: &std::path::Path) -> u32 {
        std::fs::read_to_string(path)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    fn alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    /// 读到输出里出现 needle 为止（UTF-8 文本）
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

    /// 输出流在 2 秒内结束 = 读线程退出了
    async fn assert_reader_exits(mut output: PtyOutput) {
        let ended = timeout(Duration::from_secs(2), async {
            while output.next().await.is_some() {}
        })
        .await;
        assert!(ended.is_ok(), "读线程应当退出：输出流没有结束");
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gterm-web-pty-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn echoes_input_back() {
        let (handle, mut output, _guard) = spawn(shell(), 80, 24).unwrap();
        assert!(handle.write(b"echo gterm-web-pty-ok\n".to_vec()).await);
        read_until(&mut output, "gterm-web-pty-ok").await;
    }

    #[tokio::test]
    async fn resize_reaches_the_process() {
        let (handle, mut output, _guard) = spawn(shell(), 80, 24).unwrap();
        handle.resize(120, 40);
        // 等 SIGWINCH 生效再问
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(handle.write(b"stty size < /dev/tty\n".to_vec()).await);
        let seen = read_until(&mut output, "40 120").await;
        assert!(seen.contains("40 120"), "{seen}");
    }

    #[tokio::test]
    async fn exit_is_reported_after_the_last_output() {
        let (handle, mut output, _guard) = spawn(shell(), 80, 24).unwrap();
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

    /// 回归：会话当时没有输出（raw 模式、不回显的 cat）时，
    /// 收尾必须照样杀掉子进程、让读线程退出，而且不能往它的 stdin 里注入任何字节。
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn silent_raw_child_is_reaped_without_injected_bytes() {
        let dir = scratch("raw");
        let pid_file = dir.join("pid");
        let log = dir.join("stdin.log");
        let text = format!(
            "stty raw -echo; echo $$ > {}; exec cat > {}",
            pid_file.display(),
            log.display()
        );
        let (handle, output, guard) = spawn(script(&text), 80, 24).unwrap();
        // pid 文件出现时 tty 已经是 raw 模式、cat 已经在读 stdin
        wait_for("看到 cat 启动", || pid_file.exists()).await;
        let pid = pid_of(&pid_file);
        assert!(handle.write(b"ping".to_vec()).await);
        wait_for("cat 读到输入", || {
            std::fs::read(&log).unwrap_or_default() == b"ping"
        })
        .await;

        guard.shutdown();

        wait_for("子进程退出并被回收", || !alive(pid)).await;
        assert_reader_exits(output).await;
        // 收尾前后没有任何字节被注入：cat 收到的只有我们主动写的
        assert_eq!(
            std::fs::read(&log).unwrap(),
            b"ping",
            "收尾时不能往子进程 stdin 注入字节"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：后台进程还握着 PTY 从端时（收尾杀掉的只是子进程），读线程不能因此一直挂着。
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn background_job_holding_the_tty_does_not_keep_the_reader_alive() {
        let dir = scratch("bg");
        let pid_file = dir.join("pid");
        let bg_file = dir.join("bg");
        let log = dir.join("stdin.log");
        let text = format!(
            "stty raw -echo; echo $$ > {}; setsid nohup sleep 30 & echo $! > {}; exec cat > {}",
            pid_file.display(),
            bg_file.display(),
            log.display()
        );
        let (_handle, output, guard) = spawn(script(&text), 80, 24).unwrap();
        wait_for("看到 cat 启动", || {
            pid_file.exists() && bg_file.exists()
        })
        .await;
        let pid = pid_of(&pid_file);
        let background: i32 = std::fs::read_to_string(&bg_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        guard.shutdown();

        wait_for("子进程退出并被回收", || !alive(pid)).await;
        assert_reader_exits(output).await;
        // 后台进程是用户自己起的，收尾不会动它；测试结束前把它清掉
        assert!(alive(background as u32), "收尾不应杀掉用户的后台进程");
        let _ = kill(Pid::from_raw(background), Signal::SIGKILL);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：只要所有者（PtyGuard）被放掉就收尾，不依赖读线程恰好醒来
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropping_the_guard_ends_a_silent_child() {
        let dir = scratch("drop");
        let pid_file = dir.join("pid");
        let text = format!(
            "stty raw -echo; echo $$ > {}; exec cat > /dev/null",
            pid_file.display()
        );
        let (handle, output, guard) = spawn(script(&text), 80, 24).unwrap();
        wait_for("看到 cat 启动", || pid_file.exists()).await;
        let pid = pid_of(&pid_file);

        drop(handle);
        drop(output);
        drop(guard);

        wait_for("子进程退出并被回收", || !alive(pid)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
