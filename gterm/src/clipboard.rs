//! Wayland 剪贴板支持。
//!
//! cpui 在 Linux 上只读写 X11 剪贴板。KDE Wayland 下 X11 与 Wayland 剪贴板可能不同步：
//! gterm 选中即复制会一直持有 X11 剪贴板，之后在 Wayland 应用里复制的文本不会进入 X11，
//! 粘贴时就会读到 gterm 上次复制留下的旧内容。
//!
//! Wayland 会话中改用 `wl-clipboard` 的 `wl-paste` / `wl-copy` 读写 Wayland 剪贴板；
//! 它们不可用或失败时回退到 cpui 的 X11 实现（`fallback`）。

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// wl-paste 等待剪贴板所有者响应的上限
const TIMEOUT: Duration = Duration::from_millis(800);

fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
}

/// 读取 Wayland 剪贴板文本。
///
/// `None` 表示不在 Wayland 会话，或 `wl-paste` 不可用/失败，调用方应回退到 X11；
/// `Some("")` 表示 Wayland 剪贴板明确为空（此时不应回退到可能是旧内容的 X11）。
pub fn wayland_text() -> Option<String> {
    if !on_wayland() {
        return None;
    }
    let mut child = Command::new("wl-paste")
        .arg("--no-newline")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    // 持续读 stdout，避免大段剪贴板文本写满管道导致 wl-paste 阻塞
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });
    match rx.recv_timeout(TIMEOUT) {
        Ok(bytes) => {
            let status = child.wait().ok()?;
            status
                .success()
                .then(|| String::from_utf8_lossy(&bytes).into_owned())
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// 粘贴读取：Wayland 会话下以 Wayland 剪贴板为准，否则回退到 `fallback`（X11）。
pub fn paste_text(fallback: impl FnOnce() -> Option<String>) -> Option<String> {
    choose_text(wayland_text(), fallback)
}

fn choose_text(
    wayland: Option<String>,
    fallback: impl FnOnce() -> Option<String>,
) -> Option<String> {
    match wayland {
        Some(text) => Some(text),
        None => fallback(),
    }
}

/// 把文本写入 Wayland 剪贴板（后台线程调用 `wl-copy`，避免阻塞 UI；X11 仍由 cpui 写入）。
pub fn copy_to_wayland(text: &str) {
    if !on_wayland() {
        return;
    }
    let text = text.to_owned();
    std::thread::spawn(move || {
        let Ok(mut child) = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
            let _ = stdin.flush();
        }
        let _ = child.wait();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_text_wins_over_x11_fallback() {
        let chosen = choose_text(Some("新内容".into()), || Some("旧内容".into()));
        assert_eq!(chosen.as_deref(), Some("新内容"));
    }

    #[test]
    fn empty_wayland_clipboard_does_not_fall_back_to_stale_x11() {
        let chosen = choose_text(Some(String::new()), || Some("旧内容".into()));
        assert_eq!(chosen.as_deref(), Some(""));
    }

    #[test]
    fn falls_back_when_wayland_unavailable() {
        let chosen = choose_text(None, || Some("来自X11".into()));
        assert_eq!(chosen.as_deref(), Some("来自X11"));
    }
}
