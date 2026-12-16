//! Addresses, plan and answers of the playlist route directory for one camera range.

use crate::api_server::activity::{MAX_RANGE_SECONDS, parse_timestamp, percent_decode};
use crate::api_server::config::ConfigSource;
use crate::api_server::rebase::{self, FragmentPart, InitFingerprint, PieceParts, Timeline};
use crate::api_server::recordings::to_millis;
use crate::api_server::{
    Request, Response, bad_request, config_unavailable, error_response, log_event, no_footage,
    recording_unavailable,
};
use rusqlite::{Connection, Row, params};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

const MAX_INIT_BYTES: u64 = 1024 * 1024;
const MAX_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PLAN_PIECES: i64 = 25_000;
const GAP_AFTER_MS: i64 = 1_000;
const DAY_MS: i64 = 86_400_000;
const MEDIA_TYPE_PLAYLIST: &str = "application/vnd.apple.mpegurl";
const MEDIA_TYPE_MP4: &str = "video/mp4";

const PLAN_SQL: &str = "SELECT seq, start_ts, end_ts, duration_s, path, size_bytes \
     FROM pieces WHERE camera = ?1 AND start_ts < ?2 AND end_ts > ?3 ORDER BY start_ts, seq";

const PLAN_COUNT_SQL: &str = "SELECT count(*) FROM pieces \
     WHERE camera = ?1 AND start_ts < ?2 AND end_ts > ?3";

/// One accepted file name of a playlist directory, with the parsed number the
/// `init-` and `seg-` files carry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MediaFile {
    Master,
    Index,
    Init(u64),
    Segment(u64),
    Download,
}

/// The raw parts of one playlist-route address; the values are validated by `handle`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MediaPath<'a> {
    pub(crate) camera: &'a str,
    pub(crate) start: &'a str,
    pub(crate) end: &'a str,
    pub(crate) file: MediaFile,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PieceRead {
    Unreadable,
    Malformed,
}

#[derive(Debug)]
pub(crate) enum PlanError {
    IndexUnreadable,
    PieceUnreadable { seq: i64 },
    PieceMalformed { seq: i64 },
    TooManyPieces,
}

#[derive(Debug)]
pub(crate) enum Answer {
    Playlist(Vec<u8>),
    Mp4(Vec<u8>),
    Mp4Partial {
        body: Vec<u8>,
        content_range: String,
    },
    Mp4Unsatisfiable {
        total: usize,
    },
    PieceUnreadable {
        seq: i64,
    },
    PieceMalformed {
        seq: i64,
    },
    IndexUnreadable,
    NotFound,
}

pub(crate) enum RangeAnswer {
    Whole,
    Partial { start: usize, end: usize },
    Unsatisfiable,
}

struct PieceRow {
    seq: i64,
    start_ts: i64,
    end_ts: i64,
    duration_s: f64,
    path: String,
    size_bytes: i64,
}

pub(crate) struct PlannedPiece {
    pub(crate) seq: i64,
    pub(crate) start_ts: i64,
    pub(crate) end_ts: i64,
    pub(crate) duration_s: f64,
    pub(crate) size_bytes: i64,
    pub(crate) path: PathBuf,
}

pub(crate) struct Plan {
    pub(crate) pieces: Vec<PlannedPiece>,
    pub(crate) timeline: Timeline,
}

/// Splits a playlist-route address into its camera, bounds and file, or `None`
/// when the path is not one address of one playlist directory.
pub(crate) fn media_parts(path: &str) -> Option<MediaPath<'_>> {
    let prefix = format!("{}media/", crate::api_server::API_PREFIX);
    let rest = path.strip_prefix(prefix.as_str())?;
    let parts: Vec<&str> = rest.split('/').collect();
    let [camera, "start", start, "end", end, file] = parts.as_slice() else {
        return None;
    };
    if camera.is_empty() || start.is_empty() || end.is_empty() {
        return None;
    }
    let file = match *file {
        "master.m3u8" => MediaFile::Master,
        "index.m3u8" => MediaFile::Index,
        "download.mp4" => MediaFile::Download,
        name => match (
            name.strip_prefix("init-")
                .and_then(|rest| rest.strip_suffix(".mp4")),
            name.strip_prefix("seg-")
                .and_then(|rest| rest.strip_suffix(".m4s")),
        ) {
            (Some(run), _) => MediaFile::Init(plain_u64(run)?),
            (None, Some(number)) => MediaFile::Segment(plain_u64(number)?),
            (None, None) => return None,
        },
    };
    Some(MediaPath {
        camera,
        start,
        end,
        file,
    })
}

/// The answer for one validated playlist-route request.
pub(crate) async fn handle(
    request: &Request,
    config: &ConfigSource,
    index_path: &Path,
    media_root: &Path,
    media: MediaPath<'_>,
) -> Response {
    if media.file == MediaFile::Download {
        return crate::api_server::download::handle(request, config, index_path, media_root, media)
            .await;
    }
    let (camera, start, end) = match validated_bounds(request, config, &media).await {
        Ok(bounds) => bounds,
        Err(response) => return response,
    };
    let range = request.range.clone();
    let answer = match read_plan(
        index_path,
        media_root,
        &camera,
        to_millis(start),
        to_millis(end),
    )
    .await
    {
        Err(PlanError::TooManyPieces) => Answer::NotFound,
        Err(PlanError::IndexUnreadable) => Answer::IndexUnreadable,
        Err(PlanError::PieceUnreadable { seq }) => Answer::PieceUnreadable { seq },
        Err(PlanError::PieceMalformed { seq }) => Answer::PieceMalformed { seq },
        Ok(plan) => serve(&plan, media.file, range.as_deref()),
    };
    answer_response(answer, &camera)
}

pub(crate) async fn validated_bounds(
    request: &Request,
    config: &ConfigSource,
    media: &MediaPath<'_>,
) -> Result<(String, f64, f64), Response> {
    let camera = percent_decode(media.camera).map_err(|reason| bad_request(&reason))?;
    let start = parse_timestamp("start", media.start).map_err(|reason| bad_request(&reason))?;
    let end = parse_timestamp("end", media.end).map_err(|reason| bad_request(&reason))?;
    if to_millis(start) > to_millis(end) {
        return Err(no_footage());
    }
    if end - start > MAX_RANGE_SECONDS {
        return Err(no_footage());
    }
    let allowed = config
        .allowed_camera_names(request.camera_access())
        .await
        .map_err(|err| config_unavailable(&err))?;
    if !allowed.contains(&camera) {
        return Err(no_footage());
    }
    Ok((camera, start, end))
}

pub(crate) async fn read_plan(
    index_path: &Path,
    media_root: &Path,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
) -> Result<Plan, PlanError> {
    let index_path = index_path.to_path_buf();
    let media_root = media_root.to_path_buf();
    let camera = camera.to_owned();
    tokio::task::spawn_blocking(move || {
        plan_blocking(&index_path, &media_root, &camera, start_ms, end_ms)
    })
    .await
    .map_err(|_| PlanError::IndexUnreadable)?
}

pub(crate) fn plan_blocking(
    index_path: &Path,
    media_root: &Path,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
) -> Result<Plan, PlanError> {
    let connection = crate::api_server::database::open_read_only(index_path)
        .map_err(|_| PlanError::IndexUnreadable)?;
    plan_range(&connection, media_root, camera, start_ms, end_ms)
}

pub(crate) fn answer_response(answer: Answer, camera: &str) -> Response {
    match answer {
        Answer::Playlist(body) => Response {
            status: Cow::Borrowed("200 OK"),
            body,
            content_type: Cow::Borrowed(MEDIA_TYPE_PLAYLIST),
            cache_control: Cow::Borrowed("no-store"),
            extra: Vec::new(),
            stream: None,
        },
        Answer::Mp4(body) => Response {
            status: Cow::Borrowed("200 OK"),
            body,
            content_type: Cow::Borrowed(MEDIA_TYPE_MP4),
            cache_control: Cow::Borrowed("no-store"),
            extra: vec![(Cow::Borrowed("Accept-Ranges"), "bytes".to_owned())],
            stream: None,
        },
        Answer::Mp4Partial {
            body,
            content_range,
        } => Response {
            status: Cow::Borrowed("206 Partial Content"),
            body,
            content_type: Cow::Borrowed(MEDIA_TYPE_MP4),
            cache_control: Cow::Borrowed("no-store"),
            extra: vec![(Cow::Borrowed("Content-Range"), content_range)],
            stream: None,
        },
        Answer::Mp4Unsatisfiable { total } => {
            let mut response = error_response(
                "416 Range Not Satisfiable",
                "range_unsatisfiable",
                "The requested byte range is not available.",
            );
            response
                .extra
                .push((Cow::Borrowed("Content-Range"), format!("bytes */{total}")));
            response
        }
        Answer::PieceUnreadable { seq } => {
            log_event(
                "playlist",
                "recording-piece-unreadable",
                format!("camera={camera} seq={seq}"),
            );
            recording_unavailable()
        }
        Answer::PieceMalformed { seq } => {
            log_event(
                "playlist",
                "recording-piece-malformed",
                format!("camera={camera} seq={seq}"),
            );
            recording_unavailable()
        }
        Answer::IndexUnreadable => recording_unavailable(),
        Answer::NotFound => no_footage(),
    }
}

const MAX_CACHED_PIECE_FINGERPRINTS: usize = 100_000;

static PIECE_FINGERPRINTS: LazyLock<Mutex<HashMap<(PathBuf, i64), InitFingerprint>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_fingerprint(path: &Path, size_bytes: i64) -> Option<InitFingerprint> {
    PIECE_FINGERPRINTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(path.to_path_buf(), size_bytes))
        .cloned()
}

fn store_fingerprint(path: &Path, size_bytes: i64, fingerprint: &InitFingerprint) {
    let mut cache = PIECE_FINGERPRINTS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // Clearing beats per-entry eviction: every lost entry costs one re-read.
    if cache.len() >= MAX_CACHED_PIECE_FINGERPRINTS {
        cache.clear();
    }
    cache.insert((path.to_path_buf(), size_bytes), fingerprint.clone());
}

/// The piece's `rebase` fingerprint: the cached one when known, else read,
/// computed and cached. A piece's init bytes are immutable once its `pieces`
/// row exists, so entries never go stale; errors are not cached.
fn piece_fingerprint(path: &Path, size_bytes: i64) -> Result<InitFingerprint, PieceRead> {
    if let Some(fingerprint) = cached_fingerprint(path, size_bytes) {
        return Ok(fingerprint);
    }
    let init = read_init_prefix(path)?;
    let fingerprint = rebase::fingerprint(&init).map_err(|_| PieceRead::Malformed)?;
    store_fingerprint(path, size_bytes, &fingerprint);
    Ok(fingerprint)
}

fn plan_range(
    connection: &Connection,
    root: &Path,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
) -> Result<Plan, PlanError> {
    let count: i64 = connection
        .query_row(PLAN_COUNT_SQL, params![camera, end_ms, start_ms], |row| {
            row.get(0)
        })
        .map_err(|_| PlanError::IndexUnreadable)?;
    if count > MAX_PLAN_PIECES {
        return Err(PlanError::TooManyPieces);
    }
    let mut statement = connection
        .prepare(PLAN_SQL)
        .map_err(|_| PlanError::IndexUnreadable)?;
    let rows = statement
        .query_map(params![camera, end_ms, start_ms], read_row)
        .map_err(|_| PlanError::IndexUnreadable)?;
    let mut plan = Plan {
        pieces: Vec::new(),
        timeline: Timeline::new(),
    };
    let mut previous_end: Option<i64> = None;
    for row in rows {
        let row = row.map_err(|_| PlanError::IndexUnreadable)?;
        let relative = piece_relative_path(&row.path, camera)
            .ok_or(PlanError::PieceUnreadable { seq: row.seq })?;
        let path = root.join(relative);
        let fingerprint = piece_fingerprint(&path, row.size_bytes).map_err(|err| match err {
            PieceRead::Unreadable => PlanError::PieceUnreadable { seq: row.seq },
            PieceRead::Malformed => PlanError::PieceMalformed { seq: row.seq },
        })?;
        // `Timeline::push` sums fragment durations; one synthetic fragment carries
        // the row's rounded duration, so no fragment is read while planning.
        let parts = PieceParts {
            init_len: 0,
            fragments: vec![FragmentPart {
                start: 0,
                end: 0,
                duration_ticks: duration_ticks(row.duration_s, fingerprint.timescale),
                base_decode_ticks: 0,
            }],
        };
        let gap_before =
            previous_end.is_some_and(|end| row.start_ts > end.saturating_add(GAP_AFTER_MS));
        plan.timeline
            .push(&parts, &fingerprint, gap_before)
            .map_err(|_| PlanError::PieceMalformed { seq: row.seq })?;
        previous_end = Some(row.end_ts);
        plan.pieces.push(PlannedPiece {
            seq: row.seq,
            start_ts: row.start_ts,
            end_ts: row.end_ts,
            duration_s: row.duration_s,
            size_bytes: row.size_bytes,
            path,
        });
    }
    Ok(plan)
}

fn read_row(row: &Row<'_>) -> rusqlite::Result<PieceRow> {
    Ok(PieceRow {
        seq: row.get(0)?,
        start_ts: row.get(1)?,
        end_ts: row.get(2)?,
        duration_s: row.get(3)?,
        path: row.get(4)?,
        size_bytes: row.get(5)?,
    })
}

/// The `pieces.path` layout the bridge writes — `recordings/<camera>/<date>/<hour>/<name>.mp4`
/// — as a path safe to join onto the media root, mirroring the bridge's own check.
pub(crate) fn piece_relative_path<'a>(stored: &'a str, camera: &str) -> Option<&'a str> {
    let parts = Path::new(stored).components().collect::<Vec<_>>();
    let [
        Component::Normal(recordings),
        Component::Normal(second),
        Component::Normal(_),
        Component::Normal(_),
        Component::Normal(name),
    ] = parts.as_slice()
    else {
        return None;
    };
    (*recordings == "recordings" && *second == camera && name.to_string_lossy().ends_with(".mp4"))
        .then_some(stored)
}

/// Reads a piece's init prefix by walking top-level box headers only, bounded to
/// [`MAX_INIT_BYTES`]: the file body beyond the init prefix is never read.
pub(crate) fn read_init_prefix(path: &Path) -> Result<Vec<u8>, PieceRead> {
    let mut file = File::open(path).map_err(|_| PieceRead::Unreadable)?;
    let mut header = [0_u8; 16];
    let mut start: u64 = 0;
    let init_len = loop {
        read_exact_at(&mut file, start, &mut header[..8])?;
        let size = u32::from_be_bytes(header[..4].try_into().map_err(|_| PieceRead::Malformed)?);
        let kind: [u8; 4] = header[4..8].try_into().map_err(|_| PieceRead::Malformed)?;
        let total = match size {
            0 => return Err(PieceRead::Malformed),
            1 => {
                read_exact_at(&mut file, start.saturating_add(8), &mut header[8..])?;
                let large =
                    u64::from_be_bytes(header[8..16].try_into().map_err(|_| PieceRead::Malformed)?);
                if large < 16 {
                    return Err(PieceRead::Malformed);
                }
                large
            }
            other => {
                if other < 8 {
                    return Err(PieceRead::Malformed);
                }
                u64::from(other)
            }
        };
        if kind == *b"moof" {
            if start > MAX_INIT_BYTES {
                return Err(PieceRead::Malformed);
            }
            break start;
        }
        start = start.saturating_add(total);
        if start > MAX_INIT_BYTES {
            return Err(PieceRead::Malformed);
        }
    };
    let mut init = vec![0_u8; usize::try_from(init_len).map_err(|_| PieceRead::Malformed)?];
    read_exact_at(&mut file, 0, &mut init)?;
    Ok(init)
}

fn read_exact_at(file: &mut File, at: u64, buffer: &mut [u8]) -> Result<(), PieceRead> {
    file.seek(SeekFrom::Start(at))
        .map_err(|_| PieceRead::Unreadable)?;
    match file.read_exact(buffer) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Err(PieceRead::Malformed),
        Err(_) => Err(PieceRead::Unreadable),
    }
}

pub(crate) fn segment_body(path: &Path, offset_ticks: u64) -> Result<Vec<u8>, PieceRead> {
    let length = std::fs::metadata(path)
        .map_err(|_| PieceRead::Unreadable)?
        .len();
    if length > MAX_SEGMENT_BYTES {
        return Err(PieceRead::Unreadable);
    }
    let size = usize::try_from(length).map_err(|_| PieceRead::Unreadable)?;
    let mut file = File::open(path).map_err(|_| PieceRead::Unreadable)?;
    let mut bytes = Vec::with_capacity(size);
    file.read_to_end(&mut bytes)
        .map_err(|_| PieceRead::Unreadable)?;
    let parts = rebase::rebase_piece(&mut bytes, offset_ticks).map_err(|_| PieceRead::Malformed)?;
    // The init prefix is served by its own address, so the body starts at the
    // first fragment; the shift-in-place keeps this the request's one allocation.
    bytes.drain(..parts.init_len);
    Ok(bytes)
}

fn serve(plan: &Plan, file: MediaFile, range: Option<&str>) -> Answer {
    if plan.pieces.is_empty() {
        return Answer::NotFound;
    }
    match file {
        MediaFile::Master => Answer::Playlist(master_text(plan)),
        MediaFile::Index => Answer::Playlist(index_text(plan)),
        MediaFile::Download => Answer::NotFound,
        MediaFile::Init(run) => {
            let piece = usize::try_from(run)
                .ok()
                .and_then(|run| plan.timeline.run_first_pieces().get(run).copied())
                .and_then(|first| plan.pieces.get(first));
            let Some(piece) = piece else {
                return Answer::NotFound;
            };
            match read_init_prefix(&piece.path) {
                Ok(bytes) => Answer::Mp4(bytes),
                Err(PieceRead::Unreadable) => Answer::PieceUnreadable { seq: piece.seq },
                Err(PieceRead::Malformed) => Answer::PieceMalformed { seq: piece.seq },
            }
        }
        MediaFile::Segment(number) => {
            let placed_pair = usize::try_from(number).ok().and_then(|number| {
                Some((
                    plan.pieces.get(number)?,
                    plan.timeline.pieces().get(number)?,
                ))
            });
            let Some((piece, placed)) = placed_pair else {
                return Answer::NotFound;
            };
            match segment_body(&piece.path, placed.offset_ticks) {
                Ok(body) => {
                    let total = body.len();
                    match parse_range(range, total) {
                        RangeAnswer::Whole => Answer::Mp4(body),
                        RangeAnswer::Partial { start, end } => body.get(start..=end).map_or(
                            Answer::Mp4Unsatisfiable { total },
                            |window| Answer::Mp4Partial {
                                content_range: format!("bytes {start}-{end}/{total}"),
                                body: window.to_vec(),
                            },
                        ),
                        RangeAnswer::Unsatisfiable => Answer::Mp4Unsatisfiable { total },
                    }
                }
                Err(PieceRead::Unreadable) => Answer::PieceUnreadable { seq: piece.seq },
                Err(PieceRead::Malformed) => Answer::PieceMalformed { seq: piece.seq },
            }
        }
    }
}

/// The recorder truncates each piece's media ticks to a whole millisecond for
/// `duration_s`; rounding back to the media timescale places the next piece so
/// each junction overlaps the following piece by less than one millisecond.
pub(crate) fn duration_ticks(duration_s: f64, timescale: u32) -> u64 {
    rounded_u64(duration_s.max(0.0) * f64::from(timescale), u64::MAX)
}

fn rounded_u64(value: f64, fallback: u64) -> u64 {
    format!("{:.0}", value.round())
        .parse::<u64>()
        .unwrap_or(fallback)
}

fn master_text(plan: &Plan) -> Vec<u8> {
    let total_bytes = plan
        .pieces
        .iter()
        .map(|piece| u64::try_from(piece.size_bytes.max(0)).unwrap_or(0))
        .fold(0_u64, u64::saturating_add);
    let total_ms = rounded_u64(
        plan.pieces
            .iter()
            .map(|piece| piece.duration_s.max(0.0) * 1_000.0)
            .fold(0_f64, |sum, value| sum + value),
        0,
    );
    let bandwidth = total_bytes
        .saturating_mul(8)
        .saturating_mul(1_000)
        .checked_div(total_ms)
        .unwrap_or(0);
    format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}\nindex.m3u8\n").into_bytes()
}

fn index_text(plan: &Plan) -> Vec<u8> {
    let longest = plan
        .pieces
        .iter()
        .map(|piece| piece.duration_s.max(0.0))
        .fold(0_f64, f64::max);
    let target_duration = rounded_u64(longest.ceil(), u64::MAX);
    let mut out = String::from(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-INDEPENDENT-SEGMENTS\n",
    );
    writeln!(out, "#EXT-X-TARGETDURATION:{target_duration}").ok();
    let mut previous_run: Option<usize> = None;
    for (number, (piece, placed)) in plan.pieces.iter().zip(plan.timeline.pieces()).enumerate() {
        let boundary = number == 0 || placed.has_discontinuity_before;
        if placed.has_discontinuity_before {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
        if boundary || previous_run != Some(placed.run_index) {
            writeln!(out, "#EXT-X-MAP:URI=\"init-{}.mp4\"", placed.run_index).ok();
        }
        if boundary {
            writeln!(
                out,
                "#EXT-X-PROGRAM-DATE-TIME:{}",
                program_date_time(piece.start_ts)
            )
            .ok();
        }
        previous_run = Some(placed.run_index);
        writeln!(out, "#EXTINF:{:.3},", piece.duration_s.max(0.0)).ok();
        writeln!(out, "seg-{number}.m4s").ok();
    }
    out.push_str("#EXT-X-ENDLIST\n");
    out.into_bytes()
}

fn program_date_time(start_ms: i64) -> String {
    let days = start_ms.div_euclid(DAY_MS);
    let rest = start_ms.rem_euclid(DAY_MS);
    let hours = rest / 3_600_000;
    let minutes = rest / 60_000 % 60;
    let seconds = rest / 1_000 % 60;
    let millis = rest % 1_000;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{millis:03}Z")
}

/// Days since the Unix epoch to the proleptic Gregorian date (Howard Hinnant's algorithm).
/// Every step stays inside `i64` for the day counts `program_date_time` can pass, so no
/// saturating step ever changes a date.
const fn civil_from_days(days: i64) -> (i64, i64, i64) {
    // Saturating helpers, so each algorithm step keeps its own single line.
    const fn plus(a: i64, b: i64) -> i64 {
        a.saturating_add(b)
    }
    const fn minus(a: i64, b: i64) -> i64 {
        a.saturating_sub(b)
    }
    const fn times(a: i64, b: i64) -> i64 {
        a.saturating_mul(b)
    }
    let shifted = plus(days, 719_468);
    let epoch_shifted = if shifted >= 0 {
        shifted
    } else {
        minus(shifted, 146_096)
    };
    let era = epoch_shifted / 146_097;
    let doe = minus(shifted, times(era, 146_097));
    let yoe = minus(plus(minus(doe, doe / 1460), doe / 36_524), doe / 146_096) / 365;
    let year = plus(yoe, times(era, 400));
    let doy = minus(doe, minus(plus(times(yoe, 365), yoe / 4), yoe / 100));
    let mp = plus(times(doy, 5), 2) / 153;
    let day = plus(minus(doy, plus(times(mp, 153), 2) / 5), 1);
    let month = if mp < 10 { plus(mp, 3) } else { minus(mp, 9) };
    let year = if month <= 2 { plus(year, 1) } else { year };
    (year, month, day)
}

pub(crate) fn parse_range(header: Option<&str>, length: usize) -> RangeAnswer {
    let Some(header) = header else {
        return RangeAnswer::Whole;
    };
    let Some((prefix, spec)) = header.split_at_checked(6) else {
        return RangeAnswer::Whole;
    };
    if !prefix.eq_ignore_ascii_case("bytes=") {
        return RangeAnswer::Whole;
    }
    if spec.is_empty() || spec.contains(',') {
        return RangeAnswer::Whole;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return RangeAnswer::Whole;
    };
    match (first.is_empty(), last.is_empty()) {
        (true, true) => RangeAnswer::Whole,
        (true, false) => {
            let Some(suffix) = plain_usize(last) else {
                return RangeAnswer::Whole;
            };
            if suffix == 0 {
                return RangeAnswer::Whole;
            }
            let Some(last_byte) = length.checked_sub(1) else {
                return RangeAnswer::Unsatisfiable;
            };
            RangeAnswer::Partial {
                start: length.saturating_sub(suffix),
                end: last_byte,
            }
        }
        (false, true) => match plain_usize(first) {
            Some(start) if start < length => RangeAnswer::Partial {
                start,
                end: length.saturating_sub(1),
            },
            Some(_) => RangeAnswer::Unsatisfiable,
            None => RangeAnswer::Whole,
        },
        (false, false) => match (plain_usize(first), plain_usize(last)) {
            (Some(start), Some(end)) if start > end => RangeAnswer::Whole,
            (Some(start), Some(_)) if start >= length => RangeAnswer::Unsatisfiable,
            (Some(start), Some(end)) => RangeAnswer::Partial {
                start,
                end: end.min(length.saturating_sub(1)),
            },
            _ => RangeAnswer::Whole,
        },
    }
}

fn plain_usize(text: &str) -> Option<usize> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse::<usize>().ok())
        .flatten()
}

fn plain_u64(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse::<u64>().ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::{
        InitFingerprint, MAX_CACHED_PIECE_FINGERPRINTS, PIECE_FINGERPRINTS, PieceRead, RangeAnswer,
        cached_fingerprint, parse_range, program_date_time, segment_body, store_fingerprint,
    };
    use std::path::PathBuf;
    use std::sync::PoisonError;

    #[test]
    fn a_store_over_the_bound_clears_the_map_and_the_newest_key_still_answers() {
        let fingerprint = InitFingerprint {
            sample_entry_fourcc: *b"avc1",
            width: 1,
            height: 1,
            codec_config: Vec::new(),
            timescale: 90_000,
        };
        for index in 0..MAX_CACHED_PIECE_FINGERPRINTS {
            let path = PathBuf::from(format!("/piece-{index}.mp4"));
            store_fingerprint(&path, 1, &fingerprint);
        }
        let newest = PathBuf::from("/newest.mp4");
        store_fingerprint(&newest, 1, &fingerprint);
        assert_eq!(
            PIECE_FINGERPRINTS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            1,
            "the store over the bound cleared the map"
        );
        assert!(cached_fingerprint(&newest, 1).is_some());
    }

    fn put_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_u32(
            &mut out,
            u32::try_from(body.len().saturating_add(8)).expect("fixture box fits u32"),
        );
        out.extend_from_slice(&kind);
        out.extend_from_slice(body);
        out
    }

    fn fixture_init() -> Vec<u8> {
        let mut out = mp4_box(*b"ftyp", b"iso5");
        out.extend_from_slice(&mp4_box(*b"moov", b""));
        out
    }

    fn fixture_fragment(durations: &[u32], tfdt_value: u64) -> Vec<u8> {
        let mut traf = Vec::new();
        let mut tfdt_body = Vec::new();
        put_u32(&mut tfdt_body, 1 << 24);
        tfdt_body.extend_from_slice(&tfdt_value.to_be_bytes());
        traf.extend_from_slice(&mp4_box(*b"tfdt", &tfdt_body));
        let mut trun_body = Vec::new();
        put_u32(&mut trun_body, 0x0000_0101);
        put_u32(
            &mut trun_body,
            u32::try_from(durations.len()).expect("fixture count fits u32"),
        );
        put_u32(&mut trun_body, 0);
        for duration in durations {
            put_u32(&mut trun_body, *duration);
        }
        traf.extend_from_slice(&mp4_box(*b"trun", &trun_body));
        let mut out = mp4_box(*b"moof", &mp4_box(*b"traf", &traf));
        let payload = durations.len().saturating_mul(8).saturating_add(4);
        let mut mdat_body = Vec::new();
        put_u32(
            &mut mdat_body,
            u32::try_from(payload).expect("fixture payload fits u32"),
        );
        mdat_body.extend_from_slice(&vec![0x5Au8; payload]);
        out.extend_from_slice(&mp4_box(*b"mdat", &mdat_body));
        out
    }

    fn shifted_fragment(fragment: &[u8], offset: u64) -> Vec<u8> {
        let mut out = fragment.to_vec();
        let marker = out
            .windows(4)
            .position(|window| window == *b"tfdt")
            .expect("fixture fragment carries a tfdt");
        let field = marker.saturating_add(8);
        let field_end = field.saturating_add(8);
        let base = u64::from_be_bytes(out[field..field_end].try_into().expect("fixture u64"));
        out[field..field_end].copy_from_slice(&base.saturating_add(offset).to_be_bytes());
        out
    }

    fn temp_piece_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "corvette-segment-body-{name}-{}",
            std::process::id()
        ));
        path
    }

    #[test]
    fn segment_body_returns_the_shifted_fragments_from_one_file_sized_allocation() {
        let first = fixture_fragment(&[40], 0);
        let second = fixture_fragment(&[60], 40);
        let mut piece = fixture_init();
        piece.extend_from_slice(&first);
        piece.extend_from_slice(&second);
        let path = temp_piece_path("shifted");
        std::fs::write(&path, &piece).expect("write fixture");
        let body = segment_body(&path, 1_000).expect("fixture piece answers");
        std::fs::remove_file(&path).expect("remove fixture");
        assert_eq!(body.capacity(), piece.len(), "one file-sized allocation");
        let mut expected = shifted_fragment(&first, 1_000);
        expected.extend_from_slice(&shifted_fragment(&second, 1_000));
        assert_eq!(body, expected, "the fragment bytes carry the shifted tfdt");
    }

    #[test]
    fn segment_body_refuses_a_shift_that_overflows_the_tfdt_field() {
        let mut piece = fixture_init();
        piece.extend_from_slice(&fixture_fragment(&[10], u64::MAX - 5));
        let path = temp_piece_path("overflow");
        std::fs::write(&path, &piece).expect("write fixture");
        let answer = segment_body(&path, 10);
        std::fs::remove_file(&path).expect("remove fixture");
        assert!(matches!(answer, Err(PieceRead::Malformed)));
    }

    #[test]
    fn segment_body_refuses_a_piece_truncated_inside_the_mdat() {
        let mut piece = fixture_init();
        piece.extend_from_slice(&fixture_fragment(&[10], 0));
        let path = temp_piece_path("truncated");
        std::fs::write(&path, &piece[..piece.len() - 3]).expect("write fixture");
        let answer = segment_body(&path, 0);
        std::fs::remove_file(&path).expect("remove fixture");
        assert!(matches!(answer, Err(PieceRead::Malformed)));
    }

    #[test]
    fn segment_body_refuses_bytes_that_are_not_a_piece() {
        let path = temp_piece_path("garbage");
        std::fs::write(&path, b"not an mp4 at all").expect("write fixture");
        let garbage = segment_body(&path, 0);
        std::fs::write(&path, []).expect("write empty fixture");
        let empty = segment_body(&path, 0);
        std::fs::remove_file(&path).expect("remove fixture");
        assert!(matches!(garbage, Err(PieceRead::Malformed)));
        assert!(matches!(empty, Err(PieceRead::Malformed)));
    }

    #[test]
    fn parse_range_answers_every_hostile_bound_without_indexing_past_anything() {
        // The accented header's byte 6 falls inside a character, so no split may index there.
        for header in [
            "bytes=7-3",
            "bytes=99999999999999999999999-",
            "bytes=-99999999999999999999999",
            "bytes=-",
            "bytes\u{e9}=0-10",
        ] {
            assert!(
                matches!(parse_range(Some(header), 100), RangeAnswer::Whole),
                "{header} must answer Whole"
            );
        }
        for (header, length) in [
            ("bytes=100-120", 100_usize),
            ("bytes=0-", 0),
            ("bytes=-5", 0),
        ] {
            assert!(
                matches!(
                    parse_range(Some(header), length),
                    RangeAnswer::Unsatisfiable
                ),
                "{header} of {length} must answer Unsatisfiable"
            );
        }
        for (header, length, start, end) in [
            ("bytes=0-0", 1, 0, 0),
            ("bytes=1-500", 2, 1, 1),
            ("bytes=-1", 3, 2, 2),
        ] {
            let answer = parse_range(Some(header), length);
            let RangeAnswer::Partial {
                start: got,
                end: got_end,
            } = answer
            else {
                panic!("{header} of {length} lost its window");
            };
            assert_eq!((got, got_end), (start, end), "{header} of {length}");
        }
    }

    #[test]
    fn program_date_time_formats_the_epoch_and_the_extremes_of_milliseconds() {
        assert_eq!(program_date_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(program_date_time(-86_400_000), "1969-12-31T00:00:00.000Z");
        assert_eq!(
            program_date_time(1_700_000_000_000),
            "2023-11-14T22:13:20.000Z"
        );
        let far_future = program_date_time(i64::MAX);
        assert!(far_future.ends_with('Z'), "far future {far_future}");
        let far_past = program_date_time(i64::MIN);
        assert!(far_past.ends_with('Z'), "far past {far_past}");
    }
}
