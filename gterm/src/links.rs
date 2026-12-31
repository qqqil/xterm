//! 终端里可点击的 URL 与路径：Ctrl+点击用浏览器 / 文件管理器打开。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Url(String),
    Dir(PathBuf),
}

/// 在可见行里找 `col` 所在的 URL 或路径，并解析成可打开的目标。
pub fn find_target(chars: &[char], col: usize, cwd: Option<&Path>) -> Option<Target> {
    if col >= chars.len() {
        return None;
    }
    find_url(chars, col).or_else(|| find_path(chars, col, cwd))
}

const URL_SCHEMES: [&str; 2] = ["https://", "http://"];

fn find_url(chars: &[char], col: usize) -> Option<Target> {
    // 从点击位置向两侧扩到空白，再在 token 里定位 URL scheme
    let mut start = col;
    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }
    let mut end = col;
    while end + 1 < chars.len() && !chars[end + 1].is_whitespace() {
        end += 1;
    }
    let token: String = chars[start..=end].iter().collect();
    for scheme in URL_SCHEMES {
        if let Some(offset) = token.find(scheme) {
            let url_start = start + token[..offset].chars().count();
            let mut url_end = end;
            while url_end > url_start
                && matches!(
                    chars[url_end],
                    '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '>' | '"' | '\''
                )
            {
                url_end -= 1;
            }
            if col >= url_start && col <= url_end && url_end > url_start {
                let url: String = chars[url_start..=url_end].iter().collect();
                return Some(Target::Url(url));
            }
        }
    }
    None
}

fn is_path_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';'
        )
}

fn find_path(chars: &[char], col: usize, cwd: Option<&Path>) -> Option<Target> {
    if is_path_delimiter(chars[col]) {
        return None;
    }
    let mut start = col;
    while start > 0 && !is_path_delimiter(chars[start - 1]) {
        start -= 1;
    }
    let mut end = col;
    while end + 1 < chars.len() && !is_path_delimiter(chars[end + 1]) {
        end += 1;
    }
    let mut token: String = chars[start..=end].iter().collect();
    // 编译器 / grep 输出常带 :行号[:列号] 或 #L123
    token = strip_location_suffix(&token);
    if token.is_empty() {
        return None;
    }
    if token.contains("://") || !looks_like_path(&token) {
        return None;
    }

    let expanded = expand_home(&token);
    let full = if expanded.is_absolute() {
        expanded
    } else {
        cwd?.join(expanded)
    };
    let meta = std::fs::metadata(&full).ok()?;
    if meta.is_dir() {
        Some(Target::Dir(full))
    } else {
        // 文件路径打开它所在的本地目录
        full.parent()
            .filter(|parent| parent.is_dir())
            .map(|parent| Target::Dir(parent.to_path_buf()))
    }
}

fn strip_location_suffix(mut token: &str) -> String {
    loop {
        if let Some((head, tail)) = token.rsplit_once(':') {
            if !tail.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit()) {
                token = head;
                continue;
            }
        }
        if let Some((head, tail)) = token.rsplit_once("#L") {
            if !tail.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit()) {
                token = head;
                continue;
            }
        }
        break;
    }
    token.to_owned()
}

fn looks_like_path(token: &str) -> bool {
    token.starts_with('/')
        || token.starts_with("~/")
        || token.starts_with("./")
        || token.starts_with("../")
        || token.contains('/')
}

fn expand_home(token: &str) -> PathBuf {
    if token == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = token.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(token)
}

/// 用桌面默认程序打开：URL 走浏览器，目录走文件管理器。不等待子进程退出。
pub fn open(target: &Target) {
    let arg = match target {
        Target::Url(url) => url.clone(),
        Target::Dir(dir) => dir.to_string_lossy().into_owned(),
    };
    let Ok(mut child) = Command::new("xdg-open")
        .arg(&arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    #[test]
    fn url_in_sentence_ignores_trailing_punctuation() {
        let line = chars("see (https://example.com/a?b=1). done");
        let col = line.iter().position(|&c| c == 'x').unwrap();
        assert_eq!(
            find_target(&line, col, None),
            Some(Target::Url("https://example.com/a?b=1".into()))
        );
    }

    #[test]
    fn click_outside_url_finds_nothing() {
        let line = chars("see https://example.com now");
        assert_eq!(find_target(&line, 1, None), None);
    }

    #[test]
    fn path_with_line_number_opens_parent_directory() {
        let dir = std::env::temp_dir().join(format!("gterm-links-{}", std::process::id()));
        let file = dir.join("demo.txt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, "x").unwrap();
        let text = format!("at {}/demo.txt:12:3 ok", dir.display());
        let line = chars(&text);
        let col = line.iter().position(|&c| c == 'd').unwrap();
        assert_eq!(
            find_target(&line, col, None),
            Some(Target::Dir(dir.clone()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_path_resolves_against_cwd() {
        let dir = std::env::temp_dir().join(format!("gterm-links-rel-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let line = chars("open sub/ now");
        let col = 7;
        assert_eq!(
            find_target(&line, col, Some(&dir)),
            Some(Target::Dir(dir.join("sub")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
