//! The activity model built from Corvette reviews and sampled motion buckets.

use std::cell::RefCell;
use std::rc::Rc;

use corvette_api::{ClipLinkAnswer, ReviewSegment, ReviewSeverity};
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Event, HtmlVideoElement};

use crate::api::{ActivityMotion, ActivityReview};
use crate::expanded_view::ensure_hls_script_loaded;
use crate::local_time::format_event_time;
use crate::media::RecordingRange;
use crate::shell::{Status, StatusGlyph};

pub(crate) const RECENT_ACTIVITY_HOURS: u32 = 6;

/// Width of a motion bucket, so the span a sample stands for; the server
/// buckets at the same width its response names in `motion_bucket_seconds`.
pub(crate) const MOTION_BUCKET_SECONDS: u32 = 30;

/// One motion card's picture window: one `clip-link` request answers its still.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MotionWindow {
    pub camera: String,
    pub start: f64,
    pub end: f64,
}

impl MotionWindow {
    pub(crate) fn key(&self) -> String {
        format!("{}|{}|{}", self.camera, self.start, self.end)
    }
}

/// One card in the activity list: a review, or one consolidated motion range.
#[derive(Clone, Debug)]
pub(crate) struct ActivityCard {
    pub camera: String,
    pub start: f64,
    pub end: Option<f64>,
    pub severity: ReviewSeverity,
    pub labels: Vec<String>,
    pub picture: CardPicture,
}

#[derive(Clone, Debug)]
pub(crate) enum CardPicture {
    /// A review carries its issued snapshot, or none when no piece covers it.
    Snapshot { review_id: i64, url: Option<String> },
    /// A motion range's picture arrives from one clip-link request per window.
    MotionThumb(MotionWindow),
}

impl ActivityCard {
    fn from_review(review: ActivityReview) -> Self {
        Self {
            camera: review.camera,
            start: review.start,
            end: review.end,
            severity: review.severity,
            labels: review.labels,
            picture: CardPicture::Snapshot {
                review_id: review.id,
                url: review.media.snapshot.map(|snapshot| snapshot.url),
            },
        }
    }

    fn from_motion_range(range: RecordingRange) -> Self {
        Self {
            camera: range.camera.clone(),
            start: range.start_time,
            end: Some(range.end_time),
            severity: ReviewSeverity::SignificantMotion,
            labels: Vec::new(),
            picture: CardPicture::MotionThumb(MotionWindow {
                camera: range.camera,
                start: range.start_time,
                end: range.end_time,
            }),
        }
    }
}

#[component]
pub(crate) fn ActivityFilters(filter: RwSignal<ActivityFilter>) -> impl IntoView {
    view! {
        <div class="activity-filters" aria-label="Recent event type">
            {ActivityFilter::ALL.map(|choice| view! {
                <button
                    type="button"
                    class:active=move || filter.get() == choice
                    aria-pressed=move || (filter.get() == choice).to_string()
                    on:click=move |_| filter.set(choice)
                >{choice.label()}</button>
            })}
        </div>
    }
}

#[derive(Clone, Copy)]
pub(crate) enum EventListLayout {
    Compact,
    Complete,
}

/// Events a compact list shows before the reader asks for the rest; the hidden
/// count and the per-card rule both read this, so they cannot disagree.
const COMPACT_EVENT_LIMIT: usize = 4;

#[component]
pub(crate) fn ReviewEventList(
    events: Vec<ActivityCard>,
    filter: RwSignal<ActivityFilter>,
    layout: EventListLayout,
    empty_heading: String,
) -> impl IntoView {
    let expanded = RwSignal::new(false);
    let selected_review = RwSignal::new(None::<ActivityCard>);
    let thumb_windows = motion_thumb_plan(&events);
    let thumbs = LocalResource::new(move || {
        let windows = thumb_windows.clone();
        async move { crate::api::fetch_motion_thumbs(windows).await }
    });
    move || {
        let events = review_events_for_filter(events.clone(), filter.get());
        if events.is_empty() {
            return view! { <Status
                heading=empty_heading.clone()
                detail="No matching review activity during this period."
                glyph=StatusGlyph::Event
            /> }
            .into_any();
        }
        let hidden_event_count = match layout {
            EventListLayout::Compact => events.len().saturating_sub(COMPACT_EVENT_LIMIT),
            EventListLayout::Complete => 0,
        };
        let stills = thumbs.get().unwrap_or_default();
        view! {
            <div class="event-grid" aria-label="Events">
                {events.into_iter().enumerate().map(|(index, event)| {
                    let picture = match &event.picture {
                        CardPicture::Snapshot { url, .. } => url.clone(),
                        CardPicture::MotionThumb(window) => stills
                            .get(&window.key())
                            .cloned()
                            .flatten(),
                    };
                    let detail = activity_card_title(&event);
                    let picture_alt = format!("{detail} activity from {}", event.camera);
                    let event_for_selection = event.clone();
                    view! {
                        <article
                            class="event-card"
                            class:mobile-hidden=move || {
                                hidden_event_count > 0
                                    && index >= COMPACT_EVENT_LIMIT
                                    && !expanded.get()
                            }
                        >
                            <button
                                class="event-card-link"
                                type="button"
                                on:click=move |_| selected_review.set(Some(event_for_selection.clone()))
                            >
                                // A card with no picture keeps the `img` slot
                                // with its alt text, as a failed load renders today.
                                <img src=picture alt=picture_alt loading="lazy"/>
                                <div class="event-card-body">
                                    <div class="event-card-heading">
                                        <h2>{detail}</h2>
                                        <span>{format_event_time(event.start)}</span>
                                    </div>
                                    <p>{event.camera}</p>
                                    <p class=format!(
                                        "event-severity {}",
                                        severity_class(event.severity),
                                    )>{severity_label(event.severity)}</p>
                                </div>
                            </button>
                        </article>
                    }
                }).collect_view()}
            </div>
            {(hidden_event_count > 0).then(|| view! {
                <button
                    class="event-toggle"
                    type="button"
                    aria-expanded=move || expanded.get().to_string()
                    on:click=move |_| expanded.update(|is_expanded| *is_expanded = !*is_expanded)
                >{move || if expanded.get() {
                    "Show fewer events".to_owned()
                } else {
                    format!("Show {hidden_event_count} more events")
                }}</button>
            })}
            {selected_review.get().map(|review| view! {
                <ReviewPlayback review selected_review/>
            })}
        }
        .into_any()
    }
}

#[component]
fn ReviewPlayback(
    review: ActivityCard,
    selected_review: RwSignal<Option<ActivityCard>>,
) -> impl IntoView {
    let close_button = NodeRef::<leptos::html::Button>::new();
    Effect::new(move |_| {
        if let Some(button) = close_button.get() {
            _ = button.focus();
        }
    });
    let camera = review.camera.clone();
    let start_time = review.start;
    let end_time = review.end.unwrap_or_else(|| js_sys::Date::now() / 1_000.0);
    let picture = review.picture.clone();
    let clip = LocalResource::new(move || {
        let camera = camera.clone();
        let picture = picture.clone();
        async move {
            match picture {
                CardPicture::MotionThumb(window) => motion_outcome(
                    &crate::api::fetch_clip_link(
                        &window.camera,
                        window.start,
                        window.end,
                        crate::api::MOTION_STILL_HEIGHT,
                    )
                    .await,
                ),
                CardPicture::Snapshot { review_id, .. } => {
                    let (after, before) = clip_query_range(start_time, end_time);
                    clip_outcome(
                        &crate::api::fetch_activity_reviews(&camera, after, before).await,
                        review_id,
                    )
                }
            }
        }
    });
    let heading = activity_card_title(&review);
    view! {
        <div
            class="playback-modal"
            on:click=move |_| selected_review.set(None)
            on:keydown=move |event| {
                if event.key() == "Escape" {
                    selected_review.set(None);
                }
            }
        >
            <section
                class="review-playback"
                role="dialog"
                aria-modal="true"
                aria-label="Selected event playback"
                on:click=|event| event.stop_propagation()
            >
                <div class="recording-heading playback-heading">
                    <div><h2>{heading}</h2><p>{format_event_time(review.start)}</p></div>
                    <button
                        type="button"
                        node_ref=close_button
                        on:click=move |_| selected_review.set(None)
                    >"Close"</button>
                </div>
                {move || match clip.get() {
                    None => view! { <Status
                        heading="Checking availability"
                        detail="Asking the server for this alert's clip."
                        glyph=StatusGlyph::Recording
                    /> }.into_any(),
                    Some(ClipOutcome::Playable(url)) => view! { <ClipPlayer url=url/> }.into_any(),
                    Some(outcome) => view! {
                        <>
                            <p class="recording-error" role="alert">{outcome.message()}</p>
                            <button
                                type="button"
                                on:click=move |_| clip.refetch()
                            >"Retry"</button>
                        </>
                    }.into_any(),
                }}
            </section>
        </div>
    }
}

#[component]
fn ClipPlayer(url: String) -> impl IntoView {
    let attempt = RwSignal::new(0u32);
    let failed = RwSignal::new(false);
    view! {
        // Keyed so a retry builds a new element: a plain reactive block reuses the
        // same <video>, keeping what the failed attempt left on it.
        <For
            each=move || [attempt.get()]
            key=|attempt| *attempt
            children=move |_| view! { <ClipVideo url=url.clone() failed/> }
        />
        {move || failed.get().then(|| view! {
            <>
                <p class="recording-error" role="alert">
                    "This clip did not play in this browser."
                </p>
                <button
                    type="button"
                    on:click=move |_| {
                        failed.set(false);
                        attempt.update(|attempt| *attempt += 1);
                    }
                >"Retry"</button>
            </>
        })}
    }
}

#[component]
fn ClipVideo(url: String, failed: RwSignal<bool>) -> impl IntoView {
    let video_ref = NodeRef::<leptos::html::Video>::new();
    let ladder = StoredValue::new_local(None::<ClipLadder>);
    let playlist_url = url.clone();
    Effect::new(move |_| {
        let Some(video) = video_ref.get() else {
            return;
        };
        ladder.set_value(Some(ClipLadder::start(
            &video,
            playlist_url.clone(),
            failed.write_only(),
        )));
    });
    on_cleanup(move || {
        if let Some(Some(ladder)) = ladder.try_update_value(Option::take) {
            drop(ladder);
        }
    });
    view! {
        <video
            class="recording-player"
            data-rotate-fullscreen=""
            data-clip-url=url
            controls
            autoplay
            playsinline
            node_ref=video_ref
        >"This browser cannot play the event recording."</video>
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipRung {
    WaitingForScript,
    HlsJs,
    Native,
    Failed,
}

struct ClipLadderState {
    stopped: bool,
    rung: ClipRung,
    video: HtmlVideoElement,
    playlist_url: String,
    hls_instance: JsValue,
    on_hls_error: Option<Closure<dyn FnMut(JsValue, JsValue)>>,
    on_video_error: Option<Closure<dyn FnMut(Event)>>,
    playback_failed: WriteSignal<bool>,
}

/// Every `Closure` handed to hls.js or the element stays in the ladder until the ladder itself
/// drops: freeing a `Closure` while JavaScript is inside its call would crash the page.
struct ClipLadder {
    state: Rc<RefCell<ClipLadderState>>,
}

impl ClipLadder {
    fn start(
        video: &HtmlVideoElement,
        playlist_url: String,
        playback_failed: WriteSignal<bool>,
    ) -> Self {
        let state = Rc::new(RefCell::new(ClipLadderState {
            stopped: false,
            rung: ClipRung::WaitingForScript,
            video: video.clone(),
            playlist_url,
            hls_instance: JsValue::UNDEFINED,
            on_hls_error: None,
            on_video_error: None,
            playback_failed,
        }));
        let on_video_error = {
            let shared = Rc::clone(&state);
            Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
                let Ok(mut state) = shared.try_borrow_mut() else {
                    return;
                };
                if state.stopped {
                    return;
                }
                match state.rung {
                    ClipRung::WaitingForScript | ClipRung::Failed => {}
                    ClipRung::HlsJs => start_native(&mut state),
                    ClipRung::Native => {
                        state.rung = ClipRung::Failed;
                        state.playback_failed.set(true);
                    }
                }
            })
        };
        video.set_onerror(Some(on_video_error.as_ref().unchecked_ref()));
        state.borrow_mut().on_video_error = Some(on_video_error);
        let state_for_script = Rc::clone(&state);
        ensure_hls_script_loaded(move || start_hls_rung(&state_for_script));
        Self { state }
    }
}

impl Drop for ClipLadder {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        state.stopped = true;
        state.video.set_onerror(None);
        if let Ok(destroy) =
            js_sys::Reflect::get(&state.hls_instance, &JsValue::from_str("destroy"))
                .and_then(wasm_bindgen::JsCast::dyn_into::<js_sys::Function>)
        {
            let _ = destroy.call0(&state.hls_instance);
        }
        state.hls_instance = JsValue::UNDEFINED;
        state.on_hls_error = None;
        state.on_video_error = None;
    }
}

fn start_hls_rung(state: &Rc<RefCell<ClipLadderState>>) {
    let mut borrowed = state.borrow_mut();
    // The script can finish loading after the dialog closed or Retry re-mounted: a stopped
    // ladder ignores it.
    if borrowed.stopped {
        return;
    }
    borrowed.rung = ClipRung::HlsJs;
    let Some(window) = web_sys::window() else {
        return;
    };
    // No `Hls.isSupported()` gate: its codec detection is unreliable on iOS; a fatal error
    // falls to the native rung instead.
    let Ok(hls_ctor) = js_sys::Reflect::get(&window, &JsValue::from_str("Hls"))
        .and_then(wasm_bindgen::JsCast::dyn_into::<js_sys::Function>)
    else {
        start_native(&mut borrowed);
        return;
    };
    // `preferManagedMediaSource: true` overrides hls.js's shipped default, which picks the
    // plain `MediaSource` global on iOS 17.1+ instead of the working `ManagedMediaSource`.
    let config = js_sys::Object::new();
    let _ = js_sys::Reflect::set(
        &config,
        &JsValue::from_str("preferManagedMediaSource"),
        &JsValue::TRUE,
    );
    let Ok(hls_instance) = js_sys::Reflect::construct(&hls_ctor, &js_sys::Array::of1(&config))
    else {
        start_native(&mut borrowed);
        return;
    };
    let on_hls_error = {
        let shared = Rc::clone(state);
        Closure::<dyn FnMut(JsValue, JsValue)>::new(move |_event: JsValue, data: JsValue| {
            let Ok(mut inner) = shared.try_borrow_mut() else {
                return;
            };
            if inner.stopped || inner.rung != ClipRung::HlsJs {
                return;
            }
            let fatal = js_sys::Reflect::get(&data, &JsValue::from_str("fatal"))
                .ok()
                .is_some_and(|value| value.is_truthy());
            if fatal {
                start_native(&mut inner);
            }
        })
    };
    if let Ok(on_fn) = js_sys::Reflect::get(&hls_instance, &JsValue::from_str("on"))
        .and_then(wasm_bindgen::JsCast::dyn_into::<js_sys::Function>)
    {
        // "hlsError" is the literal wire value of `Hls.Events.ERROR`.
        let _ = on_fn.call2(
            &hls_instance,
            &JsValue::from_str("hlsError"),
            on_hls_error.as_ref().unchecked_ref(),
        );
    }
    borrowed.on_hls_error = Some(on_hls_error);
    borrowed.hls_instance = hls_instance.clone();
    if let Ok(attach_media) = js_sys::Reflect::get(&hls_instance, &JsValue::from_str("attachMedia"))
        .and_then(wasm_bindgen::JsCast::dyn_into::<js_sys::Function>)
    {
        let _ = attach_media.call1(&hls_instance, &borrowed.video);
    }
    if let Ok(load_source) = js_sys::Reflect::get(&hls_instance, &JsValue::from_str("loadSource"))
        .and_then(wasm_bindgen::JsCast::dyn_into::<js_sys::Function>)
    {
        let _ = load_source.call1(&hls_instance, &JsValue::from_str(&borrowed.playlist_url));
    }
    let _ = borrowed.video.play();
}

/// Advanced to from the fatal `hlsError` handler or the element's `error` handler. The
/// element's `error` handler is what detects a native rung that fails.
fn start_native(state: &mut ClipLadderState) {
    state.rung = ClipRung::Native;
    // hls.js's destroy() also unbinds every listener it owns, including this ladder's own
    // `"hlsError"` subscription, so no separate `off()` is needed.
    if let Ok(destroy) = js_sys::Reflect::get(&state.hls_instance, &JsValue::from_str("destroy"))
        .and_then(wasm_bindgen::JsCast::dyn_into::<js_sys::Function>)
    {
        let _ = destroy.call0(&state.hls_instance);
    }
    state.hls_instance = JsValue::UNDEFINED;
    if state
        .video
        .can_play_type("application/vnd.apple.mpegurl")
        .is_empty()
    {
        state.rung = ClipRung::Failed;
        state.playback_failed.set(true);
        return;
    }
    state.video.set_src(&state.playlist_url);
    let _ = state.video.play();
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClipOutcome {
    Playable(String),
    NoRecording,
    NotReturned,
    InProgress,
    LoadFailed,
}

impl ClipOutcome {
    const fn message(&self) -> &'static str {
        match self {
            Self::Playable(_) => "",
            Self::NoRecording => "There is no recording available for this alert.",
            Self::NotReturned => "The server did not return this alert.",
            Self::InProgress => "This alert is still in progress and has no recording to play yet.",
            Self::LoadFailed => "Could not load this alert's clip.",
        }
    }
}

fn clip_outcome(reviews: &Result<Vec<ActivityReview>, String>, review_id: i64) -> ClipOutcome {
    let Ok(reviews) = reviews else {
        return ClipOutcome::LoadFailed;
    };
    let Some(review) = reviews.iter().find(|review| review.id == review_id) else {
        return ClipOutcome::NotReturned;
    };
    if let Some(clip) = &review.media.clip {
        return ClipOutcome::Playable(clip.url.clone());
    }
    if review.end.is_none() {
        return ClipOutcome::InProgress;
    }
    ClipOutcome::NoRecording
}

fn motion_outcome(link: &Result<Option<ClipLinkAnswer>, String>) -> ClipOutcome {
    match link {
        Ok(Some(link)) => ClipOutcome::Playable(link.url.clone()),
        Ok(None) => ClipOutcome::NoRecording,
        Err(_) => ClipOutcome::LoadFailed,
    }
}

/// The window Frigate's own interface plays an alert of no stored length.
const MIN_QUERY_SECONDS: f64 = 8.0;

/// The `after`/`before` range for an alert's clip query: when the stored end
/// is not after the start, widen to the minimum window from the start.
fn clip_query_range(start: f64, end: f64) -> (f64, f64) {
    if end <= start {
        (start, start + MIN_QUERY_SECONDS)
    } else {
        (start, end)
    }
}

fn review_events_for_filter(
    events: Vec<ActivityCard>,
    filter: ActivityFilter,
) -> Vec<ActivityCard> {
    events
        .into_iter()
        .filter(|event| filter.keeps(event.severity))
        .collect()
}

pub(crate) fn review_and_motion_events(
    reviews: Vec<ActivityReview>,
    motion: &[ActivityMotion],
) -> Vec<ActivityCard> {
    let mut cards = reviews
        .into_iter()
        .map(ActivityCard::from_review)
        .collect::<Vec<_>>();
    cards.extend(
        consolidated_motion_ranges(motion)
            .into_iter()
            .map(ActivityCard::from_motion_range),
    );
    cards.sort_by(|left, right| right.start.total_cmp(&left.start));
    cards
}

/// The distinct motion-card windows, one clip-link request each.
fn motion_thumb_plan(cards: &[ActivityCard]) -> Vec<MotionWindow> {
    let mut seen = std::collections::HashSet::new();
    cards
        .iter()
        .filter_map(|card| match &card.picture {
            CardPicture::MotionThumb(window) if seen.insert(window.key()) => Some(window.clone()),
            _ => None,
        })
        .collect()
}

fn consolidated_motion_ranges(motion: &[ActivityMotion]) -> Vec<RecordingRange> {
    let mut ranges = motion
        .iter()
        .filter(|bucket| bucket.level > 0)
        .flat_map(|bucket| {
            let start_time = bucket.start;
            bucket.cameras.iter().map(move |camera| RecordingRange {
                camera: camera.clone(),
                start_time,
                end_time: start_time + f64::from(MOTION_BUCKET_SECONDS),
            })
        })
        .collect::<Vec<_>>();
    ranges.sort_by(|left, right| {
        left.camera
            .cmp(&right.camera)
            .then_with(|| left.start_time.total_cmp(&right.start_time))
    });

    let mut consolidated = Vec::<RecordingRange>::new();
    for range in ranges {
        match consolidated.last_mut() {
            Some(previous) if motion_ranges_touch(previous, &range) => {
                previous.end_time = previous.end_time.max(range.end_time);
            }
            _ => consolidated.push(range),
        }
    }
    consolidated
}

fn motion_ranges_touch(previous: &RecordingRange, next: &RecordingRange) -> bool {
    let same_camera = previous.camera == next.camera;
    let intervals_touch = next.start_time <= previous.end_time;
    same_camera && intervals_touch
}

pub(crate) fn review_event_day_severity(
    reviews: &[ActivityReview],
    day_start: f64,
    day_end: f64,
) -> Option<ReviewSeverity> {
    day_severity_from_ranges(
        reviews
            .iter()
            .map(|review| (review.start, review.end, review.severity)),
        day_start,
        day_end,
    )
}

pub(crate) fn recent_activity_empty_heading() -> String {
    format!("No events in the last {RECENT_ACTIVITY_HOURS} hours")
}

/// The card title is its first label, else the severity word.
fn activity_card_title(card: &ActivityCard) -> String {
    card.labels
        .first()
        .cloned()
        .unwrap_or_else(|| severity_label(card.severity).to_owned())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ActivityFilter {
    #[default]
    AlertsAndDetections,
    All,
    SignificantMotion,
    Detection,
    Alert,
}

impl ActivityFilter {
    pub(crate) const ALL: [Self; 5] = [
        Self::AlertsAndDetections,
        Self::All,
        Self::Alert,
        Self::Detection,
        Self::SignificantMotion,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::AlertsAndDetections => "Alerts and detections",
            Self::All => "All",
            Self::SignificantMotion => "Motion",
            Self::Detection => "Detections",
            Self::Alert => "Alerts",
        }
    }

    pub(crate) const fn keeps(self, severity: ReviewSeverity) -> bool {
        match self {
            Self::All => true,
            Self::AlertsAndDetections => {
                matches!(severity, ReviewSeverity::Alert | ReviewSeverity::Detection)
            }
            Self::SignificantMotion => matches!(severity, ReviewSeverity::SignificantMotion),
            Self::Detection => matches!(severity, ReviewSeverity::Detection),
            Self::Alert => matches!(severity, ReviewSeverity::Alert),
        }
    }
}

pub(crate) fn day_severity(
    reviews: &[ReviewSegment],
    day_start: f64,
    day_end: f64,
) -> Option<ReviewSeverity> {
    day_severity_from_ranges(
        reviews
            .iter()
            .map(|review| (review.start_time, review.end_time, review.severity)),
        day_start,
        day_end,
    )
}

fn day_severity_from_ranges(
    ranges: impl Iterator<Item = (f64, Option<f64>, ReviewSeverity)>,
    day_start: f64,
    day_end: f64,
) -> Option<ReviewSeverity> {
    ranges
        .filter(|(start_time, end_time, _)| {
            *start_time < day_end && end_time.unwrap_or(day_end) > day_start
        })
        .map(|(_, _, severity)| severity)
        .reduce(ReviewSeverity::highest)
}

pub(crate) const fn severity_class(severity: ReviewSeverity) -> &'static str {
    match severity {
        ReviewSeverity::SignificantMotion => "activity-motion",
        ReviewSeverity::Detection => "activity-detection",
        ReviewSeverity::Alert => "activity-alert",
    }
}

pub(crate) const fn severity_label(severity: ReviewSeverity) -> &'static str {
    match severity {
        ReviewSeverity::SignificantMotion => "Motion",
        ReviewSeverity::Detection => "Detection",
        ReviewSeverity::Alert => "Alert",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ActivityReviewMedia;
    use corvette_api::{ClipLinkAnswer, MediaLink};

    #[test]
    fn day_uses_the_highest_overlapping_review_severity() {
        let reviews = [
            ReviewSegment {
                camera: "front".to_owned(),
                start_time: 90.0,
                end_time: Some(110.0),
                severity: ReviewSeverity::Detection,
            },
            ReviewSegment {
                camera: "front".to_owned(),
                start_time: 120.0,
                end_time: Some(130.0),
                severity: ReviewSeverity::Alert,
            },
            ReviewSegment {
                camera: "front".to_owned(),
                start_time: 140.0,
                end_time: Some(210.0),
                severity: ReviewSeverity::SignificantMotion,
            },
        ];

        assert_eq!(
            day_severity(&reviews, 100.0, 200.0),
            Some(ReviewSeverity::Alert)
        );
        assert_eq!(day_severity(&reviews, 220.0, 230.0), None);
    }

    fn card(severity: ReviewSeverity) -> ActivityCard {
        ActivityCard {
            camera: "front".to_owned(),
            start: 100.0,
            end: Some(110.0),
            severity,
            labels: Vec::new(),
            picture: CardPicture::Snapshot {
                review_id: 1,
                url: None,
            },
        }
    }

    fn kept_severities(cards: &[ActivityCard]) -> Vec<ReviewSeverity> {
        cards.iter().map(|card| card.severity).collect()
    }

    #[test]
    fn recent_activity_filter_keeps_only_the_selected_severity() {
        let cards = || {
            [
                card(ReviewSeverity::Alert),
                card(ReviewSeverity::Detection),
                card(ReviewSeverity::SignificantMotion),
            ]
            .into_iter()
            .collect::<Vec<_>>()
        };

        assert_eq!(
            kept_severities(&review_events_for_filter(cards(), ActivityFilter::All)),
            [
                ReviewSeverity::Alert,
                ReviewSeverity::Detection,
                ReviewSeverity::SignificantMotion
            ]
        );
        assert_eq!(
            kept_severities(&review_events_for_filter(cards(), ActivityFilter::Alert)),
            [ReviewSeverity::Alert]
        );
        assert_eq!(
            kept_severities(&review_events_for_filter(
                cards(),
                ActivityFilter::AlertsAndDetections
            )),
            [ReviewSeverity::Alert, ReviewSeverity::Detection]
        );
        assert_eq!(
            ActivityFilter::default(),
            ActivityFilter::AlertsAndDetections
        );
        assert_eq!(
            recent_activity_empty_heading(),
            "No events in the last 6 hours"
        );
    }

    #[test]
    fn card_title_is_the_first_label_or_else_the_severity_word() {
        let mut labeled = card(ReviewSeverity::Detection);
        labeled.labels = ["person".to_owned(), "cat".to_owned()].into();
        assert_eq!(activity_card_title(&labeled), "person");
        assert_eq!(activity_card_title(&card(ReviewSeverity::Alert)), "Alert");
        assert_eq!(
            activity_card_title(&card(ReviewSeverity::SignificantMotion)),
            "Motion"
        );
    }

    #[test]
    fn day_severity_uses_the_reviews_overlapping_the_day() {
        let reviews = [activity_review(1, Some(110.0), None), {
            let mut later = activity_review(2, Some(210.0), None);
            later.start = 140.0;
            later.severity = ReviewSeverity::Detection;
            later
        }];
        assert_eq!(
            review_event_day_severity(&reviews, 90.0, 120.0),
            Some(ReviewSeverity::Alert)
        );
        assert_eq!(review_event_day_severity(&reviews, 220.0, 230.0), None);
    }

    #[test]
    fn motion_cards_plan_one_thumb_request_per_window() {
        let window = MotionWindow {
            camera: "front".to_owned(),
            start: 100.0,
            end: 130.0,
        };
        let motion = ActivityCard {
            camera: "front".to_owned(),
            start: 100.0,
            end: Some(130.0),
            severity: ReviewSeverity::SignificantMotion,
            labels: Vec::new(),
            picture: CardPicture::MotionThumb(window.clone()),
        };
        let planned = motion_thumb_plan(&[motion.clone(), motion, card(ReviewSeverity::Alert)]);
        assert_eq!(planned, [window]);
    }

    #[test]
    fn reviews_and_motion_merge_into_cards_newest_first() {
        let reviews = vec![activity_review(7, Some(110.0), None)];
        let motion = [ActivityMotion {
            start: 200.0,
            level: 2,
            cameras: vec!["front".to_owned()],
        }];
        let cards = review_and_motion_events(reviews, &motion);
        assert_eq!(
            cards.iter().map(|card| card.start).collect::<Vec<_>>(),
            [200.0, 100.0]
        );
        assert!(matches!(cards[0].picture, CardPicture::MotionThumb(_)));
    }

    #[test]
    fn decodes_the_corvette_backing_activity_answer() {
        let body = r#"{
            "after": 100, "before": 200, "motion_bucket_seconds": 30,
            "reviews": [{
                "id": 7, "camera": "front", "severity": "alert",
                "start": 150.5, "end": null, "labels": ["cat", "person"],
                "media": {
                    "clip": {"url": "/corvette/api/v1/media/front/start/150/end/160/master.m3u8"},
                    "snapshot": {"url": "/corvette/api/v1/media/front/start/150/end/160/still.jpg?height=360"}
                }
            }],
            "motion": [{"start": 150, "level": 4, "cameras": ["front"]}]
        }"#;
        let answer: crate::api::ActivityAnswer =
            serde_json::from_str(body).expect("the contract shape decodes");
        assert_eq!(answer.reviews.len(), 1);
        let review = &answer.reviews[0];
        assert_eq!(review.id, 7);
        assert_eq!(review.severity, ReviewSeverity::Alert);
        assert_eq!(review.end, None);
        assert_eq!(review.labels, ["cat", "person"]);
        assert_eq!(
            review.media.clip.as_ref().map(|link| link.url.as_str()),
            Some("/corvette/api/v1/media/front/start/150/end/160/master.m3u8")
        );
        assert_eq!(
            review.media.snapshot.as_ref().map(|link| link.url.as_str()),
            Some("/corvette/api/v1/media/front/start/150/end/160/still.jpg?height=360")
        );
        assert_eq!(
            answer.motion,
            [ActivityMotion {
                start: 150.0,
                level: 4,
                cameras: vec!["front".to_owned()],
            }]
        );
    }

    #[test]
    fn adjacent_motion_buckets_merge_per_camera_but_gaps_remain() {
        let motion = [
            ActivityMotion {
                start: 100.0,
                level: 10,
                cameras: vec!["front".to_owned(), "back".to_owned()],
            },
            ActivityMotion {
                start: 130.0,
                level: 20,
                cameras: vec!["front".to_owned()],
            },
            ActivityMotion {
                start: 160.0,
                level: 0,
                cameras: Vec::new(),
            },
            ActivityMotion {
                start: 190.0,
                level: 30,
                cameras: vec!["front".to_owned()],
            },
        ];

        assert_eq!(
            consolidated_motion_ranges(&motion),
            [
                RecordingRange {
                    camera: "back".to_owned(),
                    start_time: 100.0,
                    end_time: 130.0,
                },
                RecordingRange {
                    camera: "front".to_owned(),
                    start_time: 100.0,
                    end_time: 160.0,
                },
                RecordingRange {
                    camera: "front".to_owned(),
                    start_time: 190.0,
                    end_time: 220.0,
                },
            ]
        );
    }

    fn activity_review(id: i64, end: Option<f64>, clip: Option<&str>) -> ActivityReview {
        ActivityReview {
            id,
            camera: "front".to_owned(),
            severity: ReviewSeverity::Alert,
            start: 100.0,
            end,
            labels: Vec::new(),
            media: ActivityReviewMedia {
                clip: clip.map(|url| MediaLink {
                    url: url.to_owned(),
                }),
                snapshot: None,
            },
        }
    }

    type Reviews = Result<Vec<ActivityReview>, String>;

    #[test]
    fn clip_outcome_gives_the_matching_review_its_link() {
        let reviews: Reviews = Ok(vec![activity_review(7, Some(110.0), Some("/a.m3u8"))]);
        assert_eq!(
            clip_outcome(&reviews, 7),
            ClipOutcome::Playable("/a.m3u8".to_owned())
        );
    }

    #[test]
    fn clip_outcome_of_an_ended_review_without_a_link_is_no_recording() {
        let reviews: Reviews = Ok(vec![activity_review(7, Some(110.0), None)]);
        assert_eq!(clip_outcome(&reviews, 7), ClipOutcome::NoRecording);
    }

    #[test]
    fn clip_outcome_of_a_review_absent_from_the_answer_is_not_returned() {
        let other_review: Reviews = Ok(vec![activity_review(8, Some(110.0), Some("/other.m3u8"))]);
        assert_eq!(clip_outcome(&other_review, 7), ClipOutcome::NotReturned);
        let empty: Reviews = Ok(Vec::new());
        assert_eq!(clip_outcome(&empty, 7), ClipOutcome::NotReturned);
    }

    #[test]
    fn clip_outcome_of_an_in_progress_review_is_in_progress() {
        let reviews: Reviews = Ok(vec![activity_review(7, None, None)]);
        assert_eq!(clip_outcome(&reviews, 7), ClipOutcome::InProgress);
    }

    #[test]
    fn clip_outcome_of_an_in_progress_review_with_a_link_is_playable() {
        let reviews: Reviews = Ok(vec![activity_review(7, None, Some("/alert.m3u8"))]);
        assert_eq!(
            clip_outcome(&reviews, 7),
            ClipOutcome::Playable("/alert.m3u8".to_owned())
        );
    }

    #[test]
    fn clip_outcome_of_a_failed_request_is_load_failed() {
        let failed: Reviews = Err("request /corvette/api/v1/activity: no route".to_owned());
        assert_eq!(clip_outcome(&failed, 7), ClipOutcome::LoadFailed);
    }

    #[test]
    fn motion_outcome_of_a_link_is_playable() {
        assert_eq!(
            motion_outcome(&Ok(Some(ClipLinkAnswer {
                url: "/m.m3u8".to_owned(),
                still: Some("/m.jpg".to_owned()),
            }))),
            ClipOutcome::Playable("/m.m3u8".to_owned())
        );
    }

    #[test]
    fn motion_outcome_of_no_footage_is_no_recording() {
        assert_eq!(motion_outcome(&Ok(None)), ClipOutcome::NoRecording);
    }

    #[test]
    fn motion_outcome_of_a_failed_request_is_load_failed() {
        assert_eq!(
            motion_outcome(&Err("request failed".to_owned())),
            ClipOutcome::LoadFailed
        );
    }

    #[test]
    fn clip_outcome_uses_the_link_of_the_review_whose_id_matches() {
        let reviews: Reviews = Ok(vec![
            activity_review(8, Some(110.0), Some("/other.m3u8")),
            activity_review(7, Some(110.0), Some("/alert.m3u8")),
        ]);
        assert_eq!(
            clip_outcome(&reviews, 7),
            ClipOutcome::Playable("/alert.m3u8".to_owned())
        );
    }

    #[test]
    fn equal_alert_times_query_the_minimum_window() {
        assert_eq!(clip_query_range(100.0, 100.0), (100.0, 108.0));
    }

    #[test]
    fn an_alert_end_before_its_start_queries_the_minimum_window() {
        assert_eq!(clip_query_range(100.0, 90.0), (100.0, 108.0));
    }

    #[test]
    fn a_normal_alert_range_is_queried_unchanged() {
        assert_eq!(clip_query_range(100.0, 130.0), (100.0, 130.0));
    }

    #[test]
    fn a_fractional_start_with_equal_end_widens_from_the_start() {
        let start = 1_795_260_459.047_344;
        assert_eq!(clip_query_range(start, start), (start, start + 8.0));
    }
}
