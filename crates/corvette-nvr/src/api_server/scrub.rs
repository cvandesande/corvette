//! `GET /corvette/api/v1/scrub/<camera>/<start>/<end>`: one span's stored pictures.
//!
//! Assembled from the picture tree by listings and file reads only, so that one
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
use corvette_api::scrub::{self, PictureFile};
use corvette_media_bridge::record_config::MAX_PIECE_SPAN_MS;
use corvette_media_bridge::utc::utc_parts;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::OnceCell;

const TREE_DIR: &str = "scrub";
const HOUR_MS: i64 = 3_600_000;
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
            let left = self.span.waiters.fetch_sub(1, Ordering::Relaxed) - 1;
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
    if end - start > SPAN_CAP_SECONDS {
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
    let (start_ms, end_ms) = (start * 1_000, end * 1_000);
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

fn named_span(name: &str) -> Option<(i64, i64)> {
    let stem = name.strip_suffix(".scrub")?;
    let (start, end) = stem.split_once('-')?;
    Some((whole_number(start)?, whole_number(end)?))
}

/// One picture file overlapping the span: path, declared start, name for log lines.
struct PicturePiece {
    path: PathBuf,
    start_ms: i64,
    name: String,
}

/// One kept picture: time, its file's start and name (deterministic tie-breaks), length, bytes.
struct ChosenPicture {
    at: i64,
    piece_start: i64,
    name: String,
    len: u32,
    jpeg: Vec<u8>,
}

fn chosen(
    file: &PictureFile<'_>,
    piece: &PicturePiece,
    start_ms: i64,
    end_ms: i64,
) -> Option<Vec<ChosenPicture>> {
    let mut picked = Vec::new();
    for picture in file.pictures() {
        let len = u32::try_from(picture.jpeg.len()).ok()?;
        let Ok(offset) = i64::try_from(picture.offset_ms) else {
            continue;
        };
        let Some(at) = piece.start_ms.checked_add(offset) else {
            continue;
        };
        if at >= start_ms && at <= end_ms {
            picked.push(ChosenPicture {
                at,
                piece_start: piece.start_ms,
                name: piece.name.clone(),
                len,
                jpeg: picture.jpeg.to_vec(),
            });
        }
    }
    Some(picked)
}

/// The picture files overlapping `[start_ms, end_ms]` and their combined size; `None`
/// when a listing or metadata cannot be read, absent hour directories contributing nothing.
fn overlapping_pieces(
    camera_dir: &Path,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
) -> Option<(Vec<PicturePiece>, u64)> {
    let wide_start = start_ms - i64::from(MAX_PIECE_SPAN_MS);
    let mut pieces: Vec<PicturePiece> = Vec::new();
    let mut span_bytes: u64 = 0;
    for hour in wide_start.div_euclid(HOUR_MS)..=end_ms.div_euclid(HOUR_MS) {
        let parts = utc_parts(hour * HOUR_MS);
        let hour_dir = camera_dir
            .join(format!(
                "{:04}-{:02}-{:02}",
                parts.year, parts.month, parts.day
            ))
            .join(format!("{:02}", parts.hour));
        let listing = match std::fs::read_dir(&hour_dir) {
            Ok(listing) => listing,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                log_event("scrub", "chunk-tree-unreadable", format!("camera={camera}"));
                return None;
            }
        };
        for entry in listing {
            let Ok(entry) = entry else {
                log_event("scrub", "chunk-tree-unreadable", format!("camera={camera}"));
                return None;
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(piece) = named_span(name) else {
                continue;
            };
            if piece.1 < start_ms || piece.0 > end_ms {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                log_event(
                    "scrub",
                    "chunk-file-unreadable",
                    format!("camera={camera} name={name}"),
                );
                return None;
            };
            span_bytes = span_bytes.saturating_add(metadata.len());
            pieces.push(PicturePiece {
                path: hour_dir.join(name),
                start_ms: piece.0,
                name: name.to_string(),
            });
        }
    }
    Some((pieces, span_bytes))
}

fn build_chunk(root: &Path, camera: &str, start_ms: i64, end_ms: i64) -> Built {
    let camera_dir = root.join(TREE_DIR).join(camera);
    let Some((pieces, span_bytes)) = overlapping_pieces(&camera_dir, camera, start_ms, end_ms)
    else {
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
    let mut pictures: Vec<ChosenPicture> = Vec::new();
    for piece in &pieces {
        let bytes = match std::fs::read(&piece.path) {
            Ok(bytes) => bytes,
            // Expiry can remove a file between the listing and the read.
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                log_event(
                    "scrub",
                    "chunk-file-unreadable",
                    format!("camera={camera} name={}", piece.name),
                );
                return Built::TreeUnreadable;
            }
        };
        match scrub::parse(&bytes) {
            Err(err) => {
                log_event(
                    "scrub",
                    "chunk-file-skipped",
                    format!("camera={camera} name={}: {err}", piece.name),
                );
            }
            Ok(file) => match chosen(&file, piece, start_ms, end_ms) {
                Some(picked) => pictures.extend(picked),
                None => {
                    log_event(
                        "scrub",
                        "chunk-file-skipped",
                        format!(
                            "camera={camera} name={}: too wide for the header",
                            piece.name
                        ),
                    );
                }
            },
        }
    }
    if pictures.is_empty() {
        return Built::NoPictures;
    }
    // Directory listings have no defined order; this sort alone orders the answer.
    pictures.sort_by(|a, b| {
        (a.at, a.piece_start, a.name.as_str()).cmp(&(b.at, b.piece_start, b.name.as_str()))
    });
    log_event(
        "scrub",
        "chunk-built",
        format!("camera={camera} pictures={}", pictures.len()),
    );
    chunk_body(start_ms, &pictures).map_or(Built::TreeUnreadable, Built::Chunk)
}

fn chunk_body(start_ms: i64, pictures: &[ChosenPicture]) -> Option<Vec<u8>> {
    let count = u32::try_from(pictures.len()).ok()?;
    let mut out = Vec::new();
    out.extend_from_slice(&CHUNK_MAGIC);
    out.extend_from_slice(&CHUNK_VERSION.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    for picture in pictures {
        out.extend_from_slice(&(picture.at - start_ms).to_be_bytes());
        out.extend_from_slice(&picture.len.to_be_bytes());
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

    #[test]
    fn named_span_reads_declared_milliseconds_and_refuses_other_names() {
        assert_eq!(named_span("1000-1300.scrub"), Some((1_000, 1_300)));
        for name in [
            "a-b.scrub",
            "1000.scrub",
            "1000-1300",
            "-1300.scrub",
            "1000-.scrub",
            "1000-1300.txt",
        ] {
            assert_eq!(named_span(name), None, "name {name:?}");
        }
    }

    fn picture(at: i64, jpeg: &[u8]) -> ChosenPicture {
        ChosenPicture {
            at,
            piece_start: at,
            name: String::new(),
            len: u32::try_from(jpeg.len()).expect("fixture length fits the header"),
            jpeg: jpeg.to_vec(),
        }
    }

    #[test]
    fn chunk_body_lists_every_entry_then_concatenates_the_pictures() {
        let body = chunk_body(5_000, &[picture(5_000, b"ab"), picture(6_500, b"cde")])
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
            "the chunk route must read listings and files only"
        );
        assert!(
            body.contains("read_dir"),
            "the rule must be able to see a real body"
        );
    }

    #[test]
    fn the_process_rule_flags_a_planted_caller() {
        assert!(sources_start_processes(
            "fn build() { std::process::Command::new(\"ffmpeg\").output(); }"
        ));
        assert!(!sources_start_processes(
            "fn build() { std::fs::read(\"a.scrub\"); }"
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

    fn write_piece(hour: &Path, start_ms: i64, end_ms: i64, pictures: &[(u64, &[u8])]) {
        let owned: Vec<scrub::Picture<'_>> = pictures
            .iter()
            .map(|(offset_ms, jpeg)| scrub::Picture {
                offset_ms: *offset_ms,
                jpeg,
            })
            .collect();
        let bytes = scrub::encode(&owned).expect("fixture file encodes");
        std::fs::write(hour.join(format!("{start_ms}-{end_ms}.scrub")), bytes).expect("write");
    }

    #[test]
    fn pictures_merge_across_files_in_time_order_with_ties_ordered_by_their_file() {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "corvette-scrub-order-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let hour = dir
            .join("scrub")
            .join("front")
            .join("1970-01-01")
            .join("00");
        std::fs::create_dir_all(&hour).expect("picture directory");
        // Written newest picture first, and named so a lexicographic listing is
        // the reverse of time order too; the premise assert below checks the real listing.
        write_piece(&hour, 1_002_000, 1_004_000, &[(500, b"late")]);
        write_piece(&hour, 1_000_000, 1_004_000, &[(1_000, b"tie-b")]);
        write_piece(&hour, 999_500, 1_004_000, &[(1_500, b"tie-a")]);
        write_piece(&hour, 999_999, 1_004_000, &[(1, b"first")]);
        let listed: Vec<String> = std::fs::read_dir(&hour)
            .expect("listing")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_ne!(
            listed.join(","),
            "999999-1004000.scrub,999500-1004000.scrub,1000000-1004000.scrub,1002000-1004000.scrub",
            "this filesystem lists in answer order; the sort stays unpinned here"
        );
        let built = build_chunk(&dir, "front", 1_000_000, 1_004_000);
        std::fs::remove_dir_all(&dir).expect("fixture cleanup");
        let Built::Chunk(body) = built else {
            panic!("the four pictures build a chunk");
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
        assert_eq!(
            offsets,
            [0, 1_000, 1_000, 2_500],
            "answer offsets in time order"
        );
        assert_eq!(
            body.get(12 + count * 12..).expect("pictures"),
            b"firsttie-atie-blate",
            "equal times answer earlier-started file first, then by name"
        );
    }
}
