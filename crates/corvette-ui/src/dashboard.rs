//! The landing page: the live camera grid and the last few hours of activity.

use corvette_api::{CameraEntry, CameraState};
use leptos::prelude::*;

use crate::activity::{
    ActivityFilter, ActivityFilters, EventListLayout, RECENT_ACTIVITY_HOURS, ReviewEventList,
    recent_activity_empty_heading, review_and_motion_events,
};
use crate::health_line::{
    CameraStatusFeed, HealthLine, SystemCameras, provide_camera_status_feed, tile_state_text,
};
use crate::shell::{NAVIGATION, Status, StatusGlyph};
use crate::still_tile::StillTile;

#[component]
pub(crate) fn Dashboard() -> impl IntoView {
    provide_camera_status_feed();
    let cameras = LocalResource::new(crate::api::fetch_camera_entries);
    let system_cameras =
        Signal::derive(move || cameras.get().and_then(Result::ok).unwrap_or_default());
    let recent_activity = LocalResource::new(|| {
        let before = js_sys::Date::now() / 1_000.0;
        let after = f64::from(RECENT_ACTIVITY_HOURS).mul_add(-3_600.0, before);
        crate::api::fetch_reviews(after, before)
    });
    let recent_motion = LocalResource::new(|| {
        let before = js_sys::Date::now() / 1_000.0;
        let after = f64::from(RECENT_ACTIVITY_HOURS).mul_add(-3_600.0, before);
        crate::api::fetch_motion_activity(after, before)
    });
    let active_section = RwSignal::new("/#live");
    let activity_filter = RwSignal::new(ActivityFilter::default());

    view! {
        <header class="site-header">
            <a class="wordmark" href="#live" aria-label="Corvette home">
                <span class="wordmark-mark" aria-hidden="true">"C"</span>
                <span>"Corvette"</span>
            </a>
            <div class="chrome-session"><crate::auth::ChromeControls/></div>
        </header>

        <div class="app-frame">
            <nav aria-label="Primary navigation">
                <ul>
                    {NAVIGATION.map(|(label, href)| view! {
                        <li>
                            <a
                                href=href
                                class:active=move || active_section.get() == href
                                aria-current=move || {
                                    (active_section.get() == href).then_some("location")
                                }
                                on:click=move |_| active_section.set(href)
                            >
                                {label}
                            </a>
                        </li>
                    })}
                </ul>
            </nav>

            <main>
                <section id="live" class="page-section">
                    <p class="eyebrow">"Live view"</p>
                    {move || match cameras.get() {
                        None => view! { <Status heading="Loading cameras" detail="Connecting to the server." glyph=StatusGlyph::Camera/> }.into_any(),
                        Some(Err(error)) => view! { <Status heading="Cameras unavailable" detail=error glyph=StatusGlyph::Camera/> }.into_any(),
                        Some(Ok(cameras)) if cameras.is_empty() => view! { <Status heading="No cameras configured" detail="Add a camera to the configuration file and restart Corvette, then reload this page." glyph=StatusGlyph::Camera/> }.into_any(),
                        Some(Ok(cameras)) => view! {
                            <>
                                <HealthLine cameras=cameras.clone()/>
                                <div class="camera-grid" aria-label="Configured cameras">
                                    {cameras.into_iter().map(|camera| view! {
                                        <CameraCard camera=camera/>
                                    }).collect_view()}
                                </div>
                            </>
                        }.into_any(),
                    }}
                </section>

                <section id="events" class="page-section" aria-labelledby="events-heading">
                    <p class="eyebrow">"History"</p>
                    <h1 id="events-heading">"Recent events"</h1>
                    <ActivityFilters filter=activity_filter/>
                    {move || match (recent_activity.get(), recent_motion.get()) {
                        (None, _) | (_, None) => view! { <Status heading="Loading events" detail="Fetching recent activity." glyph=StatusGlyph::Event/> }.into_any(),
                        (Some(Err(error)), _) | (_, Some(Err(error))) => view! { <Status heading="Events unavailable" detail=error glyph=StatusGlyph::Event/> }.into_any(),
                        (Some(Ok(events)), Some(Ok(motion))) if events.is_empty() && motion.is_empty() => view! { <Status
                            heading=recent_activity_empty_heading()
                            detail="No activity was recorded during this period."
                            glyph=StatusGlyph::Event
                        /> }.into_any(),
                        (Some(Ok(events)), Some(Ok(motion))) => view! { <ReviewEventList
                            events=review_and_motion_events(events, &motion)
                            filter=activity_filter
                            layout=EventListLayout::Compact
                            empty_heading=recent_activity_empty_heading()
                        /> }.into_any(),
                    }}
                </section>

                <section id="system" class="page-section" aria-labelledby="system-heading">
                    <p class="eyebrow">"Health"</p>
                    <h1 id="system-heading">"System"</h1>
                    <SystemCameras cameras=system_cameras/>
                    <p class="system-perf-link">
                        <a href="/performance">"Performance and load"</a>
                    </p>
                </section>
            </main>
        </div>
    }
}

/// One camera tile: a link to the camera's own page carrying its live picture
/// when the camera is on, or a black off tile when the camera is off, plus a
/// state line while its camera has a persisted fault. The off branch follows the
/// shared poll, so switching a camera off or on shows without a reload.
#[component]
fn CameraCard(camera: CameraEntry) -> impl IntoView {
    let feed = expect_context::<CameraStatusFeed>();
    let enabled = camera.enabled;
    let display_name = camera.display_name;
    let name = camera.name;
    let shows_live = Memo::new({
        let watched = name.clone();
        move |_| camera_shows_live(enabled, feed.state_of(&watched))
    });
    let page_href = format!("/camera/{}", js_sys::encode_uri_component(&name));

    view! {
        <article class="camera-card">
            {move || if shows_live.get() {
                let href = page_href.clone();
                let live_display_name = display_name.clone();
                let still_camera_name = name.clone();
                let state_camera_name = name.clone();
                let list_camera_name = name.clone();
                view! {
                    <>
                        <a
                            class="camera-card-link"
                            href=href
                            aria-label=format!("Open {} live view", live_display_name)
                        >
                            <StillTile
                                camera_name=still_camera_name
                                title=format!("{} live video", live_display_name)
                            />
                            <h2>{live_display_name.clone()}</h2>
                            <p>{list_camera_name}</p>
                        </a>
                        {move || {
                            feed.problem_since(&state_camera_name).map(|since| view! {
                                <p class="camera-card-state camera-card-state-amber">{tile_state_text(since)}</p>
                            })
                        }}
                    </>
                }
                .into_any()
            } else {
                view! {
                    <>
                        <h2>{display_name.clone()}</h2>
                        <div class="camera-off-tile">
                            <span
                                class="camera-off-tile-text"
                                aria-label=format!("{} is switched off", display_name)
                            >
                                "Off"
                            </span>
                        </div>
                    </>
                }
                .into_any()
            }}
        </article>
    }
}

/// Whether a tile shows its live picture, from the camera list and the latest poll.
const fn camera_shows_live(enabled: bool, polled: Option<CameraState>) -> bool {
    match polled {
        Some(CameraState::OffByChoice) => false,
        Some(CameraState::Live | CameraState::Stale | CameraState::NoPicture) => true,
        None => enabled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camera_with_no_poll_yet_follows_the_list() {
        assert!(camera_shows_live(true, None));
        assert!(!camera_shows_live(false, None));
    }

    #[test]
    fn a_polled_off_state_beats_a_list_that_says_on() {
        assert!(!camera_shows_live(true, Some(CameraState::OffByChoice)));
    }

    #[test]
    fn a_polled_live_state_beats_a_list_that_says_off() {
        assert!(camera_shows_live(false, Some(CameraState::Live)));
        assert!(camera_shows_live(false, Some(CameraState::Stale)));
        assert!(camera_shows_live(false, Some(CameraState::NoPicture)));
    }

    #[test]
    fn a_failed_poll_leaves_the_list_to_decide() {
        assert!(camera_shows_live(true, None));
        assert!(!camera_shows_live(false, None));
    }
}
