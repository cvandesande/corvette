//! One still frame decoded from recorded footage for the range-still route.

use crate::api_server::activity::{
    MAX_RANGE_SECONDS, parse_parameters, parse_timestamp, percent_decode, percent_encode_segment,
};
use crate::api_server::camera_enabled;
use crate::api_server::config::ConfigSource;
use crate::api_server::detection::Relay;
use crate::api_server::download::camera_name_is_plain;
use crate::api_server::playlist::piece_relative_path;
use crate::api_server::recordings::to_millis;
use crate::api_server::still;
use crate::api_server::{
    Request, Response, bad_request, camera_not_found, config_unavailable, error_response,
    log_event, no_footage, no_picture, recording_unavailable,
};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

/// The `corvette` image installs `ffmpeg` as a package, so it is found by name on `PATH`.
pub const DEFAULT_PROGRAM: &str = "ffmpeg";

pub const MAX_HEIGHT: u32 = 720;

const DECODE_PERMITS: usize = 2;
const MAX_DECODED_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECODER_DETAIL_BYTES: usize = 4096;
const MAX_CACHED_FRAMES: usize = 64;
const MAX_CACHED_FRAME_BYTES: usize = 1024 * 1024;
const MAX_CACHED_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const JPEG_QUALITY: &str = "2";
const READ_CHUNK_BYTES: usize = 64 * 1024;

// `media.clip`'s half-open overlap check (`events.rs` `CLIP_EXISTS_SQL`) pinned to one millisecond: `at_ms` becomes `[at_ms, at_ms + 1)`; `piece_covers` answers the same predicate as a `bool`.
const COVERING_PIECE_SQL: &str = "SELECT seq, start_ts, path FROM pieces \
     WHERE camera = ?1 AND start_ts < ?2 AND end_ts > ?3 ORDER BY start_ts, seq LIMIT 1";

pub(crate) fn piece_covers(
    connection: &rusqlite::Connection,
    camera: &str,
    at_ms: i64,
) -> rusqlite::Result<bool> {
    let sql = format!("SELECT EXISTS(SELECT 1 FROM ({COVERING_PIECE_SQL}) t)");
    connection.query_row(&sql, params![camera, at_ms + 1, at_ms], |row| row.get(0))
}

/// The raw parts of one range-still address; `handle` validates the values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RangeStillPath<'a> {
    pub(crate) camera: &'a str,
    pub(crate) start: &'a str,
    pub(crate) end: &'a str,
}

/// Splits a range-still address into its camera and bounds, or `None` for any other path.
pub(crate) fn still_parts(path: &str) -> Option<RangeStillPath<'_>> {
    let prefix = format!("{}media/", crate::api_server::API_PREFIX);
    let rest = path.strip_prefix(prefix.as_str())?;
    let parts: Vec<&str> = rest.split('/').collect();
    let [camera, "start", start, "end", end, "still.jpg"] = parts.as_slice() else {
        return None;
    };
    (!camera.is_empty() && !start.is_empty() && !end.is_empty()).then_some(RangeStillPath {
        camera,
        start,
        end,
    })
}

/// The range-still address for one camera range, `height` pixels tall.
pub(crate) fn still_address(camera: &str, start: f64, end: f64, height: u32) -> String {
    format!(
        "{}media/{}/start/{}/end/{}/still.jpg?height={height}",
        crate::api_server::API_PREFIX,
        percent_encode_segment(camera),
        start,
        end,
    )
}

pub(crate) fn checked_height(value: &str) -> Result<u32, String> {
    let whole = value
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| value.parse::<u32>().ok())
        .flatten();
    match whole {
        Some(height) if (1..=MAX_HEIGHT).contains(&height) => Ok(height),
        _ => Err(format!(
            "`height` must be a whole number from 1 to {MAX_HEIGHT}"
        )),
    }
}

pub(crate) fn parse_height(query: &str) -> Result<u32, String> {
    let params = parse_parameters(query, &["height"])?;
    params
        .get("height")
        .map_or(Ok(still::DEFAULT_HEIGHT), |value| checked_height(value))
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CacheKey {
    camera: String,
    at_ms: i64,
    height: u32,
}

struct FrameCache {
    frames: HashMap<CacheKey, Vec<u8>>,
    insertion_order: VecDeque<CacheKey>,
    total_bytes: usize,
}

/// Shared per-server state: the `ffmpeg` program, [`DECODE_PERMITS`] decode slots and a cache
/// bounded to [`MAX_CACHED_FRAMES`] frames. A permit is held for exactly one decode; a waiter
/// that outlives its request is closed along with the connection, which bounds the queue.
pub(crate) struct RangeStills {
    program: PathBuf,
    decode_permits: Semaphore,
    cache: Mutex<FrameCache>,
}

impl RangeStills {
    pub(crate) fn new(program: &Path) -> Self {
        Self {
            program: program.to_path_buf(),
            decode_permits: Semaphore::const_new(DECODE_PERMITS),
            cache: Mutex::new(FrameCache {
                frames: HashMap::new(),
                insertion_order: VecDeque::new(),
                total_bytes: 0,
            }),
        }
    }

    fn lookup(&self, key: &CacheKey) -> Option<Vec<u8>> {
        let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.frames.get(key).cloned()
    }

    fn store(&self, key: &CacheKey, frame: &[u8]) {
        if frame.len() > MAX_CACHED_FRAME_BYTES {
            return;
        }
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(superseded) = cache.frames.remove(key) {
            cache.total_bytes -= superseded.len();
        }
        while cache.frames.len() >= MAX_CACHED_FRAMES
            || cache.total_bytes + frame.len() > MAX_CACHED_TOTAL_BYTES
        {
            let evicted = cache
                .insertion_order
                .pop_front()
                .expect("the eviction order holds every cached key");
            if let Some(frame) = cache.frames.remove(&evicted) {
                cache.total_bytes -= frame.len();
            }
        }
        cache.total_bytes += frame.len();
        cache.insertion_order.push_back(key.clone());
        cache.frames.insert(key.clone(), frame.to_vec());
    }
}

struct CoveringPiece {
    seek_seconds: String,
    path: PathBuf,
}

enum FrameFailure {
    IndexUnreadable,
    NoPiece,
    PieceUnreadable { seq: i64 },
    DecoderMissing { detail: String },
    DecoderFailed { detail: String },
    DecoderOverflow,
}

impl FrameFailure {
    fn response(self, camera: &str) -> Response {
        match self {
            Self::IndexUnreadable => recording_unavailable(),
            Self::NoPiece => no_footage(),
            Self::PieceUnreadable { seq } => {
                log_event(
                    "range-still",
                    "recording-piece-unreadable",
                    format!("camera={camera} seq={seq}"),
                );
                recording_unavailable()
            }
            Self::DecoderMissing { detail } => {
                log_event(
                    "range-still",
                    "decoder-missing",
                    format!("camera={camera} {detail}"),
                );
                frame_unavailable()
            }
            Self::DecoderFailed { detail } => {
                log_event(
                    "range-still",
                    "decoder-failed",
                    format!("camera={camera} {detail}"),
                );
                frame_unavailable()
            }
            Self::DecoderOverflow => {
                log_event(
                    "range-still",
                    "decoder-overflow",
                    format!("camera={camera}"),
                );
                frame_unavailable()
            }
        }
    }
}

fn frame_unavailable() -> Response {
    error_response(
        "503 Service Unavailable",
        "frame_unavailable",
        "A frame could not be decoded from the recording.",
    )
}

/// The answer to one range-still request: the frame at the midpoint of the range.
pub(crate) async fn handle(
    request: &Request,
    config: &ConfigSource,
    detection: &Relay,
    index_path: &Path,
    media: RangeStillPath<'_>,
    stills: &RangeStills,
) -> Response {
    let camera = match percent_decode(media.camera) {
        Ok(camera) => camera,
        Err(reason) => return bad_request(&reason),
    };
    let start = match parse_timestamp("start", media.start) {
        Ok(start) => start,
        Err(reason) => return bad_request(&reason),
    };
    let end = match parse_timestamp("end", media.end) {
        Ok(end) => end,
        Err(reason) => return bad_request(&reason),
    };
    let height = match parse_height(&request.query) {
        Ok(height) => height,
        Err(reason) => return bad_request(&reason),
    };
    if to_millis(start) > to_millis(end) || end - start > MAX_RANGE_SECONDS {
        return no_footage();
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
    // The midpoint names a better frame than the range's first frame, and it exists for equal bounds.
    let key = CacheKey {
        camera,
        at_ms: to_millis(f64::midpoint(start, end)),
        height,
    };
    if let Some(frame) = stills.lookup(&key) {
        return Response::jpeg(frame);
    }
    // The semaphore is created here and never closed, so a wait can only end in a permit.
    let permit = stills
        .decode_permits
        .acquire()
        .await
        .expect("the decode semaphore is never closed");
    if let Some(frame) = stills.lookup(&key) {
        return Response::jpeg(frame);
    }
    let frame = match frame_of(&key, index_path, height, &stills.program).await {
        Ok(frame) => frame,
        Err(failure) => {
            drop(permit);
            return failure.response(&key.camera);
        }
    };
    drop(permit);
    stills.store(&key, &frame);
    Response::jpeg(frame)
}

async fn frame_of(
    key: &CacheKey,
    index_path: &Path,
    height: u32,
    program: &Path,
) -> Result<Vec<u8>, FrameFailure> {
    let index_path = index_path.to_path_buf();
    let camera = key.camera.clone();
    let at_ms = key.at_ms;
    let piece = tokio::task::spawn_blocking(move || covering_piece(&index_path, &camera, at_ms))
        .await
        .map_err(|_| FrameFailure::IndexUnreadable)??;
    decode_frame(program, &piece, height).await
}

fn covering_piece(
    index_path: &Path,
    camera: &str,
    at_ms: i64,
) -> Result<CoveringPiece, FrameFailure> {
    let connection = crate::api_server::database::open_read_only(index_path)
        .map_err(|_| FrameFailure::IndexUnreadable)?;
    let row = connection
        .query_row(
            COVERING_PIECE_SQL,
            params![camera, at_ms + 1, at_ms],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|_| FrameFailure::IndexUnreadable)?;
    let Some((seq, start_ts, stored)) = row else {
        return Err(FrameFailure::NoPiece);
    };
    let relative =
        piece_relative_path(&stored, camera).ok_or(FrameFailure::PieceUnreadable { seq })?;
    let root = index_path
        .parent()
        .map_or_else(PathBuf::new, Path::to_path_buf);
    let path = root.join(relative);
    File::open(&path).map_err(|_| FrameFailure::PieceUnreadable { seq })?;
    // The covering predicate makes `start_ts` at most `at_ms`, so the seek is never negative.
    let seek_millis = at_ms - start_ts;
    Ok(CoveringPiece {
        seek_seconds: format!("{}.{:03}", seek_millis / 1000, seek_millis % 1000),
        path,
    })
}

/// Decodes one scaled JPEG frame from `piece`, bounded to [`MAX_DECODED_BYTES`]. The child is
/// killed and reaped when this future is dropped, which is how the connection deadline closes it.
async fn decode_frame(
    program: &Path,
    piece: &CoveringPiece,
    height: u32,
) -> Result<Vec<u8>, FrameFailure> {
    let mut command = Command::new(program);
    command.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);
    command.arg("-ss").arg(&piece.seek_seconds);
    command.arg("-i").arg(&piece.path);
    command.args(["-frames:v", "1"]);
    command.arg("-vf").arg(format!("scale=-2:{height}"));
    command.args([
        "-f",
        "image2",
        "-c:v",
        "mjpeg",
        "-q:v",
        JPEG_QUALITY,
        "pipe:1",
    ]);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|err| FrameFailure::DecoderMissing {
            detail: err.to_string(),
        })?;
    let stdout = child
        .stdout
        .take()
        .expect("a fresh child hands out its stdout once");
    let stderr = child.stderr.take();
    let (frame, detail) = tokio::join!(read_capped(stdout), stderr_tail(stderr));
    let frame = frame?;
    let status = child
        .wait()
        .await
        .map_err(|err| FrameFailure::DecoderFailed {
            detail: err.to_string(),
        })?;
    if !status.success() {
        return Err(FrameFailure::DecoderFailed {
            detail: format!("decoder exit {status}: {detail}"),
        });
    }
    if frame.is_empty() {
        return Err(FrameFailure::DecoderFailed {
            detail: "decoder answered no bytes".to_owned(),
        });
    }
    if !frame.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err(FrameFailure::DecoderFailed {
            detail: "decoder answered a body that is not a JPEG".to_owned(),
        });
    }
    Ok(frame)
}

async fn read_capped<R: AsyncRead + Unpin>(mut reader: R) -> Result<Vec<u8>, FrameFailure> {
    let mut body = Vec::new();
    let mut chunk = vec![0_u8; READ_CHUNK_BYTES];
    loop {
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|err| FrameFailure::DecoderFailed {
                detail: err.to_string(),
            })?;
        if read == 0 {
            return Ok(body);
        }
        if body.len() + read > MAX_DECODED_BYTES {
            return Err(FrameFailure::DecoderOverflow);
        }
        body.extend_from_slice(&chunk[..read]);
    }
}

async fn stderr_tail(stderr: Option<tokio::process::ChildStderr>) -> String {
    let Some(mut stderr) = stderr else {
        return String::new();
    };
    let mut tail = Vec::new();
    let mut chunk = vec![0_u8; 1024];
    while tail.len() < MAX_DECODER_DETAIL_BYTES {
        let Ok(read) = stderr.read(&mut chunk).await else {
            break;
        };
        if read == 0 {
            break;
        }
        tail.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn still_parts_returns_the_parts_of_the_range_still_address() {
        assert_eq!(
            still_parts("/corvette/api/v1/media/front/start/10.5/end/12/still.jpg"),
            Some(RangeStillPath {
                camera: "front",
                start: "10.5",
                end: "12"
            })
        );
    }

    #[test]
    fn still_parts_refuses_every_path_that_is_not_one_range_still_address() {
        for path in [
            "/corvette/api/v1/media/front/start/10/end/12/master.m3u8",
            "/corvette/api/v1/media//start/10/end/12/still.jpg",
            "/corvette/api/v1/media/front/start//end/12/still.jpg",
            "/corvette/api/v1/media/front/start/10/end//still.jpg",
            "/corvette/api/v1/media/front/start/10/still.jpg",
            "/corvette/api/v1/media/front/start/10/end/12/still.jpg/extra",
            "/corvette/api/v1/cameras/front/still.jpg",
            "/corvette/api/v1/media/front/still/10/end/12/still.jpg",
        ] {
            assert_eq!(still_parts(path), None, "path {path:?}");
        }
    }

    #[test]
    fn parse_height_defaults_without_a_height_and_accepts_the_ends_of_its_range() {
        assert_eq!(parse_height(""), Ok(270));
        assert_eq!(parse_height("height=1"), Ok(1));
        assert_eq!(parse_height("height=720"), Ok(720));
    }

    #[test]
    fn parse_height_refuses_anything_but_a_plain_whole_number_in_range() {
        for query in [
            "height=0",
            "height=721",
            "height=abc",
            "height=",
            "height=+5",
            "height=-1",
            "height=1.5",
            "height=99999999999999999999",
            "height=1&height=2",
            "width=1",
        ] {
            assert!(parse_height(query).is_err(), "query {query:?}");
        }
    }
}
