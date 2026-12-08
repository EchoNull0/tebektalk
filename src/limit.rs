//! Failed sign-in limits, per client address and per account name, and a
//! rate limits on WebRTC signals and typing notes per person.
//!
//! The address limit is the tight one (password guessing from one place).
//! The name limit is looser: it slows guessing spread across many addresses,
//! but stays high enough that a stranger cannot easily lock someone out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const WINDOW: Duration = Duration::from_secs(15 * 60);
pub const IP_FAILURES: u32 = 10;
pub const NAME_FAILURES: u32 = 30;
const MAX_ENTRIES: usize = 100_000;

#[derive(Default)]
pub struct Limiter {
    entries: Mutex<HashMap<String, (u32, Instant)>>,
}

/// IPv6 clients usually control a whole /64, so it counts as one address.
pub fn ip_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

fn limit_for(key: &str) -> u32 {
    if key.starts_with("ip:") {
        IP_FAILURES
    } else {
        NAME_FAILURES
    }
}

impl Limiter {
    /// Like `blocked`, with one limit for all the keys.
    pub fn blocked_after(&self, keys: &[String], limit: u32) -> Option<u64> {
        self.blocked_with(keys, |_| limit)
    }

    /// Seconds to wait if any key is over its limit.
    pub fn blocked(&self, keys: &[String]) -> Option<u64> {
        self.blocked_with(keys, limit_for)
    }

    fn blocked_with(&self, keys: &[String], limit: impl Fn(&str) -> u32) -> Option<u64> {
        let now = Instant::now();
        let m = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        keys.iter()
            .filter_map(|k| {
                let (n, start) = m.get(k)?;
                let left = WINDOW.checked_sub(now.duration_since(*start))?;
                (*n >= limit(k)).then(|| left.as_secs().max(1))
            })
            .max()
    }

    pub fn failed(&self, keys: &[String]) {
        let now = Instant::now();
        let mut m = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= MAX_ENTRIES {
            m.retain(|_, (_, start)| now.duration_since(*start) < WINDOW);
        }
        for k in keys {
            let e = m.entry(k.clone()).or_insert((0, now));
            if now.duration_since(e.1) >= WINDOW {
                *e = (0, now);
            }
            e.0 += 1;
        }
    }

    /// A correct password clears the account's count (not the address's:
    /// an attacker with one real account must not reset their guessing budget).
    pub fn succeeded(&self, key: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(key);
    }
}

/// Connection signals a person may send at once (a group call's start:
/// three peers, each an offer or answer and a few dozen candidates).
pub const SIGNAL_BURST: f64 = 200.0;
/// Signals per second regained after a burst.
pub const SIGNAL_RATE: f64 = 20.0;

/// WebRTC signals per person (token bucket). Signals are cheap to accept but
/// each is passed on to every open stream of the target, so one session
/// must not be able to flood another person's chat with them.
#[derive(Default)]
pub struct SignalLimiter {
    buckets: Mutex<HashMap<i64, (f64, Instant)>>,
}

impl SignalLimiter {
    /// Takes one signal from `user`'s bucket; `Err(seconds)` to wait if empty.
    pub fn take(&self, user: i64) -> Result<(), u64> {
        self.take_at(user, Instant::now())
    }

    fn take_at(&self, user: i64, now: Instant) -> Result<(), u64> {
        let mut m = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= MAX_ENTRIES {
            // Full buckets carry no state worth keeping.
            m.retain(|_, (t, at)| refill(*t, *at, now) < SIGNAL_BURST);
        }
        let (tokens, at) = m.entry(user).or_insert((SIGNAL_BURST, now));
        let t = refill(*tokens, *at, now);
        *at = now;
        if t >= 1.0 {
            *tokens = t - 1.0;
            Ok(())
        } else {
            *tokens = t;
            Err(((1.0 - t) / SIGNAL_RATE).ceil().max(1.0) as u64)
        }
    }
}

/// Typing notes closer together than this, per person and chat, are dropped.
pub const TYPING_EVERY: Duration = Duration::from_secs(2);

/// "… is typing" notes (src/api.rs). Each goes to every open stream of every
/// member of the chat, so one person gets at most one per chat per
/// TYPING_EVERY; the rest are accepted and dropped, as the next one would
/// say the same.
#[derive(Default)]
pub struct TypingLimiter {
    last: Mutex<HashMap<(i64, i64), Instant>>,
}

impl TypingLimiter {
    /// Whether a note from `user` in `channel` goes out now.
    pub fn allow(&self, user: i64, channel: i64) -> bool {
        self.allow_at(user, channel, Instant::now())
    }

    fn allow_at(&self, user: i64, channel: i64, now: Instant) -> bool {
        let mut m = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= MAX_ENTRIES {
            m.retain(|_, at| now.saturating_duration_since(*at) < TYPING_EVERY);
        }
        match m.get(&(user, channel)) {
            Some(at) if now.saturating_duration_since(*at) < TYPING_EVERY => false,
            _ => {
                m.insert((user, channel), now);
                true
            }
        }
    }
}

fn refill(tokens: f64, at: Instant, now: Instant) -> f64 {
    (tokens + now.saturating_duration_since(at).as_secs_f64() * SIGNAL_RATE).min(SIGNAL_BURST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_burst_then_refill_per_person() {
        let l = SignalLimiter::default();
        let t0 = Instant::now();
        for _ in 0..SIGNAL_BURST as usize {
            assert!(l.take_at(1, t0).is_ok());
        }
        assert_eq!(l.take_at(1, t0), Err(1));
        // someone else is not affected
        assert!(l.take_at(2, t0).is_ok());
        // a second later, SIGNAL_RATE more
        let t1 = t0 + Duration::from_secs(1);
        for _ in 0..SIGNAL_RATE as usize {
            assert!(l.take_at(1, t1).is_ok());
        }
        assert!(l.take_at(1, t1).is_err());
        // waiting long enough fills the bucket, but not beyond the burst
        let t2 = t1 + Duration::from_secs(3600);
        for _ in 0..SIGNAL_BURST as usize {
            assert!(l.take_at(1, t2).is_ok());
        }
        assert!(l.take_at(1, t2).is_err());
    }

    #[test]
    fn typing_once_per_chat_per_interval() {
        let l = TypingLimiter::default();
        let t0 = Instant::now();
        assert!(l.allow_at(1, 10, t0));
        assert!(!l.allow_at(1, 10, t0 + TYPING_EVERY / 2));
        // another chat, another person: their own
        assert!(l.allow_at(1, 11, t0));
        assert!(l.allow_at(2, 10, t0));
        // a dropped note does not push the next one back
        assert!(l.allow_at(1, 10, t0 + TYPING_EVERY));
        assert!(!l.allow_at(1, 10, t0 + TYPING_EVERY + TYPING_EVERY / 2));
    }

    #[test]
    fn address_limit_then_block() {
        let l = Limiter::default();
        let keys = ["ip:1.2.3.4".to_string(), "name:ana".to_string()];
        for _ in 0..IP_FAILURES {
            assert!(l.blocked(&keys).is_none());
            l.failed(&keys);
        }
        assert!(l.blocked(&keys).is_some());
        // another address, same name: not yet at the name limit
        assert!(
            l.blocked(&["ip:5.6.7.8".into(), "name:ana".into()])
                .is_none()
        );
        // success clears the name, not the address
        l.succeeded("name:ana");
        assert!(l.blocked(&keys).is_some());
    }

    #[test]
    fn ipv6_counts_per_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        assert_eq!(ip_key(a), ip_key(b));
        let m: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        assert_eq!(ip_key(m), "10.0.0.1");
    }
}
