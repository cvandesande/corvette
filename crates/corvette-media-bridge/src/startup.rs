//! Startup phase lines: one end line per slow step, and one progress line at a time while it runs.

use crate::supervise::log_event;
use std::time::{Duration, Instant};

pub const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// Seconds left at the rate so far; `None` below five percent done or without a total.
#[must_use]
pub fn remaining_estimate_s(elapsed: Duration, done: u64, total: u64) -> Option<u64> {
    if done == 0 || done.saturating_mul(20) < total {
        return None;
    }
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let remaining_ms = elapsed_ms
        .saturating_mul(total.saturating_sub(done))
        .div_ceil(done);
    Some(remaining_ms.div_ceil(1_000))
}

/// One startup step around a step body; its end line carries the counts and the elapsed time.
#[derive(Debug)]
pub struct Step {
    unit: &'static str,
    phase: &'static str,
    started: Instant,
}

impl Step {
    #[must_use]
    pub fn begin(unit: &'static str, step: &'static str) -> Self {
        Self {
            unit,
            phase: step,
            started: Instant::now(),
        }
    }

    pub fn end(&self, counts: impl std::fmt::Display) {
        let counts = counts.to_string();
        let detail = if counts.is_empty() {
            format!("elapsed_ms={}", self.started.elapsed().as_millis())
        } else {
            format!("elapsed_ms={} {counts}", self.started.elapsed().as_millis())
        };
        log_event(self.unit, &format!("{}-end", self.phase), detail);
    }
}

/// Emits one progress line per injected interval while a pass counts files.
#[derive(Debug)]
pub struct PassProgress {
    unit: &'static str,
    event: &'static str,
    interval: Duration,
    started: Instant,
    next_line: Instant,
    done: u64,
}

impl PassProgress {
    #[must_use]
    pub fn new(unit: &'static str, event: &'static str, interval: Duration) -> Self {
        let now = Instant::now();
        Self {
            unit,
            event,
            interval,
            started: now,
            next_line: now.checked_add(interval).unwrap_or(now),
            done: 0,
        }
    }

    /// Restarts `done` at zero so the next phase reports against its own total; the interval clock keeps running.
    pub(crate) const fn start_phase(&mut self) {
        self.done = 0;
    }

    /// Counts one more file seen and logs at most one line per interval; `total` is the file count when known.
    pub fn tick(&mut self, total: Option<u64>) {
        self.tick_at(Instant::now(), total);
    }

    pub(crate) fn tick_at(&mut self, now: Instant, total: Option<u64>) {
        self.done = self.done.saturating_add(1);
        if now < self.next_line {
            return;
        }
        self.next_line = now.checked_add(self.interval).unwrap_or(now);
        let elapsed = now
            .checked_duration_since(self.started)
            .unwrap_or(Duration::ZERO);
        let counted = total.map_or_else(String::new, |total| {
            let estimate = remaining_estimate_s(elapsed, self.done, total);
            let estimate_part = estimate.map_or_else(String::new, |estimate| {
                format!(" remaining_estimate_s={estimate}")
            });
            format!(" total={total}{estimate_part}")
        });
        let detail = format!(
            "done={} elapsed_s={}{}",
            self.done,
            elapsed.as_secs(),
            counted
        );
        log_event(self.unit, self.event, &detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress_lines<'a>(captured: &'a [corvette_log::Triple], event: &str) -> Vec<&'a String> {
        captured
            .iter()
            .filter(|(_, _, sentence)| sentence.starts_with(&format!("probe: {event} done=")))
            .map(|(_, _, sentence)| sentence)
            .collect()
    }

    #[test]
    fn the_estimate_is_absent_below_five_percent_and_arithmetic_above() {
        let ten = Duration::from_secs(10);
        assert_eq!(remaining_estimate_s(ten, 4, 100), None);
        assert_eq!(remaining_estimate_s(ten, 5, 100), Some(190));
        assert_eq!(remaining_estimate_s(ten, 50, 100), Some(10));
        assert_eq!(remaining_estimate_s(ten, 100, 100), Some(0));
        assert_eq!(remaining_estimate_s(ten, 0, 10), None);
    }

    #[test]
    fn the_estimate_stops_at_zero_once_done_passes_total() {
        let ten = Duration::from_secs(10);
        assert_eq!(remaining_estimate_s(ten, 101, 100), Some(0));
        assert_eq!(remaining_estimate_s(ten, 119_981, 60_142), Some(0));
    }

    #[test]
    fn progress_lines_carry_counts_and_come_at_most_one_per_interval() {
        let ((), quiet) = crate::supervise::captured_during(|| {
            let mut capped = PassProgress::new(
                "probe",
                "startup-test-progress",
                Duration::from_secs(100_000),
            );
            for _ in 0..50 {
                capped.tick(None);
            }
        });
        assert!(
            progress_lines(&quiet, "startup-test-progress").is_empty(),
            "a huge injected interval must emit no progress line at all"
        );
        let ((), captured) = crate::supervise::captured_during(|| {
            let mut every = PassProgress::new("probe", "startup-test-progress", Duration::ZERO);
            for _ in 0..6 {
                every.tick(Some(100));
            }
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let lines = progress_lines(&captured, "startup-test-progress");
        assert_eq!(lines.len(), 6, "one line per zero-length interval");
        assert!(
            lines[0].contains("done=1 ") && lines[0].contains("total=100"),
            "{}",
            lines[0]
        );
        assert!(lines[3].contains("done=4 "), "{}", lines[3]);
        assert!(
            lines[..4]
                .iter()
                .all(|l| !l.contains("remaining_estimate_s=")),
            "nothing below five percent"
        );
        assert!(
            lines[4].contains("done=5 ") && lines[4].contains("remaining_estimate_s="),
            "{}",
            lines[4]
        );
    }

    #[test]
    fn a_middle_interval_logs_at_the_first_tick_at_or_after_each_boundary_and_never_between() {
        let ((), captured) = crate::supervise::captured_during(|| {
            let mut paced =
                PassProgress::new("probe", "startup-test-paced", Duration::from_secs(10));
            let base = paced.started;
            for secs in [0_u64, 3, 9, 10, 11, 19, 20, 21] {
                paced.tick_at(base + Duration::from_secs(secs), None);
            }
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let lines = progress_lines(&captured, "startup-test-paced");
        assert_eq!(
            lines.len(),
            2,
            "eight ticks across two boundaries log exactly twice"
        );
        assert!(lines[0].contains("done=4 elapsed_s=10"), "{}", lines[0]);
        assert!(lines[1].contains("done=7 elapsed_s=20"), "{}", lines[1]);
    }
}
