//! A dashboard tile showing its camera's latest still picture, refreshed.
//!
//! One load is one unit: a transport error, a non-2xx answer, a non-image
//! body, a decode failure or a load that stalls past its deadline each land
//! in `record_failure`, and only a decoded picture reaches the tile.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use gloo_net::http::Request;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{AbortController, Document, HtmlImageElement, RequestCache};

const STILL_HEIGHT_PX: u32 = 270;
const REFRESH_MS: i32 = 30_000;
/// Below `REFRESH_MS` so an expired load has ended before the next tick.
const LOAD_DEADLINE_MS: i32 = 20_000;
const STALE_AFTER_MS: f64 = 60_000.0;
const AGE_TICK_MS: i32 = 5_000;
const FIRST_LOAD_FAILURES: u32 = 2;
const JUST_NOW_MS: f64 = 5_000.0;
const SECOND_MS: f64 = 1_000.0;
const MINUTE_MS: f64 = 60_000.0;

#[derive(Clone, Copy, PartialEq)]
enum TileStage {
    Waiting,
    Showing,
    NoPicture,
}

#[derive(Clone, Copy)]
struct TileSignals {
    stage: RwSignal<TileStage>,
    expired: RwSignal<bool>,
    age_label: RwSignal<String>,
    stale_note: RwSignal<String>,
}

type LoaderWeak = Weak<RefCell<LoaderState>>;

#[component]
pub(crate) fn StillTile(camera_name: String, title: String) -> impl IntoView {
    let image = NodeRef::<html::Img>::new();
    let signals = TileSignals {
        stage: RwSignal::new(TileStage::Waiting),
        expired: RwSignal::new(false),
        age_label: RwSignal::new(String::new()),
        stale_note: RwSignal::new(String::new()),
    };
    let TileSignals {
        stage,
        expired,
        age_label,
        stale_note,
    } = signals;
    let loader = StoredValue::new_local(None::<Rc<RefCell<LoaderState>>>);

    Effect::new(move |_| {
        let Some(image_element) = image.get() else {
            return;
        };
        let started = LoaderState::start(&camera_name, image_element, signals);
        loader.set_value(started);
    });

    on_cleanup(move || {
        if let Some(Some(finished)) = loader.try_update_value(Option::take) {
            finished.borrow().stop();
        }
    });

    view! {
        <div
            class="still-tile"
            class:still-tile-waiting=move || stage.get() == TileStage::Waiting
            class:still-tile-showing=move || stage.get() == TileStage::Showing
            class:still-tile-no-picture=move || stage.get() == TileStage::NoPicture
            class:still-tile-stale=move || expired.get()
        >
            <img node_ref=image class="still-tile-image" alt=title />
            <span
                class="still-tile-placeholder"
                aria-busy=move || (stage.get() == TileStage::Waiting).then_some("true")
            >
                "Loading"
            </span>
            <div class="still-tile-stale-overlay" role="status">
                <div class="still-tile-stale-note-block">
                    <svg class="still-tile-stale-glyph" viewBox="0 0 24 24" aria-hidden="true">
                        <rect x="6" y="5" width="4" height="14"></rect>
                        <rect x="14" y="5" width="4" height="14"></rect>
                    </svg>
                    <span class="still-tile-stale-words">"Feed stopped"</span>
                    <span class="still-tile-stale-note">{move || stale_note.get()}</span>
                </div>
            </div>
            <span class="still-tile-age">{move || age_label.get()}</span>
        </div>
    }
}

struct LoaderState {
    document: Document,
    image: HtmlImageElement,
    camera_path: String,
    signals: TileSignals,
    failed_loads: u32,
    last_loaded_at: f64,
    load_in_flight: bool,
    load_generation: u64,
    current_object_url: Option<String>,
    refresh_timer: Option<i32>,
    age_timer: Option<i32>,
    deadline_timer: Option<i32>,
    visibility_handler: RefCell<Option<Closure<dyn FnMut()>>>,
}

impl LoaderState {
    fn start(
        camera_name: &str,
        image: HtmlImageElement,
        signals: TileSignals,
    ) -> Option<Rc<RefCell<Self>>> {
        let document = web_sys::window()?.document()?;
        let loader = Rc::new(RefCell::new(Self {
            camera_path: js_sys::encode_uri_component(camera_name).into(),
            document: document.clone(),
            image,
            signals,
            failed_loads: 0,
            last_loaded_at: 0.0,
            load_in_flight: false,
            load_generation: 0,
            current_object_url: None,
            refresh_timer: None,
            age_timer: None,
            deadline_timer: None,
            visibility_handler: RefCell::new(None),
        }));

        let weak = Rc::downgrade(&loader);
        let handler = Closure::wrap(Box::new(move || {
            if let Some(state) = weak.upgrade() {
                resume_refresh(&state);
            }
        }) as Box<dyn FnMut()>);
        document
            .add_event_listener_with_callback("visibilitychange", handler.as_ref().unchecked_ref())
            .ok();
        loader
            .borrow_mut()
            .visibility_handler
            .replace(Some(handler));

        begin_load(&loader);
        schedule_refresh(&loader);
        Some(loader)
    }

    fn stop(&self) {
        if let Some(window) = web_sys::window() {
            for timer in [self.refresh_timer, self.age_timer, self.deadline_timer]
                .into_iter()
                .flatten()
            {
                window.clear_timeout_with_handle(timer);
            }
        }
        if let Some(handler) = self.visibility_handler.replace(None) {
            self.document
                .remove_event_listener_with_callback(
                    "visibilitychange",
                    handler.as_ref().unchecked_ref(),
                )
                .ok();
        }
        if let Some(url) = &self.current_object_url {
            let _ = web_sys::Url::revoke_object_url(url);
        }
    }
}

fn still_request(camera_path: &str) -> (String, Vec<(&'static str, String)>) {
    // The request builder appends `&` to a url that already carries a query,
    // so the pairs travel through `.query()` and cache busting stays `no-store`.
    (
        format!("/corvette/api/v1/cameras/{camera_path}/still.jpg"),
        vec![("height", STILL_HEIGHT_PX.to_string())],
    )
}

/// Starts one picture fetch on the WASM task queue; the answer or the
/// deadline always ends it in `record_success` or `record_failure`, and
/// `load_in_flight` keeps loads from overlapping.
fn begin_load(state: &Rc<RefCell<LoaderState>>) {
    let (path, params, generation) = {
        let mut borrowed = state.borrow_mut();
        borrowed.load_in_flight = true;
        borrowed.load_generation += 1;
        let (path, params) = still_request(&borrowed.camera_path);
        (path, params, borrowed.load_generation)
    };
    let abort = AbortController::new().ok();
    arm_load_deadline(state, generation, abort.clone());
    let weak = Rc::downgrade(state);
    leptos::task::spawn_local(async move {
        let signal = abort.as_ref().map(AbortController::signal);
        let fetched = async {
            let response = Request::get(&path)
                .query(params)
                .cache(RequestCache::NoStore)
                .abort_signal(signal.as_ref())
                .send()
                .await
                .ok()?;
            let kind = response.headers().get("content-type");
            if !answer_carries_picture(response.status(), kind.as_deref()) {
                return None;
            }
            let body = response.binary().await.ok()?;
            let parts = js_sys::Array::of1(js_sys::Uint8Array::from(body.as_slice()).as_ref());
            let blob = web_sys::Blob::new_with_buffer_source_sequence(parts.as_ref()).ok()?;
            web_sys::Url::create_object_url_with_blob(&blob).ok()
        }
        .await;
        match (fetched, weak.upgrade()) {
            (Some(object_url), Some(state)) if owns_load_slot(&state, generation) => {
                show_after_decode(&state, &object_url);
            }
            (Some(object_url), Some(_) | None) => {
                let _ = web_sys::Url::revoke_object_url(&object_url);
            }
            (None, Some(state)) if owns_load_slot(&state, generation) => record_failure(&state),
            (None, Some(_) | None) => {}
        }
    });
}

/// Arms the deadline for one load; on expiry it aborts that load's request
/// and records the failure, so a stalled server cannot hold `load_in_flight`.
fn arm_load_deadline(
    state: &Rc<RefCell<LoaderState>>,
    generation: u64,
    abort: Option<AbortController>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let weak = Rc::downgrade(state);
    let callback = Closure::once_into_js(move || load_deadline_expired(&weak, generation, abort));
    if let Ok(timeout_id) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
        callback.unchecked_ref(),
        LOAD_DEADLINE_MS,
    ) {
        state.borrow_mut().deadline_timer = Some(timeout_id);
    }
}

fn load_deadline_expired(weak: &LoaderWeak, armed_generation: u64, abort: Option<AbortController>) {
    let Some(state) = weak.upgrade() else {
        return;
    };
    if !owns_load_slot(&state, armed_generation) {
        return;
    }
    if let Some(controller) = abort {
        controller.abort();
    }
    record_failure(&state);
}

/// True while the load armed for `armed_generation` is the one in flight.
const fn load_event_applies(armed_generation: u64, load_generation: u64, in_flight: bool) -> bool {
    in_flight && armed_generation == load_generation
}

fn owns_load_slot(state: &Rc<RefCell<LoaderState>>, armed_generation: u64) -> bool {
    let borrowed = state.borrow();
    load_event_applies(
        armed_generation,
        borrowed.load_generation,
        borrowed.load_in_flight,
    )
}

/// Decodes the fetched bytes offscreen; the tile's `<img>` changes only after
/// the browser has decoded the picture.
fn show_after_decode(state: &Rc<RefCell<LoaderState>>, object_url: &str) {
    let decoded = {
        let borrowed = state.borrow();
        borrowed
            .document
            .create_element("img")
            .ok()
            .and_then(|element| element.dyn_into::<HtmlImageElement>().ok())
    };
    let Some(offscreen) = decoded else {
        record_failure(state);
        let _ = web_sys::Url::revoke_object_url(object_url);
        return;
    };

    let success_weak = Rc::downgrade(state);
    let shown_url = object_url.to_string();
    let on_load = Closure::once_into_js(move || {
        if let Some(state) = success_weak.upgrade() {
            record_success(&state, &shown_url);
        }
    });
    let failure_weak = Rc::downgrade(state);
    let dropped_url = object_url.to_string();
    let on_error = Closure::once_into_js(move || {
        if let Some(state) = failure_weak.upgrade() {
            record_failure(&state);
        }
        let _ = web_sys::Url::revoke_object_url(&dropped_url);
    });
    offscreen.set_onload(Some(on_load.unchecked_ref()));
    offscreen.set_onerror(Some(on_error.unchecked_ref()));
    offscreen.set_src(object_url);
}

fn answer_carries_picture(status: u16, content_type: Option<&str>) -> bool {
    (200..=299).contains(&status) && content_type.is_some_and(|kind| kind.starts_with("image/"))
}

const fn load_may_start(load_in_flight: bool, document_hidden: bool) -> bool {
    !load_in_flight && !document_hidden
}

fn stale_note_text(age_ms: f64) -> String {
    let minutes = (age_ms / MINUTE_MS).floor().max(1.0);
    format!("No new picture for {minutes:.0} min")
}

fn record_success(state: &Rc<RefCell<LoaderState>>, object_url: &str) {
    let (previous_url, start_age_timer, deadline) = {
        let mut borrowed = state.borrow_mut();
        borrowed.image.set_src(object_url);
        let previous = borrowed.current_object_url.replace(object_url.to_string());
        borrowed.last_loaded_at = js_sys::Date::now();
        borrowed.failed_loads = 0;
        borrowed.load_in_flight = false;
        borrowed.signals.stage.set(TileStage::Showing);
        borrowed.signals.expired.set(false);
        borrowed.signals.age_label.set("just now".to_string());
        (
            previous,
            borrowed.age_timer.is_none(),
            borrowed.deadline_timer.take(),
        )
    };
    if let Some(timer) = deadline {
        clear_timeout(timer);
    }
    if let Some(url) = previous_url {
        // revoked only after the tile shows the new picture, so no frame is blank
        let _ = web_sys::Url::revoke_object_url(&url);
    }
    if start_age_timer {
        schedule_age_tick(state);
    }
}

fn record_failure(state: &Rc<RefCell<LoaderState>>) {
    let deadline = {
        let mut borrowed = state.borrow_mut();
        borrowed.failed_loads += 1;
        borrowed.load_in_flight = false;
        if borrowed.signals.stage.get_untracked() == TileStage::Waiting
            && borrowed.failed_loads >= FIRST_LOAD_FAILURES
        {
            borrowed.signals.stage.set(TileStage::NoPicture);
            borrowed.signals.age_label.set("No picture".to_string());
        }
        borrowed.deadline_timer.take()
    };
    if let Some(timer) = deadline {
        clear_timeout(timer);
    }
}

fn clear_timeout(timer: i32) {
    if let Some(window) = web_sys::window() {
        window.clear_timeout_with_handle(timer);
    }
}

fn schedule_refresh(state: &Rc<RefCell<LoaderState>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let weak = Rc::downgrade(state);
    let callback = Closure::once_into_js(move || refresh_tick(&weak));
    if let Ok(timeout_id) = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), REFRESH_MS)
    {
        state.borrow_mut().refresh_timer = Some(timeout_id);
    }
}

fn refresh_tick(weak: &LoaderWeak) {
    let Some(state) = weak.upgrade() else {
        return;
    };
    let start = {
        let borrowed = state.borrow();
        load_may_start(borrowed.load_in_flight, borrowed.document.hidden())
    };
    if start {
        begin_load(&state);
    }
    schedule_refresh(&state);
}

fn resume_refresh(state: &Rc<RefCell<LoaderState>>) {
    if state.borrow().document.hidden() {
        return;
    }
    if let Some(window) = web_sys::window()
        && let Some(timer) = state.borrow_mut().refresh_timer.take()
    {
        window.clear_timeout_with_handle(timer);
    }
    if !state.borrow().load_in_flight {
        begin_load(state);
    }
    schedule_refresh(state);
}

fn schedule_age_tick(state: &Rc<RefCell<LoaderState>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let weak = Rc::downgrade(state);
    let callback = Closure::once_into_js(move || age_tick(&weak));
    if let Ok(timeout_id) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
        callback.unchecked_ref(),
        AGE_TICK_MS,
    ) {
        state.borrow_mut().age_timer = Some(timeout_id);
    }
}

fn age_tick(weak: &LoaderWeak) {
    let Some(state) = weak.upgrade() else {
        return;
    };
    let showing = state.borrow().signals.stage.get_untracked() == TileStage::Showing;
    if showing {
        update_age_label(&state);
    }
    schedule_age_tick(&state);
}

fn update_age_label(state: &Rc<RefCell<LoaderState>>) {
    let borrowed = state.borrow();
    let age_ms = js_sys::Date::now() - borrowed.last_loaded_at;
    if age_ms >= STALE_AFTER_MS {
        borrowed.signals.expired.set(true);
        borrowed.signals.stale_note.set(stale_note_text(age_ms));
    } else {
        borrowed.signals.expired.set(false);
        if age_ms < JUST_NOW_MS {
            borrowed.signals.age_label.set("just now".to_string());
        } else if age_ms < STALE_AFTER_MS {
            let seconds = (age_ms / SECOND_MS).floor();
            borrowed
                .signals
                .age_label
                .set(format!("{seconds:.0} s ago"));
        } else {
            let minutes = (age_ms / MINUTE_MS).floor();
            borrowed
                .signals
                .age_label
                .set(format!("{minutes:.0} min ago"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ok_image_answer_carries_a_picture() {
        assert!(answer_carries_picture(200, Some("image/jpeg")));
        assert!(answer_carries_picture(206, Some("image/png")));
    }

    #[test]
    fn a_no_picture_answer_is_not_a_picture() {
        assert!(!answer_carries_picture(404, Some("application/json")));
        assert!(!answer_carries_picture(404, Some("image/jpeg")));
        assert!(!answer_carries_picture(404, None));
    }

    #[test]
    fn a_server_error_answer_is_not_a_picture() {
        assert!(!answer_carries_picture(500, Some("image/jpeg")));
        assert!(!answer_carries_picture(503, None));
    }

    #[test]
    fn an_ok_non_image_body_is_not_a_picture() {
        assert!(!answer_carries_picture(200, Some("application/json")));
        assert!(!answer_carries_picture(200, None));
    }

    #[test]
    fn the_stale_note_counts_whole_minutes() {
        assert_eq!(stale_note_text(60_000.0), "No new picture for 1 min");
        assert_eq!(stale_note_text(95_000.0), "No new picture for 1 min");
        assert_eq!(stale_note_text(125_000.0), "No new picture for 2 min");
        assert_eq!(stale_note_text(3_725_000.0), "No new picture for 62 min");
    }

    #[test]
    fn the_stale_note_never_reads_zero_minutes() {
        assert_eq!(stale_note_text(0.0), "No new picture for 1 min");
        assert_eq!(stale_note_text(59_999.0), "No new picture for 1 min");
    }

    #[test]
    fn a_load_in_flight_skips_the_next_tick() {
        assert!(!load_may_start(true, false));
    }

    #[test]
    fn a_hidden_page_skips_the_next_tick() {
        assert!(!load_may_start(false, true));
    }

    #[test]
    fn a_visible_idle_tile_starts_the_next_load() {
        assert!(load_may_start(false, false));
    }

    #[test]
    fn a_deadline_applies_to_the_load_generation_it_was_armed_for() {
        assert!(load_event_applies(4, 4, true));
    }

    #[test]
    fn a_late_deadline_of_an_older_load_does_not_fail_a_newer_one() {
        assert!(!load_event_applies(3, 4, true));
    }

    #[test]
    fn a_deadline_after_the_load_finished_does_nothing() {
        assert!(!load_event_applies(4, 4, false));
    }

    #[test]
    fn the_still_request_is_a_bare_path_with_one_height_parameter() {
        let (path, params) = still_request("front");
        assert_eq!(path, "/corvette/api/v1/cameras/front/still.jpg");
        assert!(!path.contains('?'), "query left in the path: {path}");
        assert_eq!(params, [("height", "270".to_owned())]);
    }

    #[test]
    fn the_issued_still_address_is_the_path_plus_one_query() {
        // mirrors the builder's assembly: empty url search plus the serialized pairs
        let (path, params) = still_request("front");
        let query: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        assert_eq!(
            format!("{path}?{}", query.join("&")),
            "/corvette/api/v1/cameras/front/still.jpg?height=270"
        );
    }
}
