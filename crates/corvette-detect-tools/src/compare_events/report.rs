//! Renders the plain-text comparison report: counts, offset statistics and unmatched listings.

use std::collections::HashSet;
use std::fmt::Write as _;

use super::{Event, Track};

// Appending to a String cannot fail, so the write results are consumed with ok() here and below.

// read_count is the pre-filter track total, present only when a track filter is on.
pub(super) fn render(
    events: &[Event],
    read_count: Option<usize>,
    tracks: &[Track],
    pairs: &[(usize, usize)],
) -> String {
    let matched = pairs.len();
    let mut report = String::from("compare-events report\nmatching is greedy and deterministic\n");
    writeln!(report, "events read {}", events.len()).ok();
    writeln!(report, "tracks read {}", read_count.unwrap_or(tracks.len())).ok();
    if read_count.is_some() {
        writeln!(report, "tracks kept {}", tracks.len()).ok();
    }
    writeln!(report, "events matched {matched}").ok();
    let missing_track = events.len().saturating_sub(matched);
    let missing_event = tracks.len().saturating_sub(matched);
    writeln!(report, "events without a track {missing_track}").ok();
    writeln!(report, "tracks without an event {missing_event}").ok();
    writeln!(report, "events matched {matched}/{}", events.len()).ok();
    writeln!(report, "tracks matched {matched}/{}", tracks.len()).ok();
    let mut start_offsets: Vec<f64> = Vec::new();
    let mut end_offsets: Vec<f64> = Vec::new();
    let mut identical = 0_usize;
    let mut missed = 0_usize;
    let mut extra = 0_usize;
    for (event, track) in pairs.iter().filter_map(|&(event_index, track_index)| {
        Some((events.get(event_index)?, tracks.get(track_index)?))
    }) {
        start_offsets.push(track.start - event.start);
        end_offsets.extend(
            event
                .end
                .zip(track.end)
                .map(|(event_end, track_end)| track_end - event_end),
        );
        identical = identical.saturating_add(usize::from(event.zones == track.zones));
        missed = missed.saturating_add(usize::from(zone_mismatch(&event.zones, &track.zones)));
        extra = extra.saturating_add(usize::from(zone_mismatch(&track.zones, &event.zones)));
    }
    writeln!(report, "{}", offsets_line("start", &mut start_offsets)).ok();
    writeln!(report, "{}", offsets_line("end", &mut end_offsets)).ok();
    writeln!(
        report,
        "zones identical {identical} missed {missed} extra {extra}"
    )
    .ok();
    let matched_events: HashSet<usize> = pairs.iter().map(|&(index, _)| index).collect();
    let matched_tracks: HashSet<usize> = pairs.iter().map(|&(_, index)| index).collect();
    write_unmatched_events(&mut report, events, &matched_events);
    write_unmatched_tracks(&mut report, tracks, &matched_tracks);
    report
}

fn write_unmatched_events(report: &mut String, events: &[Event], matched: &HashSet<usize>) {
    report.push_str("unmatched events:\n");
    for (index, event) in events.iter().enumerate() {
        if matched.contains(&index) {
            continue;
        }
        let end = end_text(event.end);
        let zones = zones_text(&event.zones);
        writeln!(
            report,
            "{} {} {} {} {end} {zones}",
            event.id, event.camera, event.label, event.start
        )
        .ok();
    }
}

fn write_unmatched_tracks(report: &mut String, tracks: &[Track], matched: &HashSet<usize>) {
    let mut unmatched: Vec<&Track> = tracks
        .iter()
        .enumerate()
        .filter(|(index, _)| !matched.contains(index))
        .map(|(_, track)| track)
        .collect();
    unmatched.sort_by(|left, right| {
        left.record
            .cmp(&right.record)
            .then_with(|| left.start.total_cmp(&right.start))
            .then_with(|| left.id.cmp(&right.id))
    });
    report.push_str("unmatched tracks:\n");
    for track in unmatched {
        let end = end_text(track.end);
        let zones = zones_text(&track.zones);
        writeln!(
            report,
            "{} {} {} {} {} {end} {zones} frames={}..{}",
            track.path,
            track.camera,
            track.label,
            track.id,
            track.start,
            track.first_frame,
            track.last_frame
        )
        .ok();
    }
}

fn offsets_line(name: &str, values: &mut [f64]) -> String {
    values.sort_by(f64::total_cmp);
    let shown = |value: Option<f64>| {
        value.map_or_else(|| String::from("n/a"), |number| format!("{number}"))
    };
    format!(
        "{name} offsets count {} median {} p95 {} min {} max {}",
        values.len(),
        shown(median(values)),
        shown(p95(values)),
        shown(values.first().copied()),
        shown(values.last().copied())
    )
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let half = values.len() / 2;
    if values.len() % 2 == 1 {
        return values.get(half).copied();
    }
    let low = values.get(half.saturating_sub(1)).copied()?;
    let high = values.get(half).copied()?;
    Some(f64::midpoint(low, high))
}

// Nearest-rank p95: the value at 1-based rank ceil(95 * n / 100) of the sorted values.
fn p95(values: &[f64]) -> Option<f64> {
    let rank = 95_usize.checked_mul(values.len())?.div_ceil(100);
    values.get(rank.checked_sub(1)?).copied()
}

fn set_has(set: &[String], zone: &str) -> bool {
    set.binary_search_by(|entry| entry.as_str().cmp(zone))
        .is_ok()
}

fn zone_mismatch(needles: &[String], haystack: &[String]) -> bool {
    needles.iter().any(|zone| !set_has(haystack, zone))
}

fn end_text(value: Option<f64>) -> String {
    value.map_or_else(|| String::from("open"), |value| format!("{value}"))
}

fn zones_text(zones: &[String]) -> String {
    if zones.is_empty() {
        return String::from("-");
    }
    zones.join(",")
}
