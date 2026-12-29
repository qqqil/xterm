//! 命令执行状态跟踪（OSC 133 shell 集成 + Linux 前台进程组兜底）与 shell 集成脚本生成。

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandStatus {
    Idle,
    Working,
    Done,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedCommand {
    pub command: String,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
}

struct ActiveCommand {
    pgid: i32,
    command: String,
    started_at: Instant,
}

pub struct CommandTrack {
    pub status: CommandStatus,
    pub exit_code: Option<i32>,
    pub seq: u64,
    active: Option<ActiveCommand>,
    uses_shell_integration: bool,
    osc_tail: Vec<u8>,
    finished: Vec<FinishedCommand>,
    shell_prompt_since: Option<Instant>,
}

impl Default for CommandTrack {
    fn default() -> Self {
        Self {
            status: CommandStatus::Idle,
            exit_code: None,
            seq: 0,
            active: None,
            uses_shell_integration: false,
            osc_tail: Vec::new(),
            finished: Vec::new(),
            shell_prompt_since: None,
        }
    }
}

static SEQ: AtomicU64 = AtomicU64::new(1);
static FINISHED: AtomicU64 = AtomicU64::new(0);

fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 命令状态每变一次加一：标签栏据此判断要不要重算摘要
pub fn current_seq() -> u64 {
    SEQ.load(Ordering::Relaxed)
}

/// 每有一条命令结束加一：通知逻辑据此判断有没有新东西要处理
pub fn finished_seq() -> u64 {
    FINISHED.load(Ordering::Relaxed)
}

impl CommandTrack {
    pub fn snapshot(&self) -> (CommandStatus, Option<i32>, u64) {
        (self.status, self.exit_code, self.seq)
    }

    pub fn take_finished(&mut self) -> Vec<FinishedCommand> {
        std::mem::take(&mut self.finished)
    }

    fn handle_osc133(&mut self, payload: &str) {
        let mut parts = payload.split(';');
        match parts.next() {
            Some("C") => {
                self.uses_shell_integration = true;
                self.shell_prompt_since = None;
                self.begin(None);
            }
            Some("D") => {
                self.uses_shell_integration = true;
                let code = parts
                    .next()
                    .filter(|s| !s.is_empty())
                    .and_then(|s| s.parse::<i32>().ok());
                self.complete(code);
            }
            _ => {}
        }
    }

    fn begin(&mut self, pgid: Option<i32>) {
        if let Some(active) = self.active.as_mut() {
            if active.command.is_empty() {
                if let Some(pgid) = pgid.filter(|p| *p > 0) {
                    active.pgid = pgid;
                    active.command = command_line_of(pgid);
                }
            }
            return;
        }

        let command = pgid
            .filter(|p| *p > 0)
            .map(command_line_of)
            .unwrap_or_default();
        self.active = Some(ActiveCommand {
            pgid: pgid.unwrap_or(0),
            command,
            started_at: Instant::now(),
        });
        self.status = CommandStatus::Working;
        self.exit_code = None;
        self.seq = next_seq();
    }

    fn complete(&mut self, exit_code: Option<i32>) {
        let Some(active) = self.active.take() else {
            return;
        };
        self.shell_prompt_since = None;
        let duration_ms = active.started_at.elapsed().as_millis() as u64;
        self.status = if exit_code.is_some_and(|c| c != 0) {
            CommandStatus::Error
        } else {
            CommandStatus::Done
        };
        self.exit_code = exit_code;
        self.seq = next_seq();
        self.finished.push(FinishedCommand {
            command: if active.command.trim().is_empty() {
                "当前命令".to_owned()
            } else {
                active.command
            },
            duration_ms,
            exit_code,
        });
        // 只保留最近 64 条：通知关掉时没人来取，也不能无限增长
        if self.finished.len() > 64 {
            self.finished.drain(..self.finished.len() - 64);
        }
        FINISHED.fetch_add(1, Ordering::Relaxed);
    }

    /// 返回命令状态是否变了（后台轮询线程据此决定要不要请求一帧）
    fn observe_foreground(&mut self, state: char, pgrp: i32, tpgid: i32) -> bool {
        let before = (self.status, self.seq);
        if state != 'Z' && tpgid > 0 && pgrp > 0 {
            if tpgid != pgrp {
                self.shell_prompt_since = None;
                self.begin(Some(tpgid));
            } else if self.active.is_none() {
                self.shell_prompt_since = None;
            } else if !self.uses_shell_integration {
                self.complete(None);
            } else {
                match self.shell_prompt_since {
                    None => self.shell_prompt_since = Some(Instant::now()),
                    Some(since) if since.elapsed().as_millis() >= 1500 => self.complete(None),
                    Some(_) => {}
                }
            }
        }
        (self.status, self.seq) != before
    }
}

/// 从 PTY 输出中提取并剥离 OSC 133（保留其它 OSC 如标题/cwd），返回给 rio-vt 的字节。
pub fn process_pty_output<'a>(data: &'a [u8], track: &Arc<Mutex<CommandTrack>>) -> Cow<'a, [u8]> {
    let mut guard = track.lock().unwrap_or_else(|e| e.into_inner());
    // 快速路径：没有挂起的 OSC 尾部、这一块也没有 OSC 起始符 → 原样透传，不分配不拷贝
    if guard.osc_tail.is_empty() && find_subslice(data, b"\x1b]").is_none() {
        return Cow::Borrowed(data);
    }
    let mut events = Vec::new();
    let cleaned = filter_osc133(data, &mut guard.osc_tail, &mut |payload| {
        events.push(payload.to_owned());
    });
    for payload in events {
        guard.handle_osc133(&payload);
    }
    Cow::Owned(cleaned)
}

pub fn take_osc_tail(track: &Arc<Mutex<CommandTrack>>) -> Vec<u8> {
    let mut guard = track.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut guard.osc_tail)
}

fn filter_osc133(data: &[u8], tail: &mut Vec<u8>, on_event: &mut dyn FnMut(&str)) -> Vec<u8> {
    let mut buf = std::mem::take(tail);
    buf.extend_from_slice(data);

    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        let Some(rel_start) = find_subslice(&buf[i..], b"\x1b]") else {
            out.extend_from_slice(&buf[i..]);
            break;
        };
        let start = i + rel_start;
        out.extend_from_slice(&buf[i..start]);
        let payload_start = start + 2;

        enum End {
            Terminated(usize, usize),
            Aborted(usize),
            Incomplete,
        }
        let mut found = End::Incomplete;
        let mut j = payload_start;
        while j < buf.len() {
            if buf[j] == 0x07 {
                found = End::Terminated(j, 1);
                break;
            }
            if buf[j] == 0x1b {
                if j + 1 >= buf.len() {
                    found = End::Incomplete;
                    break;
                }
                if buf[j + 1] == b'\\' {
                    found = End::Terminated(j, 2);
                    break;
                }
                if buf[j + 1] == b']' {
                    found = End::Aborted(j);
                    break;
                }
            }
            j += 1;
        }

        let (end, term_len) = match found {
            End::Terminated(end, term_len) => (end, term_len),
            End::Aborted(next_start) => {
                i = next_start;
                continue;
            }
            End::Incomplete => {
                if buf.len() - start <= 4096 {
                    tail.extend_from_slice(&buf[start..]);
                } else {
                    out.extend_from_slice(&buf[start..]);
                }
                return out;
            }
        };

        let payload = &buf[payload_start..end];
        if payload.starts_with(b"133;") {
            on_event(&String::from_utf8_lossy(&payload[4..]));
        } else {
            out.extend_from_slice(&buf[start..end + term_len]);
        }
        i = end + term_len;
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn command_line_of(pgid: i32) -> String {
    let read_cmd = |suffix: &str| -> Option<String> {
        let raw = std::fs::read(format!("/proc/{pgid}/{suffix}")).ok()?;
        let text = if suffix == "cmdline" {
            raw.split(|b| *b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| String::from_utf8_lossy(part).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            String::from_utf8_lossy(&raw).trim().to_owned()
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut result: String = trimmed.chars().take(160).collect();
        if trimmed.chars().count() > 160 {
            result.push_str("...");
        }
        Some(result)
    };
    read_cmd("cmdline")
        .or_else(|| read_cmd("comm"))
        .unwrap_or_default()
}

/// 读一次 `/proc/<pid>/stat`，更新前台进程组带来的命令状态变化；返回状态是否变了
#[cfg(target_os = "linux")]
pub fn poll_foreground(shell_pid: u32, track: &Arc<Mutex<CommandTrack>>) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{shell_pid}/stat")) else {
        return false;
    };
    let Some(close_paren) = stat.rfind(')') else {
        return false;
    };
    let fields: Vec<&str> = stat[close_paren + 1..].split_whitespace().collect();
    if fields.len() < 6 {
        return false;
    }
    let state = fields[0].chars().next().unwrap_or('S');
    let (Ok(pgrp), Ok(tpgid)) = (fields[2].parse::<i32>(), fields[5].parse::<i32>()) else {
        return false;
    };

    let mut guard = track.lock().unwrap_or_else(|e| e.into_inner());
    guard.observe_foreground(state, pgrp, tpgid)
}

#[cfg(not(target_os = "linux"))]
pub fn poll_foreground(_shell_pid: u32, _track: &Arc<Mutex<CommandTrack>>) -> bool {
    false
}

pub struct ShellIntegration {
    pub bash_rc_path: PathBuf,
    pub zsh_dir: PathBuf,
}

pub fn shell_integration_for(shell_name: &str) -> Option<ShellIntegration> {
    if shell_name != "bash" && shell_name != "zsh" {
        return None;
    }
    prepare_shell_integration().ok()
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        if existing == content {
            return Ok(());
        }
    }
    std::fs::write(path, content)
}

fn prepare_shell_integration() -> std::io::Result<ShellIntegration> {
    let base = crate::config::config_dir().join("shell-integration");
    let zsh_dir = base.join("zsh");
    std::fs::create_dir_all(&zsh_dir)?;

    let bash_rc_path = base.join("bashrc");
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
    let orig_zdot = std::env::var("ZDOTDIR").unwrap_or_else(|_| home.clone());

    let bashrc = format!(
        "if [ -r {} ]; then source {}; fi\n\
         __xterm_precmd() {{\n\
           local __xterm_ec=$?\n\
           printf '\\033]133;D;%s\\007' \"$__xterm_ec\"\n\
         }}\n\
         PROMPT_COMMAND=(__xterm_precmd ${{PROMPT_COMMAND[@]+\"${{PROMPT_COMMAND[@]}}\"}})\n\
         PS0=$'\\033]133;C\\007'\"$PS0\"\n",
        shell_quote(&format!("{home}/.bashrc")),
        shell_quote(&format!("{home}/.bashrc")),
    );
    write_if_changed(&bash_rc_path, &bashrc)?;

    let zdot_source = |name: &str| -> String {
        let p = shell_quote(&format!("{orig_zdot}/{name}"));
        format!("[[ -r {p} ]] && source {p}")
    };
    write_if_changed(
        &zsh_dir.join(".zshenv"),
        &format!("{}\n", zdot_source(".zshenv")),
    )?;
    write_if_changed(
        &zsh_dir.join(".zprofile"),
        &format!("{}\n", zdot_source(".zprofile")),
    )?;
    write_if_changed(
        &zsh_dir.join(".zlogin"),
        &format!(
            "{}\nZDOTDIR={}\n",
            zdot_source(".zlogin"),
            shell_quote(&orig_zdot)
        ),
    )?;
    write_if_changed(
        &zsh_dir.join(".zshrc"),
        &format!(
            "{}\n\
             __xterm_precmd() {{ local __ec=$?; printf '\\e]133;D;%s\\a' \"$__ec\"; }}\n\
             __xterm_preexec() {{ printf '\\e]133;C\\a'; }}\n\
             typeset -ga precmd_functions preexec_functions\n\
             precmd_functions=(__xterm_precmd $precmd_functions)\n\
             preexec_functions+=(__xterm_preexec)\n\
             [[ -o login ]] || ZDOTDIR={}\n",
            zdot_source(".zshrc"),
            shell_quote(&orig_zdot),
        ),
    )?;

    Ok(ShellIntegration {
        bash_rc_path,
        zsh_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Arc<Mutex<CommandTrack>> {
        Arc::new(Mutex::new(CommandTrack::default()))
    }

    fn feed(track: &Arc<Mutex<CommandTrack>>, chunks: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&process_pty_output(chunk, track));
        }
        out
    }

    #[test]
    fn plain_output_is_passed_through_without_copying() {
        let t = track();
        assert!(matches!(
            process_pty_output(b"plain output\r\n", &t),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn finished_seq_advances_with_every_finished_command() {
        let before = finished_seq();
        let mut t = CommandTrack::default();
        t.handle_osc133("C");
        t.handle_osc133("D;0");
        assert!(finished_seq() > before);
    }

    #[test]
    fn osc133_is_stripped_and_other_osc_preserved() {
        let t = track();
        let out = feed(
            &t,
            &[b"hello \x1b]0;title\x07\x1b]133;C\x07world\x1b]133;D;1\x1b\\!"],
        );
        assert_eq!(out, b"hello \x1b]0;title\x07world!");
        let (status, code, _) = t.lock().unwrap().snapshot();
        assert_eq!(status, CommandStatus::Error);
        assert_eq!(code, Some(1));
    }

    #[test]
    fn split_sequences_across_reads_are_reassembled() {
        let t = track();
        let first = feed(&t, &[b"ok\x1b]13"]);
        assert_eq!(first, b"ok");
        let second = feed(&t, &[b"3;C\x07\x1b]", b"133;D;0\x07done"]);
        assert_eq!(second, b"done");
        let (status, code, _) = t.lock().unwrap().snapshot();
        assert_eq!(status, CommandStatus::Done);
        assert_eq!(code, Some(0));

        // 未闭合的旧 OSC 被新 OSC 起始符打断时，不吞掉后面的序列
        let third = feed(&t, &[b"\x1b]133;C", b"\x1b]133;D;2\x07ok"]);
        assert_eq!(third, b"ok");
    }

    #[test]
    fn working_done_and_error_transitions_produce_finished_events() {
        let mut t = CommandTrack::default();
        t.handle_osc133("C");
        assert_eq!(t.status, CommandStatus::Working);
        t.complete(Some(0));
        assert_eq!(t.status, CommandStatus::Done);
        t.handle_osc133("C");
        t.handle_osc133("D;130");
        assert_eq!(t.status, CommandStatus::Error);
        assert_eq!(t.exit_code, Some(130));

        let finished = t.take_finished();
        assert_eq!(finished.len(), 2);
        assert_eq!(finished[1].exit_code, Some(130));
        assert!(t.take_finished().is_empty());
        // 空命令（如初始提示符 D;0）不产生结束事件
        t.handle_osc133("D;0");
        assert!(t.take_finished().is_empty());
    }

    #[test]
    fn observe_foreground_reports_whether_status_changed() {
        let mut t = CommandTrack::default();
        assert!(t.observe_foreground('S', 100, 200));
        assert!(!t.observe_foreground('S', 100, 200));
        assert!(t.observe_foreground('S', 100, 100));
        assert!(!t.observe_foreground('S', 100, 100));
        assert!(!t.observe_foreground('Z', 100, 100));
    }

    #[test]
    fn foreground_polling_fallback_without_shell_integration() {
        let mut t = CommandTrack::default();
        t.observe_foreground('S', 100, 200);
        assert_eq!(t.status, CommandStatus::Working);
        t.observe_foreground('S', 100, 100);
        assert_eq!(t.status, CommandStatus::Done);
        assert_eq!(t.take_finished().len(), 1);
    }

    #[test]
    fn seq_orders_multiple_panes_for_tab_aggregation() {
        let mut t = CommandTrack::default();
        let s0 = t.seq;
        t.handle_osc133("C");
        let s1 = t.seq;
        t.handle_osc133("D;0");
        let s2 = t.seq;
        assert!(s2 > s1 && s1 > s0);
    }

    #[test]
    fn shell_integration_files_reference_original_home_not_temp_zdot() {
        let home = std::env::var("HOME").unwrap();
        let integration = prepare_shell_integration().unwrap();
        let zshrc = std::fs::read_to_string(integration.zsh_dir.join(".zshrc")).unwrap();
        assert!(zshrc.contains(&shell_quote(&format!("{home}/.zshrc"))));
        assert!(zshrc.contains(&format!("ZDOTDIR={}", shell_quote(&home))));
        assert!(zshrc.contains("preexec_functions"));
        let bashrc = std::fs::read_to_string(integration.bash_rc_path).unwrap();
        assert!(bashrc.contains("PROMPT_COMMAND=(__xterm_precmd"));
        assert!(bashrc.contains("PS0="));
    }
}
