//! Failure and empty-result rules: `docs/design/api-contracts.md`.

// Browser fetch futures live on the WASM thread and cannot implement `Send`.
#![allow(clippy::future_not_send)]

use crate::activity::MotionWindow;
use crate::calendar::recording_day_flags;
use crate::local_time::{CalendarDay, next_local_day};
use corvette_api::{
    Camera, CameraEntry, CameraList, CameraStatus, CameraStatusList, ClipLinkAnswer, MediaLink,
    ReviewSeverity, SavedList, SavedUsage,
};
use gloo_net::http::{Request, RequestBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

const CAMERAS_PATH: &str = "/corvette/api/v1/cameras";
const CAMERA_STATUS_PATH: &str = "/corvette/api/v1/cameras/status";
const ACTIVITY_PATH: &str = "/corvette/api/v1/activity";
const CLIP_LINK_PATH: &str = "/corvette/api/v1/clip-link";
const EVENTS_PATH: &str = "/corvette/api/v1/events";
const RECORDINGS_PATH: &str = "/corvette/api/v1/recordings";
const SCRUB_PATH: &str = "/corvette/api/v1/scrub";
const PERFORMANCE_PATH: &str = "/corvette/api/v1/performance";
const SAVED_PATH: &str = "/corvette/api/v1/saved";

// One request's bare path and its query pairs, kept apart: the request builder appends `&`
// to a url that already has a query, and these routes answer 400 for that empty segment.
type RequestQuery = (String, Vec<(&'static str, String)>);

fn get_with_query(query: RequestQuery) -> (RequestBuilder, String) {
    let (path, params) = query;
    (Request::get(&path).query(params), path)
}

/// One review of `GET /corvette/api/v1/activity` on the corvette backing.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct ActivityReview {
    pub id: i64,
    pub camera: String,
    pub severity: ReviewSeverity,
    pub start: f64,
    pub end: Option<f64>,
    pub labels: Vec<String>,
    pub media: ActivityReviewMedia,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct ActivityReviewMedia {
    pub clip: Option<MediaLink>,
    pub snapshot: Option<MediaLink>,
}

/// One motion bucket: the bucket start, its largest per-camera count, its cameras.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct ActivityMotion {
    pub start: f64,
    pub level: i64,
    pub cameras: Vec<String>,
}

/// One review row of `GET /corvette/api/v1/events`; the detail route answers
/// these same fields plus its own event list, which this decoder ignores.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct EventReview {
    pub id: i64,
    pub camera: String,
    pub severity: ReviewSeverity,
    pub start: f64,
    pub end: Option<f64>,
    pub labels: Vec<String>,
    pub media: ActivityReviewMedia,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct EventReviewList {
    pub reviews: Vec<EventReview>,
}

/// The kinds the activity route always answers, even for the omitted `include`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct ActivityAnswer {
    pub reviews: Vec<ActivityReview>,
    pub motion: Vec<ActivityMotion>,
}

/// One merged recorded range of `GET /corvette/api/v1/recordings`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct RecordedRange {
    pub camera: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, Deserialize)]
struct RecordedRanges {
    ranges: Vec<RecordedRange>,
}

// The request builder exposes no URL; callers pass the path separately.
async fn fetch_json_or_absent<T: DeserializeOwned>(
    request: RequestBuilder,
    path: &str,
) -> Result<Option<T>, String> {
    let response = request
        .send()
        .await
        .map_err(|error| format!("request {path}: {error}"))?;

    if response.status() == 404 {
        return Ok(None);
    }
    if response.status() == 401 {
        crate::auth::note_unauthorized();
    }
    if !response.ok() {
        return Err(format!(
            "request {path}: server returned HTTP {}",
            response.status()
        ));
    }

    response
        .json::<T>()
        .await
        .map(Some)
        .map_err(|error| format!("decode {path} response: {error}"))
}

async fn fetch_json<T: DeserializeOwned>(request: RequestBuilder, path: &str) -> Result<T, String> {
    fetch_json_or_absent(request, path)
        .await?
        .ok_or_else(|| format!("request {path}: server returned HTTP 404"))
}

/// The scrub chunk route's address for a camera and whole-second span.
pub(crate) fn scrub_chunk_url(camera: &str, start_seconds: f64, end_seconds: f64) -> String {
    let camera = js_sys::encode_uri_component(camera);
    format!("{SCRUB_PATH}/{camera}/{start_seconds}/{end_seconds}")
}

/// A scrub chunk answer; here with the other fetchers: `gloo_net` futures are not `Send`.
pub(crate) async fn fetch_scrub_chunk(
    url: &str,
    chunk_start: f64,
    signal: &web_sys::AbortSignal,
) -> Result<Option<crate::scrub::ChunkAnswer>, String> {
    let request = Request::get(url).abort_signal(Some(signal));
    let response = request
        .send()
        .await
        .map_err(|error| format!("request {url}: {error}"))?;
    if response.status() == 404 {
        return Ok(None);
    }
    if response.status() == 401 {
        crate::auth::note_unauthorized();
    }
    if !response.ok() {
        return Err(format!(
            "request {url}: server returned HTTP {}",
            response.status()
        ));
    }
    let body = response
        .binary()
        .await
        .map_err(|error| format!("read {url} response: {error}"))?;
    Ok(Some(crate::scrub::parse_chunk(&body).map_or(
        crate::scrub::ChunkAnswer::Failed,
        |pictures| {
            crate::scrub::ChunkAnswer::Pictures(crate::scrub::blob_urls(&pictures, chunk_start))
        },
    )))
}

async fn fetch_text(request: RequestBuilder, path: &str) -> Result<String, String> {
    let response = request
        .send()
        .await
        .map_err(|error| format!("request {path}: {error}"))?;
    if response.status() == 401 {
        crate::auth::note_unauthorized();
    }
    if !response.ok() {
        return Err(format!(
            "request {path}: server returned HTTP {}",
            response.status()
        ));
    }
    response
        .text()
        .await
        .map_err(|error| format!("read {path} response: {error}"))
}

pub(super) async fn fetch_camera_entries() -> Result<Vec<CameraEntry>, String> {
    let list: CameraList = fetch_json(Request::get(CAMERAS_PATH), CAMERAS_PATH).await?;
    Ok(list.cameras)
}

pub(super) async fn fetch_camera_status() -> Result<Vec<CameraStatus>, String> {
    let list: CameraStatusList =
        fetch_json(Request::get(CAMERA_STATUS_PATH), CAMERA_STATUS_PATH).await?;
    Ok(list.cameras)
}

pub(super) async fn fetch_cameras() -> Result<Vec<Camera>, String> {
    Ok(fetch_camera_entries()
        .await?
        .into_iter()
        .map(Camera::from)
        .collect())
}

pub(super) async fn fetch_events() -> Result<Vec<EventReview>, String> {
    let now = js_sys::Date::now() / 1_000.0;
    let (request, path) = get_with_query(events_request(now - EVENTS_WINDOW_SECONDS, now));
    let answer: EventReviewList = fetch_json(request, &path).await?;
    Ok(recent_reviews(answer.reviews))
}

pub(super) async fn fetch_event_detail(id: i64) -> Result<EventReview, String> {
    let path = event_detail_path(id);
    fetch_json(Request::get(&path), &path).await
}

fn event_detail_path(id: i64) -> String {
    format!("{EVENTS_PATH}/{id}")
}

// The events route names its own window size; the main page asks for it whole.
const EVENTS_WINDOW_SECONDS: f64 = 24.0 * 60.0 * 60.0;

pub(crate) fn recent_reviews(mut reviews: Vec<EventReview>) -> Vec<EventReview> {
    reviews.retain(|review| review.media.clip.is_some());
    reviews.sort_by(|left, right| {
        severity_group(left.severity)
            .cmp(&severity_group(right.severity))
            .then_with(|| right.start.total_cmp(&left.start))
    });
    reviews.truncate(RECENT_REVIEW_LIMIT);
    reviews
}

const RECENT_REVIEW_LIMIT: usize = 10;

const fn severity_group(severity: ReviewSeverity) -> u8 {
    match severity {
        ReviewSeverity::Alert => 0,
        ReviewSeverity::Detection | ReviewSeverity::SignificantMotion => 1,
    }
}

/// The shown title is the review's first label, else the motion word.
pub(crate) fn review_title(labels: &[String]) -> String {
    labels
        .first()
        .cloned()
        .unwrap_or_else(|| "Motion".to_owned())
}

fn activity_request(after: f64, before: f64, include: &str) -> RequestQuery {
    let params = vec![
        ("after", after.to_string()),
        ("before", before.to_string()),
        ("include", include.to_string()),
    ];
    (ACTIVITY_PATH.to_string(), params)
}

fn activity_camera_request(camera: &str, after: f64, before: f64, include: &str) -> RequestQuery {
    let (path, mut params) = activity_request(after, before, include);
    params.insert(0, ("cameras", camera.to_string()));
    (path, params)
}

fn calendar_activity_request(after: f64, before: f64) -> RequestQuery {
    let params = vec![("after", after.to_string()), ("before", before.to_string())];
    (ACTIVITY_PATH.to_string(), params)
}

fn clip_link_request(camera: &str, start: f64, end: f64) -> RequestQuery {
    let params = vec![
        ("camera", camera.to_string()),
        ("start", start.to_string()),
        ("end", end.to_string()),
    ];
    (CLIP_LINK_PATH.to_string(), params)
}

/// The window a media address names in its `start`/`end` segments, padding
/// kept; tail-anchored so a camera named `start` cannot mislead; else `None`.
pub(crate) fn playlist_window(url: &str) -> Option<(f64, f64)> {
    let segments: Vec<&str> = url.split('/').collect();
    let tail = segments.len().checked_sub(5)?;
    if segments[tail] != "start" || segments[tail + 2] != "end" {
        return None;
    }
    let (start, end) = (
        playlist_number(segments[tail + 1])?,
        playlist_number(segments[tail + 3])?,
    );
    (start < end).then_some((start, end))
}

fn playlist_number(text: &str) -> Option<f64> {
    (!text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.'))
    .then(|| text.parse::<f64>().ok())?
}

/// The media playlist addressing the range an issued `master.m3u8` names; any
/// other final file name is not an issued media address.
pub(crate) fn index_playlist_url(master_url: &str) -> Option<String> {
    let (prefix, file) = master_url.rsplit_once('/')?;
    (file == "master.m3u8").then(|| format!("{prefix}/index.m3u8"))
}

pub(crate) async fn fetch_playlist(master_url: &str) -> Result<String, String> {
    let url = index_playlist_url(master_url)
        .ok_or_else(|| format!("request {master_url}: not an issued master playlist"))?;
    fetch_text(Request::get(&url), &url).await
}

/// A time this far from every playlist edge still maps to that edge.
const MEDIA_EDGE_TOLERANCE_SECONDS: f64 = 1.0;

/// The media offset an HLS player reports for `wall_time` within `index.m3u8`:
/// pieces sit end to end by stored durations, so media time accumulates across
/// discontinuities; a time in a gap or outside maps to the nearest edge within
/// `MEDIA_EDGE_TOLERANCE_SECONDS`, else `None`.
pub(crate) fn media_time(playlist_text: &str, wall_time: f64) -> Option<f64> {
    let mut segments: Vec<(f64, f64, f64)> = Vec::new();
    let mut wall_start: Option<f64> = None;
    let mut duration: Option<f64> = None;
    let mut media_start = 0.0;
    for line in playlist_text.lines() {
        let line = line.trim();
        if let Some(stamp) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            wall_start = parse_utc_millis(stamp);
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            duration = rest.split(',').next().and_then(playlist_number);
        } else if line.starts_with("seg-")
            && line.strip_suffix(".m4s").is_some()
            && let (Some(start), Some(length)) = (wall_start, duration.take())
        {
            segments.push((start, media_start, length));
            wall_start = Some(start + length);
            media_start += length;
        }
    }
    for &(start, media, length) in &segments {
        if start <= wall_time && wall_time < start + length {
            return Some(media + (wall_time - start));
        }
    }
    let mut nearest: Option<(f64, f64)> = None;
    for &(start, media, length) in &segments {
        for edge in [(start, media), (start + length, media + length)] {
            let distance = (edge.0 - wall_time).abs();
            if nearest.is_none_or(|(best, _)| distance < best) {
                nearest = Some((distance, edge.1));
            }
        }
    }
    nearest
        .filter(|(distance, _)| *distance <= MEDIA_EDGE_TOLERANCE_SECONDS)
        .map(|(_, media)| media)
}

/// Unix seconds from `YYYY-MM-DDTHH:MM:SS.mmmZ`; any other spelling is refused.
fn parse_utc_millis(stamp: &str) -> Option<f64> {
    let bytes = stamp.as_bytes();
    let shape_ok = bytes.len() == 24
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.'
        && bytes[23] == b'Z';
    if !shape_ok {
        return None;
    }
    let field = |range: std::ops::Range<usize>| -> Option<i32> {
        let text = &stamp[range];
        text.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| text.parse().ok())?
    };
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
    let milli = field(20..23)?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    if day < 1 || day > last_day || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = i32::try_from(days_from_civil(
        i64::from(year),
        i64::from(month),
        i64::from(day),
    ))
    .ok()?;
    let seconds = f64::from(days).mul_add(86_400.0, f64::from(hour * 3_600 + minute * 60 + second));
    Some(seconds + f64::from(milli) / 1_000.0)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted = year - i64::from(month <= 2);
    let era = if shifted >= 0 { shifted } else { shifted - 399 } / 400;
    let year_of_era = shifted - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn events_request(after: f64, before: f64) -> RequestQuery {
    let params = vec![("after", after.to_string()), ("before", before.to_string())];
    (EVENTS_PATH.to_string(), params)
}

fn recordings_calendar_requests(cameras: &[String], start: f64, end: f64) -> Vec<RequestQuery> {
    let mut params = Vec::new();
    if !cameras.is_empty() {
        params.push(("cameras", cameras.join(",")));
    }
    params.push(("start", start.to_string()));
    params.push(("end", end.to_string()));
    vec![(RECORDINGS_PATH.to_string(), params)]
}

fn recordings_camera_request(camera: &str, start: f64, end: f64) -> RequestQuery {
    let params = vec![
        ("camera", camera.to_string()),
        ("start", start.to_string()),
        ("end", end.to_string()),
    ];
    (RECORDINGS_PATH.to_string(), params)
}

pub(super) async fn fetch_reviews(after: f64, before: f64) -> Result<Vec<ActivityReview>, String> {
    let (request, path) = get_with_query(activity_request(after, before, "reviews"));
    let answer: ActivityAnswer = fetch_json(request, &path).await?;
    Ok(answer.reviews)
}

pub(super) async fn fetch_calendar_activity(
    after: f64,
    before: f64,
) -> Result<ActivityAnswer, String> {
    let (request, path) = get_with_query(calendar_activity_request(after, before));
    fetch_json(request, &path).await
}

pub(super) async fn fetch_motion_activity(
    after: f64,
    before: f64,
) -> Result<Vec<ActivityMotion>, String> {
    let (request, path) = get_with_query(activity_request(after, before, "motion"));
    let answer: ActivityAnswer = fetch_json(request, &path).await?;
    Ok(answer.motion)
}

pub(super) async fn fetch_activity_reviews(
    camera: &str,
    after: f64,
    before: f64,
) -> Result<Vec<ActivityReview>, String> {
    let query = if camera.is_empty() {
        activity_request(after, before, "reviews")
    } else {
        activity_camera_request(camera, after, before, "reviews")
    };
    let (request, path) = get_with_query(query);
    let answer: ActivityAnswer = fetch_json(request, &path).await?;
    Ok(answer.reviews)
}

pub(crate) async fn fetch_camera_motion(
    camera: &str,
    after: f64,
    before: f64,
) -> Result<Vec<ActivityMotion>, String> {
    let query = if camera.is_empty() {
        activity_request(after, before, "motion")
    } else {
        activity_camera_request(camera, after, before, "motion")
    };
    let (request, path) = get_with_query(query);
    let answer: ActivityAnswer = fetch_json(request, &path).await?;
    Ok(answer.motion)
}

pub(super) async fn fetch_clip_link(
    camera: &str,
    start: f64,
    end: f64,
) -> Result<Option<ClipLinkAnswer>, String> {
    let (request, path) = get_with_query(clip_link_request(camera, start, end));
    fetch_json_or_absent(request, &path).await
}

/// The stitched-download address of an issued `master.m3u8`; any other final name is not one.
pub(crate) fn clip_download_url(master_url: &str) -> Option<String> {
    let (prefix, file) = master_url.rsplit_once('/')?;
    (file == "master.m3u8").then(|| format!("{prefix}/download.mp4"))
}

/// The `POST /corvette/api/v1/saved` body: the keys the route's parser admits, id for event cards only.
pub(crate) fn save_body(camera: &str, start: f64, end: f64, event: Option<i64>) -> String {
    let mut body = format!(
        "{{\"camera\":\"{}\",\"start\":{start},\"end\":{end}",
        json_quoted(camera)
    );
    if let Some(event) = event {
        let _ = write!(body, ",\"event\":{event}");
    }
    body.push('}');
    body
}

fn json_quoted(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(quoted, "\\u{:04x}", u32::from(ch));
            }
            ch => quoted.push(ch),
        }
    }
    quoted
}

/// The line a refused save shows: `saved_full` keeps its plain words, a 400 shows the server's text.
pub(crate) fn save_failure_line(status: u16, code: &str, message: &str) -> String {
    let message = if message.is_empty() {
        "the server did not explain"
    } else {
        message
    };
    if code == "saved_full" {
        return "The saved list is using its share of the disk; an admin needs to delete some."
            .to_owned();
    }
    if status == 400 {
        return message.to_owned();
    }
    format!("Could not save the video: {message}")
}

/// The used percent once the saved bytes reach the warning level; a zero volume never warns.
pub(crate) fn warning_fill_percent(usage: &SavedUsage) -> Option<u64> {
    (usage.volume_bytes > 0
        && usage.saved_bytes.saturating_mul(100)
            >= usage.volume_bytes.saturating_mul(usage.warn_percent))
    .then(|| usage.saved_bytes.saturating_mul(100) / usage.volume_bytes)
}

#[derive(Debug, Default, Deserialize)]
struct SaveError {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

/// What a save press ends with: a new copy, an existing one, or the line to show.
pub(crate) enum SaveAnswer {
    Saved,
    AlreadySaved,
    Refused(String),
}

/// Asks the route to keep one range; failures arrive already turned into the line to show.
pub(crate) async fn request_save(
    camera: &str,
    start: f64,
    end: f64,
    event: Option<i64>,
) -> SaveAnswer {
    let started = Request::post(SAVED_PATH)
        .header("content-type", "application/json")
        .body(save_body(camera, start, end, event));
    let response = match started {
        Ok(request) => request.send().await,
        Err(error) => Err(error),
    };
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return SaveAnswer::Refused(format!(
                "Could not save the video: request {SAVED_PATH}: {error}"
            ));
        }
    };
    if response.status() == 401 {
        crate::auth::note_unauthorized();
    }
    match response.status() {
        201 => SaveAnswer::Saved,
        200 => SaveAnswer::AlreadySaved,
        status => {
            let failure = response.json::<SaveError>().await.unwrap_or_default();
            SaveAnswer::Refused(save_failure_line(status, &failure.code, &failure.message))
        }
    }
}

/// The share figures beside the saved list, which a press reads before it posts.
pub(crate) async fn fetch_saved_usage() -> Result<SavedUsage, String> {
    let list: SavedList = fetch_json(Request::get(SAVED_PATH), SAVED_PATH).await?;
    Ok(list.usage)
}

thread_local! {
    static MOTION_THUMB_STATE: RefCell<ThumbState> = RefCell::new(ThumbState::default());
}

const MOTION_THUMB_CACHE_LIMIT: usize = 4096;

/// Kept answers with arrival order, plus which windows are mid-ask and when each
/// window was last asked. A deque entry exists for every cached key exactly once,
/// so a full store always has its oldest key at the front to evict.
#[derive(Default)]
struct ThumbState {
    answers: HashMap<String, MotionThumb>,
    arrival: VecDeque<String>,
    in_flight: HashSet<String>,
    last_ask: HashMap<String, f64>,
}

impl ThumbState {
    fn remembered(&self, key: &str) -> Option<MotionThumb> {
        self.answers.get(key).cloned()
    }

    /// Takes the window for this instance to fetch, false when another instance
    /// holds it or this one asked it less than `MOTION_RETRY_SECONDS` ago.
    fn begin_ask(&mut self, key: &str, now: f64) -> bool {
        let recently_asked = self
            .last_ask
            .get(key)
            .is_some_and(|asked| now - *asked < MOTION_RETRY_SECONDS);
        if recently_asked || !self.in_flight.insert(key.to_owned()) {
            return false;
        }
        self.last_ask.insert(key.to_owned(), now);
        true
    }

    fn end_ask(&mut self, key: &str) {
        self.in_flight.remove(key);
    }

    fn remember(&mut self, key: String, answer: MotionThumb) {
        if !self.answers.contains_key(&key) {
            if self.answers.len() >= MOTION_THUMB_CACHE_LIMIT
                && let Some(oldest) = self.arrival.pop_front()
            {
                self.answers.remove(&oldest);
            }
            self.arrival.push_back(key.clone());
        }
        self.last_ask.remove(&key);
        self.answers.insert(key, answer);
    }
}

/// A claimed window, released even if the asking future is dropped mid-fetch.
struct WindowClaim(String);

impl Drop for WindowClaim {
    fn drop(&mut self) {
        MOTION_THUMB_STATE.with(|state| state.borrow_mut().end_ask(&self.0));
    }
}

/// One motion window's standing answer, from `fetch_clip_link`'s three outcomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MotionThumb {
    Linked { still: Option<String> },
    Absent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ThumbPlan {
    Remember(MotionThumb),
    AskAgain,
}

// A window ending within this of now can be legitimately unanswerable while its piece
// stages: the bridge's GRACE_MS (gate.rs) plus MAX_PIECE_SPAN_MS (record_config.rs).
const MOTION_ABSENCE_MARGIN_SECONDS: f64 = 60.0 + 120.0;

// A linked window this recent can still gain its still, so a null still is provisional.
const MOTION_STILL_WAIT_SECONDS: f64 = 90.0;

// One window whose answer still needs re-asking is re-asked at most this often, so a
// view that re-runs its thumbs cannot turn a stalled answer into a request storm.
const MOTION_RETRY_SECONDS: f64 = 30.0;

fn thumb_plan(
    fetched: &Result<Option<ClipLinkAnswer>, String>,
    window_end: f64,
    now: f64,
) -> ThumbPlan {
    match fetched {
        Ok(Some(answer))
            if answer.still.is_some() || window_end + MOTION_STILL_WAIT_SECONDS < now =>
        {
            ThumbPlan::Remember(MotionThumb::Linked {
                still: answer.still.clone(),
            })
        }
        Ok(None) if window_end + MOTION_ABSENCE_MARGIN_SECONDS < now => {
            ThumbPlan::Remember(MotionThumb::Absent)
        }
        Ok(_) | Err(_) => ThumbPlan::AskAgain,
    }
}

fn remember_thumb(key: String, plan: ThumbPlan, answers: &mut HashMap<String, MotionThumb>) {
    let ThumbPlan::Remember(answer) = plan else {
        return;
    };
    MOTION_THUMB_STATE.with(|state| state.borrow_mut().remember(key.clone(), answer.clone()));
    answers.insert(key, answer);
}

pub(crate) async fn fetch_motion_thumbs(
    windows: Vec<MotionWindow>,
) -> HashMap<String, MotionThumb> {
    let now = js_sys::Date::now() / 1_000.0;
    let mut answers = HashMap::new();
    for window in windows {
        let key = window.key();
        let cached = MOTION_THUMB_STATE.with(|state| state.borrow().remembered(&key));
        if let Some(cached) = cached {
            answers.insert(key, cached);
            continue;
        }
        let claimed = MOTION_THUMB_STATE.with(|state| state.borrow_mut().begin_ask(&key, now));
        if !claimed {
            continue;
        }
        let _claim = WindowClaim(key.clone());
        let fetched = fetch_clip_link(&window.camera, window.start, window.end).await;
        remember_thumb(key, thumb_plan(&fetched, window.end, now), &mut answers);
    }
    answers
}

pub(crate) async fn fetch_recording_days(
    cameras: &[String],
    days: &[CalendarDay],
) -> Result<BTreeMap<String, bool>, String> {
    let (Some(first), Some(last)) = (days.first(), days.last()) else {
        return Ok(BTreeMap::new());
    };
    let start = first.start_time;
    let end = next_local_day(last.start_time);
    let mut ranges = Vec::new();
    for query in recordings_calendar_requests(cameras, start, end) {
        let (request, path) = get_with_query(query);
        let answer: RecordedRanges = fetch_json(request, &path).await?;
        ranges.extend(answer.ranges);
    }
    let bounds = days
        .iter()
        .map(|day| {
            (
                day.date_key.clone(),
                day.start_time,
                next_local_day(day.start_time),
            )
        })
        .collect::<Vec<_>>();
    Ok(recording_day_flags(&ranges, &bounds))
}

pub(super) async fn fetch_recording_segments(
    camera: &str,
    start: f64,
    end: f64,
) -> Result<Vec<RecordedRange>, String> {
    let (request, path) = get_with_query(recordings_camera_request(camera, start, end));
    let answer: RecordedRanges = fetch_json(request, &path).await?;
    Ok(answer.ranges)
}

/// One read of the performance ring; the page module owns the reply shape.
pub(crate) async fn fetch_performance() -> Result<crate::performance::PerformanceReply, String> {
    let response = Request::get(PERFORMANCE_PATH)
        .send()
        .await
        .map_err(|error| format!("request {PERFORMANCE_PATH}: {error}"))?;
    if response.status() == 401 {
        crate::auth::note_unauthorized();
    }
    if !response.ok() {
        return Err(format!(
            "request {PERFORMANCE_PATH}: server returned HTTP {}",
            response.status()
        ));
    }
    response
        .json::<crate::performance::PerformanceReply>()
        .await
        .map_err(|error| format!("decode {PERFORMANCE_PATH} response: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{
        EVENTS_WINDOW_SECONDS, EventReview, EventReviewList, MOTION_THUMB_STATE, MotionThumb,
        RecordedRange, RecordedRanges, RequestQuery, ThumbPlan, ThumbState,
        activity_camera_request, activity_request, calendar_activity_request, clip_download_url,
        clip_link_request, event_detail_path, events_request, index_playlist_url, media_time,
        parse_utc_millis, playlist_window, recent_reviews, recordings_calendar_requests,
        recordings_camera_request, remember_thumb, review_title, save_body, save_failure_line,
        thumb_plan, warning_fill_percent,
    };
    use crate::api::ActivityReviewMedia;
    use corvette_api::{ClipLinkAnswer, MediaLink, ReviewSeverity, SavedUsage};
    use std::collections::HashMap;

    fn issued(query: &RequestQuery) -> String {
        let (path, params) = query;
        let query: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("{path}?{}", query.join("&"))
    }

    #[test]
    fn no_request_url_has_an_empty_query_segment() {
        let mut requests = vec![
            activity_request(1000.0, 2000.0, "reviews"),
            activity_camera_request("front yard", 1000.0, 2000.0, "reviews"),
            clip_link_request("front yard", 100.0, 130.0),
            events_request(1000.0, 87400.0),
            recordings_camera_request("front", 1000.0, 2000.0),
        ];
        requests.extend(recordings_calendar_requests(
            &["front".to_owned(), "back".to_owned()],
            1000.0,
            2000.0,
        ));
        requests.extend(recordings_calendar_requests(&[], 1000.0, 2000.0));
        for query in requests {
            let url = issued(&query);
            assert!(!query.0.contains('?'), "query left in the path: {url}");
            assert!(
                query.1.iter().all(|(k, _)| !k.is_empty()),
                "empty name: {url}"
            );
            assert!(!url.ends_with('&'), "trailing separator: {url}");
            assert!(
                !(url.contains("&&") || url.contains("?&")),
                "empty segment: {url}"
            );
        }
    }

    #[test]
    fn activity_url_names_the_window_and_one_kind() {
        assert_eq!(
            issued(&activity_request(1000.0, 2000.0, "reviews")),
            "/corvette/api/v1/activity?after=1000&before=2000&include=reviews"
        );
        assert_eq!(
            issued(&activity_request(1000.5, 2000.0, "motion")),
            "/corvette/api/v1/activity?after=1000.5&before=2000&include=motion"
        );
    }

    #[test]
    fn calendar_activity_url_omits_include_so_the_answer_carries_both_kinds() {
        assert_eq!(
            issued(&calendar_activity_request(1000.0, 2000.0)),
            "/corvette/api/v1/activity?after=1000&before=2000"
        );
    }

    #[test]
    fn clip_link_url_names_the_window_and_nothing_else() {
        assert_eq!(
            issued(&clip_link_request("front yard", 100.0, 130.0)),
            "/corvette/api/v1/clip-link?camera=front yard&start=100&end=130"
        );
    }

    #[test]
    fn playlist_window_returns_the_padding_carried_by_the_issued_path() {
        assert_eq!(
            playlist_window("/corvette/api/v1/media/front/start/96/end/204.5/master.m3u8"),
            Some((96.0, 204.5))
        );
    }

    #[test]
    fn playlist_window_refuses_a_path_without_both_numbered_range_segments() {
        let refusals = [
            "/corvette/api/v1/media/front/master.m3u8",
            "/corvette/api/v1/media/front/start/96/master.m3u8",
            "/corvette/api/v1/media/front/start/96/end/master.m3u8",
            "/corvette/api/v1/media/front/start/soon/end/204/master.m3u8",
        ];
        for url in refusals {
            assert_eq!(playlist_window(url), None, "{url}");
        }
    }

    #[test]
    fn events_url_names_the_events_routes_own_24_hour_window() {
        let before = 100.0 + EVENTS_WINDOW_SECONDS;
        assert_eq!(
            issued(&events_request(100.0, before)),
            "/corvette/api/v1/events?after=100&before=86500"
        );
    }

    #[test]
    fn event_detail_path_addresses_one_review_with_no_query() {
        assert_eq!(event_detail_path(42), "/corvette/api/v1/events/42");
    }

    #[test]
    fn calendar_recordings_window_is_one_request_for_the_whole_camera_set() {
        let cameras = ["front".to_owned(), "back".to_owned(), "yard".to_owned()];
        let requests = recordings_calendar_requests(&cameras, 1_000.0, 1_815_400.0);
        assert_eq!(requests.len(), 1, "one request per window and camera set");
        assert_eq!(
            issued(&requests[0]),
            "/corvette/api/v1/recordings?cameras=front,back,yard&start=1000&end=1815400"
        );
    }

    #[test]
    fn calendar_recordings_without_cameras_omits_the_parameter() {
        assert_eq!(
            issued(&recordings_calendar_requests(&[], 1_000.0, 2_000.0)[0]),
            "/corvette/api/v1/recordings?start=1000&end=2000"
        );
    }

    #[test]
    fn player_recordings_request_names_one_camera() {
        assert_eq!(
            issued(&recordings_camera_request("front", 1_000.0, 2_000.0)),
            "/corvette/api/v1/recordings?camera=front&start=1000&end=2000"
        );
    }

    #[test]
    fn recorded_ranges_decode_the_contract_body() {
        let answer: RecordedRanges = serde_json::from_str(
            r#"{"ranges":[{"camera":"front","start":1700000000.25,"end":1700000060.0},
                          {"camera":"back","start":1700000030.0,"end":1700000120.5}]}"#,
        )
        .expect("contract body decodes");
        assert_eq!(answer.ranges.len(), 2);
        assert_eq!(answer.ranges[0].camera, "front");
        assert!((answer.ranges[0].start - 1_700_000_000.25).abs() < f64::EPSILON);
        assert!((answer.ranges[0].end - 1_700_000_060.0).abs() < f64::EPSILON);
        assert_eq!(
            answer.ranges[1],
            RecordedRange {
                camera: "back".to_owned(),
                start: 1_700_000_030.0,
                end: 1_700_000_120.5,
            }
        );
    }

    #[test]
    fn event_list_row_decodes_the_contract_shape() {
        let answer: EventReviewList = serde_json::from_str(
            r#"{"reviews":[{"id":12,"camera":"front","severity":"alert","start":1700000000.25,
                "end":1700000010.5,"labels":["car","person"],
                "media":{"clip":{"url":"/corvette/api/v1/media/front/start/1700000000/end/1700000010/master.m3u8"},
                         "snapshot":{"url":"/corvette/api/v1/media/front/start/1700000000/end/1700000010/still.jpg?height=360"}}}]}"#,
        )
        .expect("contract list row decodes");
        assert_eq!(answer.reviews.len(), 1);
        let review = &answer.reviews[0];
        assert_eq!(review.id, 12);
        assert_eq!(review.camera, "front");
        assert_eq!(review.severity, ReviewSeverity::Alert);
        assert!((review.start - 1_700_000_000.25).abs() < f64::EPSILON);
        assert!(
            review
                .end
                .is_some_and(|end| (end - 1_700_000_010.5).abs() < f64::EPSILON)
        );
        assert_eq!(review.labels, ["car", "person"]);
        assert_eq!(
            review.media.clip.as_ref().map(|link| link.url.as_str()),
            Some("/corvette/api/v1/media/front/start/1700000000/end/1700000010/master.m3u8")
        );
    }

    #[test]
    fn open_review_decodes_null_media_and_titles_motion() {
        let review: EventReview = serde_json::from_str(
            r#"{"id":3,"camera":"front","severity":"detection","start":100.5,"end":null,
                "labels":[],"media":{"clip":null,"snapshot":null}}"#,
        )
        .expect("open review decodes");
        assert!(review.end.is_none());
        assert!(review.media.clip.is_none() && review.media.snapshot.is_none());
        assert_eq!(review_title(&review.labels), "Motion");
    }

    #[test]
    fn event_detail_keeps_the_issued_picture_url_as_its_poster() {
        let detail: EventReview = serde_json::from_str(
            r#"{"id":12,"camera":"front","severity":"alert","start":100.0,"end":110.0,
                "labels":["person"],
                "media":{"clip":{"url":"/corvette/api/v1/media/front/start/100/end/110/master.m3u8"},
                         "snapshot":{"url":"/corvette/api/v1/events/12/picture.jpg"}}}"#,
        )
        .expect("detail with its stored picture decodes");
        assert_eq!(
            detail.media.snapshot.map(|picture| picture.url),
            Some("/corvette/api/v1/events/12/picture.jpg".to_owned()),
            "the poster is the issued url unchanged"
        );
    }

    #[test]
    fn event_detail_decodes_despite_its_own_events_list() {
        let detail: EventReview = serde_json::from_str(
            r#"{"id":12,"camera":"front","severity":"alert","start":100.0,"end":110.0,
                "labels":["person"],
                "media":{"clip":{"url":"/corvette/api/v1/media/front/start/100/end/110/master.m3u8"},"snapshot":null},
                "events":[{"label":"person","box":[0.1,0.2,0.3,0.4],"zones":["yard"],"first_motion":100.25}]}"#,
        )
        .expect("detail fields are a superset of the list row");
        assert_eq!(review_title(&detail.labels), "person");
    }

    fn clip_review(id: i64, severity: ReviewSeverity, start: f64) -> EventReview {
        EventReview {
            id,
            camera: "front".to_owned(),
            severity,
            start,
            end: None,
            labels: vec!["person".to_owned()],
            media: ActivityReviewMedia {
                clip: Some(MediaLink {
                    url: format!("/m/{id}"),
                }),
                snapshot: None,
            },
        }
    }

    fn kept_ids(reviews: Vec<EventReview>) -> Vec<i64> {
        recent_reviews(reviews)
            .into_iter()
            .map(|review| review.id)
            .collect()
    }

    #[test]
    fn recent_reviews_puts_alerts_ahead_and_newest_first_inside_each_group() {
        let reviews = vec![
            clip_review(1, ReviewSeverity::Detection, 300.0),
            clip_review(2, ReviewSeverity::Alert, 100.0),
            clip_review(3, ReviewSeverity::Alert, 200.0),
            clip_review(4, ReviewSeverity::Detection, 150.0),
        ];
        assert_eq!(kept_ids(reviews), [3, 2, 1, 4]);
    }

    #[test]
    fn recent_reviews_drops_reviews_whose_media_clip_is_null() {
        let mut without_clip = clip_review(5, ReviewSeverity::Alert, 400.0);
        without_clip.media.clip = None;
        let reviews = vec![
            clip_review(6, ReviewSeverity::Detection, 100.0),
            without_clip,
        ];
        assert_eq!(kept_ids(reviews), [6]);
    }

    #[test]
    fn recent_reviews_keeps_at_most_the_ten_newest() {
        let reviews = (0..12i32)
            .map(|number| {
                clip_review(
                    i64::from(number),
                    ReviewSeverity::Detection,
                    f64::from(number),
                )
            })
            .collect();
        let kept = recent_reviews(reviews);
        assert_eq!(kept.len(), 10);
        assert_eq!(kept.first().map(|review| review.id), Some(11));
        assert_eq!(kept.last().map(|review| review.id), Some(2));
    }

    #[test]
    fn review_title_falls_back_to_the_motion_word() {
        assert_eq!(
            review_title(&["car".to_owned(), "person".to_owned()]),
            "car"
        );
        assert_eq!(review_title(&[]), "Motion");
    }

    const T0_TEXT: &str = "2023-11-14T22:13:20.000Z";
    const T0: f64 = 1_700_000_000.0;

    fn run(stamp: &str, durations: &[&str]) -> String {
        let mut lines = vec![format!("#EXT-X-PROGRAM-DATE-TIME:{stamp}")];
        for duration in durations {
            lines.push(format!("#EXTINF:{duration},"));
            lines.push(format!("seg-{}.m4s", lines.len()));
        }
        lines.join("\n")
    }

    fn playlist(runs: &[(String, &str)]) -> String {
        format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n{}\n#EXT-X-ENDLIST\n",
            runs.iter()
                .map(|(body, discontinuity)| format!("{discontinuity}{body}"))
                .collect::<Vec<String>>()
                .join("\n#EXT-X-DISCONTINUITY\n")
        )
    }

    #[test]
    fn a_single_run_maps_wall_clock_onto_cumulative_durations() {
        let text = playlist(&[(run(T0_TEXT, &["2.000", "3.500", "1.000"]), "")]);
        let at = |offset: f64| media_time(&text, T0 + offset);
        assert!((at(1.0).expect("inside the first segment") - 1.0).abs() < 1e-9);
        assert!((at(2.0).expect("exactly on a segment boundary") - 2.0).abs() < 1e-9);
        assert!((at(4.25).expect("inside the second segment") - 4.25).abs() < 1e-9);
        assert!((at(6.499).expect("inside the last segment") - 6.499).abs() < 1e-6);
        assert!(at(-0.001).expect("one millisecond before the first segment") < 1e-9);
        assert!(
            media_time(&text, T0 + 8.0).is_none(),
            "beyond the edge tolerance"
        );
    }

    #[test]
    fn a_gap_between_runs_keeps_media_time_cumulative() {
        let later = "2023-11-14T22:13:24.000Z";
        let text = playlist(&[(run(T0_TEXT, &["1.000"]), ""), (run(later, &["2.000"]), "")]);
        let at = |offset: f64| media_time(&text, T0 + offset);
        assert!((at(4.5).expect("inside the second run") - 1.5).abs() < 1e-9);
        assert!((at(1.6).expect("near the first run's end edge") - 1.0).abs() < 1e-9);
        assert!(at(2.3).is_none(), "deep in the gap");
    }

    #[test]
    fn a_malformed_program_date_time_is_refused() {
        for stamp in [
            "soon",
            "2023-11-14T22:13:20Z",
            "2023-11-14T22:13:20.000+00:00",
            "2023-13-14T22:13:20.000Z",
            "2025-02-29T22:13:20.000Z",
        ] {
            let text = playlist(&[(run(stamp, &["2.000"]), "")]);
            assert!(
                media_time(&text, T0).is_none(),
                "stamp {stamp} must not place media"
            );
        }
    }

    #[test]
    fn the_served_utc_milliseconds_form_is_parsed() {
        assert_eq!(parse_utc_millis("1970-01-01T00:00:00.000Z"), Some(0.0));
        assert_eq!(parse_utc_millis(T0_TEXT), Some(T0));
        assert_eq!(
            parse_utc_millis("2024-02-29T12:00:00.000Z"),
            Some(1_709_208_000.0)
        );
    }

    #[test]
    fn an_extinf_without_its_segment_line_is_ignored() {
        let text = format!(
            "{}\n#EXTINF:10.000,\n",
            playlist(&[(run(T0_TEXT, &["2.000"]), "")])
        );
        assert!(
            media_time(&text, T0 + 3.4).is_none(),
            "the ghost duration must not map"
        );
        assert!((media_time(&text, T0 + 2.5).expect("near the real end edge") - 2.0).abs() < 1e-9);
    }

    #[test]
    fn fractional_durations_and_milliseconds_map() {
        let text = playlist(&[(run("2023-11-14T22:13:20.123Z", &["0.123", "2.345"]), "")]);
        let at = |offset: f64| media_time(&text, T0 + 0.123 + offset);
        assert!((at(1.0).expect("inside the second segment") - 1.0).abs() < 1e-6);
        assert!((at(0.0).expect("the run's own start") - 0.0).abs() < 1e-6);
    }

    #[test]
    fn a_hundred_segments_map_where_their_durations_accumulate() {
        let durations: Vec<String> = (0..100).map(|_| "1.000".to_owned()).collect();
        let refs: Vec<&str> = durations.iter().map(String::as_str).collect();
        let text = playlist(&[(run(T0_TEXT, &refs), "")]);
        let at = |offset: f64| media_time(&text, T0 + offset);
        assert!((at(57.5).expect("inside the fifty-eighth segment") - 57.5).abs() < 1e-6);
        assert!((at(99.5).expect("inside the last segment") - 99.5).abs() < 1e-6);
    }

    #[test]
    fn the_media_playlist_address_is_the_issued_directorys_own() {
        assert_eq!(
            index_playlist_url("/corvette/api/v1/media/front/start/96/end/204/master.m3u8"),
            Some("/corvette/api/v1/media/front/start/96/end/204/index.m3u8".to_owned())
        );
        assert_eq!(
            index_playlist_url("/corvette/api/v1/media/front/download.mp4"),
            None
        );
    }

    #[test]
    fn playlist_window_refuses_windows_the_server_never_issues() {
        let refusals = [
            "/corvette/api/v1/media/front/start/-4/end/204/master.m3u8",
            "/corvette/api/v1/media/front/start/NaN/end/204/master.m3u8",
            "/corvette/api/v1/media/front/start/96/end/inf/master.m3u8",
            "/corvette/api/v1/media/front/start/204/end/96/master.m3u8",
        ];
        for url in refusals {
            assert_eq!(playlist_window(url), None, "{url}");
        }
    }

    #[test]
    fn playlist_window_anchors_on_the_issued_tail_not_a_camera_name() {
        assert_eq!(
            playlist_window("/corvette/api/v1/media/start/1/end/2/start/96/end/204/master.m3u8"),
            Some((96.0, 204.0))
        );
    }

    #[test]
    fn a_link_is_remembered_whether_or_not_it_carries_a_still() {
        let linked = Ok(Some(ClipLinkAnswer {
            url: "/m.m3u8".to_owned(),
            still: Some("/m.jpg".to_owned()),
        }));
        assert_eq!(
            thumb_plan(&linked, 100.0, 1_000.0),
            ThumbPlan::Remember(MotionThumb::Linked {
                still: Some("/m.jpg".to_owned())
            })
        );
        let without_still = Ok(Some(ClipLinkAnswer {
            url: "/m.m3u8".to_owned(),
            still: None,
        }));
        assert_eq!(
            thumb_plan(&without_still, 100.0, 1_000.0),
            ThumbPlan::Remember(MotionThumb::Linked { still: None })
        );
    }

    #[test]
    fn a_not_found_for_a_finished_window_is_remembered_as_absent() {
        let absent: Result<Option<ClipLinkAnswer>, String> = Ok(None);
        assert_eq!(
            thumb_plan(&absent, 1_000.0, 10_000.0),
            ThumbPlan::Remember(MotionThumb::Absent)
        );
    }

    #[test]
    fn a_recent_windows_not_found_neither_drops_nor_remembers() {
        let absent: Result<Option<ClipLinkAnswer>, String> = Ok(None);
        assert_eq!(
            thumb_plan(&absent, 1_000.0, 1_100.0),
            ThumbPlan::AskAgain,
            "ten seconds past the window end is inside the margin"
        );
        assert_eq!(
            thumb_plan(&absent, 1_000.0, 1_181.0),
            ThumbPlan::Remember(MotionThumb::Absent),
            "past the 60 s + 120 s margin the absence stands"
        );
    }

    #[test]
    fn a_failed_request_never_enters_the_thumb_cache() {
        let failed: Result<Option<ClipLinkAnswer>, String> =
            Err("request /corvette/api/v1/clip-link: server returned HTTP 503".to_owned());
        assert_eq!(thumb_plan(&failed, 100.0, 10_000.0), ThumbPlan::AskAgain);
        let mut answers = HashMap::new();
        remember_thumb(
            "front|100|130".to_owned(),
            thumb_plan(&failed, 100.0, 10_000.0),
            &mut answers,
        );
        assert!(answers.is_empty(), "a failed window stays unanswered");
        let cached = MOTION_THUMB_STATE.with(|state| state.borrow().remembered("front|100|130"));
        assert!(
            cached.is_none(),
            "a failure must not become a remembered answer"
        );
    }

    #[test]
    fn a_remembered_answer_enters_the_cache_and_the_render() {
        let mut answers = HashMap::new();
        remember_thumb(
            "back|50|80".to_owned(),
            ThumbPlan::Remember(MotionThumb::Absent),
            &mut answers,
        );
        assert_eq!(answers.get("back|50|80"), Some(&MotionThumb::Absent));
        let cached = MOTION_THUMB_STATE.with(|state| state.borrow().remembered("back|50|80"));
        assert_eq!(cached, Some(MotionThumb::Absent));
    }

    fn thumb_key(number: usize) -> String {
        format!("front|{number}|{}", number + 30)
    }

    fn clear_thumb_state() {
        MOTION_THUMB_STATE.with(|state| {
            let mut state = state.borrow_mut();
            state.answers.clear();
            state.arrival.clear();
            state.last_ask.clear();
        });
    }

    #[test]
    fn a_65th_answer_does_not_evict_the_first() {
        clear_thumb_state();
        let mut answers = HashMap::new();
        for number in 0..65 {
            remember_thumb(
                thumb_key(number),
                ThumbPlan::Remember(MotionThumb::Absent),
                &mut answers,
            );
        }
        let first = MOTION_THUMB_STATE.with(|state| state.borrow().remembered(&thumb_key(0)));
        assert_eq!(first, Some(MotionThumb::Absent), "65 answers fit the store");
    }

    #[test]
    fn eviction_replaces_only_the_oldest_answer() {
        clear_thumb_state();
        let mut answers = HashMap::new();
        for number in 0..=4096 {
            remember_thumb(
                thumb_key(number),
                ThumbPlan::Remember(MotionThumb::Absent),
                &mut answers,
            );
        }
        MOTION_THUMB_STATE.with(|state| {
            let state = state.borrow();
            assert_eq!(
                state.remembered(&thumb_key(0)),
                None,
                "the oldest answer left"
            );
            assert!(
                state.remembered(&thumb_key(1)).is_some(),
                "the next-oldest stands"
            );
            assert!(
                state.remembered(&thumb_key(4096)).is_some(),
                "the newest stands"
            );
            assert_eq!(state.answers.len(), 4096, "the store holds the limit");
            assert_eq!(
                state.arrival.len(),
                state.answers.len(),
                "order tracks answers"
            );
        });
    }

    #[test]
    fn a_fresh_null_still_asks_again_and_an_old_one_stands() {
        let without_still = Ok(Some(ClipLinkAnswer {
            url: "/m.m3u8".to_owned(),
            still: None,
        }));
        assert_eq!(
            thumb_plan(&without_still, 1_000.0, 1_080.0),
            ThumbPlan::AskAgain,
            "eighty seconds past the end more pictures can still arrive"
        );
        assert_eq!(
            thumb_plan(&without_still, 1_000.0, 1_091.0),
            ThumbPlan::Remember(MotionThumb::Linked { still: None }),
            "past the ninety-second wait the null still stands"
        );
        let with_still = Ok(Some(ClipLinkAnswer {
            url: "/m.m3u8".to_owned(),
            still: Some("/m.jpg".to_owned()),
        }));
        assert_eq!(
            thumb_plan(&with_still, 1_000.0, 1_080.0),
            ThumbPlan::Remember(MotionThumb::Linked {
                still: Some("/m.jpg".to_owned())
            }),
            "an issued still stands at once"
        );
    }

    #[test]
    fn an_unanswered_window_waits_the_retry_span_before_asking_again() {
        let mut state = ThumbState::default();
        assert!(
            state.begin_ask("front|100|130", 1_000.0),
            "the first ask is taken"
        );
        state.end_ask("front|100|130");
        assert!(
            !state.begin_ask("front|100|130", 1_029.0),
            "inside the span the window waits"
        );
        assert!(
            state.begin_ask("front|100|130", 1_030.0),
            "once the span passed the window asks"
        );
    }

    #[test]
    fn a_window_being_asked_is_not_asked_twice() {
        let mut state = ThumbState::default();
        assert!(state.begin_ask("front|100|130", 1_000.0));
        assert!(
            !state.begin_ask("front|100|130", 1_000.0),
            "a second instance skips the window mid-ask"
        );
        state.end_ask("front|100|130");
        assert!(
            state.begin_ask("front|100|130", 1_031.0),
            "after release and the span the window can be asked again"
        );
    }

    #[test]
    fn the_download_address_is_the_issued_directorys_own_download() {
        assert_eq!(
            clip_download_url("/corvette/api/v1/media/front/start/96/end/204/master.m3u8"),
            Some("/corvette/api/v1/media/front/start/96/end/204/download.mp4".to_owned())
        );
        assert_eq!(
            clip_download_url("/corvette/api/v1/media/front/start/96/end/204/index.m3u8"),
            None
        );
    }

    #[test]
    fn save_body_names_the_range_and_the_event_only_when_given() {
        assert_eq!(
            save_body("front", 96.0, 204.5, None),
            r#"{"camera":"front","start":96,"end":204.5}"#
        );
        assert_eq!(
            save_body("front", 100.0, 130.0, Some(7)),
            r#"{"camera":"front","start":100,"end":130,"event":7}"#
        );
        assert_eq!(
            save_body("a\"b\\c", 1.0, 2.0, None),
            r#"{"camera":"a\"b\\c","start":1,"end":2}"#
        );
    }

    #[test]
    fn the_share_refusal_keeps_its_plain_words_and_other_failures_get_one_line() {
        assert_eq!(
            save_failure_line(
                409,
                "saved_full",
                "the saved list is using its share of the disk; an admin needs to delete some"
            ),
            "The saved list is using its share of the disk; an admin needs to delete some."
        );
        assert_eq!(
            save_failure_line(
                400,
                "bad_request",
                "`end` is more than 14400 seconds after `start`"
            ),
            "`end` is more than 14400 seconds after `start`"
        );
        assert_eq!(
            save_failure_line(
                503,
                "recording_unavailable",
                "The recording index could not be read."
            ),
            "Could not save the video: The recording index could not be read."
        );
        assert_eq!(
            save_failure_line(500, "unexpected", ""),
            "Could not save the video: the server did not explain"
        );
    }

    #[test]
    fn the_confirmation_shows_at_the_warning_level_and_names_the_used_share() {
        let usage = |saved, volume, warn| SavedUsage {
            saved_bytes: saved,
            volume_bytes: volume,
            max_percent: 30,
            warn_percent: warn,
        };
        assert_eq!(warning_fill_percent(&usage(19, 100, 20)), None);
        assert_eq!(warning_fill_percent(&usage(20, 100, 20)), Some(20));
        assert_eq!(warning_fill_percent(&usage(45, 100, 20)), Some(45));
        assert_eq!(warning_fill_percent(&usage(50, 0, 20)), None);
    }
}
