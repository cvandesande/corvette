//! The controls, calendar and playback parts of the `/events` page: one reactive
//! context, its controls components and the playback block.

use corvette_api::Camera;
use leptos::prelude::*;
use leptos::reactive::owner::LocalStorage;

use crate::activity::{ActivityCard, ReviewPlayback, card_from_event_review};
use crate::all_cameras::AllCamerasPlayback;
use crate::api::{ActivityReview, EventReview};
use crate::download_offer::{DownloadOffers, DownloadSelection};
use crate::local_time::{
    CalendarDay, CalendarSelection, format_event_time, local_day_time, recent_calendar_days,
    select_calendar_range,
};
use crate::media::{RECORDING_PRESETS, RecordingMedia, RecordingRange, recording_media};
use crate::shell::{Status, StatusGlyph};
use crate::timeline::RecordingTimeline;

/// The camera-select value meaning "every camera at once", never a real camera name.
pub(crate) const ALL_CAMERAS: &str = "all";

/// Bar requests name the role's full camera set when the select says "all".
fn bar_camera(camera: String) -> String {
    if camera == ALL_CAMERAS {
        String::new()
    } else {
        camera
    }
}

/// The review id the query names under `event`; the first one decides, as the browser's parser.
fn event_id_in_query(search: &str) -> Option<i64> {
    let query = search.strip_prefix('?').unwrap_or(search);
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == "event")
        .and_then(|(_, value)| value.parse::<i64>().ok())
}

enum RecentList {
    Loading,
    Complete(Vec<EventReview>),
    Failed,
}

enum OpenPlan {
    Select(EventReview),
    FetchById(i64),
    Nothing,
}

/// Picks how to open review `id`; when `opened` already names it, nothing opens.
fn plan_review_open(id: Option<i64>, list: RecentList, opened: Option<i64>) -> OpenPlan {
    let Some(id) = id else {
        return OpenPlan::Nothing;
    };
    if opened == Some(id) {
        return OpenPlan::Nothing;
    }
    match list {
        RecentList::Loading => OpenPlan::Nothing,
        RecentList::Failed => OpenPlan::FetchById(id),
        RecentList::Complete(reviews) => reviews
            .into_iter()
            .find(|review| review.id == id)
            .map_or(OpenPlan::FetchById(id), OpenPlan::Select),
    }
}

/// Calendar availability for the day strip, one `/recordings` request for the
/// whole window and camera set, re-fetched when the camera select changes.
fn recording_days_resource(
    recording_camera: RwSignal<String>,
    days: Vec<CalendarDay>,
) -> LocalResource<Result<std::collections::BTreeMap<String, bool>, String>> {
    LocalResource::new(move || {
        let camera = recording_camera.get();
        let days = days.clone();
        async move {
            let cameras: Vec<String> = if camera == ALL_CAMERAS {
                Vec::new()
            } else {
                vec![camera]
            };
            crate::api::fetch_recording_days(&cameras, &days).await
        }
    })
}

/// The loaded window's motion bars: one request, empty until a range loads.
fn motion_bars(
    recording_range: RwSignal<Option<RecordingRange>>,
) -> LocalResource<Result<Vec<RecordingRange>, String>> {
    LocalResource::new(move || {
        let range = recording_range.get();
        async move {
            let Some(range) = range else {
                return Ok(Vec::new());
            };
            let camera = bar_camera(range.camera);
            let motion =
                crate::api::fetch_camera_motion(&camera, range.start_time, range.end_time).await?;
            Ok(crate::activity::consolidated_motion_ranges(&motion))
        }
    })
}

#[derive(Clone)]
pub(crate) struct RecordingContext {
    cameras: LocalResource<Result<Vec<Camera>, String>>,
    selected_event: RwSignal<Option<i64>>,
    recording_range: RwSignal<Option<RecordingRange>>,
    pub(crate) calendar_selection: RwSignal<Option<CalendarSelection>>,
    playback_failed: RwSignal<bool>,
    selection_error: RwSignal<Option<String>>,
    recording_camera: RwSignal<String>,
    pub(crate) calendar_days: Vec<CalendarDay>,
    start_clock: RwSignal<String>,
    end_clock: RwSignal<String>,
    review_activity: LocalResource<Result<Vec<ActivityReview>, String>>,
    pub(crate) recording_days:
        LocalResource<Result<std::collections::BTreeMap<String, bool>, String>>,
    recording_clips: LocalResource<Result<RecordingMedia, String>>,
    window_motion: LocalResource<Result<Vec<RecordingRange>, String>>,
    downloads: StoredValue<DownloadSelection, LocalStorage>,
}

impl RecordingContext {
    pub(crate) fn load(&self, start_time: f64, end_time: f64) {
        self.playback_failed.set(false);
        self.selection_error.set(None);
        let camera = self.recording_camera.get_untracked();
        if camera.is_empty() {
            self.selection_error.set(Some(
                "Choose a camera before loading a recording.".to_owned(),
            ));
            return;
        }
        self.selected_event.set(None);
        self.recording_range.set(Some(RecordingRange {
            camera,
            start_time,
            end_time,
        }));
    }
}

/// Builds the shared browser state, wires the `event` query and the download block,
/// provides the context and returns it for the page's own calendar and list.
pub(crate) fn provide_browser() -> RecordingContext {
    let cameras = LocalResource::new(crate::api::fetch_cameras);
    let events = LocalResource::new(crate::api::fetch_events);
    let selected_event = RwSignal::new(None::<i64>);
    let opened_link = RwSignal::new(None::<i64>);
    let recording_range = RwSignal::new(None::<RecordingRange>);
    let calendar_selection = RwSignal::new(None::<CalendarSelection>);
    let playback_failed = RwSignal::new(false);
    let selection_error = RwSignal::new(None::<String>);
    let recording_camera = RwSignal::new(ALL_CAMERAS.to_owned());
    let calendar_days = recent_calendar_days(21);
    let calendar_after = calendar_days.first().map_or(0.0, |day| day.start_time);
    let start_clock = RwSignal::new("00:00".to_owned());
    let end_clock = RwSignal::new("23:59".to_owned());
    let downloads = StoredValue::new_local(DownloadSelection::default());
    let review_activity = LocalResource::new(move || {
        let camera = bar_camera(recording_camera.get());
        async move {
            crate::api::fetch_activity_reviews(
                &camera,
                calendar_after,
                js_sys::Date::now() / 1_000.0,
            )
            .await
        }
    });
    let recording_days = recording_days_resource(recording_camera, calendar_days.clone());
    let window_motion = motion_bars(recording_range);
    let recording_clips = LocalResource::new(move || {
        let range = recording_range.get();
        async move {
            // "All" mode has no real camera for `/recordings?camera=` to answer,
            // so it is filtered out here rather than requested and failed,
            // mirroring the no-range-loaded-yet early return below.
            let Some(range) = range.filter(|range| range.camera != ALL_CAMERAS) else {
                return Ok(RecordingMedia { clips: Vec::new() });
            };
            crate::api::fetch_recording_segments(&range.camera, range.start_time, range.end_time)
                .await
                .map(|segments| recording_media(&range, segments))
        }
    });
    Effect::new(move |_| {
        let search = web_sys::window()
            .and_then(|window| window.location().search().ok())
            .unwrap_or_default();
        let list = match events.get() {
            None => RecentList::Loading,
            Some(Err(_)) => RecentList::Failed,
            Some(Ok(reviews)) => RecentList::Complete(reviews),
        };
        let review_id = match plan_review_open(
            event_id_in_query(&search),
            list,
            opened_link.get_untracked(),
        ) {
            OpenPlan::Nothing => return,
            OpenPlan::Select(review) => review.id,
            OpenPlan::FetchById(review_id) => review_id,
        };
        opened_link.set(Some(review_id));
        selected_event.set(Some(review_id));
    });

    Effect::new(move |_| {
        let range = recording_range.get();
        downloads
            .get_value()
            .restart(range.filter(|range| range.camera != ALL_CAMERAS));
    });
    on_cleanup(move || downloads.get_value().cancel());

    let context = RecordingContext {
        cameras,
        selected_event,
        recording_range,
        calendar_selection,
        playback_failed,
        selection_error,
        recording_camera,
        calendar_days,
        start_clock,
        end_clock,
        review_activity,
        recording_days,
        recording_clips,
        window_motion,
        downloads,
    };
    provide_context(context.clone());
    context
}

#[component]
pub(crate) fn SelectionErrors() -> impl IntoView {
    let context = expect_context::<RecordingContext>();
    let selection_error = context.selection_error;
    view! {
        {move || selection_error.get().map(|error| view! {
            <p class="recording-error" role="alert">{error}</p>
        })}
    }
}

#[component]
pub(crate) fn QuickRanges() -> impl IntoView {
    let context = expect_context::<RecordingContext>();
    view! {
        <aside class="recording-presets" aria-label="Recording shortcuts">
            <h2>"Quick ranges"</h2>
            {RECORDING_PRESETS.map(|preset| {
                let context = context.clone();
                view! { <button type="button" on:click=move |_| {
                    let (start_time, end_time) = preset.range();
                    context.calendar_selection.set(None);
                    context.load(start_time, end_time);
                }>{preset.label()}</button> }
            })}
        </aside>
    }
}

#[component]
pub(crate) fn CameraAndTimeControls() -> impl IntoView {
    let context = expect_context::<RecordingContext>();
    let camera_context = context.clone();
    view! {
        <label><span>"Camera"</span><select
            prop:value=move || context.recording_camera.get()
            on:change=move |event| {
                context.recording_camera.set(event_target_value(&event));
                context.recording_range.set(None);
                context.calendar_selection.set(None);
            }
        >
            <option value=ALL_CAMERAS>"All cameras"</option>
            {move || camera_context.cameras.get().and_then(Result::ok).unwrap_or_default()
                .into_iter().map(|camera| view! {
                    <option value=camera.name>{camera.display_name}</option>
                }).collect_view()}
        </select></label>
        <div class="recording-times">
            <label><span>"From"</span><input type="time"
                prop:value=move || context.start_clock.get()
                on:input=move |event| context.start_clock.set(event_target_value(&event))
            /></label>
            <label><span>"To"</span><input type="time"
                prop:value=move || context.end_clock.get()
                on:input=move |event| context.end_clock.set(event_target_value(&event))
            /></label>
        </div>
    }
}

pub(crate) fn select_calendar_day(context: &RecordingContext, day_start: f64) {
    let selection = select_calendar_range(context.calendar_selection.get_untracked(), day_start);
    let (Some(start_time), Some(end_time)) = (
        local_day_time(selection.start_day, &context.start_clock.get_untracked()),
        local_day_time(selection.end_day, &context.end_clock.get_untracked()),
    ) else {
        context.selection_error.set(Some(
            "Enter both times as 24-hour HH:MM before choosing a date.".to_owned(),
        ));
        return;
    };
    if start_time >= end_time {
        context.selection_error.set(Some(
            "The end time must be later than the start time.".to_owned(),
        ));
        return;
    }

    context.calendar_selection.set(Some(selection));
    context.load(start_time, end_time);
}

#[component]
pub(crate) fn RecordingPlayback() -> impl IntoView {
    let context = expect_context::<RecordingContext>();
    move || {
        if let Some(event_id) = context.selected_event.get() {
            view! { <EventQueryDialog event_id/> }.into_any()
        } else if let Some(range) = context.recording_range.get() {
            if context.recording_camera.get() == ALL_CAMERAS {
                view! {
                    <AllCamerasPlayback
                        start_time=range.start_time
                        end_time=range.end_time
                        cameras=context.cameras
                        review_activity=context.review_activity
                        motion=context.window_motion
                    />
                }
                .into_any()
            } else {
                view! { <RangePlayback range/> }.into_any()
            }
        } else {
            view! { <Status
                heading="Choose a time range"
                detail="Load continuous footage above, or choose a recent event."
                glyph=StatusGlyph::Event
            /> }
            .into_any()
        }
    }
}

/// The review an `event` query opens, shown in the same dialog a card click opens.
/// Closing the dialog returns the page to its range or prompt state.
#[component]
fn EventQueryDialog(event_id: i64) -> impl IntoView {
    let context = expect_context::<RecordingContext>();
    let detail = LocalResource::new(move || crate::api::fetch_event_detail(event_id));
    let card = RwSignal::new(None::<ActivityCard>);
    let opened = RwSignal::new(false);
    Effect::new(move |_| {
        if let Some(Ok(review)) = detail.get() {
            card.set(Some(card_from_event_review(review)));
            opened.set(true);
        }
    });
    Effect::new(move |_| {
        if opened.get() && card.get().is_none() {
            context.selected_event.set(None);
        }
    });
    view! {
        {move || card.get().map_or_else(
            || match detail.get() {
                Some(Err(error)) => view! { <>
                    <p class="recording-error" role="alert">{error}</p>
                    <button type="button" on:click=move |_| context.selected_event.set(None)
                    >"Close"</button>
                </> }.into_any(),
                _ => view! { <Status
                    heading="Checking availability"
                    detail="Asking the server for this event's recording."
                    glyph=StatusGlyph::Recording
                /> }.into_any(),
            },
            |review| view! { <ReviewPlayback review selected_review=card/> }.into_any(),
        )}
    }
}

#[component]
fn RangePlayback(range: RecordingRange) -> impl IntoView {
    let context = expect_context::<RecordingContext>();
    let heading = format!("{} recording", range.camera);
    let detail = format!(
        "{} – {}",
        format_event_time(range.start_time),
        format_event_time(range.end_time),
    );
    let downloads = context.downloads;
    view! {
        <div class="playback-heading"><h2>{heading}</h2><p>{detail}</p></div>
        {move || match (
            context.recording_clips.get(),
            context.review_activity.get(),
            context.window_motion.get(),
        ) {
            (None, _, _) | (_, None, _) | (_, _, None) => view! { <Status
                heading="Loading recordings"
                detail="Checking retained footage and activity in the selected range."
                glyph=StatusGlyph::Recording
            /> }.into_any(),
            (Some(Err(error)), _, _) | (_, Some(Err(error)), _) | (_, _, Some(Err(error))) => {
                view! { <p class="recording-error" role="alert">{error}</p> }.into_any()
            }
            (Some(Ok(media)), _, _) if media.clips.is_empty() => view! {
                <p class="recording-error" role="alert">
                    "There are no retained recordings for this camera and time range."
                </p>
            }.into_any(),
            (Some(Ok(media)), Some(Ok(reviews)), Some(Ok(motion))) => view! {
                <RecordingTimeline
                    range_start=range.start_time
                    range_end=range.end_time
                    camera=range.camera.clone()
                    clips=media.clips
                    motion_ranges=motion
                    reviews
                />
                {move || context.playback_failed.get().then(|| view! {
                    <p class="recording-error" role="alert">
                        "One or more recordings could not be loaded."
                    </p>
                })}
            }.into_any(),
        }}
        <DownloadOffers selection=downloads/>
    }
}

#[cfg(test)]
mod tests {
    use super::{OpenPlan, RecentList, event_id_in_query, plan_review_open};
    use crate::api::{ActivityReviewMedia, EventReview};
    use corvette_api::{MediaLink, ReviewSeverity};

    #[test]
    fn the_query_reads_the_event_id_and_refuses_what_it_cannot_read() {
        assert_eq!(event_id_in_query("?event=7"), Some(7));
        assert_eq!(event_id_in_query("?camera=a&event=7"), Some(7));
        assert_eq!(event_id_in_query("?event=7&x=1"), Some(7));
        assert_eq!(event_id_in_query("event=7"), Some(7));
        assert_eq!(event_id_in_query("?event=-12"), Some(-12));
        assert_eq!(event_id_in_query("?event=7&event=9"), Some(7));
        assert_eq!(event_id_in_query("?event=abc"), None);
        assert_eq!(event_id_in_query("?event="), None);
        assert_eq!(event_id_in_query("?event=abc&event=7"), None);
        assert_eq!(event_id_in_query(""), None);
        assert_eq!(event_id_in_query("?camera=a"), None);
    }

    fn list_review(id: i64) -> EventReview {
        EventReview {
            id,
            camera: "front".to_owned(),
            severity: ReviewSeverity::Detection,
            start: 100.0,
            end: None,
            labels: Vec::new(),
            media: ActivityReviewMedia {
                clip: Some(MediaLink {
                    url: format!("/m/{id}"),
                }),
                snapshot: None,
            },
        }
    }

    #[test]
    fn a_review_the_list_holds_is_selected_without_a_second_request() {
        let list = RecentList::Complete(vec![list_review(7), list_review(8)]);
        assert!(
            matches!(
                plan_review_open(Some(7), list, None),
                OpenPlan::Select(review) if review.id == 7
            ),
            "the list's own review must be the one opened"
        );
    }

    #[test]
    fn a_review_outside_the_finished_list_is_fetched_by_id() {
        let list = RecentList::Complete(vec![list_review(8)]);
        assert!(
            matches!(
                plan_review_open(Some(7), list, None),
                OpenPlan::FetchById(7)
            ),
            "an older review must still open"
        );
    }

    #[test]
    fn a_failed_list_still_opens_the_linked_review_by_id() {
        assert!(
            matches!(
                plan_review_open(Some(7), RecentList::Failed, None),
                OpenPlan::FetchById(7)
            ),
            "a failed list must not leave the link unopened"
        );
    }

    #[test]
    fn a_link_opens_once_and_never_after_the_user_moved_on() {
        let list = RecentList::Complete(vec![list_review(8)]);
        assert!(matches!(
            plan_review_open(Some(7), list, Some(7)),
            OpenPlan::Nothing
        ));
    }

    #[test]
    fn no_event_id_in_the_query_opens_nothing() {
        let list = RecentList::Complete(vec![list_review(8)]);
        assert!(matches!(
            plan_review_open(None, list, None),
            OpenPlan::Nothing
        ));
    }
}
