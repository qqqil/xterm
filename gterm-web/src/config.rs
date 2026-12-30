//! 命令行与环境变量 → 运行配置。

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use crate::tmux;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:7681";
pub const DEFAULT_SESSION: &str = "main";
pub const DEFAULT_MAX_SESSIONS: usize = 8;
/// 令牌最短长度：太短的令牌扛不住公网暴力猜测
pub const MIN_TOKEN_LEN: usize = 16;

pub const USAGE: &str = "\
gterm-web —— 把服务器上的 tmux 会话交给浏览器（手机 / 平板 / 电脑）

用法:
  gterm-web [选项]

选项:
  -l, --listen <地址:端口>   监听地址（默认 127.0.0.1:7681；也可用 GTERM_WEB_LISTEN）
  -t, --token <令牌>         访问令牌，至少 16 个字符（也可用 GTERM_WEB_TOKEN；不给则随机生成并打印）
  -s, --session <名称>       默认 tmux 会话名（默认 main）
      --tls-cert <文件>      TLS 证书（PEM），与 --tls-key 一起用
      --tls-key <文件>       TLS 私钥（PEM）
      --tmux <路径>          tmux 可执行文件（默认 tmux）
      --no-tmux              不使用 tmux：每个连接直接起一个 shell（不共享、不持久）
      --shell <路径>         不使用 tmux 时的 shell（默认取 $SHELL）
      --max-sessions <数量>  同时允许的终端连接数（默认 8）
      --insecure             允许在非回环地址上以明文 HTTP 监听（不推荐）
      --trust-proxy         信任本机回环地址发来的 X-Forwarded-For（放在 nginx 等反向代理后面时用）
  -h, --help                 显示本帮助
  -V, --version              显示版本

环境变量:
  GTERM_WEB_TOKEN, GTERM_WEB_LISTEN, GTERM_WEB_SESSION
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsPaths {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub token: String,
    /// 令牌是随机生成的（启动时打印一次）
    pub token_generated: bool,
    pub session: String,
    pub tls: Option<TlsPaths>,
    /// tmux 可执行文件；`None` 表示不用 tmux（每个连接直接起 shell）
    pub tmux: Option<String>,
    /// 用户是否显式给了 `--tmux`（显式给了却跑不起来就直接报错，而不是悄悄退回 shell）
    pub tmux_explicit: bool,
    pub shell: Option<String>,
    pub max_sessions: usize,
    pub insecure: bool,
    /// 信任来自本机回环地址的 X-Forwarded-For（放在 nginx 等反向代理后面时打开）
    pub trust_proxy: bool,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 令牌不能进日志：手写 Debug，把它脱敏
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("token", &"<redacted>")
            .field("token_generated", &self.token_generated)
            .field("session", &self.session)
            .field("tls", &self.tls)
            .field("tmux", &self.tmux)
            .field("tmux_explicit", &self.tmux_explicit)
            .field("shell", &self.shell)
            .field("max_sessions", &self.max_sessions)
            .field("insecure", &self.insecure)
            .field("trust_proxy", &self.trust_proxy)
            .finish()
    }
}

#[derive(Debug)]
pub enum Parsed {
    Run(Config),
    Help,
    Version,
}

#[derive(Debug, Default)]
struct Options {
    listen: Option<String>,
    token: Option<String>,
    session: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    tmux: Option<String>,
    no_tmux: bool,
    shell: Option<String>,
    max_sessions: Option<String>,
    insecure: bool,
    trust_proxy: bool,
}

pub fn parse<I>(args: I) -> Result<Parsed, String>
where
    I: IntoIterator<Item = String>,
{
    let mut opts = Options::default();
    let mut args = args.into_iter();

    while let Some(arg) = args.next() {
        // `--opt=value` 与 `--opt value` 两种写法都接受
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => {
                (name.to_owned(), Some(value.to_owned()))
            }
            _ => (arg.clone(), None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            match inline.clone() {
                Some(value) => Ok(value),
                None => args.next().ok_or_else(|| format!("选项 {what} 缺少参数")),
            }
        };

        match name.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            "-l" | "--listen" => opts.listen = Some(value("--listen")?),
            "-t" | "--token" => opts.token = Some(value("--token")?),
            "-s" | "--session" => opts.session = Some(value("--session")?),
            "--tls-cert" => opts.tls_cert = Some(PathBuf::from(value("--tls-cert")?)),
            "--tls-key" => opts.tls_key = Some(PathBuf::from(value("--tls-key")?)),
            "--tmux" => opts.tmux = Some(value("--tmux")?),
            "--no-tmux" => opts.no_tmux = true,
            "--shell" => opts.shell = Some(value("--shell")?),
            "--max-sessions" => opts.max_sessions = Some(value("--max-sessions")?),
            "--insecure" => opts.insecure = true,
            "--trust-proxy" => opts.trust_proxy = true,
            other => return Err(format!("未知选项 {other}")),
        }
    }

    opts.build(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))
        .map(Parsed::Run)
}

impl Options {
    fn build(self, env: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let listen_raw = self
            .listen
            .or_else(|| env("GTERM_WEB_LISTEN"))
            .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
        let listen: SocketAddr = listen_raw
            .parse()
            .map_err(|_| format!("监听地址 {listen_raw:?} 不是合法的 地址:端口"))?;

        let (token, token_generated) = match self.token.or_else(|| env("GTERM_WEB_TOKEN")) {
            Some(token) => {
                let len = token.chars().count();
                if len < MIN_TOKEN_LEN {
                    return Err(format!("令牌至少 {MIN_TOKEN_LEN} 个字符（当前 {len} 个）"));
                }
                (token, false)
            }
            None => (random_token()?, true),
        };

        let session = self
            .session
            .or_else(|| env("GTERM_WEB_SESSION"))
            .unwrap_or_else(|| DEFAULT_SESSION.to_owned());
        if !tmux::valid_session_name(&session) {
            return Err(format!(
                "会话名 {session:?} 不合法：只能用字母、数字、下划线、连字符，最长 {} 个字符，且不能以 - 开头",
                tmux::MAX_SESSION_NAME
            ));
        }

        let tls = match (self.tls_cert, self.tls_key) {
            (Some(cert), Some(key)) => {
                for path in [&cert, &key] {
                    if !path.is_file() {
                        return Err(format!("找不到文件 {}", path.display()));
                    }
                }
                Some(TlsPaths { cert, key })
            }
            (None, None) => None,
            _ => return Err("--tls-cert 与 --tls-key 必须同时给出".to_owned()),
        };

        if !listen.ip().is_loopback() && tls.is_none() && !self.insecure {
            return Err(format!(
                "{listen} 不是本机回环地址：明文 HTTP 会让令牌和按键内容在网络上裸奔。\n\
                 请用 --tls-cert/--tls-key 启用 TLS，或确认风险后加 --insecure"
            ));
        }

        let max_sessions = match self.max_sessions {
            None => DEFAULT_MAX_SESSIONS,
            Some(raw) => {
                let n: usize = raw
                    .parse()
                    .ok()
                    .filter(|n| (1..=64).contains(n))
                    .ok_or_else(|| {
                        format!("--max-sessions 必须是 1 到 64 之间的整数（收到 {raw:?}）")
                    })?;
                n
            }
        };

        let tmux_explicit = self.tmux.is_some() && !self.no_tmux;
        let tmux = if self.no_tmux {
            None
        } else {
            Some(self.tmux.unwrap_or_else(|| "tmux".to_owned()))
        };

        Ok(Config {
            listen,
            token,
            token_generated,
            session,
            tls,
            tmux,
            tmux_explicit,
            shell: self.shell,
            max_sessions,
            insecure: self.insecure,
            trust_proxy: self.trust_proxy,
        })
    }
}

fn random_token() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("无法生成随机令牌: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn build(args: &[&str]) -> Result<Config, String> {
        parse(args.iter().map(|a| a.to_string())).map(|parsed| match parsed {
            Parsed::Run(cfg) => cfg,
            other => panic!("期望 Run，得到 {other:?}"),
        })
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn defaults_are_loopback_only_with_a_random_token() {
        let opts = Options::default();
        let cfg = opts.build(no_env).unwrap();
        assert_eq!(cfg.listen.to_string(), DEFAULT_LISTEN);
        assert_eq!(cfg.session, DEFAULT_SESSION);
        assert_eq!(cfg.tmux.as_deref(), Some("tmux"));
        assert!(!cfg.tmux_explicit);
        assert_eq!(cfg.max_sessions, DEFAULT_MAX_SESSIONS);
        assert!(cfg.token_generated);
        assert_eq!(cfg.token.len(), 32);
        assert!(cfg.token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(cfg.tls.is_none());
    }

    #[test]
    fn explicit_options_are_applied() {
        let cfg = build(&[
            "--listen=0.0.0.0:8443",
            "--token",
            TOKEN,
            "--session",
            "work",
            "--no-tmux",
            "--shell",
            "/bin/sh",
            "--max-sessions",
            "3",
            "--insecure",
        ])
        .unwrap();
        assert_eq!(cfg.listen.to_string(), "0.0.0.0:8443");
        assert_eq!(cfg.token, TOKEN);
        assert!(!cfg.token_generated);
        assert_eq!(cfg.session, "work");
        assert!(cfg.tmux.is_none());
        assert!(!cfg.tmux_explicit);
        assert_eq!(cfg.shell.as_deref(), Some("/bin/sh"));
        assert_eq!(cfg.max_sessions, 3);
        assert!(cfg.insecure);
    }

    #[test]
    fn environment_fills_in_missing_options() {
        let opts = Options::default();
        let cfg = opts
            .build(|key| match key {
                "GTERM_WEB_TOKEN" => Some(TOKEN.to_owned()),
                "GTERM_WEB_LISTEN" => Some("127.0.0.1:9000".to_owned()),
                "GTERM_WEB_SESSION" => Some("dev".to_owned()),
                _ => None,
            })
            .unwrap();
        assert_eq!(cfg.token, TOKEN);
        assert!(!cfg.token_generated);
        assert_eq!(cfg.listen.to_string(), "127.0.0.1:9000");
        assert_eq!(cfg.session, "dev");
    }

    #[test]
    fn command_line_wins_over_environment() {
        let opts = Options {
            token: Some(TOKEN.to_owned()),
            ..Default::default()
        };
        let cfg = opts
            .build(|key| {
                (key == "GTERM_WEB_TOKEN").then(|| "ffffffffffffffffffffffffffffffff".to_owned())
            })
            .unwrap();
        assert_eq!(cfg.token, TOKEN);
    }

    #[test]
    fn short_token_is_rejected() {
        let err = build(&["--token", "short"]).unwrap_err();
        assert!(err.contains("至少 16"), "{err}");
    }

    #[test]
    fn public_listen_requires_tls_or_insecure() {
        let err = build(&["--listen", "0.0.0.0:7681", "--token", TOKEN]).unwrap_err();
        assert!(err.contains("--insecure"), "{err}");
        assert!(build(&["--listen", "0.0.0.0:7681", "--token", TOKEN, "--insecure"]).is_ok());
        assert!(build(&["--listen", "127.0.0.1:7681", "--token", TOKEN]).is_ok());
        assert!(build(&["--listen", "[::1]:7681", "--token", TOKEN]).is_ok());
    }

    #[test]
    fn tls_needs_both_files_that_exist() {
        let dir = std::env::temp_dir().join(format!("gterm-web-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("cert.pem");
        let key = dir.join("key.pem");
        std::fs::write(&cert, b"cert").unwrap();
        std::fs::write(&key, b"key").unwrap();
        let cert = cert.to_str().unwrap().to_owned();
        let key = key.to_str().unwrap().to_owned();

        let cfg = build(&[
            "--listen",
            "0.0.0.0:8443",
            "--token",
            TOKEN,
            "--tls-cert",
            &cert,
            "--tls-key",
            &key,
        ])
        .unwrap();
        assert_eq!(cfg.tls.unwrap().cert, PathBuf::from(&cert));

        assert!(build(&["--token", TOKEN, "--tls-cert", &cert]).is_err());
        assert!(build(&["--token", TOKEN, "--tls-key", &key]).is_err());
        assert!(build(&[
            "--token",
            TOKEN,
            "--tls-cert",
            "/no/such/cert.pem",
            "--tls-key",
            &key
        ])
        .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_name_is_validated() {
        assert!(build(&["--token", TOKEN, "--session", "bad.name"]).is_err());
        assert!(build(&["--token", TOKEN, "--session", "-x"]).is_err());
        assert!(build(&["--token", TOKEN, "--session", ""]).is_err());
    }

    #[test]
    fn unknown_options_and_missing_values_are_errors() {
        assert!(build(&["--nope"]).unwrap_err().contains("未知选项"));
        assert!(build(&["--listen"]).unwrap_err().contains("缺少参数"));
        assert!(build(&["--listen", "not-an-address", "--token", TOKEN]).is_err());
        assert!(build(&["--token", TOKEN, "--max-sessions", "0"]).is_err());
        assert!(build(&["--token", TOKEN, "--max-sessions", "65"]).is_err());
    }

    #[test]
    fn help_and_version_short_circuit() {
        assert!(matches!(parse(["-h".to_owned()]), Ok(Parsed::Help)));
        assert!(matches!(
            parse(["--version".to_owned()]),
            Ok(Parsed::Version)
        ));
    }

    #[test]
    fn trust_proxy_is_opt_in() {
        assert!(!build(&["--token", TOKEN]).unwrap().trust_proxy);
        assert!(
            build(&["--token", TOKEN, "--trust-proxy"])
                .unwrap()
                .trust_proxy
        );
    }

    #[test]
    fn token_never_shows_up_in_debug_output() {
        let cfg = build(&["--token", TOKEN]).unwrap();
        let shown = format!("{cfg:?}");
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
        let parsed = parse(["--token".to_owned(), TOKEN.to_owned()]).unwrap();
        assert!(!format!("{parsed:?}").contains(TOKEN));
    }

    #[test]
    fn explicit_tmux_is_remembered() {
        let cfg = build(&["--token", TOKEN, "--tmux", "/usr/bin/tmux"]).unwrap();
        assert!(cfg.tmux_explicit);
        assert_eq!(cfg.tmux.as_deref(), Some("/usr/bin/tmux"));
    }
}
