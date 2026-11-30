//! The landing page: the live camera grid and the last few hours of activity.

use corvette_api::CameraEntry;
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
            <span class="connection-state">"Frigate API"</span>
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
                        None => view! { <Status heading="Loading cameras" detail="Connecting to the Frigate API." glyph=StatusGlyph::Camera/> }.into_any(),
                        Some(Err(error)) => view! { <Status heading="Cameras unavailable" detail=error glyph=StatusGlyph::Camera/> }.into_any(),
                        Some(Ok(cameras)) if cameras.is_empty() => view! { <Status heading="No cameras configured" detail="Add or enable a camera in Frigate, then reload this page." glyph=StatusGlyph::Camera/> }.into_any(),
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
                            detail="Frigate reported no activity during this period."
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
                </section>
            </main>
        </div>
    }
}

/// One camera tile: a link to the camera's own page carrying its live picture
/// when the camera is on, or a plain off line when the camera is off, plus a
/// state line while its camera has a persisted fault.
#[component]
fn CameraCard(camera: CameraEntry) -> impl IntoView {
    if camera.enabled {
        let player_title = format!("{} live video", camera.display_name);
        let page_camera_name = camera.name.clone();
        let state_camera_name = camera.name.clone();
        let feed = expect_context::<CameraStatusFeed>();
        view! {
            <article class="camera-card">
                <a
                    class="camera-card-link"
                    href=format!("/camera/{}", js_sys::encode_uri_component(&page_camera_name))
                    aria-label=format!("Open {} live view", camera.display_name)
                >
                    <StillTile camera_name=camera.name.clone() title=player_title/>
                    <h2>{camera.display_name.clone()}</h2>
                    <p>{camera.name}</p>
                </a>
                {move || {
                    feed.problem_since(&state_camera_name).map(|since| view! {
                        <p class="camera-card-state camera-card-state-amber">{tile_state_text(since)}</p>
                    })
                }}
            </article>
        }
        .into_any()
    } else {
        view! {
            <article class="camera-card">
                <h2>{camera.display_name.clone()}</h2>
                <p class="camera-card-off">{format!("{}: off", camera.display_name)}</p>
            </article>
        }
        .into_any()
    }
}
