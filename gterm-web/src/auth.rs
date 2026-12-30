//! 令牌比较与失败限流。

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 恒定时间比较：不因为「前几个字节对了」而提前返回，避免时序侧信道。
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
/// 记录的上限：到点先清过期项，还超就淘汰最旧的，避免被伪造来源地址撑爆内存
const MAX_TRACKED: usize = 4096;

struct Entry {
    failures: u32,
    since: Instant,
}

/// 按来源地址统计鉴权失败：窗口内失败达到上限就拒绝，直到窗口过去。
pub struct RateLimiter {
    max_failures: u32,
    window: Duration,
    entries: Mutex<HashMap<String, Entry>>,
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

    /// 判断「这个来源还能不能试」并记账，在一次加锁里完成。
    ///
    /// - 令牌正确：清掉这个来源的失败记录，放行；
    /// - 令牌错误：记一次失败，这次仍然返回 true（调用方回 401）；
    /// - 这个来源已经在封禁期内：返回 false（调用方回 429），不管令牌对不对。
    pub fn authorize(&self, ip: IpAddr, ok: bool) -> bool {
        self.authorize_at(ip, ok, Instant::now())
    }

    pub fn authorize_at(&self, ip: IpAddr, ok: bool, now: Instant) -> bool {
        let key = limiter_key(ip);
        let mut entries = self.lock();
        let blocked = entries.get(&key).is_some_and(|entry| {
            now.duration_since(entry.since) < self.window && entry.failures >= self.max_failures
        });
        if blocked {
            return false;
        }
        if ok {
            entries.remove(&key);
            return true;
        }
        match entries.get_mut(&key) {
            Some(entry) if now.duration_since(entry.since) < self.window => {
                entry.failures = entry.failures.saturating_add(1);
            }
            _ => {
                entries.insert(
                    key,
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
                // 淘汰最旧的一半。整体清空会把正在封禁的来源也一起放掉，不能那么做。
                let mut ages: Vec<(String, Instant)> = entries
                    .iter()
                    .map(|(key, entry)| (key.clone(), entry.since))
                    .collect();
                ages.sort_by_key(|(_, since)| *since);
                for (key, _) in ages.into_iter().take(entries.len() - MAX_TRACKED / 2) {
                    entries.remove(&key);
                }
            }
        }
        true
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 限流键：IPv4 按地址；IPv6 按 /64 聚合——同一个 /64 里换地址太容易，按单地址算等于不限。
pub fn limiter_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let segments = v6.segments();
                format!(
                    "{:x}-{:x}-{:x}-{:x}",
                    segments[0], segments[1], segments[2], segments[3]
                )
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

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
        let limiter = RateLimiter::new(3, MINUTE);
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let t0 = Instant::now();

        // 前三次错误都被记账并放行（调用方回 401）
        assert!(limiter.authorize_at(ip, false, t0));
        assert!(limiter.authorize_at(ip, false, t0 + Duration::from_secs(1)));
        assert!(limiter.authorize_at(ip, false, t0 + Duration::from_secs(2)));
        // 记满之后，即使拿着正确的令牌也要等窗口过去
        assert!(!limiter.authorize_at(ip, true, t0 + Duration::from_secs(3)));
        assert!(limiter.authorize_at(ip, true, t0 + Duration::from_secs(62)));
    }

    #[test]
    fn limiter_is_per_address_and_resets_on_success() {
        let limiter = RateLimiter::new(2, MINUTE);
        let a: IpAddr = "198.51.100.1".parse().unwrap();
        let b: IpAddr = "198.51.100.2".parse().unwrap();
        let t0 = Instant::now();

        assert!(limiter.authorize_at(a, false, t0));
        assert!(limiter.authorize_at(a, false, t0));
        assert!(!limiter.authorize_at(a, true, t0));
        assert!(limiter.authorize_at(b, true, t0));

        // 窗口过去后，一次成功就把记录清掉，之后又可以重新计数
        assert!(limiter.authorize_at(a, true, t0 + Duration::from_secs(61)));
        assert!(limiter.authorize_at(a, false, t0 + Duration::from_secs(62)));
        assert!(limiter.authorize_at(a, true, t0 + Duration::from_secs(63)));
        assert!(limiter.authorize_at(a, false, t0 + Duration::from_secs(64)));
        assert!(limiter.authorize_at(a, true, t0 + Duration::from_secs(65)));
    }

    #[test]
    fn failures_outside_the_window_start_over() {
        let limiter = RateLimiter::new(2, Duration::from_secs(10));
        let ip: IpAddr = "198.51.100.9".parse().unwrap();
        let t0 = Instant::now();
        assert!(limiter.authorize_at(ip, false, t0));
        // 第二次失败已经过了窗口：重新计数，而不是封禁
        assert!(limiter.authorize_at(ip, false, t0 + Duration::from_secs(20)));
        assert!(limiter.authorize_at(ip, false, t0 + Duration::from_secs(21)));
        assert!(!limiter.authorize_at(ip, false, t0 + Duration::from_secs(22)));
    }

    #[test]
    fn ipv6_is_limited_per_64_and_mapped_v4_per_address() {
        let a: IpAddr = "2001:db8:abcd:12::1".parse().unwrap();
        let b: IpAddr = "2001:db8:abcd:12:ffff:ffff:ffff:ffff".parse().unwrap();
        let c: IpAddr = "2001:db8:abcd:13::1".parse().unwrap();
        assert_eq!(limiter_key(a), limiter_key(b));
        assert_ne!(limiter_key(a), limiter_key(c));
        assert_eq!(
            limiter_key("::ffff:198.51.100.7".parse().unwrap()),
            limiter_key("198.51.100.7".parse().unwrap())
        );

        let limiter = RateLimiter::new(1, MINUTE);
        let t0 = Instant::now();
        assert!(limiter.authorize_at(a, false, t0));
        // 同一个 /64 里换个地址照样被拒
        assert!(!limiter.authorize_at(b, true, t0));
    }

    #[test]
    fn table_stays_bounded_and_keeps_recent_bans() {
        let limiter = RateLimiter::new(1, Duration::from_secs(3600));
        let t0 = Instant::now();
        let address = |i: u32| IpAddr::from([10, (i >> 16) as u8, (i >> 8) as u8, i as u8]);
        let last = (MAX_TRACKED + 99) as u32;
        for i in 0..=last {
            assert!(limiter.authorize_at(address(i), false, t0));
        }
        assert!(limiter.lock().len() <= MAX_TRACKED);
        // 最后写入的那个来源仍在封禁期：淘汰的是最旧的，不是新近的
        assert!(!limiter.authorize_at(address(last), true, t0));
    }
}
