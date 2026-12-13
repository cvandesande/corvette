//! The `/events` page: the one history page -- day strip, camera and time controls,
//! event list and the playback block.

use crate::api::ActivityAnswer;
use leptos::prelude::*;

use crate::activity::{
    ActivityFilter, ActivityFilters, EventListLayout, ReviewEventList,
    review_and_motion_day_severity, review_and_motion_events, severity_class,
};
use crate::browser::{
    CameraAndTimeControls, EventOpening, QuickRanges, RecordingContext, RecordingPlayback,
    SelectionErrors, provide_browser, select_calendar_day,
};
use crate::calendar::{
    ActivityLegend, CalendarRecordingStatus, calendar_day_label, recording_day_available,
};
use crate::local_time::{CalendarSelection, local_day_start, next_local_day};
use crate::shell::{PageShell, Status, StatusGlyph};

#[component]
pub(crate) fn EventBrowser() -> impl IntoView {
    let context = provide_browser(EventOpening::AsDialog, StatusGlyph::Event);
    let default_day = local_day_start(&js_sys::Date::new_0());
    let activity_filter = RwSignal::new(ActivityFilter::default());
    let calendar_after = context
        .calendar_days
        .first()
        .map_or(0.0, |day| day.start_time);
    let calendar_activity = LocalResource::new(move || {
        crate::api::fetch_calendar_activity(calendar_after, js_sys::Date::now() / 1_000.0)
    });
    let events = LocalResource::new(move || {
        let selection = context
            .calendar_selection
            .get()
            .unwrap_or_else(|| CalendarSelection::single(default_day));
        crate::api::fetch_reviews(selection.start_day, next_local_day(selection.end_day))
    });
    let motion_events = LocalResource::new(move || {
        let selection = context
            .calendar_selection
            .get()
            .unwrap_or_else(|| CalendarSelection::single(default_day));
        crate::api::fetch_motion_activity(selection.start_day, next_local_day(selection.end_day))
    });
    let controls_folded = RwSignal::new(true);

    view! {
        <PageShell active_path="/events">
            <section class="page-section" aria-labelledby="all-events-heading">
                <p class="eyebrow">"History"</p>
                <h1 id="all-events-heading">"Events"</h1>
                <SelectionErrors/>
                <button type="button" class="controls-disclosure"
                    aria-expanded=move || (!controls_folded.get()).to_string()
                    on:click=move |_| controls_folded.update(|folded| *folded = !*folded)
                >"Choose camera and times"</button>
                <div class="recording-browser" class:folded=move || controls_folded.get()>
                    <QuickRanges/>
                    <div class="recording-calendar">
                        <CameraAndTimeControls/>
                        <div class="calendar-heading"><div>
                            <h2>"Choose dates"</h2>
                            <p>"Tap a start day, then an end day to browse a range."</p>
                        </div></div>
                        <EventCalendarDays default_day calendar_activity/>
                        <CalendarRecordingStatus
                            recording_days=context.recording_days
                            empty_detail="No retained recordings are available."
                        />
                        <ActivityLegend/>
                    </div>
                </div>
                <RecordingPlayback/>
                <ActivityFilters filter=activity_filter/>
                {move || match (events.get(), motion_events.get()) {
                    (None, _) | (_, None) => view! { <Status
                        heading="Loading events"
                        detail="Fetching review activity for the selected day."
                        glyph=StatusGlyph::Event
                    /> }.into_any(),
                    (Some(Err(error)), _) | (_, Some(Err(error))) => view! { <Status
                        heading="Events unavailable"
                        detail=error
                        glyph=StatusGlyph::Event
                    /> }.into_any(),
                    (Some(Ok(events)), Some(Ok(motion))) => view! { <ReviewEventList
                        events=review_and_motion_events(events, &motion)
                        filter=activity_filter
                        layout=EventListLayout::Complete
                        empty_heading=if context.calendar_selection.get()
                            .is_some_and(|selection| selection.start_day < selection.end_day)
                        {
                            "No events in this date range".to_owned()
                        } else {
                            "No events on this day".to_owned()
                        }
                    /> }.into_any(),
                }}
            </section>
        </PageShell>
    }
}

/// The merged day strip: days without retained footage dim (re-checked per camera),
/// each day carries its worst review-or-motion severity, and a click browses it.
#[component]
fn EventCalendarDays(
    default_day: f64,
    calendar_activity: LocalResource<Result<ActivityAnswer, String>>,
) -> impl IntoView {
    let context = expect_context::<RecordingContext>();
    let selection_of = move || {
        context
            .calendar_selection
            .get()
            .unwrap_or_else(|| CalendarSelection::single(default_day))
    };
    view! { <div class="calendar-grid" role="group" aria-label="Event days">
        {context.calendar_days.clone().into_iter().map(|day| {
            let start_time = day.start_time;
            let date_key = day.date_key.clone();
            let label_key = date_key.clone();
            let accessible_label = day.accessible_label.clone();
            let click_context = context.clone();
            view! { <button
                type="button"
                disabled=move || !recording_day_available(context.recording_days.get(), &date_key)
                class:in-range=move || selection_of().contains(start_time)
                aria-pressed=move || selection_of().contains(start_time).to_string()
                aria-label=move || calendar_day_label(
                    context.recording_days.get(),
                    &accessible_label,
                    &label_key,
                )
                on:click=move |_| select_calendar_day(&click_context, start_time)
            >
                <span>{day.weekday}</span>
                <strong>{day.day_number}</strong>
                <small>{day.month}</small>
                <i class=move || calendar_activity.get().and_then(Result::ok)
                    .and_then(|answer| {
                        review_and_motion_day_severity(&answer.reviews, &answer.motion, start_time, next_local_day(start_time))
                    })
                    .map_or("activity-none", severity_class)
                    aria-hidden="true"
                ></i>
            </button> }
        }).collect_view()}
    </div> }
}
