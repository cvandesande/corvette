//! One camera's open review item: activity within the cutoff extends it, an alert upgrade happens at most once and never back, and split and sweep closes land at last activity plus the cutoff, decided without `SQLite`.

use crate::index::{ALERT_EVENT_CUTOFF_MS, DETECTION_EVENT_CUTOFF_MS};

pub const SEVERITY_ALERT: &str = "alert";
pub const SEVERITY_DETECTION: &str = "detection";

#[derive(Debug)]
pub struct OpenReview {
    pub id: i64,
    pub severity: String,
    pub last_activity_ts: i64,
}

#[derive(Debug)]
pub enum AggregationAction {
    Extend { upgrade_to_alert: bool },
    CloseThenOpen { closed_end_ts: i64 },
}

#[must_use]
pub const fn severity_for(is_alert: bool) -> &'static str {
    if is_alert {
        SEVERITY_ALERT
    } else {
        SEVERITY_DETECTION
    }
}

/// The camera's review cutoffs in milliseconds, one per severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewCutoffs {
    pub alert_ms: i64,
    pub detection_ms: i64,
}

impl ReviewCutoffs {
    pub const DEFAULT: Self = Self {
        alert_ms: ALERT_EVENT_CUTOFF_MS,
        detection_ms: DETECTION_EVENT_CUTOFF_MS,
    };

    #[must_use]
    pub fn for_severity(self, severity: &str) -> i64 {
        if severity == SEVERITY_ALERT {
            self.alert_ms
        } else {
            self.detection_ms
        }
    }
}

#[must_use]
pub fn on_open(
    open: &OpenReview,
    activity_ts: i64,
    is_alert: bool,
    cutoffs: ReviewCutoffs,
) -> AggregationAction {
    let cutoff = cutoffs.for_severity(&open.severity);
    // A stored row can name any i64 instant; a saturated gap always reads as past the cutoff.
    if activity_ts.saturating_sub(open.last_activity_ts) > cutoff {
        AggregationAction::CloseThenOpen {
            closed_end_ts: open.last_activity_ts.saturating_add(cutoff),
        }
    } else {
        AggregationAction::Extend {
            upgrade_to_alert: is_alert && open.severity != SEVERITY_ALERT,
        }
    }
}

#[must_use]
pub fn sweep_close_ts(open: &OpenReview, now_ms: i64, cutoffs: ReviewCutoffs) -> Option<i64> {
    let cutoff = cutoffs.for_severity(&open.severity);
    (now_ms.saturating_sub(open.last_activity_ts) > cutoff)
        .then(|| open.last_activity_ts.saturating_add(cutoff))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extreme_stored_instants_close_and_sweep_without_overflow() {
        let cutoffs = ReviewCutoffs::DEFAULT;
        let oldest = OpenReview {
            id: 1,
            severity: SEVERITY_DETECTION.to_owned(),
            last_activity_ts: i64::MIN,
        };
        match on_open(&oldest, i64::MAX, false, cutoffs) {
            AggregationAction::CloseThenOpen { closed_end_ts } => assert_eq!(
                Some(closed_end_ts),
                i64::MIN.checked_add(cutoffs.detection_ms)
            ),
            AggregationAction::Extend { .. } => {
                panic!("a saturated gap must read as past the cutoff")
            }
        }
        let newest = OpenReview {
            id: 2,
            severity: SEVERITY_ALERT.to_owned(),
            last_activity_ts: i64::MAX,
        };
        assert_eq!(sweep_close_ts(&newest, i64::MIN, cutoffs), None);
    }
}
