//! The ladder a recorded clip plays through: hls.js, then native HLS, then a failed signal.

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Event, HtmlVideoElement};

use crate::expanded_view::ensure_hls_script_loaded;

#[component]
pub(crate) fn ClipVideo(
    url: String,
    failed: RwSignal<bool>,
    #[prop(optional)] autoplay: Option<bool>,
) -> impl IntoView {
    let autoplay = autoplay.unwrap_or(true);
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
            autoplay,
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
            autoplay=autoplay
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
    autoplay: bool,
    rung: ClipRung,
    video: HtmlVideoElement,
    playlist_url: String,
    hls_instance: JsValue,
    on_hls_error: Option<Closure<dyn FnMut(JsValue, JsValue)>>,
    on_video_error: Option<Closure<dyn FnMut(Event)>>,
    playback_failed: WriteSignal<bool>,
}

/// Every `Closure` handed to hls.js or the element lives until the ladder drops: freeing one while JavaScript is inside its call crashes the page.
pub(crate) struct ClipLadder {
    state: Rc<RefCell<ClipLadderState>>,
}

impl ClipLadder {
    /// Drives an element the caller owns; `autoplay` false leaves starting to the caller.
    pub(crate) fn start(
        video: &HtmlVideoElement,
        playlist_url: String,
        playback_failed: WriteSignal<bool>,
        autoplay: bool,
    ) -> Self {
        let state = Rc::new(RefCell::new(ClipLadderState {
            stopped: false,
            autoplay,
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
    if borrowed.stopped {
        return;
    }
    borrowed.rung = ClipRung::HlsJs;
    let Some(window) = web_sys::window() else {
        return;
    };
    // No `Hls.isSupported()` gate: its codec detection is unreliable on iOS; a fatal error falls to the native rung instead.
    let Ok(hls_ctor) = js_sys::Reflect::get(&window, &JsValue::from_str("Hls"))
        .and_then(wasm_bindgen::JsCast::dyn_into::<js_sys::Function>)
    else {
        start_native(&mut borrowed);
        return;
    };
    // `preferManagedMediaSource: true` overrides hls.js's shipped default, which picks the plain `MediaSource` global on iOS 17.1+ instead of the working `ManagedMediaSource`.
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
    if borrowed.autoplay {
        let _ = borrowed.video.play();
    }
}

fn start_native(state: &mut ClipLadderState) {
    state.rung = ClipRung::Native;
    // hls.js's destroy() also unbinds every listener it owns, this ladder's `"hlsError"` subscription included, so no separate `off()` is needed.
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
    if state.autoplay {
        let _ = state.video.play();
    }
}
