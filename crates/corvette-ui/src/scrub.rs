//! In-memory scrub pictures for a timeline drag: parser, store, browser drive.
//! Contract: "Scrub pictures answer as one chunk per span" in api-contracts.md.

use std::cell::RefCell;
use std::collections::HashMap;

use crate::local_time::format_event_time;
use leptos::prelude::*;
use leptos::reactive::owner::LocalStorage;
use web_sys::AbortController;

pub(crate) const CHUNK_SECONDS: f64 = 60.0;

const MAX_STORED_CHUNKS: usize = 6;

const HEADER_BYTES: usize = 12;
const ENTRY_BYTES: usize = 12;
const MAX_OFFSET_MS: i64 = 1 << 53;
const CHUNK_VERSION: u32 = 1;
const CHUNK_MAGIC: &[u8; 4] = b"SCRH";

/// Chunk-grid start of the chunk containing `time_seconds`.
#[must_use]
pub(crate) fn chunk_start(time_seconds: f64) -> f64 {
    (time_seconds / CHUNK_SECONDS).floor() * CHUNK_SECONDS
}

/// Exact i64-to-f64 (the workspace denies `as`); refuses |value| >= 2^53.
#[must_use]
fn exact_f64_from_i64(value: i64) -> Option<f64> {
    let magnitude = value.unsigned_abs();
    if magnitude > (1u64 << 53) {
        return None;
    }
    let high = u32::try_from(magnitude >> 32).ok()?;
    let low = u32::try_from(magnitude & 0xFFFF_FFFF).ok()?;
    let converted = f64::from(high) * 4_294_967_296.0 + f64::from(low);
    Some(if value < 0 { -converted } else { converted })
}

/// Reads a chunk body into pictures of (ms offset, JPEG bytes); refuses malformed bodies.
#[must_use]
pub(crate) fn parse_chunk(bytes: &[u8]) -> Option<Vec<(i64, &[u8])>> {
    let header = bytes.get(..HEADER_BYTES)?;
    if &header[..4] != CHUNK_MAGIC
        || u32::from_be_bytes(header[4..8].try_into().ok()?) != CHUNK_VERSION
    {
        return None;
    }
    let count = usize::try_from(u32::from_be_bytes(header[8..12].try_into().ok()?)).ok()?;
    let body_start = HEADER_BYTES.checked_add(count.checked_mul(ENTRY_BYTES)?)?;
    let table = bytes.get(HEADER_BYTES..body_start)?;
    let body = bytes.get(body_start..)?;
    let mut pictures = Vec::with_capacity(count);
    let mut body_used = 0usize;
    let mut previous_offset: Option<i64> = None;
    for entry in table.chunks_exact(ENTRY_BYTES) {
        let offset_ms = i64::from_be_bytes(entry[..8].try_into().ok()?);
        let length = usize::try_from(u32::from_be_bytes(entry[8..12].try_into().ok()?)).ok()?;
        let end = body_used.checked_add(length)?;
        // Contract: offsets are non-negative and exact below 2^53 ms.
        if !(0..MAX_OFFSET_MS).contains(&offset_ms)
            || previous_offset.is_some_and(|previous| offset_ms < previous)
            || end > body.len()
        {
            return None;
        }
        pictures.push((offset_ms, body.get(body_used..end)?));
        body_used = end;
        previous_offset = Some(offset_ms);
    }
    if table.len() != count * ENTRY_BYTES || body_used != body.len() {
        return None;
    }
    Some(pictures)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrubDirection {
    Forward,
    Backward,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ChunkKey {
    camera: usize,
    start_seconds: f64,
}

#[derive(Debug, PartialEq)]
enum ChunkState {
    Requested,
    Pictures(Vec<(f64, String)>),
    NoPreview,
    Failed,
}

/// A finished chunk: pictures with blob URLs, a span with none, or a failure.
pub(crate) enum ChunkAnswer {
    Pictures(Vec<(f64, String)>),
    NoPreview,
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ScrubShown {
    Picture { picture_time: f64, blob_url: String },
    NoPreview,
    KeepLast,
}

#[derive(Default)]
pub(crate) struct ScrubStore {
    entries: Vec<(ChunkKey, ChunkState)>,
    last_time: Option<f64>,
    direction: Option<ScrubDirection>,
    last_shown: Vec<Option<(f64, String)>>,
    camera_count: usize,
}

impl ScrubStore {
    pub(crate) fn new(camera_count: usize) -> Self {
        Self {
            last_shown: vec![None; camera_count],
            camera_count,
            ..Self::default()
        }
    }

    pub(crate) fn begin_drag(&mut self) {
        for kept in &mut self.last_shown {
            kept.take();
        }
        self.last_time = None;
        self.direction = None;
    }

    /// Records the cursor; reports chunks to fetch and pending chunks the
    /// drag's direction left behind.
    pub(crate) fn note_cursor(&mut self, time: f64) -> (Vec<ChunkKey>, Vec<ChunkKey>) {
        if let Some(previous) = self.last_time.replace(time) {
            if time > previous {
                self.direction = Some(ScrubDirection::Forward);
            } else if time < previous {
                self.direction = Some(ScrubDirection::Backward);
            }
        }
        let cursor = chunk_start(time);
        let direction = self.direction.unwrap_or(ScrubDirection::Forward);
        let ahead = cursor
            + match direction {
                ScrubDirection::Forward => CHUNK_SECONDS,
                ScrubDirection::Backward => -CHUNK_SECONDS,
            };
        let mut fetches = Vec::new();
        for camera in 0..self.camera_count {
            for start_seconds in [cursor, ahead] {
                let key = ChunkKey {
                    camera,
                    start_seconds,
                };
                if !self.entries.iter().any(|(held, _)| *held == key) {
                    self.entries.push((key, ChunkState::Requested));
                    fetches.push(key);
                }
            }
        }
        let abandoned: Vec<ChunkKey> = self
            .entries
            .iter()
            .filter(|(key, state)| {
                *state == ChunkState::Requested && left_behind(*key, cursor, direction)
            })
            .map(|(key, _)| *key)
            .collect();
        self.entries.retain(|(key, _)| !abandoned.contains(key));
        (fetches, abandoned)
    }

    /// Stores a finished chunk; reports pending chunks to abort and URLs to
    /// revoke. Eviction takes the oldest inserted chunk of that camera first.
    pub(crate) fn finish_fetch(
        &mut self,
        key: ChunkKey,
        answer: ChunkAnswer,
    ) -> (Vec<ChunkKey>, Vec<String>) {
        let (state, answer_urls) = match answer {
            ChunkAnswer::Pictures(pictures) => {
                let urls = pictures.iter().map(|(_, url)| url.clone()).collect();
                (ChunkState::Pictures(pictures), urls)
            }
            ChunkAnswer::NoPreview => (ChunkState::NoPreview, Vec::new()),
            ChunkAnswer::Failed => (ChunkState::Failed, Vec::new()),
        };
        let mut revoked = Vec::new();
        let mut abandoned = Vec::new();
        match self.entries.iter_mut().find(|(held, _)| *held == key) {
            Some(entry) => {
                if let ChunkState::Pictures(pictures) = std::mem::replace(&mut entry.1, state) {
                    revoked.extend(pictures.into_iter().map(|(_, url)| url));
                }
            }
            None => revoked.extend(answer_urls),
        }
        while self
            .entries
            .iter()
            .filter(|(held, _)| held.camera == key.camera)
            .count()
            > MAX_STORED_CHUNKS
        {
            let index = self
                .entries
                .iter()
                .position(|(held, _)| held.camera == key.camera)
                .unwrap_or_default();
            match self.entries.remove(index) {
                (evicted, ChunkState::Requested) => abandoned.push(evicted),
                (_, ChunkState::Pictures(pictures)) => {
                    revoked.extend(pictures.into_iter().map(|(_, url)| url));
                }
                (_, ChunkState::NoPreview | ChunkState::Failed) => {}
            }
        }
        (abandoned, revoked)
    }

    /// Nearest picture, no-preview, or `KeepLast` while unresolved.
    pub(crate) fn shown_at(&mut self, camera: usize, time: f64) -> ScrubShown {
        let start = chunk_start(time);
        let held = self.entries.iter().find_map(|(key, state)| {
            (key.camera == camera
                && key.start_seconds.total_cmp(&start) == std::cmp::Ordering::Equal)
                .then_some(state)
        });
        match held {
            Some(ChunkState::Pictures(pictures)) => pictures
                .iter()
                .min_by(|(left, _), (right, _)| {
                    (left - time).abs().total_cmp(&(right - time).abs())
                })
                .map_or(ScrubShown::NoPreview, |(picture_time, blob_url)| {
                    if let Some(kept) = self.last_shown.get_mut(camera) {
                        *kept = Some((*picture_time, blob_url.clone()));
                    }
                    ScrubShown::Picture {
                        picture_time: *picture_time,
                        blob_url: blob_url.clone(),
                    }
                }),
            Some(ChunkState::NoPreview) => ScrubShown::NoPreview,
            Some(ChunkState::Requested | ChunkState::Failed) | None => {
                self.last_shown.get(camera).cloned().flatten().map_or(
                    ScrubShown::KeepLast,
                    |(picture_time, blob_url)| ScrubShown::Picture {
                        picture_time,
                        blob_url,
                    },
                )
            }
        }
    }

    pub(crate) fn step_picture(&self, camera: usize, time: f64, forward: bool) -> Option<f64> {
        let mut best: Option<f64> = None;
        for (key, state) in &self.entries {
            if key.camera != camera {
                continue;
            }
            let ChunkState::Pictures(pictures) = state else {
                continue;
            };
            for (picture_time, _) in pictures {
                let ahead = if forward {
                    picture_time > &time
                } else {
                    picture_time < &time
                };
                let nearer = best.is_none_or(|held| {
                    if forward {
                        picture_time < &held
                    } else {
                        picture_time > &held
                    }
                });
                if ahead && nearer {
                    best = Some(*picture_time);
                }
            }
        }
        best
    }

    /// Whether any held picture of this camera falls inside the span.
    pub(crate) fn has_pictures_between(&self, camera: usize, start: f64, end: f64) -> bool {
        self.entries.iter().any(|(key, state)| {
            key.camera == camera
                && matches!(state, ChunkState::Pictures(pictures)
                    if pictures.iter().any(|(time, _)| *time >= start && *time < end))
        })
    }

    pub(crate) fn drain_pictures(&mut self) -> Vec<String> {
        self.entries
            .drain(..)
            .filter_map(|(_, state)| match state {
                ChunkState::Pictures(pictures) => Some(pictures),
                _ => None,
            })
            .flatten()
            .map(|(_, url)| url)
            .collect()
    }
}

/// Whether the cursor's direction leaves a pending chunk behind.
fn left_behind(key: ChunkKey, cursor: f64, direction: ScrubDirection) -> bool {
    match direction {
        ScrubDirection::Forward => key.start_seconds + CHUNK_SECONDS <= cursor,
        ScrubDirection::Backward => key.start_seconds >= cursor + CHUNK_SECONDS,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrubIntentKind {
    Pressed,
    Paused,
    Released,
}

/// A moment the drag sends to the player; `seq` re-fires repeats of one time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ScrubIntent {
    seq: u64,
    time: f64,
    kind: ScrubIntentKind,
}

impl ScrubIntent {
    pub(crate) const fn time(self) -> f64 {
        self.time
    }

    pub(crate) const fn kind(self) -> ScrubIntentKind {
        self.kind
    }

    pub(crate) const fn seq(self) -> u64 {
        self.seq
    }
}

/// Live chunk store of one timeline: fetches, blobs and aborts around `ScrubStore`.
#[derive(Clone, Copy)]
pub(crate) struct ScrubDrive {
    inner: StoredValue<ScrubDriveInner, LocalStorage>,
    tick: RwSignal<u64>,
    dragging: RwSignal<bool>,
    selected_time: RwSignal<f64>,
    intents: RwSignal<Option<ScrubIntent>>,
}

struct ScrubDriveInner {
    cameras: Vec<String>,
    store: RefCell<ScrubStore>,
    inflight: RefCell<HashMap<String, AbortController>>,
    next_seq: std::cell::Cell<u64>,
}

impl ScrubDrive {
    pub(crate) fn new(cameras: Vec<String>, selected_time: RwSignal<f64>) -> Self {
        let camera_count = cameras.len();
        Self {
            inner: StoredValue::new_local(ScrubDriveInner {
                cameras,
                store: RefCell::new(ScrubStore::new(camera_count)),
                inflight: RefCell::new(HashMap::new()),
                next_seq: std::cell::Cell::new(0),
            }),
            tick: RwSignal::new(0),
            dragging: RwSignal::new(false),
            selected_time,
            intents: RwSignal::new(None),
        }
    }

    pub(crate) const fn dragging(&self) -> RwSignal<bool> {
        self.dragging
    }

    pub(crate) const fn intent(&self) -> RwSignal<Option<ScrubIntent>> {
        self.intents
    }

    /// Bumped when a chunk answer lands; surfaces read it to repaint.
    pub(crate) const fn tick(&self) -> RwSignal<u64> {
        self.tick
    }

    pub(crate) fn begin_drag(self) {
        self.dragging.set(true);
        self.inner
            .with_value(|inner| inner.store.borrow_mut().begin_drag());
    }

    pub(crate) fn end_drag(self) {
        let _ = self.dragging.try_set(false);
    }

    /// Moves the drag cursor; the scrubber's effect feeds it to the store.
    pub(crate) fn set_selected_time(self, time: f64) {
        self.selected_time.set(time);
    }

    pub(crate) fn cursor_time(&self) -> f64 {
        self.selected_time.get_untracked()
    }

    pub(crate) fn note_pressed(self) {
        self.emit_intent(self.selected_time.get_untracked(), ScrubIntentKind::Pressed);
    }

    pub(crate) fn note_paused(self, time: f64) {
        self.emit_intent(time, ScrubIntentKind::Paused);
    }

    pub(crate) fn note_released(self, time: f64) {
        self.emit_intent(time, ScrubIntentKind::Released);
    }

    fn emit_intent(self, time: f64, kind: ScrubIntentKind) {
        let seq = self.inner.with_value(|inner| {
            let seq = inner.next_seq.get() + 1;
            inner.next_seq.set(seq);
            seq
        });
        self.intents.set(Some(ScrubIntent { seq, time, kind }));
    }

    pub(crate) fn step_picture(self, camera: &str, time: f64, forward: bool) -> Option<f64> {
        let index = self
            .inner
            .with_value(|inner| inner.cameras.iter().position(|name| name == camera))?;
        self.inner
            .with_value(move |inner| inner.store.borrow().step_picture(index, time, forward))
    }

    /// Whether the strip store answered pictures of this camera inside the span.
    pub(crate) fn has_pictures_between(self, camera: &str, start: f64, end: f64) -> bool {
        let index = self
            .inner
            .with_value(|inner| inner.cameras.iter().position(|name| name == camera));
        let Some(index) = index else {
            return false;
        };
        self.inner
            .with_value(move |inner| inner.store.borrow().has_pictures_between(index, start, end))
    }

    /// Feed a moved cursor to the store and act on its reports.
    pub(crate) fn note_cursor(self, time: f64) {
        let (fetches, abandoned) = self
            .inner
            .with_value(|inner| inner.store.borrow_mut().note_cursor(time));
        for key in abandoned {
            self.abort_key(&key);
        }
        for key in fetches {
            self.ask(key);
        }
    }

    pub(crate) fn shown_at(self, camera: &str, time: f64) -> ScrubShown {
        let index = self
            .inner
            .with_value(|inner| inner.cameras.iter().position(|name| name == camera));
        let Some(index) = index else {
            return ScrubShown::KeepLast;
        };
        self.inner
            .with_value(move |inner| inner.store.borrow_mut().shown_at(index, time))
    }

    /// A camera surface's drag overlay, read inside a reactive closure.
    pub(crate) fn overlay(self, camera: &str) -> AnyView {
        if !self.dragging.get() {
            return ().into_any();
        }
        self.tick.get();
        let time = self.selected_time.get();
        match self.shown_at(camera, time) {
            ScrubShown::Picture {
                picture_time,
                blob_url,
            } => view! { <div class="scrub-picture">
                <img
                    class="scrub-picture-image"
                    src=blob_url
                    data-picture-time=format!("{picture_time:.3}")
                    alt=""
                />
                <span class="scrub-picture-time">{format_event_time(time)}</span>
            </div> }
            .into_any(),
            ScrubShown::NoPreview => {
                view! { <div class="scrub-picture scrub-no-preview" role="status">
                    "No preview"
                </div> }
                .into_any()
            }
            ScrubShown::KeepLast => ().into_any(),
        }
    }

    pub(crate) fn release(self) {
        let (controllers, revoked) = self.inner.with_value(|inner| {
            let controllers: Vec<AbortController> = inner
                .inflight
                .borrow_mut()
                .drain()
                .map(|(_, c)| c)
                .collect();
            let revoked = inner.store.borrow_mut().drain_pictures();
            (controllers, revoked)
        });
        for controller in controllers {
            controller.abort();
        }
        for url in revoked {
            let _ = web_sys::Url::revoke_object_url(&url);
        }
    }

    fn abort_key(self, key: &ChunkKey) {
        let name = self.inner.with_value(|inner| {
            inner
                .cameras
                .get(key.camera)
                .map(|c| inflight_name(c, key.start_seconds))
        });
        if let Some(name) = name
            && let Some(controller) = self
                .inner
                .with_value(|inner| inner.inflight.borrow_mut().remove(&name))
        {
            controller.abort();
        }
    }

    fn ask(self, key: ChunkKey) {
        let prepared = self.inner.with_value(|inner| {
            let camera = inner.cameras.get(key.camera)?.clone();
            let url = crate::api::scrub_chunk_url(
                &camera,
                key.start_seconds,
                key.start_seconds + CHUNK_SECONDS,
            );
            let controller = AbortController::new().ok()?;
            let name = inflight_name(&camera, key.start_seconds);
            inner
                .inflight
                .borrow_mut()
                .insert(name.clone(), controller.clone());
            Some((url, controller, name))
        });
        let Some((url, controller, inflight_key)) = prepared else {
            return;
        };
        let (inner, tick) = (self.inner, self.tick);
        leptos::task::spawn_local(async move {
            let answer =
                match crate::api::fetch_scrub_chunk(&url, key.start_seconds, &controller.signal())
                    .await
                {
                    Ok(Some(answer)) => answer,
                    Ok(None) => ChunkAnswer::NoPreview,
                    Err(_) => ChunkAnswer::Failed,
                };
            if inner.try_with_value(|_| ()).is_none() {
                // The drive was released while this chunk was in flight; the
                // store is gone, so revoke the pictures this answer holds.
                if let ChunkAnswer::Pictures(pictures) = &answer {
                    for (_, url) in pictures {
                        let _ = web_sys::Url::revoke_object_url(url);
                    }
                }
                return;
            }
            let (abandoned, revoked) =
                inner.with_value(|inner| inner.store.borrow_mut().finish_fetch(key, answer));
            inner.with_value(|inner| inner.inflight.borrow_mut().remove(&inflight_key));
            for key in abandoned {
                let name = inner.with_value(|inner| {
                    inner
                        .cameras
                        .get(key.camera)
                        .map(|c| inflight_name(c, key.start_seconds))
                });
                if let Some(name) = name
                    && let Some(controller) =
                        inner.with_value(|inner| inner.inflight.borrow_mut().remove(&name))
                {
                    controller.abort();
                }
            }
            for url in revoked {
                let _ = web_sys::Url::revoke_object_url(&url);
            }
            tick.set(tick.get() + 1);
        });
    }
}

fn inflight_name(camera: &str, start_seconds: f64) -> String {
    format!("{camera}|{start_seconds}")
}

pub(crate) fn blob_urls(pictures: &[(i64, &[u8])], chunk_start: f64) -> Vec<(f64, String)> {
    pictures
        .iter()
        .filter_map(|(offset_ms, jpeg)| {
            let offset = exact_f64_from_i64(*offset_ms)?;
            let parts = js_sys::Array::of1(js_sys::Uint8Array::from(*jpeg).as_ref());
            let blob = web_sys::Blob::new_with_buffer_source_sequence(parts.as_ref()).ok()?;
            let url = web_sys::Url::create_object_url_with_blob(&blob).ok()?;
            Some((chunk_start + offset / 1_000.0, url))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chunk body for pictures at whole-second offsets, as the route builds it.
    fn chunk_body(pictures: &[(i64, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(CHUNK_MAGIC);
        body.extend_from_slice(&CHUNK_VERSION.to_be_bytes());
        body.extend_from_slice(
            &u32::try_from(pictures.len())
                .expect("fixture count")
                .to_be_bytes(),
        );
        for (offset_ms, jpeg) in pictures {
            body.extend_from_slice(&offset_ms.to_be_bytes());
            body.extend_from_slice(
                &u32::try_from(jpeg.len())
                    .expect("fixture length")
                    .to_be_bytes(),
            );
        }
        for (_, jpeg) in pictures {
            body.extend_from_slice(jpeg);
        }
        body
    }

    fn key(camera: usize, start_seconds: f64) -> ChunkKey {
        ChunkKey {
            camera,
            start_seconds,
        }
    }

    fn shown_url(shown: &ScrubShown) -> Option<&str> {
        match shown {
            ScrubShown::Picture { blob_url, .. } => Some(blob_url),
            _ => None,
        }
    }

    #[test]
    fn a_chunk_round_trips_to_pictures_with_offsets_and_jpegs() {
        let pictures = [
            (0i64, &b"aa"[..]),
            (1_500, &b"bbb"[..]),
            (60_000, &b"c"[..]),
        ];
        let body = chunk_body(&pictures);
        let parsed = parse_chunk(&body).expect("the body parses");
        let round: Vec<(i64, Vec<u8>)> = parsed
            .into_iter()
            .map(|(offset, jpeg)| (offset, jpeg.to_vec()))
            .collect();
        assert_eq!(
            round,
            vec![
                (0, b"aa".to_vec()),
                (1_500, b"bbb".to_vec()),
                (60_000, b"c".to_vec())
            ]
        );
    }

    #[test]
    fn an_empty_chunk_parses_to_no_pictures() {
        assert_eq!(parse_chunk(&chunk_body(&[])), Some(Vec::new()));
    }

    #[test]
    fn every_truncation_of_a_chunk_is_refused() {
        let pictures = [(0i64, &b"abcd"[..]), (1_000, &b"ef"[..])];
        let body = chunk_body(&pictures);
        for length in 0..body.len() {
            assert!(parse_chunk(&body[..length]).is_none(), "length {length}");
        }
        assert!(parse_chunk(&body).is_some(), "the whole body parses");
    }

    #[test]
    fn a_wrong_magic_word_or_version_is_refused() {
        let mut body = chunk_body(&[(0i64, &b"ab"[..])]);
        body[0] = b'X';
        assert!(parse_chunk(&body).is_none());
        let mut body = chunk_body(&[(0i64, &b"ab"[..])]);
        body[7] = 2;
        assert!(parse_chunk(&body).is_none());
    }

    #[test]
    fn a_trailing_byte_beyond_the_declared_pictures_is_refused() {
        let mut body = chunk_body(&[(0i64, &b"ab"[..])]);
        body.push(0);
        assert!(parse_chunk(&body).is_none());
    }

    #[test]
    fn decreasing_picture_times_are_refused() {
        let body = chunk_body(&[(1_000i64, &b"a"[..]), (0, &b"b"[..])]);
        assert!(parse_chunk(&body).is_none());
    }

    #[test]
    fn a_picture_offset_before_the_span_start_is_refused() {
        let body = chunk_body(&[(-5_000i64, &b"a"[..])]);
        assert!(parse_chunk(&body).is_none());
    }

    #[test]
    fn a_picture_offset_beyond_the_exact_f64_range_is_refused() {
        assert!(parse_chunk(&chunk_body(&[(MAX_OFFSET_MS, &b"a"[..])])).is_none());
        assert!(parse_chunk(&chunk_body(&[(MAX_OFFSET_MS - 1, &b"a"[..])])).is_some());
    }

    #[test]
    fn a_drag_asks_for_the_cursor_chunk_then_the_one_ahead_in_its_direction() {
        let mut store = ScrubStore::new(1);
        let (fetches, abandoned) = store.note_cursor(120.0);
        assert_eq!(fetches, [key(0, 120.0), key(0, 180.0)]);
        assert!(abandoned.is_empty());
        store.finish_fetch(key(0, 120.0), ChunkAnswer::NoPreview);
        let (fetches, abandoned) = store.note_cursor(150.0);
        assert!(
            fetches.is_empty(),
            "a move inside stored chunks asks nothing"
        );
        assert!(abandoned.is_empty());
        let (fetches, abandoned) = store.note_cursor(230.0);
        assert_eq!(fetches, [key(0, 240.0)], "the next chunk ahead");
        assert!(
            abandoned.is_empty(),
            "the passed chunk is already stored: {abandoned:?}"
        );
    }

    #[test]
    fn a_forward_drag_aborts_the_pending_chunk_it_passed() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        // Cursor jumps to 230: pending chunk 120 is abandoned, 180 stays ahead.
        let (fetches, abandoned) = store.note_cursor(230.0);
        assert_eq!(fetches, [key(0, 240.0)]);
        assert_eq!(abandoned, [key(0, 120.0)]);
    }

    #[test]
    fn reversing_the_drag_abandons_the_forward_chunk_left_behind() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.note_cursor(140.0);
        store.finish_fetch(key(0, 120.0), ChunkAnswer::NoPreview);
        // 125 s turns the drag around inside the same chunk.
        let (fetches, abandoned) = store.note_cursor(125.0);
        assert_eq!(fetches, [key(0, 60.0)], "the new direction's chunk ahead");
        assert_eq!(
            abandoned,
            [key(0, 180.0)],
            "the still-pending forward chunk"
        );
    }

    #[test]
    fn the_store_keeps_six_chunks_per_camera_and_evicts_the_oldest_first() {
        let mut store = ScrubStore::new(1);
        for chunk in 0..6i64 {
            let start = f64::from(i32::try_from(chunk * 60).expect("fixture range"));
            store.note_cursor(start + 1.0);
            let (abandoned, urls) = store.finish_fetch(
                key(0, start),
                ChunkAnswer::Pictures(vec![(start, format!("blob-{start}"))]),
            );
            assert!(abandoned.is_empty(), "chunk {chunk}");
            if chunk < 5 {
                assert!(
                    urls.is_empty(),
                    "no eviction before the seventh chunk arrives: {urls:?}"
                );
            } else {
                assert_eq!(urls, ["blob-0"], "the oldest inserted chunk is revoked");
            }
        }
        assert_eq!(store.entries.len(), MAX_STORED_CHUNKS);
    }

    #[test]
    fn evicting_a_still_pending_chunk_aborts_it() {
        let mut store = ScrubStore::new(1);
        store.entries.push((key(0, 60.0), ChunkState::Requested));
        for start in [120.0, 180.0, 240.0, 300.0, 360.0] {
            store.entries.push((key(0, start), ChunkState::NoPreview));
        }
        store.entries.push((key(0, 420.0), ChunkState::Requested));
        assert_eq!(store.entries.len(), MAX_STORED_CHUNKS + 1);
        let (abandoned, _) = store.finish_fetch(key(0, 420.0), ChunkAnswer::NoPreview);
        assert_eq!(
            abandoned,
            [key(0, 60.0)],
            "the oldest pending chunk of the camera"
        );
    }

    #[test]
    fn an_answer_for_an_already_dropped_chunk_revokes_its_blobs() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.entries.clear();
        let (abandoned, revoked) = store.finish_fetch(
            key(0, 120.0),
            ChunkAnswer::Pictures(vec![(120.0, "blob-gone".to_owned())]),
        );
        assert!(abandoned.is_empty());
        assert_eq!(revoked, ["blob-gone"]);
    }

    #[test]
    fn shown_picks_the_picture_nearest_the_cursor() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.finish_fetch(
            key(0, 120.0),
            ChunkAnswer::Pictures(vec![(121.0, "a".to_owned()), (150.0, "b".to_owned())]),
        );
        assert!(
            matches!(&store.shown_at(0, 135.0), ScrubShown::Picture { picture_time, blob_url }
            if (picture_time - 121.0).abs() < 0.001 && blob_url == "a")
        );
        assert!(
            matches!(&store.shown_at(0, 145.0), ScrubShown::Picture { blob_url, .. } if blob_url == "b")
        );
    }

    #[test]
    fn an_unresolved_chunk_keeps_the_last_shown_picture() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.finish_fetch(
            key(0, 120.0),
            ChunkAnswer::Pictures(vec![(120.0, "a".to_owned())]),
        );
        assert_eq!(shown_url(&store.shown_at(0, 120.0)), Some("a"));
        store.note_cursor(180.0);
        // Chunk 180 is pending: the kept picture stays, never a blank.
        assert_eq!(shown_url(&store.shown_at(0, 185.0)), Some("a"));
        store.finish_fetch(
            key(0, 180.0),
            ChunkAnswer::Pictures(vec![(185.0, "b".to_owned())]),
        );
        assert_eq!(shown_url(&store.shown_at(0, 185.0)), Some("b"));
    }

    #[test]
    fn a_no_preview_span_shows_the_no_preview_tile() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.finish_fetch(key(0, 180.0), ChunkAnswer::NoPreview);
        assert_eq!(store.shown_at(0, 185.0), ScrubShown::NoPreview);
    }

    #[test]
    fn a_failed_chunk_never_shows_the_no_preview_tile() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.finish_fetch(key(0, 180.0), ChunkAnswer::Failed);
        assert_eq!(store.shown_at(0, 185.0), ScrubShown::KeepLast);
    }

    #[test]
    fn stepping_walks_the_stored_picture_times_in_both_directions() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.finish_fetch(
            key(0, 120.0),
            ChunkAnswer::Pictures(vec![(120.0, "a".to_owned()), (121.0, "b".to_owned())]),
        );
        assert_eq!(store.step_picture(0, 120.0, true), Some(121.0));
        assert_eq!(store.step_picture(0, 121.0, true), None);
        assert_eq!(store.step_picture(0, 121.0, false), Some(120.0));
        assert_eq!(store.step_picture(0, 119.0, false), None);
        assert_eq!(store.step_picture(0, 120.5, true), Some(121.0));
    }

    #[test]
    fn a_new_drag_stops_keeping_the_previous_drag_picture() {
        let mut store = ScrubStore::new(1);
        store.note_cursor(120.0);
        store.finish_fetch(
            key(0, 120.0),
            ChunkAnswer::Pictures(vec![(120.0, "a".to_owned())]),
        );
        store.shown_at(0, 120.0);
        store.begin_drag();
        store.note_cursor(600.0);
        assert_eq!(store.shown_at(0, 600.0), ScrubShown::KeepLast);
    }
}
