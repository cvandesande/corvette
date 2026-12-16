//! Per-camera covered time ranges proved by detection's `alive` lines, shared between the events consumer and the index writer thread; in-memory, rebuilt by each detection run.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

const ALIVE_STALL_MS: i64 = 3_000;

#[derive(Debug)]
struct CameraCoverage {
    intervals: Vec<(i64, i64)>,
    open: bool,
    anchor: i64,
    processed_through: Option<i64>,
}

impl Default for CameraCoverage {
    fn default() -> Self {
        Self {
            intervals: Vec::new(),
            open: false,
            anchor: i64::MIN,
            processed_through: None,
        }
    }
}

/// Cheap-to-clone handle over the covered intervals of every camera; every time is in the detection frame-time clock (Unix epoch milliseconds of the frame time the camera stamps at capture) that an `alive` line carries, the same clock an `alive` advance names its `through_ms` in.
#[derive(Clone, Debug)]
pub struct Coverage {
    cameras: Arc<Mutex<HashMap<String, CameraCoverage>>>,
}

impl Default for Coverage {
    fn default() -> Self {
        Self::new()
    }
}

impl Coverage {
    #[must_use]
    pub fn new() -> Self {
        Self {
            cameras: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Extend the camera's coverage through `through_ms`; a gap of more than [`ALIVE_STALL_MS`] past the current interval, or a loss seen since it, opens a new interval instead of bridging.
    pub fn advance(&self, camera: &str, through_ms: i64) {
        Self::apply_advance(
            &mut self.cameras.lock().unwrap_or_else(PoisonError::into_inner),
            camera,
            through_ms,
        );
    }

    fn apply_advance(cameras: &mut HashMap<String, CameraCoverage>, camera: &str, through_ms: i64) {
        let state = cameras.entry(camera.to_owned()).or_default();
        state.processed_through = Some(
            state
                .processed_through
                .map_or(through_ms, |seen| seen.max(through_ms)),
        );
        if through_ms <= state.anchor {
            return;
        }
        if state.open
            && let Some(last) = state.intervals.last_mut()
        {
            if through_ms <= last.1 {
                return;
            }
            if through_ms.saturating_sub(last.1) <= ALIVE_STALL_MS {
                last.1 = through_ms;
                return;
            }
        }
        state.intervals.push((through_ms, through_ms));
        state.open = true;
    }

    /// End the camera's current interval at `at_ms`; coverage resumes only with an advance past this time.
    pub fn mark_lost(&self, camera: &str, at_ms: i64) {
        Self::apply_loss(
            &mut self.cameras.lock().unwrap_or_else(PoisonError::into_inner),
            camera,
            at_ms,
        );
    }

    fn apply_loss(cameras: &mut HashMap<String, CameraCoverage>, camera: &str, at_ms: i64) {
        let state = cameras.entry(camera.to_owned()).or_default();
        state.anchor = state.anchor.max(at_ms);
        if state.open {
            if let Some(last) = state.intervals.last_mut() {
                last.1 = last.1.min(at_ms);
            }
            state.open = false;
        }
    }

    /// The highest time any [`Self::advance`] proved this camera processed through, or `None` before its first advance; a loss does not lower it.
    #[must_use]
    pub fn processed_through(&self, camera: &str) -> Option<i64> {
        self.cameras
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(camera)
            .and_then(|state| state.processed_through)
    }

    #[must_use]
    pub fn is_covered(&self, camera: &str, from_ms: i64, to_ms: i64) -> bool {
        to_ms > from_ms
            && self
                .cameras
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(camera)
                .is_some_and(|state| {
                    state
                        .intervals
                        .iter()
                        .any(|(start, end)| *start <= from_ms && to_ms <= *end)
                })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000;

    #[test]
    fn an_advance_chain_within_one_interval_covers_the_span_and_nothing_before_it() {
        let coverage = Coverage::new();
        coverage.advance("front", 10 * S);
        coverage.advance("front", 11 * S);
        coverage.advance("front", 12 * S);
        assert!(coverage.is_covered("front", 10 * S, 12 * S));
        assert!(!coverage.is_covered("front", 9 * S, 12 * S));
    }

    #[test]
    fn a_lost_point_inside_a_span_makes_it_uncovered_and_a_point_inside_the_interval_stays_covered()
    {
        let coverage = Coverage::new();
        coverage.advance("front", 10 * S);
        coverage.advance("front", 12 * S);
        coverage.mark_lost("front", 11 * S);
        assert!(
            !coverage.is_covered("front", 10 * S, 12 * S),
            "the span contains the lost point"
        );
        assert!(coverage.is_covered("front", 10 * S, 11 * S));
    }

    #[test]
    fn coverage_resumes_only_with_an_advance_after_a_loss() {
        let coverage = Coverage::new();
        coverage.advance("front", 10 * S);
        coverage.mark_lost("front", 11 * S);
        assert!(!coverage.is_covered("front", 10 * S, 11 * S));
        coverage.advance("front", 11 * S);
        assert!(
            !coverage.is_covered("front", 10 * S, 11 * S),
            "the lost span stays uncovered"
        );
        assert!(!coverage.is_covered("front", 11 * S, 12 * S));
    }

    #[test]
    fn a_gap_longer_than_the_stall_opens_a_new_interval_instead_of_bridging() {
        let coverage = Coverage::new();
        coverage.advance("front", 10 * S);
        coverage.advance("front", 14 * S);
        assert!(
            !coverage.is_covered("front", 10 * S, 14 * S),
            "no `alive` for over three seconds is a loss"
        );
        coverage.advance("front", 15 * S);
        assert!(coverage.is_covered("front", 14 * S, 15 * S));
    }

    #[test]
    fn a_stall_at_exactly_the_limit_still_bridges() {
        let coverage = Coverage::new();
        coverage.advance("front", 10 * S);
        coverage.advance("front", 13 * S);
        assert!(coverage.is_covered("front", 10 * S, 13 * S));
    }

    #[test]
    fn a_backward_advance_does_not_move_the_interval_start() {
        let coverage = Coverage::new();
        coverage.advance("front", 12 * S);
        coverage.advance("front", 11 * S);
        coverage.advance("front", 13 * S);
        assert!(coverage.is_covered("front", 12 * S, 13 * S));
        assert!(!coverage.is_covered("front", 11 * S, 13 * S));
    }

    #[test]
    fn a_camera_never_advanced_is_not_covered() {
        let coverage = Coverage::new();
        assert!(!coverage.is_covered("front", 0, 10 * S));
    }

    #[test]
    fn processed_through_is_the_highest_advance_and_a_loss_does_not_lower_it() {
        let coverage = Coverage::new();
        assert_eq!(coverage.processed_through("front"), None);
        coverage.advance("front", 12 * S);
        coverage.advance("front", 10 * S);
        coverage.advance("front", 13 * S);
        assert_eq!(coverage.processed_through("front"), Some(13 * S));
        coverage.mark_lost("front", 12 * S);
        assert_eq!(coverage.processed_through("front"), Some(13 * S));
        assert_eq!(coverage.processed_through("back"), None);
    }

    #[test]
    fn an_empty_span_is_not_covered() {
        let coverage = Coverage::new();
        coverage.advance("front", 10 * S);
        assert!(!coverage.is_covered("front", 10 * S, 10 * S));
    }
}
