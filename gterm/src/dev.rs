//! 开发/验证辅助：自动探测与压力测试。
//!
//! 只有设置 `GTERM_PROBE=1` 或 `GTERM_FLOOD=N` 时才参与，正常使用完全不走这里。
//! 用途是在没有人工交互的机器上验证「shell → PTY → rio-vt → cpui」这条链路。

use std::time::{Duration, Instant};

use cpui::Ui;

use crate::config::Connection;
use crate::session::Session;

/// 自动跑一遍的探测命令：颜色、中文宽字符、PTY 尺寸
const PROBE: &str = concat!(
    "printf '\\033[31mRED\\033[0m 中文宽度测试 abc\\n'; ",
    "printf '\\033[44;37m bg \\033[0m \\033[1;33mbold-yellow\\033[0m ",
    "\\033[4munderline\\033[0m \\033[7minverse\\033[0m\\n'; ",
    "printf 'PTY size: '; stty size; ",
    "printf '中文输入测试: '\n"
);

pub struct DevHarness {
    probe: bool,
    frames: u64,
    probe_sent: bool,
    last_report: Instant,
    flood: Option<usize>,
    flood_started_at: Option<Instant>,
}

impl DevHarness {
    pub fn new(probe: bool) -> Self {
        let flood = std::env::var("GTERM_FLOOD")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0);
        Self {
            probe,
            frames: 0,
            probe_sent: false,
            last_report: Instant::now(),
            flood,
            flood_started_at: None,
        }
    }

    pub fn from_env() -> Self {
        let probe = std::env::var("GTERM_PROBE")
            .map(|v| v == "1")
            .unwrap_or(false)
            || std::env::var("GTERM_FLOOD").is_ok();
        Self::new(probe)
    }

    pub fn enabled(&self) -> bool {
        self.probe || self.flood.is_some()
    }

    pub fn on_frame(&mut self, ui: &mut Ui<'_>, sessions: &mut [Session]) {
        if !self.enabled() {
            return;
        }
        self.frames += 1;
        // 开发模式需要持续驱动帧（探测/压测/统计）
        ui.request_repaint_after(Duration::from_millis(16));

        if self.probe && !self.probe_sent && self.frames >= 20 {
            self.probe_sent = true;
            for session in sessions.iter_mut() {
                session.write(PROBE.as_bytes());
            }
            eprintln!("[gterm] 会话数: {}", sessions.len());
            for session in sessions.iter() {
                let (osc_title, cwd) =
                    session.with_term(|term| (term.title.clone(), term.current_directory.clone()));
                eprintln!(
                    "[gterm]   id={} kind={:?} running={} 标签={:?} OSC标题={:?} cwd={:?}",
                    session.id,
                    session.kind,
                    session.is_running(),
                    session.title(),
                    osc_title,
                    cwd
                );
            }
        }

        if let Some(lines) = self.flood {
            if self.probe_sent && self.flood_started_at.is_none() {
                self.flood_started_at = Some(Instant::now());
                if let Some(session) = sessions.first_mut() {
                    let command = format!(
                        "seq 1 {lines} | awk '{{printf \"\\033[32mline %06d\\033[0m 中文测试 abc def ghi\\n\", $1}}'\n"
                    );
                    session.write(command.as_bytes());
                    eprintln!("[gterm] 压力测试: 灌入 {lines} 行带色输出");
                }
            }
        }

        if self.last_report.elapsed() >= Duration::from_secs(2) {
            self.last_report = Instant::now();
            let rx: u64 = sessions
                .iter()
                .map(|s| s.counters.rx.load(std::sync::atomic::Ordering::Relaxed))
                .sum();
            let since_flood = self
                .flood_started_at
                .map(|t| format!("{:.2}s", t.elapsed().as_secs_f64()))
                .unwrap_or_else(|| "-".to_owned());
            eprintln!(
                "[gterm] frames={} paints={} PTY 收到 {rx} B | flood {since_flood}",
                self.frames,
                crate::view::paint_count()
            );
        }
    }
}

/// 连接列表为空时的示例数据（仅内存，不写盘），让探测界面能反映真实布局
pub fn demo_connections() -> Vec<Connection> {
    let mut production = Connection::new("生产机", "10.0.0.21", "deploy");
    production.port = 2222;
    production.auth_type = "key".to_owned();
    production.key_path = Some("~/.ssh/id_ed25519".to_owned());

    let mut staging = Connection::new("测试机", "192.168.1.30", "andy");
    staging.auth_type = "password".to_owned();

    vec![production, staging]
}
