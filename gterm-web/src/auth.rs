//! 令牌比较与失败限流。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 恒定时间比较：不因为"前几个字节对了"而提前返回，避免时序侧信道。
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u64;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= u64::from(x ^ y);
    }
    diff == 0
}

const DEFAULT_MAX_FAILURES: u32 = 10;
const DEFAULT_WINDOW: Duration = Duration::from_secs(60);
/// 记录的上限：到点先清过期项，还超就整体清空，避免被伪造来源地址撑爆内存
const MAX_TRACKED: usize = 4096;

struct Entry {
    failures: u32,
    since: Instant,
}

/// 按来源地址统计鉴权失败：窗口内失败达到上限就拒绝，直到窗口过去。
pub struct RateLimiter {
    max_failures: u32,
    window: Duration,
    entries: Mutex<HashMap<IpAddr, Entry>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FAILURES, DEFAULT_WINDOW)
    }
}

impl RateLimiter {
    pub fn new(max_failures: u32, window: Duration) -> Self {
        Self {
            max_failures,
            window,
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn blocked(&self, ip: IpAddr) -> bool {
        self.blocked_at(ip, Instant::now())
    }

    pub fn blocked_at(&self, ip: IpAddr, now: Instant) -> bool {
        let entries = self.lock();
        entries.get(&ip).is_some_and(|entry| {
            now.duration_since(entry.since) < self.window && entry.failures >= self.max_failures
        })
    }

    pub fn record_failure(&self, ip: IpAddr) {
        self.record_failure_at(ip, Instant::now());
    }

    pub fn record_failure_at(&self, ip: IpAddr, now: Instant) {
        let mut entries = self.lock();
        match entries.get_mut(&ip) {
            Some(entry) if now.duration_since(entry.since) < self.window => {
                entry.failures = entry.failures.saturating_add(1)
            }
            _ => {
                entries.insert(
                    ip,
                    Entry {
                        failures: 1,
                        since: now,
                    },
                );
            }
        }
        if entries.len() > MAX_TRACKED {
            let window = self.window;
            entries.retain(|_, entry| now.duration_since(entry.since) < window);
            if entries.len() > MAX_TRACKED {
                entries.clear();
            }
        }
    }

    /// 鉴权成功后清掉这个地址的失败记录
    pub fn forget(&self, ip: IpAddr) {
        self.lock().remove(&ip);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_matches_normal_equality() {
        assert!(ct_eq("", ""));
        assert!(ct_eq("令牌", "令牌"));
        assert!(ct_eq("0123456789abcdef", "0123456789abcdef"));
        assert!(!ct_eq("0123456789abcdef", "0123456789abcdee"));
        assert!(!ct_eq("0123456789abcdef", "0123456789abcde"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(!ct_eq("abc", ""));
        assert!(!ct_eq("令牌", "令"));
    }

    #[test]
    fn limiter_blocks_after_max_failures_within_the_window() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let t0 = Instant::now();

        assert!(!limiter.blocked_at(ip, t0));
        limiter.record_failure_at(ip, t0);
        limiter.record_failure_at(ip, t0 + Duration::from_secs(1));
        assert!(!limiter.blocked_at(ip, t0 + Duration::from_secs(1)));
        limiter.record_failure_at(ip, t0 + Duration::from_secs(2));
        assert!(limiter.blocked_at(ip, t0 + Duration::from_secs(2)));
        // 窗口过去后重新放行
        assert!(!limiter.blocked_at(ip, t0 + Duration::from_secs(62)));
    }

    #[test]
    fn limiter_is_per_address_and_resets_on_success() {
        let limiter = RateLimiter::new(2, Duration::from_secs(60));
        let a: IpAddr = "198.51.100.1".parse().unwrap();
        let b: IpAddr = "198.51.100.2".parse().unwrap();
        limiter.record_failure(a);
        limiter.record_failure(a);
        assert!(limiter.blocked(a));
        assert!(!limiter.blocked(b));

        limiter.forget(a);
        assert!(!limiter.blocked(a));
    }

    #[test]
    fn failures_outside_the_window_start_over() {
        let limiter = RateLimiter::new(2, Duration::from_secs(10));
        let ip: IpAddr = "198.51.100.9".parse().unwrap();
        let t0 = Instant::now();
        limiter.record_failure_at(ip, t0);
        limiter.record_failure_at(ip, t0 + Duration::from_secs(20));
        assert!(!limiter.blocked_at(ip, t0 + Duration::from_secs(20)));
        limiter.record_failure_at(ip, t0 + Duration::from_secs(21));
        assert!(limiter.blocked_at(ip, t0 + Duration::from_secs(21)));
    }
}
