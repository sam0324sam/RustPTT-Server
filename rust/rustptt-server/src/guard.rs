//! Abuse-limit primitives: per-IP failed-auth throttle/ban, per-IP pre-auth connection
//! limiter and a log rate gate. Pure data structures; callers hold them behind their own locks.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Max IP keys tracked by the failed-auth throttle; the oldest is evicted beyond this.
pub const AUTH_THROTTLE_MAX_IPS: usize = 4096;

/// Groups clients: IPv4 as is, IPv4-mapped IPv6 as IPv4, other IPv6 by its /64.
pub fn ip_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let mut o = v6.octets();
                o[8..].fill(0);
                IpAddr::V6(Ipv6Addr::from(o))
            }
        },
    }
}

struct Entry {
    first_failure: Instant,
    failures: u32,
    banned_until: Option<Instant>,
    last_seen: Instant,
}

pub struct AuthThrottle {
    limit: u32,
    window: Duration,
    ban: Duration,
    cap: usize,
    map: HashMap<IpAddr, Entry>,
}

impl AuthThrottle {
    pub fn new(limit: u32, window: Duration, ban: Duration, cap: usize) -> Self {
        Self { limit, window, ban, cap, map: HashMap::new() }
    }

    pub fn is_banned(&mut self, key: IpAddr, now: Instant) -> bool {
        matches!(self.map.get(&key).and_then(|e| e.banned_until), Some(until) if now < until)
    }

    /// Records a failed authentication; true when this failure starts a ban.
    pub fn record_failure(&mut self, key: IpAddr, now: Instant) -> bool {
        if !self.map.contains_key(&key) && self.map.len() >= self.cap {
            self.make_room(now);
        }
        let e = self.map.entry(key).or_insert(Entry {
            first_failure: now,
            failures: 0,
            banned_until: None,
            last_seen: now,
        });
        e.last_seen = now;
        if now.saturating_duration_since(e.first_failure) > self.window {
            e.first_failure = now;
            e.failures = 0;
        }
        e.failures += 1;
        if e.failures >= self.limit && !matches!(e.banned_until, Some(u) if now < u) {
            e.banned_until = Some(now + self.ban);
            e.failures = 0;
            e.first_failure = now;
            return true;
        }
        false
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    fn make_room(&mut self, now: Instant) {
        let window = self.window;
        self.map.retain(|_, e| {
            now.saturating_duration_since(e.first_failure) <= window
                || matches!(e.banned_until, Some(u) if now < u)
        });
        while self.map.len() >= self.cap {
            let oldest = self.map.iter().min_by_key(|(_, e)| e.last_seen).map(|(k, _)| *k);
            match oldest {
                Some(k) => {
                    self.map.remove(&k);
                }
                None => break,
            }
        }
    }
}

/// Limits concurrent connections per IP key that are not yet authenticated. Its lock ignores
/// poison: a guard may be dropped while `world` is held, and must never poison it.
pub struct PreAuthLimiter {
    per_ip: usize,
    counts: Mutex<HashMap<IpAddr, usize>>,
}

impl PreAuthLimiter {
    pub fn new(per_ip: usize) -> Arc<Self> {
        Arc::new(Self { per_ip, counts: Mutex::new(HashMap::new()) })
    }

    pub fn try_acquire(self: &Arc<Self>, key: IpAddr) -> Option<PreAuthGuard> {
        let mut m = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let cur = m.get(&key).copied().unwrap_or(0);
        if cur >= self.per_ip {
            return None;
        }
        m.insert(key, cur + 1);
        Some(PreAuthGuard { limiter: self.clone(), key })
    }

    pub fn count(&self, key: IpAddr) -> usize {
        self.counts.lock().unwrap_or_else(PoisonError::into_inner).get(&key).copied().unwrap_or(0)
    }
}

pub struct PreAuthGuard {
    limiter: Arc<PreAuthLimiter>,
    key: IpAddr,
}

impl Drop for PreAuthGuard {
    fn drop(&mut self) {
        let mut m = self.limiter.counts.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(c) = m.get_mut(&self.key) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                m.remove(&self.key);
            }
        }
    }
}

/// Allows one log line per interval and counts the lines suppressed in between.
#[derive(Default)]
pub struct LogGate {
    last: Option<Instant>,
    suppressed: u32,
}

impl LogGate {
    /// `Some(suppressed_since_last)` when a line may be logged now.
    pub fn allow(&mut self, now: Instant, every: Duration) -> Option<u32> {
        match self.last {
            Some(t) if now.saturating_duration_since(t) < every => {
                self.suppressed = self.suppressed.saturating_add(1);
                None
            }
            _ => {
                self.last = Some(now);
                Some(std::mem::take(&mut self.suppressed))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn ban_starts_on_tenth_failure_within_window() {
        let (ip, t0) = ("192.0.2.1".parse().unwrap(), Instant::now());
        let mut t = AuthThrottle::new(10, s(600), s(300), 4096);
        for i in 0..9 {
            assert!(!t.record_failure(ip, t0 + s(i)));
        }
        assert!(!t.is_banned(ip, t0 + s(9)));
        assert!(t.record_failure(ip, t0 + s(9)));
        assert!(t.is_banned(ip, t0 + s(10)));
        assert!(!t.is_banned(ip, t0 + s(9 + 301)));
    }

    #[test]
    fn failures_outside_the_window_do_not_accumulate() {
        let (ip, t0) = ("192.0.2.1".parse().unwrap(), Instant::now());
        let mut t = AuthThrottle::new(10, s(600), s(300), 4096);
        for i in 0..9 {
            assert!(!t.record_failure(ip, t0 + s(i)));
        }
        assert!(!t.record_failure(ip, t0 + s(601 + 9)));
        assert!(!t.is_banned(ip, t0 + s(601 + 10)));
        for i in 1..9 {
            assert!(!t.record_failure(ip, t0 + s(610 + i)));
        }
        assert!(t.record_failure(ip, t0 + s(620)));
    }

    #[test]
    fn throttle_map_is_bounded_and_evicts_the_oldest() {
        let t0 = Instant::now();
        let mut t = AuthThrottle::new(10, s(600), s(300), AUTH_THROTTLE_MAX_IPS);
        let ip = |n: u32| IpAddr::from([10, (n >> 16) as u8, (n >> 8) as u8, n as u8]);
        for n in 0..=4096u32 {
            t.record_failure(ip(n), t0 + Duration::from_millis(n as u64));
        }
        assert_eq!(t.len(), AUTH_THROTTLE_MAX_IPS);
        // the first IP was evicted, so its count restarted: 9 more failures stay below the limit
        let late = t0 + s(10);
        for _ in 0..9 {
            assert!(!t.record_failure(ip(0), late));
        }
    }

    #[test]
    fn ip_key_groups_ipv6_by_slash64_and_unmaps_ipv4() {
        assert_eq!(ip_key("2001:db8::1".parse().unwrap()), ip_key("2001:db8::ffff".parse().unwrap()));
        assert_ne!(ip_key("2001:db8::1".parse().unwrap()), ip_key("2001:db8:0:1::1".parse().unwrap()));
        assert_eq!(
            ip_key("::ffff:192.0.2.1".parse().unwrap()),
            "192.0.2.1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn preauth_limiter_caps_per_ip_and_releases_on_drop() {
        let l = PreAuthLimiter::new(8);
        let a: IpAddr = "192.0.2.1".parse().unwrap();
        let b: IpAddr = "192.0.2.2".parse().unwrap();
        let mut gs: Vec<_> = (0..8).map(|_| l.try_acquire(a).unwrap()).collect();
        assert!(l.try_acquire(a).is_none());
        assert!(l.try_acquire(b).is_some());
        gs.pop();
        let g = l.try_acquire(a);
        assert!(g.is_some());
        assert!(l.try_acquire(a).is_none());
        drop(g);
        drop(gs);
        assert_eq!(l.count(a), 0);
        assert_eq!(l.count(b), 0);
    }

    #[test]
    fn log_gate_allows_one_per_interval_and_counts_suppressed() {
        let (mut g, t0, every) = (LogGate::default(), Instant::now(), s(60));
        assert_eq!(g.allow(t0, every), Some(0));
        for n in 1..=3 {
            assert_eq!(g.allow(t0 + s(n), every), None);
        }
        assert_eq!(g.allow(t0 + s(61), every), Some(3));
    }
}
