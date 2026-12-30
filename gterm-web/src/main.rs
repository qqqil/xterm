//! gterm-web 可执行入口：解析参数、起服务、监听退出信号。
//!
//! 用法见 `gterm-web --help`，部署步骤见 README.md。

use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

use axum_server::tls_rustls::RustlsConfig;
use gterm_web::config::{self, Config, Parsed, TlsPaths};
use gterm_web::{agent, log, server};

/// 证书多久重新读一次文件：Let's Encrypt 的 IP 证书只有 6 天有效期，续期后不用重启
const TLS_RELOAD_INTERVAL: Duration = Duration::from_secs(3600);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // 子命令 agent：跑在 tmux 面板里的代理桥，不起服务
    if args.first().map(String::as_str) == Some("agent") {
        return match agent::parse_args(&args[1..]) {
            Ok(cfg) => ExitCode::from(agent::run(cfg) as u8),
            Err(message) => {
                eprintln!("gterm-web agent: {message}");
                ExitCode::from(2)
            }
        };
    }
    let cfg = match config::parse(args) {
        Ok(Parsed::Help) => {
            print!("{}", config::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("gterm-web {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Run(cfg)) => cfg,
        Err(message) => {
            eprintln!("gterm-web: {message}\n\n{}", config::USAGE);
            return ExitCode::from(2);
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            log(format!("无法启动 tokio 运行时: {e}"));
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(cfg)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log(format!("退出: {e}"));
            ExitCode::FAILURE
        }
    }
}

async fn run(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.token_generated {
        log(format!("随机生成的访问令牌: {}", cfg.token));
    }
    let listen = cfg.listen;
    let tls = cfg.tls.clone();
    let plaintext_public = cfg.insecure && !listen.ip().is_loopback();

    let state = server::AppState::new(cfg)?;
    state.start_background().await;
    let make = server::router(state).into_make_service_with_connect_info::<SocketAddr>();
    let handle = axum_server::Handle::new();
    tokio::spawn(shutdown_on_signal(handle.clone()));

    match tls {
        Some(paths) => {
            // ring 后端在 rustls 0.23.49 起被标记为 deprecated（不支持后量子密钥交换），
            // 但它只靠 cc 就能编译，不需要在服务器上装 cmake；个人终端服务用不到后量子。
            #[allow(deprecated)]
            rustls::crypto::ring::default_provider()
                .install_default()
                .expect("安装 rustls 默认加密后端");
            let tls = RustlsConfig::from_pem_file(&paths.cert, &paths.key).await?;
            log(format!(
                "HTTPS 监听 {listen}（证书 {}）",
                paths.cert.display()
            ));
            tokio::spawn(reload_tls(tls.clone(), paths));
            axum_server::bind_rustls(listen, tls)
                .handle(handle)
                .serve(make)
                .await?;
        }
        None => {
            if plaintext_public {
                log("警告：以明文 HTTP 监听非回环地址，令牌与终端内容可能被网络中间人截获");
            }
            log(format!(
                "HTTP 监听 {listen}（明文，只建议本机或隧道内使用）"
            ));
            axum_server::bind(listen).handle(handle).serve(make).await?;
        }
    }
    Ok(())
}

/// 定期重新读取证书文件；失败时继续用旧证书
async fn reload_tls(tls: RustlsConfig, paths: TlsPaths) {
    let mut ticker = tokio::time::interval(TLS_RELOAD_INTERVAL);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        if let Err(e) = tls.reload_from_pem_file(&paths.cert, &paths.key).await {
            log(format!("证书热加载失败（继续使用旧证书）: {e}"));
        }
    }
}

async fn shutdown_on_signal(handle: axum_server::Handle<SocketAddr>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;

    log("收到退出信号，2 秒内结束现有连接…");
    handle.graceful_shutdown(Some(Duration::from_secs(2)));
}
