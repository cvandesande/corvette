//! The login failure window: when an address has failed the password check too often.

use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard, PoisonError};

const WINDOW_SECONDS: u64 = 60;
const MAX_FAILURES: u32 = 5;
const MAX_KEYS: usize = 10_000;

pub const DEFAULT_PROXY_DEPTH: usize = 1;

pub const PROXY_DEPTH_ENV: &str = "CORVETTE_AUTH_PROXY_DEPTH";

const MAX_PROXY_DEPTH: usize = 16;

/// # Errors
/// Names the variable and the accepted range, echoing only the offending text length-limited.
pub fn proxy_depth_from_setting(value: Option<&str>) -> Result<usize, String> {
    let Some(text) = value else {
        return Ok(DEFAULT_PROXY_DEPTH);
    };
    text.parse::<usize>()
        .ok()
        .filter(|depth| (1..=MAX_PROXY_DEPTH).contains(depth))
        .ok_or_else(|| {
            let shown: String = text.chars().take(32).collect();
            format!("{PROXY_DEPTH_ENV}={shown:?} is not an integer from 1 to {MAX_PROXY_DEPTH}")
        })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ClientKey {
    Address(IpAddr),
    Shared,
}

/// Bucket a request lands in.
///
/// All values form one comma-separated list in wire order; the key is the entry counted
/// `proxy_depth` from the right, trimmed and canonicalised to an address; invalid or
/// missing entries share one bucket.
pub fn client_key(forwarded_for: &[&str], proxy_depth: usize) -> ClientKey {
    let entries: Vec<&str> = forwarded_for
        .iter()
        .flat_map(|value| value.split(','))
        .collect();
    let Some(entry) = proxy_depth
        .checked_sub(1)
        .and_then(|skip| entries.iter().rev().nth(skip))
    else {
        return ClientKey::Shared;
    };
    entry
        .trim()
        .parse::<IpAddr>()
        .map_or(ClientKey::Shared, ClientKey::Address)
}

/// Fixed-window failure counts, in memory behind one mutex; the table is lost on restart.
pub struct RateLimiter {
    windows: Mutex<HashMap<ClientKey, Window>>,
}

struct Window {
    failures: u32,
    started_at: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Reservation {
    window_started_at: u64,
}

impl RateLimiter {
    #[must_use = "a RateLimiter only counts once attempts are reserved and refunded"]
    pub fn new() -> Self {
        Self {
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Checks and counts one attempt by `key` at `now` (epoch seconds) as one step: while
    /// the window holds fewer than the failure maximum it counts, and `None` refuses it.
    pub fn reserve(&self, key: &ClientKey, now: u64) -> Option<Reservation> {
        let mut windows = self.locked();
        Self::evict_expired(&mut windows, now);
        match windows.get_mut(key) {
            Some(window) if window.failures >= MAX_FAILURES => None,
            Some(window) => {
                window.failures = window.failures.saturating_add(1);
                Some(Reservation {
                    window_started_at: window.started_at,
                })
            }
            None => {
                Self::count_or_insert(&mut windows, key, now);
                Some(Reservation {
                    window_started_at: now,
                })
            }
        }
    }

    /// Returns a reservation's count once its attempt succeeded, only in its own live window, never below zero.
    pub fn refund(&self, key: &ClientKey, reservation: Reservation) {
        if let Some(window) = self.locked().get_mut(key)
            && window.started_at == reservation.window_started_at
        {
            window.failures = window.failures.saturating_sub(1);
        }
    }

    pub fn record_failure(&self, key: &ClientKey, now: u64) {
        let mut windows = self.locked();
        Self::evict_expired(&mut windows, now);
        match windows.get_mut(key) {
            Some(window) => window.failures = window.failures.saturating_add(1),
            None => Self::count_or_insert(&mut windows, key, now),
        }
    }

    fn count_or_insert(windows: &mut HashMap<ClientKey, Window>, key: &ClientKey, now: u64) {
        windows.insert(
            *key,
            Window {
                failures: 1,
                started_at: now,
            },
        );
        if windows.len() > MAX_KEYS {
            let oldest = windows
                .iter()
                .min_by_key(|(_, window)| window.started_at)
                .map(|(key, _)| *key);
            if let Some(oldest) = oldest {
                windows.remove(&oldest);
            }
        }
    }

    fn locked(&self) -> MutexGuard<'_, HashMap<ClientKey, Window>> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn evict_expired(windows: &mut HashMap<ClientKey, Window>, now: u64) {
        windows.retain(|_, window| now.saturating_sub(window.started_at) < WINDOW_SECONDS);
    }
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for RateLimiter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RateLimiter")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const PROXY_DEPTH: usize = DEFAULT_PROXY_DEPTH;

    fn address(a: u8, b: u8, c: u8, d: u8) -> ClientKey {
        ClientKey::Address(IpAddr::V4(Ipv4Addr::new(a, b, c, d)))
    }

    #[test]
    fn login_rate_limited_per_ip() {
        let limiter = RateLimiter::new();
        let first = address(192, 0, 2, 7);
        let second = address(198, 51, 100, 8);
        for _ in 0..5 {
            assert!(limiter.reserve(&first, 1000).is_some());
        }
        assert!(limiter.reserve(&first, 1000).is_none());
        assert!(limiter.reserve(&second, 1000).is_some());
    }

    #[test]
    fn fifth_failure_still_allows_the_attempt_and_the_sixth_is_blocked() {
        let limiter = RateLimiter::new();
        let key = address(192, 0, 2, 9);
        for attempt in 1..=5 {
            assert!(
                limiter.reserve(&key, 500).is_some(),
                "attempt {attempt} is inside the allowance"
            );
        }
        assert!(limiter.reserve(&key, 500).is_none());
    }

    #[test]
    fn a_success_between_failures_does_not_reset_the_count() {
        let limiter = RateLimiter::new();
        let key = address(192, 0, 2, 11);
        for _ in 0..3 {
            limiter.reserve(&key, 2000).expect("reserved");
        }
        let success = limiter.reserve(&key, 2010).expect("reserved");
        limiter.refund(&key, success);
        limiter.reserve(&key, 2020).expect("reserved");
        limiter.reserve(&key, 2030).expect("reserved");
        assert!(limiter.reserve(&key, 2040).is_none());
    }

    #[test]
    fn a_refunded_attempt_leaves_its_slot_for_the_next_failure() {
        let limiter = RateLimiter::new();
        let key = address(192, 0, 2, 22);
        for _ in 0..4 {
            assert!(limiter.reserve(&key, 0).is_some());
        }
        let success = limiter.reserve(&key, 0).expect("counted");
        limiter.refund(&key, success);
        assert!(limiter.reserve(&key, 10).is_some());
        assert!(
            limiter.reserve(&key, 10).is_none(),
            "the maximum counts five unrefunded attempts"
        );
    }

    #[test]
    fn a_refund_never_touches_a_later_window() {
        let limiter = RateLimiter::new();
        let key = address(192, 0, 2, 21);
        let early = limiter.reserve(&key, 0).expect("first attempt counted");
        assert_eq!(early.window_started_at, 0);
        for _ in 0..5 {
            limiter.reserve(&key, 60).expect("new window attempt");
        }
        assert!(limiter.reserve(&key, 60).is_none());
        limiter.refund(&key, early);
        assert!(
            limiter.reserve(&key, 119).is_none(),
            "a refund from an expired window must not reopen a full window"
        );
    }

    #[test]
    fn a_new_window_opens_exactly_sixty_seconds_after_the_first_failure() {
        let limiter = RateLimiter::new();
        let key = address(192, 0, 2, 12);
        for _ in 0..5 {
            assert!(limiter.reserve(&key, 0).is_some());
        }
        assert!(limiter.reserve(&key, 0).is_none());
        assert!(limiter.reserve(&key, 59).is_none());
        assert!(limiter.reserve(&key, 60).is_some());
        for _ in 1..5 {
            assert!(limiter.reserve(&key, 60).is_some());
        }
        assert!(limiter.reserve(&key, 119).is_none());
        assert!(limiter.reserve(&key, 180).is_some());
        let late = address(198, 51, 100, 13);
        for _ in 0..4 {
            assert!(limiter.reserve(&late, 0).is_some());
        }
        assert!(limiter.reserve(&late, 30).is_some());
        assert!(limiter.reserve(&late, 59).is_none());
        assert!(limiter.reserve(&late, 60).is_some());
    }

    #[test]
    fn no_xff_uses_one_shared_bucket() {
        assert_eq!(client_key(&[], PROXY_DEPTH), ClientKey::Shared);
        assert_eq!(client_key(&["", "  "], PROXY_DEPTH), ClientKey::Shared);
        let limiter = RateLimiter::new();
        for _ in 0..5 {
            limiter.reserve(&ClientKey::Shared, 0).expect("reserved");
        }
        assert!(limiter.reserve(&client_key(&[], PROXY_DEPTH), 0).is_none());
    }

    #[test]
    fn client_key_refuses_zero_depth_huge_depth_and_blank_entries() {
        assert_eq!(client_key(&["203.0.113.9"], 0), ClientKey::Shared);
        assert_eq!(client_key(&["203.0.113.9"], usize::MAX), ClientKey::Shared);
        assert_eq!(client_key(&[" , "], 1), ClientKey::Shared);
        assert_eq!(client_key(&[], usize::MAX), ClientKey::Shared);
    }

    #[test]
    fn xff_client_authored_entries_cannot_move_the_key() {
        let first = client_key(&["198.51.100.5, 192.0.2.44"], PROXY_DEPTH);
        let second = client_key(&["203.0.113.9, 192.0.2.44"], PROXY_DEPTH);
        let alone = client_key(&["192.0.2.44"], PROXY_DEPTH);
        assert_eq!(first, second);
        assert_eq!(first, alone);
        assert_ne!(first, client_key(&["203.0.113.9"], PROXY_DEPTH));
    }

    #[test]
    fn multiple_xff_lines_read_as_one_list() {
        assert_eq!(
            client_key(&["192.0.2.5", "198.51.100.6, 203.0.113.8"], PROXY_DEPTH),
            address(203, 0, 113, 8)
        );
        assert_eq!(
            client_key(&["192.0.2.5, 198.51.100.6", "203.0.113.8"], 2),
            address(198, 51, 100, 6)
        );
    }

    #[test]
    fn proxy_depth_two_reads_the_second_entry_from_the_right() {
        let values = ["192.0.2.1", "198.51.100.2, 203.0.113.3"];
        assert_eq!(client_key(&values, 2), address(198, 51, 100, 2));
        assert_eq!(client_key(&["203.0.113.3"], 2), ClientKey::Shared);
        assert_eq!(client_key(&["203.0.113.3"], 0), ClientKey::Shared);
    }

    #[test]
    fn invalid_or_empty_entries_fall_to_the_shared_bucket() {
        for value in [
            "",
            "   ",
            "junk",
            "999.1.2.3",
            "1.2.3.4/24",
            "1.2.3.4:80",
            "1.2.3.4,",
            "١٢٣",
        ] {
            assert_eq!(
                client_key(&[value], PROXY_DEPTH),
                ClientKey::Shared,
                "{value:?} must not become a key"
            );
        }
        assert_eq!(
            client_key(&["192.0.2.9, junk"], PROXY_DEPTH),
            ClientKey::Shared
        );
        assert_eq!(
            client_key(&["junk, 192.0.2.9"], PROXY_DEPTH),
            address(192, 0, 2, 9)
        );
        assert_eq!(client_key(&["junk", "192.0.2.9"], 2), ClientKey::Shared);
    }

    #[test]
    fn ipv6_spellings_of_one_address_share_one_key() {
        let loopback = client_key(&["::1"], PROXY_DEPTH);
        assert_eq!(loopback, client_key(&["0:0:0:0:0:0:0:1"], PROXY_DEPTH));
        assert_eq!(loopback, client_key(&[" 0000:0:0:0:0:0:0:1 "], PROXY_DEPTH));
        assert_eq!(
            client_key(&["::ffff:1.2.3.4"], PROXY_DEPTH),
            client_key(&["::ffff:0102:0304"], PROXY_DEPTH)
        );
        assert_eq!(
            client_key(&["2001:db8::4"], PROXY_DEPTH),
            ClientKey::Address("2001:db8::4".parse().unwrap())
        );
    }

    #[test]
    fn a_blocked_key_survives_a_flood_of_fewer_than_the_cap_distinct_keys() {
        let limiter = RateLimiter::new();
        let victim = address(192, 0, 2, 1);
        for _ in 0..5 {
            limiter.record_failure(&victim, 0);
        }
        for offset in 0..MAX_KEYS - 1 {
            let flood = 0x0a00_0001_u32 + u32::try_from(offset).unwrap();
            limiter.record_failure(&ClientKey::Address(Ipv4Addr::from(flood).into()), 10);
        }
        assert!(limiter.reserve(&victim, 30).is_none());
    }

    #[test]
    fn over_cap_insert_evicts_the_entry_with_the_earliest_window() {
        let limiter = RateLimiter::new();
        let victim = address(192, 0, 2, 1);
        for _ in 0..5 {
            limiter.record_failure(&victim, 0);
        }
        for offset in 0..MAX_KEYS {
            let flood = 0x0a00_0001_u32 + u32::try_from(offset).unwrap();
            limiter.record_failure(&ClientKey::Address(Ipv4Addr::from(flood).into()), 10);
        }
        assert!(limiter.reserve(&victim, 30).is_some());
    }

    #[test]
    fn client_key_never_panics_on_malformed_header_text() {
        let huge = "x".repeat(200_000);
        let messy = "1.2.3.4\x00 9";
        for value in [
            "",
            ",",
            ",,,",
            "\u{7f}",
            "🦀",
            huge.as_str(),
            messy,
            "x".repeat(50).as_str(),
        ] {
            for depth in [0usize, 1, 2, usize::MAX] {
                let _ = client_key(&[value], depth);
            }
        }
        assert_eq!(client_key(&[huge.as_str()], 0), ClientKey::Shared);
        assert_eq!(
            client_key(&[huge.as_str(), " 1.2.3.4 "], 1),
            address(1, 2, 3, 4)
        );
    }

    #[test]
    fn proxy_depth_setting_accepts_one_to_sixteen_and_names_the_rule_otherwise() {
        assert_eq!(
            proxy_depth_from_setting(None).expect("unset"),
            DEFAULT_PROXY_DEPTH
        );
        for good in ["1", "2", "16"] {
            assert_eq!(
                proxy_depth_from_setting(Some(good)).expect(good),
                good.parse::<usize>().expect("digits")
            );
        }
        for bad in ["", "0", "-1", "17", " 2", "2 ", "two", "٢"] {
            let reason = proxy_depth_from_setting(Some(bad)).expect_err("refused");
            assert!(reason.contains(PROXY_DEPTH_ENV), "{bad}: {reason}");
            assert!(reason.contains("1 to 16"), "{bad}: {reason}");
        }
        let long = proxy_depth_from_setting(Some(&"9".repeat(200))).expect_err("refused");
        let echoed = long.split('"').nth(1).expect("echoed text");
        assert!(echoed.chars().count() <= 32, "echo is length-limited");
    }
}
