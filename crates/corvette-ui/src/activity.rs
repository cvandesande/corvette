//! The activity model built from Corvette reviews and sampled motion buckets.

use corvette_api::{ClipLinkAnswer, ReviewSeverity};
use leptos::prelude::*;

use crate::api::{ActivityMotion, ActivityReview, EventReview, MotionThumb};
use crate::clip_ladder::ClipVideo;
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
    /// A review overlapping this card's motion window wins the card's picture.
    pub review_picture: Option<String>,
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
            review_picture: None,
        }
    }

    fn from_motion_range(range: RecordingRange, review_picture: Option<String>) -> Self {
        Self {
            camera: range.camera.clone(),
            start: range.start_time,
            end: Some(range.end_time),
            severity: ReviewSeverity::SignificantMotion,
            labels: Vec::new(),
            review_picture,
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
        let answers = thumbs.get().unwrap_or_default();
        let plan = event_list_plan(events.clone(), filter.get(), layout, &answers);
        if plan.shown.is_empty() {
            return view! { <Status
                heading=empty_heading.clone()
                detail="No matching review activity during this period."
                glyph=StatusGlyph::Event
            /> }
            .into_any();
        }
        let hidden_event_count = plan.hidden_count;
        view! {
            <div class="event-grid" aria-label="Events">
                {plan.shown.into_iter().enumerate().map(|(index, event)| {
                    let picture = card_picture(&event, &answers);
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

/// The dialog card an `event` query opens, built from the detail route's review.
pub(crate) fn card_from_event_review(review: EventReview) -> ActivityCard {
    ActivityCard {
        camera: review.camera,
        start: review.start,
        end: review.end,
        severity: review.severity,
        labels: review.labels,
        picture: CardPicture::Snapshot {
            review_id: review.id,
            url: review.media.snapshot.map(|snapshot| snapshot.url),
        },
        review_picture: None,
    }
}

#[component]
pub(crate) fn ReviewPlayback(
    review: ActivityCard,
    selected_review: RwSignal<Option<ActivityCard>>,
) -> impl IntoView {
    let close_button = NodeRef::<leptos::html::Button>::new();
    Effect::new(move |_| {
        if let Some(button) = close_button.get() {
            _ = button.focus();
        }
    });
    let heading = activity_card_title(&review);
    let saved_from = match &review.picture {
        CardPicture::Snapshot { review_id, .. } => Some(*review_id),
        CardPicture::MotionThumb(_) => None,
    };
    let start_time = review.start;
    let end_time = review.end.unwrap_or_else(|| js_sys::Date::now() / 1_000.0);
    let ActivityCard {
        camera, picture, ..
    } = review;
    let action_camera = camera.clone();
    let clip = LocalResource::new(move || {
        let camera = camera.clone();
        let picture = picture.clone();
        async move {
            match picture {
                CardPicture::MotionThumb(window) => motion_outcome(
                    &crate::api::fetch_clip_link(&window.camera, window.start, window.end).await,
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
                    <div><h2>{heading}</h2><p>{format_event_time(start_time)}</p></div>
                    <ClipActions
                        clip
                        camera=action_camera
                        event=saved_from
                        on_close=Callback::new(move |()| selected_review.set(None))
                        close_button
                    />
                </div>
                {move || match clip.get() {
                    None => view! { <Status
                        heading="Checking availability"
                        detail="Asking the server for this alert's clip."
                        glyph=StatusGlyph::Recording
                    /> }.into_any(),
                    Some(ClipOutcome::Playable(url)) => {
                        view! { <ClipPlayer url=url/> }.into_any()
                    }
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SaveState {
    Idle,
    Working,
    Confirm { percent: u64 },
    Saved,
    AlreadySaved,
    Refused(String),
}

impl From<crate::api::SaveAnswer> for SaveState {
    fn from(answer: crate::api::SaveAnswer) -> Self {
        match answer {
            crate::api::SaveAnswer::Saved => Self::Saved,
            crate::api::SaveAnswer::AlreadySaved => Self::AlreadySaved,
            crate::api::SaveAnswer::Refused(line) => Self::Refused(line),
        }
    }
}

/// The range one Save control will post: Send-safe so the reactive blocks can
/// own a copy each.
#[derive(Clone)]
struct SaveTarget {
    camera: String,
    start: f64,
    end: f64,
    event: Option<i64>,
}

fn post_save(state: RwSignal<SaveState>, target: SaveTarget) {
    state.set(SaveState::Working);
    leptos::task::spawn_local(async move {
        let answer =
            crate::api::request_save(&target.camera, target.start, target.end, target.event).await;
        state.set(SaveState::from(answer));
    });
}

/// The whole action row an answer offers once a playable clip is known: the
/// buttons first and the save answer on its own line below all of them.
#[component]
fn ClipActions(
    clip: LocalResource<ClipOutcome>,
    camera: String,
    event: Option<i64>,
    on_close: Callback<()>,
    close_button: NodeRef<leptos::html::Button>,
) -> impl IntoView {
    let state = RwSignal::new(SaveState::Idle);
    let controls = {
        let camera = camera.clone();
        move || match clip.get() {
            Some(ClipOutcome::Playable(url)) => {
                match (
                    crate::api::playlist_window(&url),
                    crate::api::clip_download_url(&url),
                ) {
                    (Some((start, end)), Some(href)) => Some(
                        view! {
                            <>
                                {save_button(state, camera.clone(), start, end, event)}
                                <a class="download-offer" href=href download="">"Download"</a>
                            </>
                        }
                        .into_any(),
                    ),
                    _ => None,
                }
            }
            _ => None,
        }
    };
    let answer = move || match clip.get() {
        Some(ClipOutcome::Playable(url)) => crate::api::playlist_window(&url)
            .map(|(start, end)| save_status(state, camera.clone(), start, end, event).into_any()),
        _ => None,
    };
    view! {
        <div class="playback-actions">
            {controls}
            <button type="button" node_ref=close_button on:click=move |_| on_close.run(())>"Close"</button>
            {answer}
        </div>
    }
}

/// The Save button half of a save place: the press first reads the saved share
/// and asks before posting when it is filling, and the request keeps the button
/// disabled until it answers.
pub(crate) fn save_button(
    state: RwSignal<SaveState>,
    camera: String,
    start: f64,
    end: f64,
    event: Option<i64>,
) -> impl IntoView {
    let target = SaveTarget {
        camera,
        start,
        end,
        event,
    };
    let press = move |_| {
        state.set(SaveState::Working);
        let target = target.clone();
        leptos::task::spawn_local(async move {
            let filling = crate::api::fetch_saved_usage()
                .await
                .ok()
                .and_then(|usage| crate::api::warning_fill_percent(&usage));
            match filling {
                Some(percent) => state.set(SaveState::Confirm { percent }),
                None => post_save(state, target),
            }
        });
    };
    view! {
        <button
            type="button"
            disabled=move || state.get() == SaveState::Working
            on:click=press
        >"Save"</button>
    }
}

/// The answer half of a save place: exactly one line, the confirm's second
/// button sitting under its question.
pub(crate) fn save_status(
    state: RwSignal<SaveState>,
    camera: String,
    start: f64,
    end: f64,
    event: Option<i64>,
) -> impl IntoView {
    let target = SaveTarget {
        camera,
        start,
        end,
        event,
    };
    move || {
        let target = target.clone();
        match state.get() {
            SaveState::Idle | SaveState::Working => None,
            SaveState::Saved => Some(view! { <p role="status">"Saved the video."</p> }.into_any()),
            SaveState::AlreadySaved => Some(
                view! { <p role="status">"This video is already saved."</p> }.into_any(),
            ),
            SaveState::Refused(line) => Some(
                view! { <p class="recording-error" role="alert">{line}</p> }.into_any(),
            ),
            SaveState::Confirm { percent } => Some(
                view! {
                    <>
                        <p role="status">{format!(
                            "Saved videos are filling their share of the recording disk: {percent}% used. Save anyway?"
                        )}</p>
                        <button
                            type="button"
                            on:click=move |_| {
                                let target = target.clone();
                                post_save(state, target);
                            }
                        >"Save anyway"</button>
                    </>
                }
                .into_any(),
            ),
        }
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

/// The cards one render shows, and how many of them the compact layout folds away.
#[derive(Clone, Debug)]
struct EventListPlan {
    shown: Vec<ActivityCard>,
    hidden_count: usize,
}

/// The motion cards the clip-link answers keep are decided first, so the compact
/// fold and the empty heading can only ever speak of the cards that will render.
fn event_list_plan(
    events: Vec<ActivityCard>,
    filter: ActivityFilter,
    layout: EventListLayout,
    answers: &std::collections::HashMap<String, MotionThumb>,
) -> EventListPlan {
    let mut shown = review_events_for_filter(events, filter);
    shown.retain(|card| match &card.picture {
        CardPicture::MotionThumb(window) => {
            !matches!(answers.get(&window.key()), Some(MotionThumb::Absent))
        }
        CardPicture::Snapshot { .. } => true,
    });
    let hidden_count = match layout {
        EventListLayout::Compact => shown.len().saturating_sub(COMPACT_EVENT_LIMIT),
        EventListLayout::Complete => 0,
    };
    EventListPlan {
        shown,
        hidden_count,
    }
}

fn card_picture(
    card: &ActivityCard,
    answers: &std::collections::HashMap<String, MotionThumb>,
) -> Option<String> {
    match &card.picture {
        CardPicture::Snapshot { url, .. } => url.clone(),
        CardPicture::MotionThumb(window) => {
            card.review_picture
                .clone()
                .or_else(|| match answers.get(&window.key()) {
                    Some(MotionThumb::Linked { still }) => still.clone(),
                    Some(MotionThumb::Absent) | None => None,
                })
        }
    }
}

/// The picture of the earliest same-camera review overlapping the window.
fn overlapping_review_picture(
    reviews: &[ActivityReview],
    window: &RecordingRange,
) -> Option<String> {
    reviews
        .iter()
        .filter(|review| {
            review.camera == window.camera
                && review.start.max(window.start_time)
                    < review.end.unwrap_or(window.end_time).min(window.end_time)
        })
        .filter_map(|review| {
            review
                .media
                .snapshot
                .as_ref()
                .map(|snapshot| (review.start, snapshot.url.clone()))
        })
        .min_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, url)| url)
}

pub(crate) fn review_and_motion_events(
    reviews: Vec<ActivityReview>,
    motion: &[ActivityMotion],
) -> Vec<ActivityCard> {
    let motion_cards = consolidated_motion_ranges(motion)
        .into_iter()
        .map(|range| {
            let review_picture = overlapping_review_picture(&reviews, &range);
            ActivityCard::from_motion_range(range, review_picture)
        })
        .collect::<Vec<_>>();
    let mut cards = reviews
        .into_iter()
        .map(ActivityCard::from_review)
        .chain(motion_cards)
        .collect::<Vec<_>>();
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

pub(crate) fn consolidated_motion_ranges(motion: &[ActivityMotion]) -> Vec<RecordingRange> {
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

// A motion bucket belongs to the day whose window holds its start.
pub(crate) fn review_and_motion_day_severity(
    reviews: &[ActivityReview],
    motion: &[ActivityMotion],
    day_start: f64,
    day_end: f64,
) -> Option<ReviewSeverity> {
    let review_ranges = reviews
        .iter()
        .map(|review| (review.start, review.end, review.severity));
    let motion_ranges = motion
        .iter()
        .filter(|bucket| bucket.level > 0 && bucket.start >= day_start && bucket.start < day_end)
        .map(|bucket| (bucket.start, None, ReviewSeverity::SignificantMotion));
    day_severity_from_ranges(review_ranges.chain(motion_ranges), day_start, day_end)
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

    fn card(severity: ReviewSeverity) -> ActivityCard {
        ActivityCard {
            camera: "front".to_owned(),
            start: 100.0,
            end: Some(110.0),
            severity,
            labels: Vec::new(),
            review_picture: None,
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
    fn a_linked_review_becomes_a_dialog_card_with_its_own_picture() {
        let review = EventReview {
            id: 7,
            camera: "front".to_owned(),
            severity: ReviewSeverity::Alert,
            start: 100.0,
            end: Some(110.0),
            labels: vec!["person".to_owned()],
            media: ActivityReviewMedia {
                clip: Some(MediaLink {
                    url: "/a.m3u8".to_owned(),
                }),
                snapshot: Some(MediaLink {
                    url: "/p.jpg".to_owned(),
                }),
            },
        };
        let card = card_from_event_review(review);
        assert_eq!(card.labels, ["person"]);
        assert_eq!(
            card_picture(&card, &std::collections::HashMap::new()),
            Some("/p.jpg".to_owned())
        );
        let CardPicture::Snapshot { review_id, .. } = card.picture else {
            panic!("the dialog card keeps its review id for the availability re-check");
        };
        assert_eq!(review_id, 7);
    }

    fn motion_bucket(start: f64, level: i64) -> ActivityMotion {
        ActivityMotion {
            start,
            level,
            cameras: vec!["front".to_owned()],
        }
    }

    #[test]
    fn day_severity_takes_the_highest_of_reviews_and_motion() {
        let motion = [motion_bucket(105.0, 30)];
        assert_eq!(
            review_and_motion_day_severity(&[], &motion, 90.0, 120.0),
            Some(ReviewSeverity::SignificantMotion)
        );
        let mut detection = activity_review(2, Some(110.0), None);
        detection.severity = ReviewSeverity::Detection;
        assert_eq!(
            review_and_motion_day_severity(&[detection], &motion, 90.0, 120.0),
            Some(ReviewSeverity::Detection)
        );
        let alert = activity_review(3, Some(110.0), None);
        assert_eq!(
            review_and_motion_day_severity(&[alert], &motion, 90.0, 120.0),
            Some(ReviewSeverity::Alert)
        );
    }

    #[test]
    fn day_without_rows_has_no_severity() {
        assert_eq!(review_and_motion_day_severity(&[], &[], 90.0, 120.0), None);
    }

    #[test]
    fn motion_bucket_before_midnight_belongs_to_the_earlier_day() {
        let motion = [motion_bucket(99.5, 30)];
        assert_eq!(
            review_and_motion_day_severity(&[], &motion, 90.0, 100.0),
            Some(ReviewSeverity::SignificantMotion)
        );
        assert_eq!(
            review_and_motion_day_severity(&[], &motion, 100.0, 110.0),
            None
        );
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
            review_picture: None,
            picture: CardPicture::MotionThumb(window.clone()),
        };
        let planned = motion_thumb_plan(&[motion.clone(), motion, card(ReviewSeverity::Alert)]);
        assert_eq!(planned, [window]);
    }

    fn motion_card(camera: &str, start: f64, end: f64) -> ActivityCard {
        ActivityCard {
            camera: camera.to_owned(),
            start,
            end: Some(end),
            severity: ReviewSeverity::SignificantMotion,
            labels: Vec::new(),
            review_picture: None,
            picture: CardPicture::MotionThumb(MotionWindow {
                camera: camera.to_owned(),
                start,
                end,
            }),
        }
    }

    fn review_with_picture(
        id: i64,
        camera: &str,
        start: f64,
        end: f64,
        picture: &str,
    ) -> ActivityReview {
        let mut review = activity_review(id, Some(end), None);
        review.camera = camera.to_owned();
        review.start = start;
        review.media.snapshot = Some(MediaLink {
            url: picture.to_owned(),
        });
        review
    }

    fn thumb_answers(
        cards: &[&ActivityCard],
        answer: &MotionThumb,
    ) -> std::collections::HashMap<String, MotionThumb> {
        let mut answers = std::collections::HashMap::new();
        for card in cards {
            let CardPicture::MotionThumb(window) = &card.picture else {
                panic!("a thumb answer belongs to a motion card");
            };
            answers.insert(window.key(), answer.clone());
        }
        answers
    }

    #[test]
    fn a_motion_card_whose_window_answered_absent_leaves_the_list() {
        let dropped = motion_card("front", 100.0, 130.0);
        let kept = card(ReviewSeverity::Alert);
        let plan = event_list_plan(
            vec![dropped.clone(), kept],
            ActivityFilter::All,
            EventListLayout::Complete,
            &thumb_answers(&[&dropped], &MotionThumb::Absent),
        );
        assert_eq!(kept_severities(&plan.shown), [ReviewSeverity::Alert]);
    }

    #[test]
    fn a_motion_card_without_an_answer_yet_keeps_its_card() {
        let open = motion_card("front", 100.0, 130.0);
        let plan = event_list_plan(
            vec![open],
            ActivityFilter::All,
            EventListLayout::Complete,
            &std::collections::HashMap::new(),
        );
        assert_eq!(
            kept_severities(&plan.shown),
            [ReviewSeverity::SignificantMotion]
        );
    }

    #[test]
    fn a_link_without_a_still_keeps_its_card_and_its_placeholder() {
        let linked = motion_card("front", 100.0, 130.0);
        let answers = thumb_answers(&[&linked], &MotionThumb::Linked { still: None });
        let plan = event_list_plan(
            vec![linked.clone()],
            ActivityFilter::All,
            EventListLayout::Complete,
            &answers,
        );
        assert_eq!(plan.shown.len(), 1);
        assert_eq!(card_picture(&plan.shown[0], &answers), None);
        let with_still = thumb_answers(
            &[&linked],
            &MotionThumb::Linked {
                still: Some("/m.jpg".to_owned()),
            },
        );
        assert_eq!(
            card_picture(&linked, &with_still),
            Some("/m.jpg".to_owned())
        );
    }

    fn motion_windowed_card(cards: &[ActivityCard]) -> &ActivityCard {
        cards
            .iter()
            .find(|card| matches!(card.picture, CardPicture::MotionThumb(_)))
            .expect("the motion window keeps its card beside the review")
    }

    #[test]
    fn an_overlapped_motion_card_shows_the_review_picture_not_its_still() {
        let reviews = vec![review_with_picture(7, "front", 95.0, 135.0, "/boxed.jpg")];
        let motion = [ActivityMotion {
            start: 100.0,
            level: 2,
            cameras: vec!["front".to_owned()],
        }];
        let cards = review_and_motion_events(reviews, &motion);
        assert_eq!(
            cards.len(),
            2,
            "no motion card leaves because a review exists"
        );
        let windowed = motion_windowed_card(&cards);
        let answers = thumb_answers(
            &[windowed],
            &MotionThumb::Linked {
                still: Some("/strip.jpg".to_owned()),
            },
        );
        assert_eq!(
            card_picture(windowed, &answers),
            Some("/boxed.jpg".to_owned())
        );
    }

    #[test]
    fn an_uncovered_motion_card_shows_its_strip_still() {
        let reviews = vec![
            review_with_picture(8, "back", 100.0, 130.0, "/other.jpg"),
            {
                let mut bare = activity_review(9, Some(130.0), None);
                bare.start = 120.0;
                bare
            },
        ];
        let motion = [ActivityMotion {
            start: 100.0,
            level: 2,
            cameras: vec!["front".to_owned()],
        }];
        let cards = review_and_motion_events(reviews, &motion);
        let windowed = motion_windowed_card(&cards);
        let answers = thumb_answers(
            &[windowed],
            &MotionThumb::Linked {
                still: Some("/strip.jpg".to_owned()),
            },
        );
        assert_eq!(
            card_picture(windowed, &answers),
            Some("/strip.jpg".to_owned())
        );
    }

    #[test]
    fn a_motion_card_without_either_picture_keeps_the_placeholder() {
        let card = motion_card("front", 100.0, 130.0);
        assert_eq!(card_picture(&card, &std::collections::HashMap::new()), None);
        let answered = thumb_answers(&[&card], &MotionThumb::Linked { still: None });
        assert_eq!(card_picture(&card, &answered), None);
    }

    #[test]
    fn the_earliest_overlapping_review_picture_wins_the_window() {
        let reviews = vec![
            review_with_picture(2, "front", 120.0, 130.0, "/late.jpg"),
            review_with_picture(1, "front", 90.0, 105.0, "/early.jpg"),
        ];
        let motion = [ActivityMotion {
            start: 100.0,
            level: 2,
            cameras: vec!["front".to_owned()],
        }];
        let cards = review_and_motion_events(reviews, &motion);
        let windowed = motion_windowed_card(&cards);
        assert_eq!(
            card_picture(windowed, &std::collections::HashMap::new()),
            Some("/early.jpg".to_owned())
        );
    }

    #[test]
    fn absent_motion_cards_leave_before_the_compact_fold_counts() {
        let cards: Vec<ActivityCard> = (0..6)
            .map(|step| {
                motion_card(
                    "front",
                    f64::from(step).mul_add(30.0, 100.0),
                    f64::from(step).mul_add(30.0, 130.0),
                )
            })
            .collect();
        let answers = thumb_answers(&[&cards[4], &cards[5]], &MotionThumb::Absent);
        let plan = event_list_plan(
            cards,
            ActivityFilter::All,
            EventListLayout::Compact,
            &answers,
        );
        assert_eq!(plan.shown.len(), 4, "the two absent windows left the list");
        assert_eq!(
            plan.hidden_count, 0,
            "the fold counts the four shown cards, not the six asked about"
        );
    }

    #[test]
    fn a_list_whose_motion_cards_all_answered_absent_shows_the_empty_list() {
        let first = motion_card("front", 100.0, 130.0);
        let second = motion_card("back", 100.0, 130.0);
        let plan = event_list_plan(
            vec![first.clone(), second.clone()],
            ActivityFilter::All,
            EventListLayout::Complete,
            &thumb_answers(&[&first, &second], &MotionThumb::Absent),
        );
        assert!(
            plan.shown.is_empty(),
            "the empty heading reads the shown list"
        );
        assert_eq!(plan.hidden_count, 0);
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

    #[test]
    fn every_save_answer_lands_on_its_own_control_state() {
        assert_eq!(
            SaveState::from(crate::api::SaveAnswer::Saved),
            SaveState::Saved
        );
        assert_eq!(
            SaveState::from(crate::api::SaveAnswer::AlreadySaved),
            SaveState::AlreadySaved
        );
        assert_eq!(
            SaveState::from(crate::api::SaveAnswer::Refused("one line".to_owned())),
            SaveState::Refused("one line".to_owned())
        );
    }
}
