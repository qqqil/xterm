//! 配置与持久化。
//!
//! 兼容现有 Electron 版 xterm 的数据文件：
//! Electron 用 `app.getPath('userData')/connections.json`，Linux 上是
//! `~/.config/xterm/connections.json`，字段名是 camelCase（`authType` / `keyPath`）。
//! gterm 首次启动时若无自己的配置文件，会从那里导入。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

fn default_port() -> u16 {
    22
}

fn default_auth_type() -> String {
    "password".to_owned()
}

/// 一条 SSH 连接配置（与 Electron 版字段一一对应）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    #[serde(default = "default_auth_type")]
    pub auth_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_path: Option<String>,
}

impl Connection {
    pub fn new(name: impl Into<String>, host: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            id: now_id(),
            name: name.into(),
            host: host.into(),
            port: 22,
            user: user.into(),
            auth_type: default_auth_type(),
            key_path: None,
        }
    }

    /// 目标串，用于展示与 ssh 参数
    pub fn target(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    /// 用密钥认证时的密钥路径（去掉 `~` 展开）
    pub fn expanded_key_path(&self) -> Option<String> {
        self.key_path.as_ref().map(|p| expand_tilde(p))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("请输入连接名称".into());
        }
        if self.host.trim().is_empty() {
            return Err("请输入主机地址".into());
        }
        if self.host.contains(char::is_whitespace) {
            return Err("主机地址不能包含空格".into());
        }
        if self.port == 0 {
            return Err("端口必须是 1 到 65535".into());
        }
        if self.user.trim().is_empty() {
            return Err("请输入用户名".into());
        }
        if self.user.contains(char::is_whitespace) {
            return Err("用户名不能包含空格".into());
        }
        if self.auth_type == "key"
            && self
                .key_path
                .as_ref()
                .map(|p| p.trim().is_empty())
                .unwrap_or(true)
        {
            return Err("请输入密钥文件路径".into());
        }
        Ok(())
    }
}

/// 应用设置
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub font_size: f32,
    pub scrollback: usize,
    pub theme: String,
    pub shell: Option<String>,
    /// 自定义等宽字体文件（留空则用内置候选列表）
    pub font_path: Option<String>,
    pub auto_copy_on_select: bool,
    pub right_click_paste: bool,
    pub cursor_blink: bool,
    pub notify_command: bool,
    pub notify_min_duration: usize,
    /// 允许终端里的程序通过 OSC 52 写入剪贴板
    pub osc52_write: bool,
    /// 允许终端里的程序通过 OSC 52 读取剪贴板
    pub osc52_read: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            font_size: 16.0,
            scrollback: 10_000,
            theme: "gterm-dark".to_owned(),
            shell: None,
            font_path: None,
            auto_copy_on_select: true,
            right_click_paste: true,
            cursor_blink: true,
            notify_command: true,
            notify_min_duration: 3,
            osc52_write: true,
            osc52_read: false,
        }
    }
}

pub const FONT_MIN: f32 = 8.0;
pub const FONT_MAX: f32 = 40.0;

impl Settings {
    pub fn set_font_size(&mut self, size: f32) {
        self.font_size = size.clamp(FONT_MIN, FONT_MAX);
    }

    pub fn zoom(&mut self, delta: f32) {
        self.set_font_size(self.font_size + delta);
    }
}

/// `$XDG_CONFIG_HOME/gterm` 或 `~/.config/gterm`
pub fn config_dir() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("gterm")
}

/// Electron 版 xterm 的连接文件位置（用于一次性导入）
pub fn legacy_connections_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("xterm").join("connections.json")
}

pub fn connections_path() -> PathBuf {
    config_dir().join("connections.json")
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn load_connections() -> Vec<Connection> {
    let path = connections_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        match serde_json::from_str::<Vec<Connection>>(&text) {
            Ok(list) => return list,
            Err(e) => {
                // 自己的文件坏了：留底，不再导入旧版，免得下次保存把原文件覆盖掉
                eprintln!("[config] {} 解析失败: {e}", path.display());
                if let Some(backup) = quarantine(&path) {
                    eprintln!("[config] 原文件已改名留底: {}", backup.display());
                }
                return Vec::new();
            }
        }
    }

    // 首次运行：从 Electron 版导入
    let legacy = legacy_connections_path();
    if let Ok(text) = std::fs::read_to_string(&legacy) {
        if let Ok(list) = serde_json::from_str::<Vec<Connection>>(&text) {
            eprintln!(
                "[config] 从 {} 导入 {} 条连接",
                legacy.display(),
                list.len()
            );
            let _ = save_connections(&list);
            return list;
        }
    }
    Vec::new()
}

pub fn save_connections(list: &[Connection]) -> Result<(), String> {
    let path = connections_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    write_atomic(&path, &text).map_err(|e| format!("写入 {} 失败: {e}", path.display()))
}

/// 先写临时文件再改名：中途崩溃或磁盘满不会损坏原文件
pub(crate) fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// 解析失败的文件改名留底，免得下次保存把用户原文件覆盖掉
pub(crate) fn quarantine(path: &Path) -> Option<PathBuf> {
    let backup = path.with_extension("json.invalid");
    std::fs::rename(path, &backup).ok().map(|()| backup)
}

pub fn load_settings() -> Settings {
    let path = settings_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            eprintln!("[config] {} 解析失败: {e}", path.display());
            if let Some(backup) = quarantine(&path) {
                eprintln!("[config] 原文件已改名留底: {}", backup.display());
            }
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

pub fn save_settings(settings: &Settings) -> Result<(), String> {
    let path = settings_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    }
    let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    write_atomic(&path, &text).map_err(|e| format!("写入 {} 失败: {e}", path.display()))
}

pub fn now_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{ns}-{seq}")
}

pub fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned();
        }
    }
    path.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_defaults_allow_write_and_deny_read() {
        let s = Settings::default();
        assert!(s.osc52_write);
        assert!(!s.osc52_read);
        let from_old: Settings = serde_json::from_str("{}").unwrap();
        assert!(from_old.osc52_write);
        assert!(!from_old.osc52_read);
    }

    #[test]
    fn write_atomic_replaces_content_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("gterm-cfg-{}-0", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        write_atomic(&path, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        write_atomic(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("settings.json")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quarantine_moves_a_corrupt_file_aside() {
        let dir = std::env::temp_dir().join(format!("gterm-cfg-{}-1", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("connections.json");
        std::fs::write(&path, "not json").unwrap();
        let backup = quarantine(&path).expect("应改名留底");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "not json");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connection_roundtrip_uses_camel_case_like_electron() {
        let raw = r#"[
            {
              "id": "1731000000000",
              "name": "测试机",
              "host": "10.0.0.5",
              "port": 2222,
              "user": "andy",
              "authType": "key",
              "keyPath": "~/.ssh/id_ed25519"
            }
        ]"#;
        let list: Vec<Connection> = serde_json::from_str(raw).expect("应能解析 Electron 的格式");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].auth_type, "key");
        assert_eq!(list[0].port, 2222);
        assert!(list[0].expanded_key_path().is_some());

        // 写回时字段名必须还是 camelCase，才能被 Electron 版读回
        let text = serde_json::to_string(&list).unwrap();
        assert!(text.contains("\"authType\""));
        assert!(text.contains("\"keyPath\""));
        assert!(!text.contains("auth_type"));
    }

    #[test]
    fn password_connection_omits_key_path() {
        let conn = Connection::new("本机", "127.0.0.1", "andy");
        let text = serde_json::to_string(&conn).unwrap();
        assert!(!text.contains("keyPath"));
        assert!(conn.validate().is_ok());
    }

    #[test]
    fn validation_rejects_bad_input() {
        let mut conn = Connection::new("", "host", "user");
        assert!(conn.validate().is_err());
        conn.name = "名字".into();
        conn.host = "has space".into();
        assert!(conn.validate().is_err());
        conn.host = "ok.example".into();
        conn.auth_type = "key".into();
        assert!(conn.validate().is_err()); // 缺 keyPath
        conn.key_path = Some("~/.ssh/id_rsa".into());
        assert!(conn.validate().is_ok());
    }

    #[test]
    fn font_size_is_clamped() {
        let mut s = Settings::default();
        s.set_font_size(1.0);
        assert_eq!(s.font_size, FONT_MIN);
        s.set_font_size(999.0);
        assert_eq!(s.font_size, FONT_MAX);
    }

    #[test]
    fn notify_settings_have_defaults_and_deserialize_when_missing() {
        let s = Settings::default();
        assert!(s.notify_command);
        assert_eq!(s.notify_min_duration, 3);
        assert!(s.auto_copy_on_select);
        let from_old: Settings = serde_json::from_str("{}").unwrap();
        assert!(from_old.notify_command);
        assert_eq!(from_old.notify_min_duration, 3);
        assert!(from_old.auto_copy_on_select);
        assert!(from_old.right_click_paste);
    }

    #[test]
    fn generated_ids_are_unique() {
        let ids: Vec<String> = (0..16).map(|_| now_id()).collect();
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }
}
