//! Recording-availability vocabulary shared by the event and recording calendars.

use crate::api::RecordedRange;
use leptos::prelude::*;

#[component]
pub(crate) fn ActivityLegend() -> impl IntoView {
    view! { <div class="activity-legend" aria-label="Activity colors">
        <span><i class="activity-motion"></i>"Motion"</span>
        <span><i class="activity-detection"></i>"Detection"</span>
        <span><i class="activity-alert"></i>"Alert"</span>
    </div> }
}

pub(crate) fn calendar_day_label(
    days: Option<Result<std::collections::BTreeMap<String, bool>, String>>,
    accessible_label: &str,
    date_key: &str,
) -> String {
    match days {
        None => format!("{accessible_label}, checking recording availability"),
        Some(Err(_)) => format!("{accessible_label}, recording availability unavailable"),
        Some(Ok(days)) if has_recording(&days, date_key) => {
            format!("{accessible_label}, recordings available")
        }
        Some(Ok(_)) => format!("{accessible_label}, no recordings"),
    }
}

pub(crate) fn recording_day_available(
    days: Option<Result<std::collections::BTreeMap<String, bool>, String>>,
    date_key: &str,
) -> bool {
    days.and_then(Result::ok)
        .is_some_and(|days| has_recording(&days, date_key))
}

#[component]
pub(crate) fn CalendarRecordingStatus(
    recording_days: LocalResource<Result<std::collections::BTreeMap<String, bool>, String>>,
    empty_detail: &'static str,
) -> impl IntoView {
    move || match recording_days.get() {
        None => {
            view! { <p class="calendar-status">"Checking recording availability…"</p> }.into_any()
        }
        Some(Err(error)) => {
            view! { <p class="recording-error" role="alert">{error}</p> }.into_any()
        }
        Some(Ok(days)) if days.is_empty() => {
            view! { <p class="calendar-status">{empty_detail}</p> }.into_any()
        }
        Some(Ok(_)) => {
            view! { <p class="calendar-status">"Dimmed dates have no retained recordings."</p> }
                .into_any()
        }
    }
}

fn has_recording(days: &std::collections::BTreeMap<String, bool>, date: &str) -> bool {
    days.get(date).copied() == Some(true)
}

/// Day keys with recordings, derived from merged ranges half-open: a range
/// ending exactly at a day's start belongs to the day before, and a 23- or
/// 25-hour day is just a shorter or longer half-open interval here.
pub(crate) fn recording_day_flags(
    ranges: &[RecordedRange],
    days: &[(String, f64, f64)],
) -> std::collections::BTreeMap<String, bool> {
    days.iter()
        .filter(|(_, day_start, day_end)| {
            ranges
                .iter()
                .any(|range| range.start < *day_end && range.end > *day_start)
        })
        .map(|(date_key, ..)| (date_key.clone(), true))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recorded_range(start: f64, end: f64) -> RecordedRange {
        RecordedRange {
            camera: "front".to_owned(),
            start,
            end,
        }
    }

    fn day(start: f64, end: f64) -> (String, f64, f64) {
        (format!("{start:.0}"), start, end)
    }

    #[test]
    fn a_range_overlapping_a_day_boundary_marks_both_days() {
        let days = vec![day(0.0, 100.0), day(100.0, 200.0)];
        let flags = recording_day_flags(&[recorded_range(60.0, 140.0)], &days);
        assert_eq!(flags.get("0"), Some(&true));
        assert_eq!(flags.get("100"), Some(&true));
    }

    #[test]
    fn a_range_ending_exactly_at_a_day_start_marks_only_the_day_before() {
        let days = vec![day(0.0, 100.0), day(100.0, 200.0)];
        let flags = recording_day_flags(&[recorded_range(60.0, 100.0)], &days);
        assert_eq!(flags.get("0"), Some(&true));
        assert!(!flags.contains_key("100"));
    }

    #[test]
    fn a_range_starting_exactly_at_a_day_end_marks_neither() {
        let flags = recording_day_flags(&[recorded_range(100.0, 120.0)], &[day(0.0, 100.0)]);
        assert!(flags.is_empty());
    }

    #[test]
    fn a_short_day_overlaps_a_range_crossing_its_end() {
        let short = ("2026-03-09".to_owned(), 0.0, 23.0 * 3_600.0);
        let crossing = recording_day_flags(
            &[recorded_range(82_799.0, 82_801.0)],
            std::slice::from_ref(&short),
        );
        assert_eq!(crossing.get("2026-03-09"), Some(&true));
        let after = recording_day_flags(&[recorded_range(82_800.0, 82_860.0)], &[short]);
        assert!(after.is_empty());
    }

    #[test]
    fn only_dates_marked_true_are_playable() {
        let days = std::collections::BTreeMap::from([
            ("2026-07-31".to_owned(), true),
            ("2026-08-01".to_owned(), false),
        ]);

        assert!(has_recording(&days, "2026-07-31"));
        assert!(!has_recording(&days, "2026-08-01"));
        assert!(!has_recording(&days, "2026-08-02"));
    }
}
