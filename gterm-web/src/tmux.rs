//! 与 tmux 的约定：会话名规则、接入参数、会话列表解析。
//!
//! 多端共享靠的就是 tmux：会话常驻在服务器上，每个连上来的终端（gterm 的 SSH 标签、
//! 手机浏览器、SSH 客户端）都只是它的一个客户端。

use serde::Serialize;

pub const MAX_SESSION_NAME: usize = 32;

/// tmux 自己拒绝带 `.` 和 `:` 的会话名；这里更严格，只放行字母、数字、下划线、连字符，
/// 并且不允许以 `-` 开头（会被 tmux 当成选项）。
pub fn valid_session_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SESSION_NAME
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 接入（不存在就创建）会话：`tmux -u new-session -A -s <name>`
///
/// `-u` 强制按 UTF-8 处理，服务器 locale 不是 UTF-8 时中文也不会错位。
pub fn attach_args(session: &str) -> [&str; 5] {
    ["-u", "new-session", "-A", "-s", session]
}

const LIST_FORMAT: &str = "#{session_name}\t#{session_windows}\t#{session_attached}";

/// 列出会话：`tmux list-sessions -F "<名称>\t<窗口数>\t<在线客户端数>"`
pub fn list_args() -> [&'static str; 3] {
    ["list-sessions", "-F", LIST_FORMAT]
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionInfo {
    pub name: String,
    pub windows: u32,
    pub attached: u32,
}

pub fn parse_sessions(output: &str) -> Vec<SessionInfo> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let name = fields.next()?.trim();
            if !valid_session_name(name) {
                return None;
            }
            let count =
                |field: Option<&str>| field.and_then(|v| v.trim().parse().ok()).unwrap_or(0);
            Some(SessionInfo {
                name: name.to_owned(),
                windows: count(fields.next()),
                attached: count(fields.next()),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_names_only() {
        for name in [
            "main",
            "work",
            "dev_1",
            "a-b",
            "0",
            &"x".repeat(MAX_SESSION_NAME),
        ] {
            assert!(valid_session_name(name), "{name:?}");
        }
        for name in [
            "",
            "-x",
            "a.b",
            "a:b",
            "a b",
            "a/b",
            "名字",
            "a\n",
            &"x".repeat(MAX_SESSION_NAME + 1),
        ] {
            assert!(!valid_session_name(name), "{name:?}");
        }
    }

    #[test]
    fn attach_args_force_utf8_and_attach_or_create() {
        assert_eq!(
            attach_args("main"),
            ["-u", "new-session", "-A", "-s", "main"]
        );
    }

    #[test]
    fn parses_the_session_list() {
        let sessions = parse_sessions("main\t2\t1\nwork\t1\t0\n");
        assert_eq!(
            sessions,
            vec![
                SessionInfo {
                    name: "main".into(),
                    windows: 2,
                    attached: 1
                },
                SessionInfo {
                    name: "work".into(),
                    windows: 1,
                    attached: 0
                },
            ]
        );
    }

    #[test]
    fn parsing_tolerates_noise() {
        assert!(parse_sessions("").is_empty());
        assert!(parse_sessions("no server running on /tmp/tmux-1000/default\n").is_empty());
        // 字段缺失时按 0 处理；名字不合法的行直接丢掉
        assert_eq!(
            parse_sessions("main\n"),
            vec![SessionInfo {
                name: "main".into(),
                windows: 0,
                attached: 0
            }]
        );
        assert!(parse_sessions("bad.name\t1\t0\n").is_empty());
    }
}
