//! The "All cameras" grid on `/recordings`: one tile per camera, each with
//! its own `TimelinePlayer`, driven by a shared `selected_time`.

use crate::api::ActivityReview;
use corvette_api::Camera;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Element, ResizeObserver, ResizeObserverEntry};

use crate::local_time::{format_event_time, local_day_start, next_local_day};
use crate::media::{
    RecordingClip, RecordingMedia, RecordingRange, merge_recording_media, recording_media,
};
use crate::monitor_layout::{TileRect, pack_tiles};
use crate::scrub::{ScrubDrive, ScrubShown};
use crate::shell::{Status, StatusGlyph};
use crate::timeline::{RecordingScrubber, TimelinePlayer, clip_at_time, playable_time};

const MERGED_CAMERA_PLACEHOLDER: &str = "all";

#[component]
pub(crate) fn AllCamerasPlayback(
    start_time: f64,
    end_time: f64,
    cameras: LocalResource<Result<Vec<Camera>, String>>,
    review_activity: LocalResource<Result<Vec<ActivityReview>, String>>,
    motion: LocalResource<Result<Vec<RecordingRange>, String>>,
) -> impl IntoView {
    let detail = format!(
        "{} – {}",
        format_event_time(start_time),
        format_event_time(end_time),
    );
    let selected_time = RwSignal::new(start_time);

    view! {
        <div class="playback-heading"><h2>"All cameras"</h2><p>{detail}</p></div>
        {move || match cameras.get() {
            None => view! {
                <Status heading="Loading cameras" detail="Connecting to the server." glyph=StatusGlyph::Camera/>
            }.into_any(),
            Some(Err(error)) => view! {
                <Status heading="Cameras unavailable" detail=error glyph=StatusGlyph::Camera/>
            }.into_any(),
            Some(Ok(cameras)) if cameras.is_empty() => view! {
                <Status heading="No cameras configured" detail="Add a camera to the configuration file and restart Corvette, then reload this page." glyph=StatusGlyph::Camera/>
            }.into_any(),
            Some(Ok(cameras)) => view! {
                <AllCamerasGrid
                    cameras
                    start_time
                    end_time
                    selected_time
                    review_activity
                    motion
                />
            }.into_any(),
        }}
    }
}

#[component]
fn AllCamerasGrid(
    cameras: Vec<Camera>,
    start_time: f64,
    end_time: f64,
    selected_time: RwSignal<f64>,
    review_activity: LocalResource<Result<Vec<ActivityReview>, String>>,
    motion: LocalResource<Result<Vec<RecordingRange>, String>>,
) -> impl IntoView {
    let grid_container = NodeRef::<html::Div>::new();
    let scrub = ScrubDrive::new(
        cameras.iter().map(|camera| camera.name.clone()).collect(),
        selected_time,
    );
    on_cleanup(move || scrub.release());
    // Tiles answer the moment from held pictures without waiting for a drag;
    // while dragging the scrubber's own effect feeds the cursor.
    Effect::new(move |_| {
        if scrub.dragging().get() {
            return;
        }
        let time = selected_time.get();
        scrub.note_cursor(time);
    });
    let camera_dims: Vec<(u32, u32)> = cameras
        .iter()
        .map(|camera| (camera.width, camera.height))
        .collect();
    let layout = RwSignal::new(Vec::<TileRect>::new());
    // Non-`Send` browser objects; `on_cleanup` needs a `Send + Sync` closure.
    let resize_watcher = StoredValue::new_local(None::<GridResizeWatcher>);

    // Index-aligned with `cameras`: tiles look their resource up by index.
    let recording_media_resources: Vec<LocalResource<Result<RecordingMedia, String>>> = cameras
        .iter()
        .map(|camera| {
            let camera_name = camera.name.clone();
            LocalResource::new(move || {
                let camera_name = camera_name.clone();
                async move {
                    crate::api::fetch_recording_segments(&camera_name, start_time, end_time)
                        .await
                        .map(|segments| {
                            let range = RecordingRange {
                                camera: camera_name,
                                start_time,
                                end_time,
                            };
                            recording_media(&range, segments)
                        })
                }
            })
        })
        .collect();

    // Merge only once every camera resolves: an incremental merge would
    // reset the scrubber's pinch/zoom. Every `.get()` runs to keep tracking.
    let merged_media: Memo<Option<RecordingMedia>> = {
        let resources = recording_media_resources.clone();
        Memo::new(move |_| {
            let statuses = resources.iter().map(LocalResource::get).collect::<Vec<_>>();
            if statuses.iter().any(Option::is_none) {
                return None;
            }
            let resolved = statuses
                .into_iter()
                .filter_map(|status| status.and_then(Result::ok))
                .collect();
            Some(merge_recording_media(MERGED_CAMERA_PLACEHOLDER, resolved))
        })
    };

    Effect::new(move |_| {
        let Some(container) = grid_container.get() else {
            return;
        };
        let bounds = container.get_bounding_client_rect();
        if bounds.width() > 0.0 && bounds.height() > 0.0 {
            layout.set(pack_tiles(&camera_dims, bounds.width(), bounds.height()));
        }
        resize_watcher.set_value(GridResizeWatcher::start(
            &container,
            camera_dims.clone(),
            layout,
        ));
    });

    on_cleanup(move || {
        if let Some(Some(watcher)) = resize_watcher.try_update_value(Option::take) {
            watcher.stop();
        }
    });

    view! {
        {move || match (merged_media.get(), review_activity.get(), motion.get()) {
            (Some(media), Some(reviews), Some(motion)) => view! {
                <section class="recording-timeline" aria-label="All-cameras timeline">
                    <RecordingScrubber
                        range_start=start_time
                        range_end=end_time
                        clips=media.clips
                        motion_ranges=motion.unwrap_or_default()
                        reviews=reviews.unwrap_or_default()
                        active_activity=RwSignal::new(None)
                        selected_time
                        scrub=scrub
                        playhead_aria_label="All-cameras playhead".to_string()
                    />
                </section>
            }.into_any(),
            _ => view! {
                <Status
                    heading="Loading recording availability"
                    detail="Checking retained footage and activity across every camera."
                    glyph=StatusGlyph::Recording
                />
            }.into_any(),
        }}
        <div class="all-cameras-grid" node_ref=grid_container aria-label="All cameras">
            {cameras.into_iter().enumerate().map(|(index, camera)| {
                let media = recording_media_resources[index];
                view! {
                    <AllCameraTile
                        camera=camera
                        index=index
                        layout=layout
                        media
                        motion
                        selected_time
                        scrub
                    />
                }
            }).collect_view()}
        </div>
    }
}

struct GridResizeWatcher {
    observer: ResizeObserver,
    _on_resize: Closure<dyn FnMut(js_sys::Array)>,
}

impl GridResizeWatcher {
    fn start(
        container: &Element,
        camera_dims: Vec<(u32, u32)>,
        layout: RwSignal<Vec<TileRect>>,
    ) -> Option<Self> {
        let on_resize = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let Some(entry) = entries.get(0).dyn_into::<ResizeObserverEntry>().ok() else {
                return;
            };
            let rect = entry.content_rect();
            if rect.width() <= 0.0 || rect.height() <= 0.0 {
                return;
            }
            layout.set(pack_tiles(&camera_dims, rect.width(), rect.height()));
        });
        let observer = ResizeObserver::new(on_resize.as_ref().unchecked_ref()).ok()?;
        observer.observe(container);
        Some(Self {
            observer,
            _on_resize: on_resize,
        })
    }

    fn stop(self) {
        self.observer.disconnect();
    }
}

fn tile_placement_style(rect: TileRect) -> String {
    format!(
        "left: {:.4}px; top: {:.4}px; width: {:.4}px; height: {:.4}px",
        rect.x, rect.y, rect.width, rect.height
    )
}

#[component]
fn AllCameraTile(
    camera: Camera,
    index: usize,
    layout: RwSignal<Vec<TileRect>>,
    media: LocalResource<Result<RecordingMedia, String>>,
    motion: LocalResource<Result<Vec<RecordingRange>, String>>,
    selected_time: RwSignal<f64>,
    scrub: ScrubDrive,
) -> impl IntoView {
    let Camera {
        name: camera_name,
        display_name,
        ..
    } = camera;
    let recording_clips = media;
    let content_camera_name = camera_name.clone();
    let overlay_camera = camera_name.clone();

    view! {
        <div
            class="all-cameras-tile"
            data-camera=camera_name
            style=move || {
                tile_placement_style(layout.get().get(index).copied().unwrap_or_default())
            }
        >
            <h2>{display_name}</h2>
            {
                let camera_name = content_camera_name;
                move || match recording_clips.get() {
                    Some(Err(error)) => view! {
                        <p class="all-cameras-tile-error" role="alert">{error}</p>
                    }.into_any(),
                    Some(Ok(media)) => view! {
                        <AllCameraTileContent
                            media
                            motion=motion
                            camera_name=camera_name.clone()
                            selected_time
                            scrub
                        />
                    }
                    .into_any(),
                    None => ().into_any(),
                }
            }
            {
                let camera_name = overlay_camera;
                move || scrub.overlay(&camera_name)
            }
        </div>
    }
}

enum EmptyRange {
    Still {
        blob_url: String,
        offset_seconds: f64,
    },
    NoRecordings,
}

fn empty_range_still(shown: &ScrubShown, selected_time: f64) -> EmptyRange {
    match shown {
        ScrubShown::Picture {
            picture_time,
            blob_url,
        } => EmptyRange::Still {
            blob_url: blob_url.clone(),
            offset_seconds: picture_time - selected_time,
        },
        ScrubShown::NoPreview | ScrubShown::KeepLast => EmptyRange::NoRecordings,
    }
}

/// Gap/live switch: no clips -> nearest held scrub picture or the plain note;
/// gap inside clips -> nearest poster. The `Memo` keeps a mounted player alive
/// across ticks.
#[component]
fn AllCameraTileContent(
    media: RecordingMedia,
    motion: LocalResource<Result<Vec<RecordingRange>, String>>,
    camera_name: String,
    selected_time: RwSignal<f64>,
    scrub: ScrubDrive,
) -> impl IntoView {
    if media.clips.is_empty() {
        return view! {
            {move || {
                let _ = scrub.tick().get();
                let time = selected_time.get();
                let shown = scrub.shown_at(&camera_name, time);
                match empty_range_still(&shown, time) {
                    EmptyRange::Still {
                        blob_url,
                        offset_seconds,
                    } => view! {
                        <div class="all-cameras-tile-gap">
                            <img class="all-cameras-tile-gap-preview" src=blob_url alt="" />
                            <p class="all-cameras-tile-gap-offset">
                                "No recording at this exact time (nearest "
                                {format_gap_offset(offset_seconds)}
                                ")"
                            </p>
                        </div>
                    }
                    .into_any(),
                    EmptyRange::NoRecordings => view! {
                        <div class="all-cameras-tile-no-recordings" role="status">
                            <p>"No recordings for this camera in this range."</p>
                        </div>
                    }
                    .into_any(),
                }
            }}
        }
        .into_any();
    }

    let clips = media.clips;
    let is_gap = Memo::new({
        let clips = clips.clone();
        move |_| clip_at_time(&clips, selected_time.get()).is_none()
    });

    view! {
        {move || if is_gap.get() {
            let time = selected_time.get();
            let nearest_time = playable_time(&clips, time);
            let offset_seconds = nearest_time - time;
            let _ = scrub.tick().get();
            let (gap_start, gap_end) = gap_bounds(&clips, time);
            let motion_rows = motion.get().and_then(Result::ok).unwrap_or_default();
            let day_start = local_day_start(&js_sys::Date::new(&JsValue::from_f64(time * 1_000.0)));
            let label = gap_picture_label(
                gap_overlaps_motion(&motion_rows, &camera_name, gap_start, gap_end),
                scrub.has_pictures_between(&camera_name, day_start, next_local_day(day_start)),
            );
            view! {
                <div class="all-cameras-tile-gap">
                    <p class="all-cameras-tile-gap-label">{label}</p>
                    <p class="all-cameras-tile-gap-offset">
                        "No recording at this exact time (nearest "
                        {format_gap_offset(offset_seconds)}
                        ")"
                    </p>
                </div>
            }.into_any()
        } else {
            let settled = RwSignal::new(false);
            view! {
                <TimelinePlayer
                    clips=clips.clone()
                    activities=Vec::new()
                    active_activity=RwSignal::new(None)
                    selected_time
                    settled=settled
                />
                {move || (!settled.get()).then(|| view! {
                    <div class="all-cameras-tile-unsettled" aria-hidden="true"></div>
                })}
            }.into_any()
        }}
    }
    .into_any()
}

/// The unrecorded span holding `time`, bounded by the clips either side.
fn gap_bounds(clips: &[RecordingClip], time: f64) -> (f64, f64) {
    let start = clips
        .iter()
        .filter(|clip| clip.range.end_time <= time)
        .map(|clip| clip.range.end_time)
        .fold(0.0, f64::max);
    let end = clips
        .iter()
        .filter(|clip| clip.range.start_time >= time)
        .map(|clip| clip.range.start_time)
        .fold(f64::INFINITY, f64::min);
    (start, end)
}

fn gap_overlaps_motion(
    ranges: &[RecordingRange],
    camera: &str,
    gap_start: f64,
    gap_end: f64,
) -> bool {
    ranges.iter().any(|range| {
        range.camera == camera && range.start_time < gap_end && range.end_time > gap_start
    })
}

const fn gap_picture_label(
    overlaps_motion: bool,
    store_has_pictures_that_day: bool,
) -> &'static str {
    if !overlaps_motion && store_has_pictures_that_day {
        "footage was not kept (no motion)"
    } else {
        "no picture from this span"
    }
}

fn format_gap_offset(offset_seconds: f64) -> String {
    format!("{offset_seconds:+.0}s")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_no_recording_tile_shows_the_nearest_scrub_still() {
        let mut store = crate::scrub::ScrubStore::new(1);
        let (fetches, _) = store.note_cursor(120.0);
        store.finish_fetch(
            fetches[0],
            crate::scrub::ChunkAnswer::Pictures(vec![
                (121.0, "a".to_owned()),
                (150.0, "b".to_owned()),
            ]),
        );

        let shown = store.shown_at(0, 145.0);
        let EmptyRange::Still {
            blob_url,
            offset_seconds,
        } = empty_range_still(&shown, 145.0)
        else {
            panic!("the held picture answers a still");
        };
        assert_eq!(blob_url, "b");
        assert!((offset_seconds - 5.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_tile_without_a_held_picture_names_no_recordings() {
        assert!(matches!(
            empty_range_still(&ScrubShown::NoPreview, 100.0),
            EmptyRange::NoRecordings
        ));
        assert!(matches!(
            empty_range_still(&ScrubShown::KeepLast, 100.0),
            EmptyRange::NoRecordings
        ));
    }

    fn clip(camera: &str, start: f64, end: f64) -> RecordingClip {
        RecordingClip {
            range: RecordingRange {
                camera: camera.to_owned(),
                start_time: start,
                end_time: end,
            },
        }
    }

    #[test]
    fn a_gap_runs_between_the_clips_either_side_of_it() {
        let clips = [
            clip("front", 0.0, 100.0),
            clip("front", 200.0, 300.0),
            clip("back", 120.0, 180.0),
        ];
        assert_eq!(gap_bounds(&clips, 150.0), (100.0, 200.0));
        assert_eq!(gap_bounds(&clips, 400.0), (300.0, f64::INFINITY));
    }

    #[test]
    fn a_motion_row_touching_the_gap_counts_as_motion_in_it() {
        let ranges = [RecordingRange {
            camera: "front".to_owned(),
            start_time: 190.0,
            end_time: 210.0,
        }];
        assert!(gap_overlaps_motion(&ranges, "front", 100.0, 200.0));
        assert!(
            !gap_overlaps_motion(&ranges, "back", 100.0, 200.0),
            "another camera's row cannot answer this camera's gap"
        );
    }

    #[test]
    fn a_quiet_gap_on_a_store_day_reads_as_not_kept() {
        assert_eq!(
            gap_picture_label(false, true),
            "footage was not kept (no motion)"
        );
        assert_eq!(gap_picture_label(false, false), "no picture from this span");
        assert_eq!(gap_picture_label(true, true), "no picture from this span");
        assert_eq!(gap_picture_label(true, false), "no picture from this span");
    }

    #[test]
    fn held_pictures_answer_their_own_span_only() {
        let mut store = crate::scrub::ScrubStore::new(1);
        let (fetches, _) = store.note_cursor(120.0);
        store.finish_fetch(
            fetches[0],
            crate::scrub::ChunkAnswer::Pictures(vec![(121.0, "a".to_owned())]),
        );
        assert!(store.has_pictures_between(0, 100.0, 200.0));
        assert!(!store.has_pictures_between(0, 200.0, 300.0));
    }
}
