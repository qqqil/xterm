//! gterm-web 的库部分：配置、鉴权、tmux 约定、PTY 桥接与 HTTP/WebSocket 路由。
//!
//! 可执行入口在 `main.rs`；集成测试（`tests/`）通过这里暴露的模块起一个真实服务。

// unsafe 只有一处：pty.rs 里把 dup() 返回的裸 fd 接管成 OwnedFd（见 dup_file）。

pub mod agent;
pub mod assets;
pub mod auth;
pub mod chat;
pub mod config;
pub mod pty;
pub mod server;
pub mod tmux;

/// 统一的日志出口：systemd / nohup 都会把 stderr 收下来
pub fn log(message: impl AsRef<str>) {
    eprintln!("[gterm-web] {}", message.as_ref());
}
