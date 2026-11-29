//! Retained recording ranges, the media URLs addressing them, and range presets.

use crate::api::RecordedRange;
use crate::local_time::{local_day_start, recent_calendar_days};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RecordingRange {
    pub(crate) camera: String,
    pub(crate) start_time: f64,
    pub(crate) end_time: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RecordingClip {
    pub(crate) range: RecordingRange,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RecordingMedia {
    pub(crate) clips: Vec<RecordingClip>,
}

impl RecordingRange {
    pub(crate) fn clip_url(&self) -> String {
        let camera = js_sys::encode_uri_component(&self.camera);
        format!(
            "/api/{camera}/start/{}/end/{}/clip.mp4",
            self.start_time, self.end_time
        )
    }

    pub(crate) fn poster_url(&self) -> String {
        let camera = js_sys::encode_uri_component(&self.camera);
        let frame_time = self.start_time.midpoint(self.end_time);
        format!("/api/{camera}/recordings/{frame_time}/snapshot.jpg?height=720")
    }
}

/// Gap tolerance, in seconds, for stitching adjacent segments into one span.
const MAX_SEGMENT_GAP_SECONDS: f64 = 1.0;

pub(crate) fn recording_media(
    selection: &RecordingRange,
    mut ranges: Vec<RecordedRange>,
) -> RecordingMedia {
    ranges.sort_by(|left, right| left.start.total_cmp(&right.start));
    let mut clip_ranges = Vec::<RecordingRange>::new();
    for range in ranges {
        let start_time = range.start.max(selection.start_time);
        let end_time = range.end.min(selection.end_time);
        if start_time >= end_time {
            continue;
        }
        push_contiguous_range(
            &mut clip_ranges,
            &selection.camera,
            start_time,
            end_time,
            MAX_SEGMENT_GAP_SECONDS,
        );
    }
    let mut clips = clip_ranges
        .into_iter()
        .map(|range| RecordingClip { range })
        .collect::<Vec<_>>();
    clips.reverse();
    RecordingMedia { clips }
}

/// Merges every camera's `RecordingMedia` into one union track for the shared
/// scrubber. Inputs are newest-first, so sort ascending before the fold and
/// reverse back to newest-first. `camera` is a placeholder label: a union span
/// cannot name one camera and consumers of merged clips never read it.
pub(crate) fn merge_recording_media(
    camera: &str,
    per_camera: Vec<RecordingMedia>,
) -> RecordingMedia {
    let mut clip_ranges = Vec::<RecordingRange>::new();
    for media in per_camera {
        clip_ranges.extend(media.clips.into_iter().map(|clip| clip.range));
    }
    clip_ranges.sort_by(|left, right| left.start_time.total_cmp(&right.start_time));

    let mut merged_ranges = Vec::<RecordingRange>::new();
    for range in clip_ranges {
        push_contiguous_range(
            &mut merged_ranges,
            camera,
            range.start_time,
            range.end_time,
            MAX_SEGMENT_GAP_SECONDS,
        );
    }
    let mut clips = merged_ranges
        .into_iter()
        .map(|range| RecordingClip { range })
        .collect::<Vec<_>>();
    clips.reverse();

    RecordingMedia { clips }
}

fn push_contiguous_range(
    ranges: &mut Vec<RecordingRange>,
    camera: &str,
    start_time: f64,
    end_time: f64,
    maximum_gap: f64,
) {
    if let Some(range) = ranges.last_mut()
        && start_time <= range.end_time + maximum_gap
    {
        range.end_time = range.end_time.max(end_time);
        return;
    }
    ranges.push(RecordingRange {
        camera: camera.to_owned(),
        start_time,
        end_time,
    });
}

pub(crate) const RECORDING_PRESETS: [RecordingPreset; 5] = [
    RecordingPreset::Today,
    RecordingPreset::Yesterday,
    RecordingPreset::LastTenMinutes,
    RecordingPreset::LastHour,
    RecordingPreset::LastSevenDays,
];

#[derive(Clone, Copy)]
pub(crate) enum RecordingPreset {
    Today,
    Yesterday,
    LastTenMinutes,
    LastHour,
    LastSevenDays,
}

impl RecordingPreset {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Yesterday => "Yesterday",
            Self::LastTenMinutes => "Last 10 minutes",
            Self::LastHour => "Last hour",
            Self::LastSevenDays => "Last 7 days",
        }
    }

    pub(crate) fn range(self) -> (f64, f64) {
        let now = js_sys::Date::new_0();
        let end_time = now.get_time() / 1_000.0;
        let today = local_day_start(&now);
        match self {
            Self::Today => (today, end_time),
            Self::Yesterday => {
                let yesterday = recent_calendar_days(2)[0].start_time;
                (yesterday, today)
            }
            Self::LastTenMinutes => (end_time - 600.0, end_time),
            Self::LastHour => (end_time - 3_600.0, end_time),
            Self::LastSevenDays => (recent_calendar_days(7)[0].start_time, end_time),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_segments_become_newest_first_recordings() {
        let selection = RecordingRange {
            camera: "front".to_owned(),
            start_time: 100.0,
            end_time: 200.0,
        };
        let segments = vec![
            RecordedRange {
                camera: "front".to_owned(),
                start: 150.0,
                end: 160.0,
            },
            RecordedRange {
                camera: "front".to_owned(),
                start: 90.0,
                end: 110.0,
            },
            RecordedRange {
                camera: "front".to_owned(),
                start: 160.5,
                end: 170.0,
            },
            RecordedRange {
                camera: "front".to_owned(),
                start: 205.0,
                end: 215.0,
            },
        ];

        assert_eq!(
            recording_media(&selection, segments),
            RecordingMedia {
                clips: vec![
                    RecordingClip {
                        range: RecordingRange {
                            camera: "front".to_owned(),
                            start_time: 150.0,
                            end_time: 170.0,
                        },
                    },
                    RecordingClip {
                        range: RecordingRange {
                            camera: "front".to_owned(),
                            start_time: 100.0,
                            end_time: 110.0,
                        },
                    },
                ],
            }
        );
    }

    #[test]
    fn merge_recording_media_unions_overlapping_availability_across_cameras() {
        let camera_a = RecordingMedia {
            clips: vec![RecordingClip {
                range: RecordingRange {
                    camera: "camera-a".to_owned(),
                    start_time: 100.0,
                    end_time: 160.0,
                },
            }],
        };
        let camera_b = RecordingMedia {
            clips: vec![RecordingClip {
                range: RecordingRange {
                    camera: "camera-b".to_owned(),
                    start_time: 150.0,
                    end_time: 200.0,
                },
            }],
        };

        assert_eq!(
            merge_recording_media("all", vec![camera_a, camera_b]),
            RecordingMedia {
                clips: vec![RecordingClip {
                    range: RecordingRange {
                        camera: "all".to_owned(),
                        start_time: 100.0,
                        end_time: 200.0,
                    },
                }],
            }
        );
    }

    #[test]
    fn merge_recording_media_sorts_ascending_before_folding_newest_first_per_camera_lists() {
        let camera_a = RecordingMedia {
            // Newest-first, as `recording_media` returns.
            clips: vec![
                RecordingClip {
                    range: RecordingRange {
                        camera: "camera-a".to_owned(),
                        start_time: 260.0,
                        end_time: 300.0,
                    },
                },
                RecordingClip {
                    range: RecordingRange {
                        camera: "camera-a".to_owned(),
                        start_time: 100.0,
                        end_time: 150.0,
                    },
                },
            ],
        };
        let camera_b = RecordingMedia {
            clips: vec![RecordingClip {
                range: RecordingRange {
                    camera: "camera-b".to_owned(),
                    start_time: 149.0,
                    end_time: 261.0,
                },
            }],
        };

        assert_eq!(
            merge_recording_media("all", vec![camera_a, camera_b]),
            RecordingMedia {
                clips: vec![RecordingClip {
                    range: RecordingRange {
                        camera: "all".to_owned(),
                        start_time: 100.0,
                        end_time: 300.0,
                    },
                }],
            }
        );
    }
}
