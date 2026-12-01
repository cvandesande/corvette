//! The recording timeline and the single player that follows its playhead.

use crate::api::{ActivityReview, fetch_clip_link, fetch_playlist, media_time, playlist_window};
use corvette_api::PreviewClip;
use leptos::prelude::*;
use leptos::reactive::owner::LocalStorage;

use crate::activity::{severity_class, severity_label};
use crate::clip_ladder::ClipLadder;
use crate::local_time::{format_clock_time, format_event_time};
use crate::media::{RecordingClip, RecordingRange};

/// The poster height the player asks the clip-link route for.
const CLIP_STILL_HEIGHT: u32 = 720;

/// How long a failed clip-link ask blocks re-asking the same range.
const FAILED_ASK_RETRY_MS: f64 = 10_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct TimelineView {
    start_time: f64,
    end_time: f64,
}

impl TimelineView {
    fn duration(self) -> f64 {
        self.end_time - self.start_time
    }

    fn fraction_of(self, time: f64) -> f64 {
        ((time - self.start_time) / self.duration()).clamp(0.0, 1.0)
    }
}

#[derive(Clone, Copy)]
struct TimelineControls {
    bounds: TimelineView,
    view: RwSignal<TimelineView>,
    active_activity: RwSignal<Option<TimelineActivity>>,
    selected_time: RwSignal<f64>,
    uses_preview: RwSignal<bool>,
}

impl TimelineControls {
    fn select(self, activity: Option<TimelineActivity>, time: f64) {
        self.active_activity.set(activity);
        self.uses_preview.set(true);
        self.selected_time.set(time);
    }

    /// Positions a span; reads a signal, so call it inside a reactive closure.
    fn span_style(self, start_time: f64, end_time: f64) -> String {
        let view = self.view.get();
        timeline_segment_style(start_time, end_time, view.start_time, view.end_time)
    }
}

#[component]
pub(crate) fn RecordingTimeline(
    range_start: f64,
    range_end: f64,
    clips: Vec<RecordingClip>,
    motion_ranges: Vec<RecordingRange>,
    previews: Vec<PreviewClip>,
    reviews: Vec<ActivityReview>,
) -> impl IntoView {
    let playback_activities = timeline_activities(&motion_ranges, &reviews, range_start, range_end);
    let active_activity = RwSignal::new(None::<TimelineActivity>);
    let selected_time = RwSignal::new(playable_time(&clips, range_start));
    let uses_preview = RwSignal::new(true);

    view! {
        <section class="recording-timeline" aria-label="Recording timeline">
            <RecordingScrubber
                range_start
                range_end
                clips=clips.clone()
                motion_ranges
                reviews
                active_activity
                selected_time
                uses_preview
                playhead_aria_label="Recording playhead".to_string()
            />
            <TimelinePlayer
                clips
                previews
                activities=playback_activities
                active_activity
                selected_time
                uses_preview
            />
        </section>
    }
}

/// The track UI: heading, availability/motion/review spans, playhead, scale.
/// Owns its pan/zoom window internally; nothing outside reads it.
#[component]
pub(crate) fn RecordingScrubber(
    range_start: f64,
    range_end: f64,
    clips: Vec<RecordingClip>,
    motion_ranges: Vec<RecordingRange>,
    reviews: Vec<ActivityReview>,
    active_activity: RwSignal<Option<TimelineActivity>>,
    selected_time: RwSignal<f64>,
    uses_preview: RwSignal<bool>,
    playhead_aria_label: String,
) -> impl IntoView {
    let selectable_clips = clips.clone();
    let bounds = TimelineView {
        start_time: range_start,
        end_time: range_end,
    };
    let controls = TimelineControls {
        bounds,
        view: RwSignal::new(bounds),
        active_activity,
        selected_time,
        uses_preview,
    };
    let view_window = controls.view;
    let track = NodeRef::<leptos::html::Div>::new();
    let gestures = TimelineGestures {
        bounds,
        view: view_window,
        track,
        fingers: StoredValue::new(PinchGesture::default()),
    };

    view! {
        <div class="timeline-heading">
            <h3>"Timeline"</h3>
            <output>{move || format_event_time(selected_time.get())}</output>
        </div>
        <div
            class="timeline-track"
            node_ref=track
            on:wheel=move |event| gestures.wheel(&event)
            on:pointerdown=move |event| gestures.finger_down(&event)
            on:pointermove=move |event| gestures.finger_moved(&event)
            on:pointerup=move |event| gestures.finger_lifted(&event)
            on:pointercancel=move |event| gestures.finger_lifted(&event)
        >
            <AvailabilitySpans clips=clips.clone() controls/>
            <MotionSpans motion_ranges clips=clips.clone() controls/>
            <ReviewMarkers reviews clips controls/>
            <input
                type="range"
                min=move || view_window.get().start_time
                max=move || view_window.get().end_time
                step="1"
                prop:value=move || selected_time.get()
                aria-label=playhead_aria_label
                on:input=move |event| {
                    let requested_time = event_target_value(&event)
                        .parse::<f64>()
                        .unwrap_or(range_start);
                    controls.select(
                        None,
                        snap_or_raw(&selectable_clips, requested_time),
                    );
                }
            />
        </div>
        <TimelineScale view=view_window/>
    }
}

/// Turns wheel and two-finger gestures into movements of the view window.
/// They need the track laid out on screen, so all no-op until then.
#[derive(Clone, Copy)]
struct TimelineGestures {
    bounds: TimelineView,
    view: RwSignal<TimelineView>,
    track: NodeRef<leptos::html::Div>,
    fingers: StoredValue<PinchGesture>,
}

impl TimelineGestures {
    /// `ctrl`/`meta` + wheel zooms; a plain vertical wheel still scrolls.
    fn wheel(self, event: &web_sys::WheelEvent) {
        if event.ctrl_key() || event.meta_key() {
            event.prevent_default();
            self.zoom_about(
                (event.delta_y() * WHEEL_ZOOM_PER_PIXEL).exp(),
                f64::from(event.client_x()),
            );
        } else if event.delta_x() != 0.0 {
            event.prevent_default();
            self.pan_by(-event.delta_x());
        }
    }

    fn finger_down(self, event: &web_sys::PointerEvent) {
        self.fingers.set_value(
            self.fingers
                .get_value()
                .press(event.pointer_id(), f64::from(event.client_x())),
        );
    }

    fn finger_moved(self, event: &web_sys::PointerEvent) {
        let (moved, delta) = self
            .fingers
            .get_value()
            .slide(event.pointer_id(), f64::from(event.client_x()));
        self.fingers.set_value(moved);
        let Some(delta) = delta else {
            return;
        };

        event.prevent_default();
        self.zoom_about(delta.scale, delta.anchor_client_x);
        self.pan_by(delta.pan_pixels);
    }

    fn finger_lifted(self, event: &web_sys::PointerEvent) {
        self.fingers
            .set_value(self.fingers.get_value().release(event.pointer_id()));
    }

    fn zoom_about(self, scale: f64, client_x: f64) {
        let Some(track) = self.laid_out_track() else {
            return;
        };
        let current = self.view.get_untracked();
        let anchor = time_at_client_x(current, track.left(), track.width(), client_x);
        self.view
            .set(zoom_view(current, self.bounds, scale, anchor));
    }

    fn pan_by(self, pan_pixels: f64) {
        let Some(track) = self.laid_out_track() else {
            return;
        };
        let current = self.view.get_untracked();
        let seconds = -pan_pixels / track.width() * current.duration();
        self.view.set(pan_view(current, self.bounds, seconds));
    }

    fn laid_out_track(self) -> Option<web_sys::DomRect> {
        self.track
            .get_untracked()
            .map(|element| element.get_bounding_client_rect())
            .filter(|track| track.width() > 0.0)
    }
}

#[component]
fn TimelineScale(view: RwSignal<TimelineView>) -> impl IntoView {
    view! {
        <div class="timeline-scale" aria-hidden="true">
            <span>{move || format_clock_time(view.get().start_time)}</span>
            <span>{move || {
                let view = view.get();
                format_clock_time(view.start_time.midpoint(view.end_time))
            }}</span>
            <span>{move || format_clock_time(view.get().end_time)}</span>
        </div>
    }
}

#[component]
fn AvailabilitySpans(clips: Vec<RecordingClip>, controls: TimelineControls) -> impl IntoView {
    clips
        .into_iter()
        .map(|clip| {
            let start_time = clip.range.start_time;
            let end_time = clip.range.end_time;
            let label = format!("Play from {}", format_event_time(start_time));
            view! { <button
                type="button"
                class="timeline-availability"
                style=move || controls.span_style(start_time, end_time)
                aria-label=label
                on:click=move |_| controls.select(None, start_time)
            ></button> }
        })
        .collect_view()
}

#[component]
fn MotionSpans(
    motion_ranges: Vec<RecordingRange>,
    clips: Vec<RecordingClip>,
    controls: TimelineControls,
) -> impl IntoView {
    motion_ranges
        .into_iter()
        .map(|range| {
            let activity = TimelineActivity {
                start_time: range.start_time,
                end_time: range.end_time,
            };
            let label = format!(
                "Motion recording at {}",
                format_event_time(activity.start_time),
            );
            let click_clips = clips.clone();
            view! { <button
                type="button"
                class="timeline-activity timeline-motion-recording activity-motion"
                style=move || controls.span_style(activity.start_time, activity.end_time)
                aria-label=label
                on:click=move |_| controls.select(
                    Some(activity),
                    playable_time(&click_clips, activity.start_time),
                )
            ></button> }
        })
        .collect_view()
}

#[component]
fn ReviewMarkers(
    reviews: Vec<ActivityReview>,
    clips: Vec<RecordingClip>,
    controls: TimelineControls,
) -> impl IntoView {
    reviews
        .into_iter()
        .filter_map(|review| {
            let is_point = review.end.is_some_and(|end_time| end_time <= review.start);
            let (start_time, end_time) = review_timeline_bounds(
                review.start,
                review.end,
                controls.bounds.start_time,
                controls.bounds.end_time,
            )?;
            let activity = TimelineActivity {
                start_time,
                end_time,
            };
            let severity = review.severity;
            let label = format!(
                "{} activity at {}",
                severity_label(severity),
                format_event_time(start_time),
            );
            let click_clips = clips.clone();
            Some(view! { <button
                type="button"
                class=format!(
                    "timeline-activity {}{}",
                    severity_class(severity),
                    if is_point { " timeline-point" } else { "" },
                )
                style=move || controls.span_style(start_time, end_time)
                aria-label=label
                on:click=move |_| controls.select(
                    Some(activity),
                    snap_or_raw(&click_clips, start_time),
                )
            ></button> })
        })
        .collect_view()
}

/// Shortest zoomable window: a minute across the track is already finer
/// per pixel than the playhead's one-second step can address.
const MINIMUM_VIEW_SECONDS: f64 = 60.0;

/// Per-pixel zoom exponent: one 100-pixel notch changes the window by
/// about a fifth, too small to overshoot the span a flick aims at.
const WHEEL_ZOOM_PER_PIXEL: f64 = 0.002;

/// Below this, a pinch is too coarse to scale from; zero divides.
const MINIMUM_PINCH_SPAN_PIXELS: f64 = 8.0;

/// Narrows (`scale` < 1.0) or widens `view` within `bounds`, keeping
/// `anchor_time` under the same track point; never shorter than
/// `MINIMUM_VIEW_SECONDS`, never longer than or outside `bounds`.
fn zoom_view(
    view: TimelineView,
    bounds: TimelineView,
    scale: f64,
    anchor_time: f64,
) -> TimelineView {
    let shortest = MINIMUM_VIEW_SECONDS.min(bounds.duration());
    let duration = (view.duration() * scale).clamp(shortest, bounds.duration());
    let anchor_fraction = view.fraction_of(anchor_time);
    positioned_view(
        anchor_fraction.mul_add(-duration, anchor_time),
        duration,
        bounds,
    )
}

fn pan_view(view: TimelineView, bounds: TimelineView, seconds: f64) -> TimelineView {
    positioned_view(view.start_time + seconds, view.duration(), bounds)
}

fn positioned_view(start_time: f64, duration: f64, bounds: TimelineView) -> TimelineView {
    // Only well-formed while duration fits bounds; callers guarantee it.
    let start_time = start_time.clamp(bounds.start_time, bounds.end_time - duration);
    TimelineView {
        start_time,
        end_time: start_time + duration,
    }
}

fn time_at_client_x(view: TimelineView, track_left: f64, track_width: f64, client_x: f64) -> f64 {
    let fraction = ((client_x - track_left) / track_width).clamp(0.0, 1.0);
    fraction.mul_add(view.duration(), view.start_time)
}

/// The two fingers of a pinch: spreading zooms, sliding together pans.
#[derive(Clone, Copy, Default)]
struct PinchGesture {
    fingers: [Option<TrackedFinger>; 2],
}

#[derive(Clone, Copy)]
struct TrackedFinger {
    pointer_id: i32,
    client_x: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PinchDelta {
    /// Multiplier for the view's duration; below 1.0 the fingers spread apart.
    scale: f64,
    pan_pixels: f64,
    anchor_client_x: f64,
}

impl PinchGesture {
    fn press(mut self, pointer_id: i32, client_x: f64) -> Self {
        let finger = TrackedFinger {
            pointer_id,
            client_x,
        };
        if let Some(slot) = self
            .fingers
            .iter_mut()
            .find(|slot| slot.is_none_or(|tracked| tracked.pointer_id == pointer_id))
        {
            *slot = Some(finger);
        }
        self
    }

    fn tracks(self, pointer_id: i32) -> bool {
        self.fingers
            .iter()
            .any(|slot| slot.is_some_and(|tracked| tracked.pointer_id == pointer_id))
    }

    fn release(mut self, pointer_id: i32) -> Self {
        for slot in &mut self.fingers {
            if slot.is_some_and(|tracked| tracked.pointer_id == pointer_id) {
                *slot = None;
            }
        }
        self
    }

    /// No delta until both fingers are down, so a lone drag is the playhead's.
    fn slide(self, pointer_id: i32, client_x: f64) -> (Self, Option<PinchDelta>) {
        if !self.tracks(pointer_id) {
            return (self, None);
        }

        // A lone finger is followed, so a pinch after a playhead drag measures
        // from where that finger now is, not where it first landed.
        let previous = self.fingers;
        let moved = self.press(pointer_id, client_x);
        let ([Some(first), Some(second)], [Some(next_first), Some(next_second)]) =
            (previous, moved.fingers)
        else {
            return (moved, None);
        };
        let previous_span = (first.client_x - second.client_x).abs();
        let current_span = (next_first.client_x - next_second.client_x).abs();
        if previous_span < MINIMUM_PINCH_SPAN_PIXELS || current_span < MINIMUM_PINCH_SPAN_PIXELS {
            return (moved, None);
        }

        let current_midpoint = next_first.client_x.midpoint(next_second.client_x);
        (
            moved,
            Some(PinchDelta {
                scale: previous_span / current_span,
                pan_pixels: current_midpoint - first.client_x.midpoint(second.client_x),
                anchor_client_x: current_midpoint,
            }),
        )
    }
}

/// This close counts as positioned: a seek restarts decoding for nothing.
const SEEK_TOLERANCE_SECONDS: f64 = 0.25;

/// A seek lands on a keyframe, so the settled bound is looser than asked.
const SETTLED_SEEK_TOLERANCE_SECONDS: f64 = 0.5;

/// A clip's end is exclusive, so the playhead stops this far short of it.
const CLIP_END_MARGIN_SECONDS: f64 = 1.0;

/// Keeps a final reported time inside its source without moving it visibly.
const SOURCE_END_EPSILON_SECONDS: f64 = 0.001;

/// Owns the seek/settle signals `TimelinePlayer` handlers share: a new
/// selected time swaps the source, seeks the `<video>`, or queues behind a
/// seek already in flight (`pending_seek`, cleared on `seeked`).
#[derive(Clone, Copy)]
struct SeekReconciler {
    video: NodeRef<leptos::html::Video>,
    sources: StoredValue<(Vec<RecordingClip>, Vec<PreviewClip>)>,
    active_source: RwSignal<Option<PlaybackSource>>,
    pending_seek: RwSignal<Option<f64>>,
    tracks_playback: RwSignal<bool>,
    /// Mirrors `tracks_playback` for a caller's "not yet settled" indicator.
    settled: Option<RwSignal<bool>>,
    clip_link: RwSignal<Option<AppliedClipLink>>,
    ladder: StoredValue<Option<ClipLadder>, LocalStorage>,
}

impl SeekReconciler {
    fn set_tracks_playback(self, value: bool) {
        self.tracks_playback.set(value);
        if let Some(settled) = self.settled {
            settled.set(value);
        }
    }

    /// The media offset to seek to; `None` when no playlist places the time.
    fn requested_offset(self, source: &PlaybackSource, selected_time: f64) -> Option<f64> {
        if !source.playlist {
            return Some(selected_time - source.start_time);
        }
        self.clip_link
            .get_untracked()
            .filter(|link| link.source.url == source.url)
            .and_then(|link| media_time(&link.playlist, selected_time))
    }

    fn reconcile(self, selected_time: f64, uses_preview: bool) {
        let next_source = self.sources.with_value(|(clips, previews)| {
            playback_source(
                clips,
                previews,
                selected_time,
                uses_preview,
                self.clip_link.get().as_ref(),
            )
        });
        let source_changed = self.active_source.with_untracked(|active| {
            active.as_ref().map(|source| &source.url)
                != next_source.as_ref().map(|source| &source.url)
        });
        if source_changed {
            // Release the element before the new source writes its own media.
            if let Some(Some(ladder)) = self.ladder.try_update_value(Option::take) {
                drop(ladder);
            }
            self.set_tracks_playback(false);
            self.active_source.set(next_source);
            return;
        }

        let Some(video) = self.video.get() else {
            return;
        };
        if video.ready_state() == 0 {
            return;
        }
        self.active_source.with_untracked(|source| {
            let Some(source) = source else {
                return;
            };
            let Some(requested_offset) = self.requested_offset(source, selected_time) else {
                return;
            };
            if (video.current_time() - requested_offset).abs() < SEEK_TOLERANCE_SECONDS {
                return;
            }
            if video.seeking() {
                self.pending_seek.set(Some(requested_offset));
            } else {
                self.set_tracks_playback(false);
                video.set_current_time(requested_offset);
            }
        });
    }

    fn on_loaded_metadata(self, video: &web_sys::HtmlVideoElement, selected_time: f64) {
        self.active_source.with_untracked(|source| {
            let Some(source) = source else {
                return;
            };
            let Some(requested_offset) = self.requested_offset(source, selected_time) else {
                self.set_tracks_playback(true);
                return;
            };
            let requested_offset = requested_offset.max(0.0);
            if (video.current_time() - requested_offset).abs() >= SEEK_TOLERANCE_SECONDS {
                self.set_tracks_playback(false);
                video.set_current_time(requested_offset);
            } else {
                self.set_tracks_playback(true);
            }
        });
    }

    fn on_seeked(self, video: &web_sys::HtmlVideoElement) {
        let Some(requested_offset) = self.pending_seek.get_untracked() else {
            return;
        };
        if (video.current_time() - requested_offset).abs() >= SETTLED_SEEK_TOLERANCE_SECONDS {
            video.set_current_time(requested_offset);
        } else {
            self.pending_seek.set(None);
            self.set_tracks_playback(true);
        }
    }
}

/// Owns the play/pause and `play`/`timeupdate` reaction signals: the first
/// real play on a muted preview switches to the full-resolution clip.
#[derive(Clone, Copy)]
struct PlaybackControl {
    video: NodeRef<leptos::html::Video>,
    uses_preview: RwSignal<bool>,
    starts_after_load: RwSignal<bool>,
    is_playing: RwSignal<bool>,
    playback_error: RwSignal<Option<String>>,
    active_source: RwSignal<Option<PlaybackSource>>,
    tracks_playback: RwSignal<bool>,
    selected_time: RwSignal<f64>,
    ladder_failed: RwSignal<bool>,
    seek: SeekReconciler,
    activity_playback: ActivityPlaybackState,
}

impl PlaybackControl {
    fn toggle(self) {
        let Some(video) = self.video.get() else {
            return;
        };
        self.playback_error.set(None);
        self.ladder_failed.set(false);
        if video.paused() {
            if self.uses_preview.get_untracked() {
                self.starts_after_load.set(true);
                self.uses_preview.set(false);
                return;
            }
            if let Err(error) = video.play() {
                self.playback_error
                    .set(Some(format!("The recording could not start: {error:?}")));
            }
        } else if let Err(error) = video.pause() {
            self.playback_error
                .set(Some(format!("The recording could not pause: {error:?}")));
        }
    }

    /// A muted preview pauses itself and swaps to the full-res clip.
    fn on_play(self) {
        if self.uses_preview.get_untracked() {
            if let Some(video) = self.video.get()
                && let Err(error) = video.pause()
            {
                self.playback_error
                    .set(Some(format!("The preview could not pause: {error:?}")));
                return;
            }
            self.starts_after_load.set(true);
            self.uses_preview.set(false);
            return;
        }
        self.is_playing.set(true);
    }

    fn on_loaded_metadata(self) {
        let Some(video) = self.video.get() else {
            return;
        };
        self.seek
            .on_loaded_metadata(&video, self.selected_time.get_untracked());
        if self.starts_after_load.get_untracked() {
            self.starts_after_load.set(false);
            if let Err(error) = video.play() {
                self.playback_error
                    .set(Some(format!("The recording could not start: {error:?}")));
            }
        }
    }

    fn on_ended(self) {
        if let Some(video) = self.video.get() {
            self.activity_playback.advance(&video, true);
        }
    }

    fn on_seeked(self) {
        if let Some(video) = self.video.get() {
            self.seek.on_seeked(&video);
        }
    }

    /// Follows the playhead while settled, ceding to `advance` mid-activity.
    fn on_timeupdate(self, video: &web_sys::HtmlVideoElement) {
        if !self.tracks_playback.get_untracked() {
            return;
        }
        if self.activity_playback.advance(video, false) {
            return;
        }
        self.active_source.with_untracked(|source| {
            if let Some(source) = source {
                let playback_time = source.start_time + video.current_time();
                self.selected_time
                    .set(playback_time.min(source.end_time - CLIP_END_MARGIN_SECONDS));
            }
        });
    }
}

/// A range whose last clip-link ask failed, with the wall-clock ms of that failure.
#[derive(Clone)]
struct FailedAsk {
    range: RecordingRange,
    failed_at_ms: f64,
}

/// Whether a fresh ask for `range` must be skipped because the same range failed recently.
fn failed_ask_blocks(range: &RecordingRange, failure: Option<&FailedAsk>, now_ms: f64) -> bool {
    failure.is_some_and(|failure| {
        failure.range == *range && now_ms - failure.failed_at_ms < FAILED_ASK_RETRY_MS
    })
}

/// One clip-link request per retained span, asked the first time that span is the source.
#[derive(Clone, Copy)]
struct FullQualityFetch {
    sources: StoredValue<(Vec<RecordingClip>, Vec<PreviewClip>)>,
    selected_time: RwSignal<f64>,
    uses_preview: RwSignal<bool>,
    clip_link: RwSignal<Option<AppliedClipLink>>,
    fetch_key: StoredValue<Option<RecordingRange>>,
    failed_ask: StoredValue<Option<FailedAsk>>,
    starts_after_load: RwSignal<bool>,
    playback_error: RwSignal<Option<String>>,
}

#[derive(Clone)]
pub(crate) struct AppliedClipLink {
    range: RecordingRange,
    source: PlaybackSource,
    playlist: String,
}

impl FullQualityFetch {
    fn ask(self) {
        let choice = self.sources.with_value(|(clips, previews)| {
            playback_choice(
                clips,
                previews,
                self.selected_time.get(),
                self.uses_preview.get(),
            )
        });
        let Some(PlaybackChoice::Full(clip)) = choice else {
            return;
        };
        let range = clip.range;
        let asked = self.fetch_key.with_value(Clone::clone);
        let answered = self
            .clip_link
            .with_untracked(|link| link.as_ref().is_some_and(|link| link.range == range));
        if asked.as_ref() == Some(&range) || answered {
            return;
        }
        let now_ms = js_sys::Date::now();
        if self
            .failed_ask
            .with_value(|failure| failed_ask_blocks(&range, failure.as_ref(), now_ms))
        {
            return;
        }
        self.fetch_key.set_value(Some(range.clone()));
        let camera = range.camera.clone();
        let (start, end) = (range.start_time, range.end_time);
        let (
            clip_link,
            fetch_key,
            failed_ask,
            starts_after_load,
            playback_error,
            sources,
            selected_time,
            uses_preview,
        ) = (
            self.clip_link,
            self.fetch_key,
            self.failed_ask,
            self.starts_after_load,
            self.playback_error,
            self.sources,
            self.selected_time,
            self.uses_preview,
        );
        leptos::task::spawn_local(async move {
            let answered = if let Some(answer) =
                fetch_clip_link(&camera, start, end, CLIP_STILL_HEIGHT)
                    .await
                    .ok()
                    .flatten()
                && let Some((start_time, end_time)) = playlist_window(&answer.url)
                && let Ok(playlist) = fetch_playlist(&answer.url).await
            {
                Some(AppliedClipLink {
                    range: range.clone(),
                    source: PlaybackSource {
                        url: answer.url,
                        poster: answer.still,
                        start_time,
                        end_time,
                        playlist: true,
                    },
                    playlist,
                })
            } else {
                None
            };
            let still_selected = sources.with_value(|(clips, previews)| {
                matches!(
                    playback_choice(
                        clips,
                        previews,
                        selected_time.get_untracked(),
                        uses_preview.get_untracked(),
                    ),
                    Some(PlaybackChoice::Full(chosen)) if chosen.range == range
                )
            });
            if !still_selected {
                fetch_key.set_value(None);
                return;
            }
            if let Some(link) = answered {
                failed_ask.set_value(None);
                clip_link.set(Some(link));
            } else {
                fetch_key.set_value(None);
                failed_ask.set_value(Some(FailedAsk {
                    range,
                    failed_at_ms: js_sys::Date::now(),
                }));
                starts_after_load.set(false);
                playback_error.set(Some("The recording is not available.".to_owned()));
            }
        });
    }
}

#[component]
pub(crate) fn TimelinePlayer(
    clips: Vec<RecordingClip>,
    previews: Vec<PreviewClip>,
    activities: Vec<TimelineActivity>,
    active_activity: RwSignal<Option<TimelineActivity>>,
    selected_time: RwSignal<f64>,
    uses_preview: RwSignal<bool>,
    /// Mirrors settle state for a caller's own "not yet settled" indicator.
    #[prop(optional)]
    settled: Option<RwSignal<bool>>,
) -> impl IntoView {
    let video = NodeRef::<leptos::html::Video>::new();
    let initial_source =
        playback_source(&clips, &previews, selected_time.get_untracked(), true, None);
    let sources = StoredValue::new((clips, previews));
    let activities = StoredValue::new(activities);
    let active_source = RwSignal::new(initial_source);
    let clip_link = RwSignal::new(None::<AppliedClipLink>);
    let pending_seek = RwSignal::new(None::<f64>);
    let is_playing = RwSignal::new(false);
    let playback_error = RwSignal::new(None::<String>);
    let starts_after_load = RwSignal::new(false);
    let tracks_playback = RwSignal::new(false);
    let ladder_failed = RwSignal::new(false);
    let ladder = StoredValue::new_local(None::<ClipLadder>);
    let seek = SeekReconciler {
        video,
        sources,
        active_source,
        pending_seek,
        tracks_playback,
        settled,
        clip_link,
        ladder,
    };
    let activity_playback = ActivityPlaybackState {
        sources,
        activities,
        active_source,
        active_activity,
        selected_time,
        starts_after_load,
        tracks_playback,
        playback_error,
        clip_link,
    };
    let control = PlaybackControl {
        video,
        uses_preview,
        starts_after_load,
        is_playing,
        playback_error,
        active_source,
        tracks_playback,
        selected_time,
        ladder_failed,
        seek,
        activity_playback,
    };

    let links = FullQualityFetch {
        sources,
        selected_time,
        uses_preview,
        clip_link,
        fetch_key: StoredValue::new(None::<RecordingRange>),
        failed_ask: StoredValue::new(None::<FailedAsk>),
        starts_after_load,
        playback_error,
    };
    Effect::new(move |_| links.ask());

    Effect::new(move |_| {
        if ladder_failed.get() {
            playback_error.set(Some("This clip did not play in this browser.".to_owned()));
        }
    });

    Effect::new(move |_| {
        seek.reconcile(selected_time.get(), uses_preview.get());
    });

    let player = view! {
        <div class="timeline-player-controls">
            <button type="button" on:click=move |_| control.toggle()
            >{move || if is_playing.get() { "Pause" } else { "Play" }}</button>
        </div>
        <video
            node_ref=video
            class="recording-player timeline-player"
            src=move || active_source.get().filter(|source| !source.playlist).map(|source| source.url)
            poster=move || active_source.get().and_then(|source| source.poster)
            data-playlist-url=move || active_source.get().filter(|source| source.playlist).map(|source| source.url)
            preload="auto"
            muted
            controls
            playsinline
            on:play=move |_| control.on_play()
            on:pause=move |_| is_playing.set(false)
            on:ended=move |_| control.on_ended()
            on:loadedmetadata=move |_| control.on_loaded_metadata()
            on:seeked=move |_| control.on_seeked()
            on:timeupdate=move |_| {
            let Some(video) = video.get() else {
                return;
            };
            control.on_timeupdate(&video);
            }
        >"This browser cannot play the selected recording."</video>
        {move || playback_error.get().map(|error| view! {
            <p class="recording-error" role="alert">{error}</p>
        })}
    };

    // The `src` attribute write must flush before the ladder takes the element.
    Effect::new(move |_| attach_ladder(&ladder, video, active_source.get(), ladder_failed));
    player
}

fn attach_ladder(
    ladder: &StoredValue<Option<ClipLadder>, LocalStorage>,
    video: NodeRef<leptos::html::Video>,
    source: Option<PlaybackSource>,
    ladder_failed: RwSignal<bool>,
) {
    if let Some(Some(previous)) = ladder.try_update_value(Option::take) {
        drop(previous);
    }
    let (Some(source), Some(element)) = (source.filter(|source| source.playlist), video.get())
    else {
        return;
    };
    ladder_failed.set(false);
    ladder.set_value(Some(ClipLadder::start(
        &element,
        source.url,
        ladder_failed.write_only(),
        false,
    )));
}

#[derive(Clone, Copy)]
struct ActivityPlaybackState {
    sources: StoredValue<(Vec<RecordingClip>, Vec<PreviewClip>)>,
    activities: StoredValue<Vec<TimelineActivity>>,
    active_source: RwSignal<Option<PlaybackSource>>,
    active_activity: RwSignal<Option<TimelineActivity>>,
    selected_time: RwSignal<f64>,
    starts_after_load: RwSignal<bool>,
    tracks_playback: RwSignal<bool>,
    playback_error: RwSignal<Option<String>>,
    clip_link: RwSignal<Option<AppliedClipLink>>,
}

impl ActivityPlaybackState {
    fn advance(self, video: &web_sys::HtmlVideoElement, media_ended: bool) -> bool {
        let Some(activity) = self.active_activity.get_untracked() else {
            return false;
        };
        let Some(source) = self.active_source.get_untracked() else {
            return false;
        };
        let playback_time = source.start_time + video.current_time();
        if !media_ended && playback_time < activity.end_time {
            return false;
        }

        let next_activity = self
            .activities
            .with_value(|activities| next_timeline_activity(activities, activity));
        if let Some(next_activity) = next_activity {
            let next_time = self
                .sources
                .with_value(|(clips, _)| playable_time(clips, next_activity.start_time));
            let source_changes = self.sources.with_value(|(clips, previews)| {
                playback_source(
                    clips,
                    previews,
                    next_time,
                    false,
                    self.clip_link.get_untracked().as_ref(),
                )
                .is_none_or(|next_source| next_source.url != source.url)
            });
            if source_changes {
                self.starts_after_load.set(true);
            }
            self.active_activity.set(Some(next_activity));
            self.selected_time.set(next_time);
        } else {
            self.tracks_playback.set(false);
            let final_time = activity
                .end_time
                .min(source.end_time - SOURCE_END_EPSILON_SECONDS);
            self.selected_time.set(final_time);
            if let Err(error) = video.pause() {
                self.playback_error
                    .set(Some(format!("The recording could not stop: {error:?}")));
            }
        }
        true
    }
}

#[derive(Clone)]
pub(crate) struct PlaybackSource {
    url: String,
    poster: Option<String>,
    start_time: f64,
    end_time: f64,
    playlist: bool,
}

/// Which side a moment plays from: preview track while scrubbing, else the span's clip-link window.
enum PlaybackChoice {
    Preview(PreviewClip),
    Full(RecordingClip),
}

fn playback_choice(
    clips: &[RecordingClip],
    previews: &[PreviewClip],
    time: f64,
    uses_preview: bool,
) -> Option<PlaybackChoice> {
    if uses_preview
        && let Some(preview) = previews
            .iter()
            .find(|preview| preview.start <= time && time < preview.end)
    {
        return Some(PlaybackChoice::Preview(preview.clone()));
    }
    clip_at_time(clips, time).map(PlaybackChoice::Full)
}

/// Full-quality sources stay `None` until their span's clip-link answer arrives.
pub(crate) fn playback_source(
    clips: &[RecordingClip],
    previews: &[PreviewClip],
    time: f64,
    uses_preview: bool,
    clip_link: Option<&AppliedClipLink>,
) -> Option<PlaybackSource> {
    match playback_choice(clips, previews, time, uses_preview) {
        Some(PlaybackChoice::Preview(preview)) => Some(PlaybackSource {
            url: preview.src,
            poster: None,
            start_time: preview.start,
            end_time: preview.end,
            playlist: false,
        }),
        Some(PlaybackChoice::Full(clip)) => clip_link
            .filter(|link| link.range == clip.range)
            .map(|link| link.source.clone()),
        None => None,
    }
}

pub(crate) fn clip_at_time(clips: &[RecordingClip], time: f64) -> Option<RecordingClip> {
    clips
        .iter()
        .find(|clip| clip.range.start_time <= time && time < clip.range.end_time)
        .cloned()
}

pub(crate) fn playable_time(clips: &[RecordingClip], requested_time: f64) -> f64 {
    if clip_at_time(clips, requested_time).is_some() {
        return requested_time;
    }

    clips
        .iter()
        .map(|clip| {
            let last_playable_time =
                (clip.range.end_time - CLIP_END_MARGIN_SECONDS).max(clip.range.start_time);
            requested_time.clamp(clip.range.start_time, last_playable_time)
        })
        .min_by(|left, right| {
            (left - requested_time)
                .abs()
                .total_cmp(&(right - requested_time).abs())
        })
        .expect("recording timeline requires at least one clip")
}

/// Snaps via `playable_time`, or passes through when `clips` is empty --
/// `playable_time` panics there, which merged All-cameras lists can be.
pub(crate) fn snap_or_raw(clips: &[RecordingClip], requested_time: f64) -> f64 {
    if clips.is_empty() {
        requested_time
    } else {
        playable_time(clips, requested_time)
    }
}

fn timeline_segment_style(
    span_start: f64,
    span_end: f64,
    range_start: f64,
    range_end: f64,
) -> String {
    let duration = range_end - range_start;
    let left = (span_start - range_start) / duration * 100.0;
    let width = (span_end - span_start) / duration * 100.0;
    format!("left: {left:.4}%; width: {width:.4}%")
}

fn review_timeline_bounds(
    review_start: f64,
    review_end: Option<f64>,
    range_start: f64,
    range_end: f64,
) -> Option<(f64, f64)> {
    /// A zero-length review would render an invisible, unclickable marker.
    const MINIMUM_MARKER_SECONDS: f64 = 1.0;

    let review_end = review_end.unwrap_or(range_end);
    if review_start >= range_end || review_end < range_start {
        return None;
    }
    let start_time = review_start.max(range_start);
    let end_time = review_end
        .min(range_end)
        .max((start_time + MINIMUM_MARKER_SECONDS).min(range_end));
    (start_time < end_time).then_some((start_time, end_time))
}

fn timeline_activities(
    motion_ranges: &[RecordingRange],
    reviews: &[ActivityReview],
    range_start: f64,
    range_end: f64,
) -> Vec<TimelineActivity> {
    let mut activities = motion_ranges
        .iter()
        .map(|range| TimelineActivity {
            start_time: range.start_time,
            end_time: range.end_time,
        })
        .chain(reviews.iter().filter_map(|review| {
            review_timeline_bounds(review.start, review.end, range_start, range_end).map(
                |(start_time, end_time)| TimelineActivity {
                    start_time,
                    end_time,
                },
            )
        }))
        .collect::<Vec<_>>();
    activities.sort_by(|left, right| left.start_time.total_cmp(&right.start_time));
    activities.dedup();
    activities
}

fn next_timeline_activity(
    activities: &[TimelineActivity],
    current: TimelineActivity,
) -> Option<TimelineActivity> {
    activities
        .iter()
        .copied()
        .find(|activity| activity.start_time >= current.end_time)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TimelineActivity {
    start_time: f64,
    end_time: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playhead_keeps_available_times_and_snaps_gaps_to_the_nearest_clip() {
        let clips = vec![
            RecordingClip {
                range: RecordingRange {
                    camera: "front".to_owned(),
                    start_time: 100.0,
                    end_time: 120.0,
                },
            },
            RecordingClip {
                range: RecordingRange {
                    camera: "front".to_owned(),
                    start_time: 150.0,
                    end_time: 180.0,
                },
            },
        ];

        assert!((playable_time(&clips, 110.0) - 110.0).abs() < f64::EPSILON);
        assert!((playable_time(&clips, 140.0) - 150.0).abs() < f64::EPSILON);
        assert!((playable_time(&clips, 125.0) - 119.0).abs() < f64::EPSILON);
        assert!((playable_time(&clips, 180.0) - 179.0).abs() < f64::EPSILON);
    }

    #[test]
    fn snap_or_raw_returns_the_requested_time_unchanged_for_empty_clips() {
        assert!((snap_or_raw(&[], 125.0) - 125.0).abs() < f64::EPSILON);
    }

    #[test]
    fn snap_or_raw_matches_playable_time_for_non_empty_clips() {
        let clips = vec![
            RecordingClip {
                range: RecordingRange {
                    camera: "front".to_owned(),
                    start_time: 100.0,
                    end_time: 120.0,
                },
            },
            RecordingClip {
                range: RecordingRange {
                    camera: "front".to_owned(),
                    start_time: 150.0,
                    end_time: 180.0,
                },
            },
        ];

        for requested_time in [110.0, 140.0, 125.0, 180.0] {
            assert!(
                (snap_or_raw(&clips, requested_time) - playable_time(&clips, requested_time)).abs()
                    < f64::EPSILON
            );
        }
    }

    #[test]
    fn timeline_segments_are_positioned_within_the_available_span() {
        assert_eq!(
            timeline_segment_style(125.0, 150.0, 100.0, 200.0),
            "left: 25.0000%; width: 25.0000%"
        );
    }

    #[test]
    fn timeline_keeps_zero_duration_review_markers() {
        assert_eq!(
            review_timeline_bounds(125.0, Some(125.0), 100.0, 200.0),
            Some((125.0, 126.0))
        );
        assert_eq!(
            review_timeline_bounds(250.0, Some(250.0), 100.0, 200.0),
            None
        );
    }

    #[test]
    fn activity_playback_advances_after_the_current_event() {
        let activities = [
            TimelineActivity {
                start_time: 100.0,
                end_time: 110.0,
            },
            TimelineActivity {
                start_time: 105.0,
                end_time: 115.0,
            },
            TimelineActivity {
                start_time: 120.0,
                end_time: 130.0,
            },
        ];

        assert_eq!(
            next_timeline_activity(&activities, activities[0]),
            Some(activities[2])
        );
        assert_eq!(next_timeline_activity(&activities, activities[2]), None);
    }

    const WEEK: TimelineView = TimelineView {
        start_time: 0.0,
        end_time: 604_800.0,
    };

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 0.001,
            "expected {expected}, got {actual}",
        );
    }

    #[test]
    fn zooming_in_keeps_the_anchored_time_under_the_same_point() {
        let zoomed = zoom_view(WEEK, WEEK, 0.5, 302_400.0);

        assert_close(zoomed.duration(), 302_400.0);
        assert_close(zoomed.fraction_of(302_400.0), WEEK.fraction_of(302_400.0));

        let off_centre = zoom_view(WEEK, WEEK, 0.5, 151_200.0);
        assert_close(off_centre.fraction_of(151_200.0), 0.25);
    }

    #[test]
    fn zooming_stops_at_one_minute_and_at_the_whole_selection() {
        let deep = zoom_view(WEEK, WEEK, 0.000_001, 302_400.0);
        assert_close(deep.duration(), MINIMUM_VIEW_SECONDS);

        assert_eq!(zoom_view(deep, WEEK, 1_000_000.0, 302_400.0), WEEK);
    }

    #[test]
    fn a_selection_shorter_than_the_minimum_window_still_zooms_to_itself() {
        let minute = TimelineView {
            start_time: 0.0,
            end_time: 30.0,
        };

        assert_eq!(zoom_view(minute, minute, 0.1, 15.0), minute);
    }

    #[test]
    fn panning_and_zooming_never_leave_the_selection() {
        let window = zoom_view(WEEK, WEEK, 0.25, 302_400.0);

        assert_close(
            pan_view(window, WEEK, -f64::MAX).start_time,
            WEEK.start_time,
        );
        assert_close(pan_view(window, WEEK, f64::MAX).end_time, WEEK.end_time);

        let at_start = zoom_view(WEEK, WEEK, 0.5, WEEK.start_time);
        assert_close(at_start.start_time, WEEK.start_time);
        let at_end = zoom_view(WEEK, WEEK, 0.5, WEEK.end_time);
        assert_close(at_end.end_time, WEEK.end_time);
    }

    #[test]
    fn a_wheel_notch_zooms_by_about_a_fifth_in_each_direction() {
        let out = zoom_view(WEEK, WEEK, (100.0 * WHEEL_ZOOM_PER_PIXEL).exp(), 302_400.0);
        let half = TimelineView {
            start_time: 0.0,
            end_time: 302_400.0,
        };
        let into = zoom_view(half, WEEK, (-100.0 * WHEEL_ZOOM_PER_PIXEL).exp(), 151_200.0);

        assert_eq!(out, WEEK);
        assert!((into.duration() / half.duration() - 0.818_7).abs() < 0.001);
    }

    #[test]
    fn one_finger_reports_nothing_until_a_second_joins_it() {
        let (dragged, delta) = PinchGesture::default().press(1, 100.0).slide(1, 200.0);
        assert_eq!(delta, None);

        let (_, delta) = dragged.press(2, 400.0).slide(2, 600.0);
        assert_eq!(
            delta,
            Some(PinchDelta {
                scale: 0.5,
                pan_pixels: 100.0,
                anchor_client_x: 400.0,
            })
        );
    }

    #[test]
    fn spreading_the_fingers_zooms_in_and_pinching_them_zooms_out() {
        let pinched = PinchGesture::default().press(1, 100.0).press(2, 200.0);

        let (_, spread) = pinched.slide(2, 300.0);
        assert_close(spread.expect("two fingers are down").scale, 0.5);

        let (_, squeezed) = pinched.slide(2, 150.0);
        assert_close(squeezed.expect("two fingers are down").scale, 2.0);
    }

    #[test]
    fn fingers_travelling_together_move_the_view_by_what_they_travelled() {
        let pinched = PinchGesture::default().press(1, 100.0).press(2, 200.0);

        let (moved, first_step) = pinched.slide(1, 150.0);
        let (_, second_step) = moved.slide(2, 250.0);

        assert_close(first_step.expect("two fingers are down").pan_pixels, 25.0);
        assert_close(second_step.expect("two fingers are down").pan_pixels, 25.0);
    }

    #[test]
    fn a_lifted_finger_stops_reporting_a_pinch() {
        let (_, delta) = PinchGesture::default()
            .press(1, 100.0)
            .press(2, 200.0)
            .release(2)
            .slide(1, 150.0);

        assert_eq!(delta, None);
    }

    #[test]
    fn a_pointer_the_track_never_saw_does_not_move_the_view() {
        let (_, delta) = PinchGesture::default()
            .press(1, 100.0)
            .press(2, 200.0)
            .slide(9, 400.0);

        assert_eq!(delta, None);
    }

    #[test]
    fn the_time_under_a_pointer_is_read_from_the_track_geometry() {
        let window = TimelineView {
            start_time: 100.0,
            end_time: 200.0,
        };

        assert_close(time_at_client_x(window, 40.0, 400.0, 240.0), 150.0);
        assert_close(time_at_client_x(window, 40.0, 400.0, 0.0), 100.0);
        assert_close(time_at_client_x(window, 40.0, 400.0, 1_000.0), 200.0);
    }

    #[test]
    fn timeline_prefers_frigate_preview_media_for_scrubbing() {
        let clips = vec![RecordingClip {
            range: RecordingRange {
                camera: "front".to_owned(),
                start_time: 100.0,
                end_time: 200.0,
            },
        }];
        let previews = vec![PreviewClip {
            camera: "front".to_owned(),
            src: "/corvette/api/v1/previews/front/90-210.mp4".to_owned(),
            media_type: "video/mp4".to_owned(),
            start: 90.0,
            end: 210.0,
        }];

        let source = playback_source(&clips, &previews, 150.0, true, None)
            .expect("recorded timestamp should have a playback source");

        assert_eq!(source.url, "/corvette/api/v1/previews/front/90-210.mp4");
        assert!(source.poster.is_none());
        assert!((source.start_time - 90.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_full_quality_moment_waits_for_its_clip_link_answer() {
        let clips = vec![RecordingClip {
            range: RecordingRange {
                camera: "front".to_owned(),
                start_time: 100.0,
                end_time: 200.0,
            },
        }];
        assert!(playback_source(&clips, &[], 150.0, false, None).is_none());

        let link = AppliedClipLink {
            range: RecordingRange {
                camera: "front".to_owned(),
                start_time: 100.0,
                end_time: 200.0,
            },
            source: PlaybackSource {
                url: "/media/front/start/96/end/204/master.m3u8".to_owned(),
                poster: Some("/media/front/start/100/end/200/still.jpg?height=720".to_owned()),
                start_time: 96.0,
                end_time: 204.0,
                playlist: true,
            },
            playlist: String::new(),
        };
        let source = playback_source(&clips, &[], 150.0, false, Some(&link))
            .expect("the answered span plays from its issued playlist");
        assert_eq!(source.url, "/media/front/start/96/end/204/master.m3u8");
        assert!(source.playlist);
        assert!((source.start_time - 96.0).abs() < f64::EPSILON);
    }

    #[test]
    fn a_failed_ask_blocks_the_same_range_until_the_retry_window_passes() {
        let range = RecordingRange {
            camera: "front".to_owned(),
            start_time: 100.0,
            end_time: 120.0,
        };
        let failure = FailedAsk {
            range: range.clone(),
            failed_at_ms: 1_000.0,
        };

        for (elapsed_ms, blocked) in [
            (0.0, true),
            (9_999.9, true),
            (FAILED_ASK_RETRY_MS, false),
            (FAILED_ASK_RETRY_MS + 1.0, false),
        ] {
            assert_eq!(
                failed_ask_blocks(&range, Some(&failure), failure.failed_at_ms + elapsed_ms),
                blocked,
                "{elapsed_ms} ms after the failure",
            );
        }
    }

    #[test]
    fn a_failed_ask_blocks_neighbouring_ranges_not_at_all() {
        let failure = FailedAsk {
            range: RecordingRange {
                camera: "front".to_owned(),
                start_time: 100.0,
                end_time: 120.0,
            },
            failed_at_ms: 1_000.0,
        };
        for other in [
            RecordingRange {
                camera: "back".to_owned(),
                start_time: 100.0,
                end_time: 120.0,
            },
            RecordingRange {
                camera: "front".to_owned(),
                start_time: 100.0,
                end_time: 121.0,
            },
        ] {
            assert!(
                !failed_ask_blocks(&other, Some(&failure), failure.failed_at_ms),
                "{} {}..{} is not blocked",
                other.camera,
                other.start_time,
                other.end_time,
            );
        }
    }

    #[test]
    fn a_range_with_no_remembered_failure_can_be_asked() {
        let range = RecordingRange {
            camera: "front".to_owned(),
            start_time: 100.0,
            end_time: 120.0,
        };

        assert!(!failed_ask_blocks(&range, None, 0.0));
    }
}
