//! The "All cameras" grid on `/recordings`: one tile per camera, each with
//! its own `TimelinePlayer`, driven by shared `selected_time`/`uses_preview`.

use crate::api::ActivityReview;
use corvette_api::{Camera, PreviewClip};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, ResizeObserver, ResizeObserverEntry};

use crate::local_time::format_event_time;
use crate::media::{RecordingMedia, RecordingRange, merge_recording_media, recording_media};
use crate::monitor_layout::{TileRect, pack_tiles};
use crate::scrub::ScrubDrive;
use crate::shell::{Status, StatusGlyph};
use crate::timeline::{RecordingScrubber, TimelinePlayer, clip_at_time, playable_time};

const MERGED_CAMERA_PLACEHOLDER: &str = "all";

#[component]
pub(crate) fn AllCamerasPlayback(
    start_time: f64,
    end_time: f64,
    cameras: LocalResource<Result<Vec<Camera>, String>>,
    preview_clips: LocalResource<Result<Vec<PreviewClip>, String>>,
    review_activity: LocalResource<Result<Vec<ActivityReview>, String>>,
    motion: LocalResource<Result<Vec<RecordingRange>, String>>,
) -> impl IntoView {
    let detail = format!(
        "{} – {}",
        format_event_time(start_time),
        format_event_time(end_time),
    );
    let selected_time = RwSignal::new(start_time);
    let uses_preview = RwSignal::new(true);
    let preview_status: Memo<Option<Result<(), String>>> =
        Memo::new(move |_| preview_clips.get().map(|result| result.map(|_| ())));

    view! {
        <div class="playback-heading"><h2>"All cameras"</h2><p>{detail}</p></div>
        {move || match (cameras.get(), preview_status.get()) {
            (None, _) | (_, None) => view! {
                <Status heading="Loading cameras" detail="Connecting to the Frigate API." glyph=StatusGlyph::Camera/>
            }.into_any(),
            (Some(Err(error)), _) | (_, Some(Err(error))) => view! {
                <Status heading="Cameras unavailable" detail=error glyph=StatusGlyph::Camera/>
            }.into_any(),
            (Some(Ok(cameras)), _) if cameras.is_empty() => view! {
                <Status heading="No cameras configured" detail="Add or enable a camera in Frigate, then reload this page." glyph=StatusGlyph::Camera/>
            }.into_any(),
            (Some(Ok(cameras)), Some(Ok(()))) => view! {
                <AllCamerasGrid
                    cameras
                    previews=preview_clips
                    start_time
                    end_time
                    selected_time
                    uses_preview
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
    previews: LocalResource<Result<Vec<PreviewClip>, String>>,
    start_time: f64,
    end_time: f64,
    selected_time: RwSignal<f64>,
    uses_preview: RwSignal<bool>,
    review_activity: LocalResource<Result<Vec<ActivityReview>, String>>,
    motion: LocalResource<Result<Vec<RecordingRange>, String>>,
) -> impl IntoView {
    let grid_container = NodeRef::<html::Div>::new();
    let scrub = ScrubDrive::new(
        cameras.iter().map(|camera| camera.name.clone()).collect(),
        selected_time,
    );
    on_cleanup(move || scrub.release());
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
                        uses_preview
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
                        previews
                        selected_time
                        uses_preview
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
    previews: LocalResource<Result<Vec<PreviewClip>, String>>,
    selected_time: RwSignal<f64>,
    uses_preview: RwSignal<bool>,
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
                move || match (recording_clips.get(), previews.get()) {
                    (Some(Err(error)), _) => view! {
                        <p class="all-cameras-tile-error" role="alert">{error}</p>
                    }.into_any(),
                    (Some(Ok(media)), Some(Ok(list))) => {
                        let camera_previews = list
                            .into_iter()
                            .filter(|preview| preview.camera == camera_name)
                            .collect::<Vec<_>>();
                        view! {
                            <AllCameraTileContent
                                media
                                previews=camera_previews
                                camera_name=camera_name.clone()
                                selected_time
                                uses_preview
                            />
                        }
                        .into_any()
                    }
                    _ => ().into_any(),
                }
            }
            {
                let camera_name = overlay_camera;
                move || scrub.overlay(&camera_name)
            }
        </div>
    }
}

/// Gap/live switch: no clips -> placeholder or nearest preview (previews are
/// pruned independently of clips, so they outlive them); gap inside clips ->
/// nearest poster. The `Memo` keeps a mounted player alive across ticks.
#[component]
fn AllCameraTileContent(
    media: RecordingMedia,
    previews: Vec<PreviewClip>,
    camera_name: String,
    selected_time: RwSignal<f64>,
    uses_preview: RwSignal<bool>,
) -> impl IntoView {
    if media.clips.is_empty() {
        if previews.is_empty() {
            return view! {
                <div class="all-cameras-tile-no-recordings" role="status">
                    <p>"No recordings for this camera in this range."</p>
                </div>
            }
            .into_any();
        }

        return view! {
            {move || {
                let Some((preview, nearest_time)) =
                    nearest_preview(&previews, selected_time.get())
                else {
                    // Unreachable: renders only with non-empty previews.
                    return ().into_any();
                };
                let offset_seconds = nearest_time - selected_time.get();
                // Pause the preview at the nearest instant via a Media
                // Fragments URI (#t=); snapshot lookup needs a clip we lack.
                let offset_in_preview = (nearest_time - preview.start).max(0.0);
                let video_src = format!("{}#t={offset_in_preview:.3}", preview.src);
                view! {
                    <div class="all-cameras-tile-gap">
                        <video
                            class="all-cameras-tile-gap-preview"
                            src=video_src
                            muted
                            playsinline
                            preload="auto"
                        ></video>
                        <p class="all-cameras-tile-gap-offset">
                            "No recording at this exact time (nearest "
                            {format_gap_offset(offset_seconds)}
                            ")"
                        </p>
                    </div>
                }
                .into_any()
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
            let nearest_time = playable_time(&clips, selected_time.get());
            let offset_seconds = nearest_time - selected_time.get();
            let poster = crate::api::range_still_url(
                &camera_name,
                nearest_time - 0.5,
                nearest_time + 0.5,
                GAP_STILL_HEIGHT,
            );
            view! {
                <div class="all-cameras-tile-gap">
                    <img class="all-cameras-tile-gap-preview" src=poster alt="" />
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
                    previews=previews.clone()
                    activities=Vec::new()
                    active_activity=RwSignal::new(None)
                    selected_time
                    uses_preview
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

const GAP_STILL_HEIGHT: u32 = 270;

fn format_gap_offset(offset_seconds: f64) -> String {
    format!("{offset_seconds:+.0}s")
}

/// A preview's `end` is exclusive when playing, so stay this far short of it.
const PREVIEW_END_MARGIN_SECONDS: f64 = 1.0;

/// Previews-only stand-in for `playable_time`, which panics on empty clips.
fn nearest_preview(previews: &[PreviewClip], requested_time: f64) -> Option<(PreviewClip, f64)> {
    if let Some(preview) = previews
        .iter()
        .find(|preview| preview.start <= requested_time && requested_time < preview.end)
    {
        return Some((preview.clone(), requested_time));
    }

    previews
        .iter()
        .map(|preview| {
            let last_playable_time = (preview.end - PREVIEW_END_MARGIN_SECONDS).max(preview.start);
            (
                preview.clone(),
                requested_time.clamp(preview.start, last_playable_time),
            )
        })
        .min_by(|(_, left), (_, right)| {
            (left - requested_time)
                .abs()
                .total_cmp(&(right - requested_time).abs())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(camera: &str, start: f64, end: f64) -> PreviewClip {
        PreviewClip {
            camera: camera.to_owned(),
            src: format!("/corvette/api/v1/previews/{camera}/{start}-{end}.mp4"),
            media_type: "video/mp4".to_owned(),
            start,
            end,
        }
    }

    #[test]
    fn nearest_preview_returns_the_requested_time_when_already_covered() {
        let previews = vec![preview("front", 100.0, 200.0)];
        let (found, nearest_time) = nearest_preview(&previews, 150.0).unwrap();
        assert_eq!(found.src, previews[0].src);
        assert!((nearest_time - 150.0).abs() < f64::EPSILON);
    }

    #[test]
    fn nearest_preview_snaps_to_the_nearest_covering_preview_on_a_gap() {
        let previews = vec![
            preview("front", 100.0, 120.0),
            preview("front", 150.0, 180.0),
        ];

        let (found, nearest_time) = nearest_preview(&previews, 140.0).unwrap();
        assert_eq!(found.src, previews[1].src);
        assert!((nearest_time - 150.0).abs() < f64::EPSILON);

        let (found, nearest_time) = nearest_preview(&previews, 125.0).unwrap();
        assert_eq!(found.src, previews[0].src);
        assert!((nearest_time - 119.0).abs() < f64::EPSILON);

        let (found, nearest_time) = nearest_preview(&previews, 180.5).unwrap();
        assert_eq!(found.src, previews[1].src);
        assert!((nearest_time - 179.0).abs() < f64::EPSILON);
    }

    #[test]
    fn nearest_preview_returns_none_for_no_previews() {
        assert!(nearest_preview(&[], 100.0).is_none());
    }
}
