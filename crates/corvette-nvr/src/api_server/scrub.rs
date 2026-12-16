//! `GET /corvette/api/v1/scrub/<camera>/<start>/<end>`: one span's stored pictures.
//!
//! Assembled from the strip minute files by file reads only, so that one
//! identical in-flight span is built once however many requests wait on it.

use crate::api_server::activity::percent_decode;
use crate::api_server::camera_enabled;
use crate::api_server::config::ConfigSource;
use crate::api_server::detection::Relay;
use crate::api_server::download::camera_name_is_plain;
use crate::api_server::{
    API_PREFIX, Request, Response, bad_request, camera_not_found, config_unavailable,
    error_response, log_event, no_picture,
};
use crate::strip_store::{self, StripRecord};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::OnceCell;

const MINUTE_MS: i64 = 60_000;
const SPAN_CAP_SECONDS: i64 = 300;
// Same ceiling as the recording playlist route's per-piece bound, checked before reading.
const SPAN_BYTES_CAP: u64 = 64 * 1024 * 1024;

/// Chunk header: magic, version, count, then per picture the millisecond offset and
/// byte length, then the JPEGs concatenated in that order.
const CHUNK_MAGIC: [u8; 4] = *b"SCRH";
const CHUNK_VERSION: u32 = 1;

enum Built {
    Chunk(Vec<u8>),
    NoPictures,
    TreeUnreadable,
}

/// One span's in-flight build: the answer cell plus how many requests wait on it.
#[derive(Default)]
struct SpanBuild {
    cell: OnceCell<Arc<Built>>,
    waiters: AtomicUsize,
}

type InflightSpans = Mutex<HashMap<(String, i64, i64), Arc<SpanBuild>>>;

#[derive(Default)]
pub(crate) struct ScrubChunks {
    inflight: InflightSpans,
}

impl ScrubChunks {
    /// Claims `key`, keeping its map entry alive for at least as long as the claim.
    fn join(&self, key: (String, i64, i64)) -> Waiter<'_> {
        let span = {
            let mut inflight = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
            let span = Arc::clone(inflight.entry(key.clone()).or_default());
            span.waiters.fetch_add(1, Ordering::Relaxed);
            drop(inflight);
            span
        };
        Waiter {
            chunks: self,
            key,
            span,
        }
    }
}

/// One request's claim on a span's build, removed on any exit path: the span leaves
/// the map when the last waiter goes with nothing built or an answer is stored.
struct Waiter<'a> {
    chunks: &'a ScrubChunks,
    key: (String, i64, i64),
    span: Arc<SpanBuild>,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut inflight = self
            .chunks
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if inflight
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.span))
        {
            let left = self
                .span
                .waiters
                .fetch_sub(1, Ordering::Relaxed)
                .saturating_sub(1);
            if left == 0 || self.span.cell.get().is_some() {
                inflight.remove(&self.key);
            }
        }
    }
}

pub(crate) struct ChunkAddress<'a> {
    camera: &'a str,
    start: &'a str,
    end: &'a str,
}

pub(crate) fn chunk_parts(path: &str) -> Option<ChunkAddress<'_>> {
    let rest = path.strip_prefix(&format!("{API_PREFIX}scrub/"))?;
    let (camera, rest) = rest.split_once('/')?;
    let (start, end) = rest.split_once('/')?;
    let plain = |segment: &str| !segment.is_empty() && !segment.contains('/');
    (plain(camera) && plain(start) && plain(end)).then_some(ChunkAddress { camera, start, end })
}

pub(crate) async fn handle(
    request: &Request,
    config: &ConfigSource,
    detection: &Relay,
    media_root: &Path,
    address: ChunkAddress<'_>,
    chunks: &ScrubChunks,
) -> Response {
    let camera = match percent_decode(address.camera) {
        Ok(camera) => camera,
        Err(reason) => return bad_request(&reason),
    };
    let (Some(start), Some(end)) = (whole_number(address.start), whole_number(address.end)) else {
        return bad_request("`start` and `end` must be whole Unix seconds");
    };
    if end < start {
        return bad_request("`end` must not be earlier than `start`");
    }
    if end.saturating_sub(start) > SPAN_CAP_SECONDS {
        return bad_request(&format!(
            "the span must not exceed {SPAN_CAP_SECONDS} seconds"
        ));
    }
    if !camera_name_is_plain(&camera) {
        return camera_not_found();
    }
    let granted = match config
        .camera_for_role(request.camera_access(), &camera)
        .await
    {
        Ok(found) => found,
        Err(err) => return config_unavailable(&err),
    };
    let Some(mut entry) = granted else {
        return camera_not_found();
    };
    let flags = camera_enabled::cached_flags(detection).await;
    camera_enabled::apply_flags(std::slice::from_mut(&mut entry), &flags);
    if !entry.enabled {
        return no_picture();
    }
    let (start_ms, end_ms) = (start.saturating_mul(1_000), end.saturating_mul(1_000));
    let waiter = chunks.join((camera.clone(), start, end));
    let built = Arc::clone(
        waiter
            .span
            .cell
            .get_or_init(|| {
                let root = media_root.to_path_buf();
                async move {
                    let built = tokio::task::spawn_blocking(move || {
                        build_chunk(&root, &camera, start_ms, end_ms)
                    })
                    .await;
                    Arc::new(built.unwrap_or_else(|_| {
                        log_event("scrub", "chunk-unreadable", "the chunk build task ended");
                        Built::TreeUnreadable
                    }))
                }
            })
            .await,
    );
    answer(&built)
}

fn whole_number(text: &str) -> Option<i64> {
    // Millisecond conversions of these values must stay inside `i64`.
    let limit = i64::MAX / 1_000;
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse::<i64>().ok())
        .flatten()
        .filter(|value| *value <= limit)
}

/// The overlapped minute files' combined size, measured before any is read; `None` when one is unreadable.
fn overlapped_span_bytes(root: &Path, camera: &str, start_ms: i64, end_ms: i64) -> Option<u64> {
    let mut span_bytes: u64 = 0;
    let last_minute = end_ms.div_euclid(MINUTE_MS);
    let mut minute = start_ms.div_euclid(MINUTE_MS);
    while minute <= last_minute {
        let minute_wall = minute.checked_mul(MINUTE_MS)?;
        match std::fs::metadata(strip_store::minute_path(root, camera, minute_wall)) {
            Ok(metadata) => span_bytes = span_bytes.saturating_add(metadata.len()),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        minute = minute.saturating_add(1);
    }
    Some(span_bytes)
}

fn build_chunk(root: &Path, camera: &str, start_ms: i64, end_ms: i64) -> Built {
    let Some(span_bytes) = overlapped_span_bytes(root, camera, start_ms, end_ms) else {
        log_event(
            "scrub",
            "chunk-unreadable",
            format!("camera={camera} minute files unreadable"),
        );
        return Built::TreeUnreadable;
    };
    if span_bytes > SPAN_BYTES_CAP {
        log_event(
            "scrub",
            "chunk-too-large",
            format!("camera={camera} bytes={span_bytes}"),
        );
        return Built::TreeUnreadable;
    }
    let Ok(records) = strip_store::read_range(root, camera, start_ms, end_ms) else {
        log_event(
            "scrub",
            "chunk-unreadable",
            format!("camera={camera} span unreadable"),
        );
        return Built::TreeUnreadable;
    };
    if records.is_empty() {
        return Built::NoPictures;
    }
    log_event(
        "scrub",
        "chunk-built",
        format!("camera={camera} pictures={}", records.len()),
    );
    chunk_body(start_ms, &records).map_or(Built::TreeUnreadable, Built::Chunk)
}

fn chunk_body(start_ms: i64, pictures: &[StripRecord]) -> Option<Vec<u8>> {
    let count = u32::try_from(pictures.len()).ok()?;
    let records = usize::try_from(count).ok()?;
    let table_bytes = records
        .saturating_mul(size_of::<i64>())
        .saturating_add(records.saturating_mul(size_of::<u32>()));
    let body_bytes: usize = pictures.iter().map(|picture| picture.jpeg.len()).sum();
    // The exact final size, so the one allocation never doubles through the span.
    let mut out = Vec::with_capacity(
        CHUNK_MAGIC
            .len()
            .saturating_add(size_of::<u32>())
            .saturating_add(size_of::<u32>())
            .saturating_add(table_bytes)
            .saturating_add(body_bytes),
    );
    out.extend_from_slice(&CHUNK_MAGIC);
    out.extend_from_slice(&CHUNK_VERSION.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    for picture in pictures {
        out.extend_from_slice(&picture.wall_ms.checked_sub(start_ms)?.to_be_bytes());
        out.extend_from_slice(&u32::try_from(picture.jpeg.len()).ok()?.to_be_bytes());
    }
    for picture in pictures {
        out.extend_from_slice(&picture.jpeg);
    }
    Some(out)
}

fn answer(built: &Built) -> Response {
    match built {
        Built::Chunk(body) => Response {
            status: Cow::Borrowed("200 OK"),
            body: body.clone(),
            content_type: Cow::Borrowed("application/octet-stream"),
            cache_control: Cow::Borrowed("no-store"),
            extra: Vec::new(),
            stream: None,
        },
        Built::NoPictures => {
            error_response("404 Not Found", "no_preview", "The span holds no pictures.")
        }
        Built::TreeUnreadable => error_response(
            "503 Service Unavailable",
            "recording_unavailable",
            "The stored scrub pictures could not be read.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_parts_accepts_only_three_plain_segments() {
        assert!(chunk_parts("/corvette/api/v1/scrub/front/1000/1300").is_some());
        for path in [
            "/corvette/api/v1/scrub/front/1000",
            "/corvette/api/v1/scrub/front/1000/1300/1",
            "/corvette/api/v1/scrub//1000/1300",
            "/corvette/api/v1/scrub/front//1300",
            "/corvette/api/v1/scrub/front/1000/",
            "/corvette/api/v1/scrubbing/front/1/2",
        ] {
            assert!(chunk_parts(path).is_none(), "path {path:?}");
        }
    }

    #[test]
    fn whole_number_accepts_digits_only_inside_the_millisecond_safe_range() {
        assert_eq!(whole_number("0"), Some(0));
        assert_eq!(whole_number("1700000000"), Some(1_700_000_000));
        assert_eq!(
            whole_number(&((i64::MAX / 1_000).to_string())),
            Some(i64::MAX / 1_000)
        );
        for text in [
            "",
            "a",
            "-1",
            "+1",
            "1.5",
            " 1",
            &i64::MAX.to_string(),
            "99999999999999999999",
        ] {
            assert!(whole_number(text).is_none(), "text {text:?}");
        }
    }

    fn record(at: i64, jpeg: &[u8]) -> StripRecord {
        StripRecord {
            wall_ms: at,
            jpeg: jpeg.to_vec(),
        }
    }

    #[test]
    fn chunk_body_lists_every_entry_then_concatenates_the_pictures() {
        let body = chunk_body(5_000, &[record(5_000, b"ab"), record(6_500, b"cde")])
            .expect("two pictures encode");
        assert_eq!(
            body.get(..12).expect("header"),
            b"SCRH\x00\x00\x00\x01\x00\x00\x00\x02"
        );
        let mut entries = Vec::new();
        entries.extend(0i64.to_be_bytes());
        entries.extend(2u32.to_be_bytes());
        entries.extend(1_500i64.to_be_bytes());
        entries.extend(3u32.to_be_bytes());
        assert_eq!(body.get(12..36).expect("entries"), entries);
        assert_eq!(body.get(36..).expect("pictures"), b"abcde");
    }

    fn sources_start_processes(text: &str) -> bool {
        const FORBIDDEN: [&str; 4] = [
            "std::process",
            "tokio::process",
            "rusqlite",
            "open_read_only",
        ];
        FORBIDDEN.iter().any(|token| text.contains(token))
    }

    #[test]
    fn the_chunk_route_body_holds_no_query_library_or_process() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/api_server/scrub.rs"
        ))
        .expect("module source readable");
        let body = text
            .split("#[cfg(test)]")
            .next()
            .expect("the test marker exists");
        assert!(
            !sources_start_processes(body),
            "the chunk route must read store files only"
        );
        assert!(
            body.contains("strip_store::read_range"),
            "the rule must be able to see a real body"
        );
    }

    #[test]
    fn the_process_rule_flags_a_planted_caller() {
        assert!(sources_start_processes(
            "fn build() { std::process::Command::new(\"ffmpeg\").output(); }"
        ));
        assert!(!sources_start_processes(
            "fn build() { std::fs::read(\"a.strip\"); }"
        ));
    }

    fn inflight_spans(chunks: &ScrubChunks) -> usize {
        chunks
            .inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    #[tokio::test]
    async fn a_cancelled_waiter_never_leaves_an_empty_span_behind() {
        let chunks = ScrubChunks::default();
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let builder = chunks.join(("front".to_string(), 1_000_i64, 1_004_i64));
        let init = builder.span.cell.get_or_init(|| async {
            assert!(gate_rx.await.is_ok(), "the build gate stays open");
            Arc::new(Built::NoPictures)
        });
        let waiter = chunks.join(("front".to_string(), 1_000_i64, 1_004_i64));
        drop(waiter);
        assert_eq!(
            inflight_spans(&chunks),
            1,
            "the running build keeps its span"
        );
        let orphan = chunks.join(("back".to_string(), 1_000_i64, 1_004_i64));
        assert_eq!(inflight_spans(&chunks), 2, "the orphan joins the map");
        drop(orphan);
        assert_eq!(
            inflight_spans(&chunks),
            1,
            "a cancelled span leaves nothing behind"
        );
        gate_tx.send(()).expect("the build gate opens");
        let built = init.await;
        assert!(matches!(**built, Built::NoPictures), "the build answers");
        drop(builder);
        assert_eq!(
            inflight_spans(&chunks),
            0,
            "a finished build leaves nothing behind"
        );
    }

    #[test]
    fn records_answer_in_time_order_across_minute_files_with_the_span_ends_inclusive() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "corvette-scrub-store-order-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // Appended out of time order across two minute files: only record times order the answer.
        strip_store::append(&dir, "front", 1_025_000, b"late").expect("later minute first");
        strip_store::append(&dir, "front", 999_500, b"before-start").expect("just before span");
        strip_store::append(&dir, "front", 1_000_000, b"first").expect("at the span start");
        strip_store::append(&dir, "front", 1_001_000, b"second").expect("inside the span");
        let built = build_chunk(&dir, "front", 1_000_000, 1_025_000);
        std::fs::remove_dir_all(&dir).expect("fixture cleanup");
        let Built::Chunk(body) = built else {
            panic!("the three in-span records build a chunk");
        };
        let count = u32::from_be_bytes(body[8..12].try_into().expect("count")) as usize;
        let offsets: Vec<i64> = (0..count)
            .map(|index| {
                i64::from_be_bytes(
                    body[12 + index * 12..20 + index * 12]
                        .try_into()
                        .expect("offset"),
                )
            })
            .collect();
        assert_eq!(offsets, [0, 1_000, 25_000], "answer offsets in time order");
        assert_eq!(
            body.get(12 + count * 12..).expect("pictures"),
            b"firstsecondlate",
            "each record in the span answers exactly once"
        );
    }

    #[test]
    fn chunk_body_reserves_the_exact_size_and_writes_the_documented_layout() {
        let pictures = [
            StripRecord {
                wall_ms: 1_000,
                jpeg: vec![0x11u8; 5],
            },
            StripRecord {
                wall_ms: 2_500,
                jpeg: vec![0x22u8; 7],
            },
        ];
        let body = chunk_body(1_000, &pictures).expect("two pictures build a chunk");
        let mut expected: Vec<u8> = Vec::new();
        expected.extend_from_slice(&CHUNK_MAGIC);
        expected.extend_from_slice(&CHUNK_VERSION.to_be_bytes());
        expected.extend_from_slice(&2u32.to_be_bytes());
        for picture in &pictures {
            expected.extend_from_slice(&(picture.wall_ms - 1_000).to_be_bytes());
            let len = u32::try_from(picture.jpeg.len()).expect("fixture length fits u32");
            expected.extend_from_slice(&len.to_be_bytes());
        }
        for picture in &pictures {
            expected.extend_from_slice(&picture.jpeg);
        }
        assert_eq!(body.capacity(), expected.len(), "one exact allocation");
        assert_eq!(body, expected);
    }
}
