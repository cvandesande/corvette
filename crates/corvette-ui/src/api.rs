//! Failure and empty-result rules: `docs/design/api-contracts.md`.

// Browser fetch futures live on the WASM thread and cannot implement `Send`.
#![allow(clippy::future_not_send)]

use crate::activity::MotionWindow;
use corvette_api::{
    Camera, CameraEntry, CameraList, CameraStatus, CameraStatusList, ClipLinkAnswer, Event,
    MediaLink, PreviewClip, RecordingSegment, ReviewSegment, ReviewSeverity,
};
use gloo_net::http::{Request, RequestBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

const CAMERAS_PATH: &str = "/corvette/api/v1/cameras";
const CAMERA_STATUS_PATH: &str = "/corvette/api/v1/cameras/status";
const ACTIVITY_PATH: &str = "/corvette/api/v1/activity";
const CLIP_LINK_PATH: &str = "/corvette/api/v1/clip-link";
const EVENTS_PATH: &str = "/api/events";
const REVIEW_PATH: &str = "/api/review";
const RECORDING_SUMMARY_PATH: &str = "/api/recordings/summary";
const REVIEW_LIMIT: u32 = 1_000;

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

/// The kinds the activity route always answers, even for the omitted `include`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub(crate) struct ActivityAnswer {
    pub reviews: Vec<ActivityReview>,
    pub motion: Vec<ActivityMotion>,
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

pub(super) async fn fetch_events() -> Result<Vec<Event>, String> {
    let (request, path) = get_with_query(events_request());
    fetch_json(request, &path).await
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

fn clip_link_request(camera: &str, start: f64, end: f64, height: u32) -> RequestQuery {
    let params = vec![
        ("camera", camera.to_string()),
        ("start", start.to_string()),
        ("end", end.to_string()),
        ("height", height.to_string()),
    ];
    (CLIP_LINK_PATH.to_string(), params)
}

fn events_request() -> RequestQuery {
    let params = vec![
        ("limit", "10".to_string()),
        ("sort", "date_desc".to_string()),
        ("has_clip", "1".to_string()),
    ];
    (EVENTS_PATH.to_string(), params)
}

fn review_request(camera: &str, after: f64, before: f64) -> RequestQuery {
    let params = vec![
        ("cameras", camera.to_string()),
        ("after", after.to_string()),
        ("before", before.to_string()),
        ("limit", REVIEW_LIMIT.to_string()),
    ];
    (REVIEW_PATH.to_string(), params)
}

fn recording_days_request(camera: &str, timezone: &str) -> RequestQuery {
    let params = vec![
        ("cameras", camera.to_string()),
        ("timezone", timezone.to_string()),
    ];
    (RECORDING_SUMMARY_PATH.to_string(), params)
}

fn recording_segments_request(camera: &str, after: f64, before: f64) -> RequestQuery {
    let params = vec![("after", after.to_string()), ("before", before.to_string())];
    (format!("/api/{camera}/recordings"), params)
}

pub(super) async fn fetch_reviews(after: f64, before: f64) -> Result<Vec<ActivityReview>, String> {
    let (request, path) = get_with_query(activity_request(after, before, "reviews"));
    let answer: ActivityAnswer = fetch_json(request, &path).await?;
    Ok(answer.reviews)
}

pub(super) async fn fetch_motion_activity(
    after: f64,
    before: f64,
) -> Result<Vec<ActivityMotion>, String> {
    let (request, path) = get_with_query(activity_request(after, before, "motion"));
    let answer: ActivityAnswer = fetch_json(request, &path).await?;
    Ok(answer.motion)
}

pub(super) async fn fetch_review_activity(
    camera: &str,
    after: f64,
    before: f64,
) -> Result<Vec<ReviewSegment>, String> {
    if camera.is_empty() {
        return Ok(Vec::new());
    }

    let (request, path) = get_with_query(review_request(camera, after, before));
    fetch_json(request, &path).await
}

pub(super) async fn fetch_activity_reviews(
    camera: &str,
    after: f64,
    before: f64,
) -> Result<Vec<ActivityReview>, String> {
    if camera.is_empty() {
        return Ok(Vec::new());
    }

    let (request, path) = get_with_query(activity_camera_request(camera, after, before, "reviews"));
    let answer: ActivityAnswer = fetch_json(request, &path).await?;
    Ok(answer.reviews)
}

pub(super) async fn fetch_clip_link(
    camera: &str,
    start: f64,
    end: f64,
    height: u32,
) -> Result<Option<ClipLinkAnswer>, String> {
    let (request, path) = get_with_query(clip_link_request(camera, start, end, height));
    fetch_json_or_absent(request, &path).await
}

pub(crate) const MOTION_STILL_HEIGHT: u32 = 360;

thread_local! {
    /// Answers already fetched this session, keyed by window.
    static MOTION_THUMB_CACHE: RefCell<HashMap<String, Option<String>>> =
        RefCell::new(HashMap::new());
}

const MOTION_THUMB_CACHE_LIMIT: usize = 64;

pub(crate) async fn fetch_motion_thumbs(
    windows: Vec<MotionWindow>,
) -> HashMap<String, Option<String>> {
    let mut stills = HashMap::new();
    for window in windows {
        let key = window.key();
        // A remembered absence answers too: an absent frame must not be re-asked.
        if let Some(cached) = MOTION_THUMB_CACHE.with(|cache| cache.borrow().get(&key).cloned()) {
            stills.insert(key, cached);
            continue;
        }
        let still = fetch_clip_link(
            &window.camera,
            window.start,
            window.end,
            MOTION_STILL_HEIGHT,
        )
        .await
        .ok()
        .flatten()
        .and_then(|link| link.still);
        MOTION_THUMB_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.len() >= MOTION_THUMB_CACHE_LIMIT {
                cache.clear();
            }
            cache.insert(key.clone(), still.clone());
        });
        stills.insert(key, still);
    }
    stills
}

pub(super) async fn fetch_recording_days(
    camera: &str,
    timezone: &str,
) -> Result<BTreeMap<String, bool>, String> {
    if camera.is_empty() {
        return Ok(BTreeMap::new());
    }

    let (request, path) = get_with_query(recording_days_request(camera, timezone));
    fetch_json(request, &path).await
}

pub(super) async fn fetch_recording_segments(
    camera: &str,
    after: f64,
    before: f64,
) -> Result<Vec<RecordingSegment>, String> {
    let camera = format!("{}", js_sys::encode_uri_component(camera));
    let (request, path) = get_with_query(recording_segments_request(&camera, after, before));
    fetch_json(request, &path).await
}

pub(super) async fn fetch_preview_clips(
    camera: &str,
    after: f64,
    before: f64,
) -> Result<Vec<PreviewClip>, String> {
    let camera = js_sys::encode_uri_component(camera);
    let path = format!("/api/preview/{camera}/start/{after}/end/{before}");
    Ok(fetch_json_or_absent(Request::get(&path), &path)
        .await?
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::{
        RequestQuery, activity_camera_request, activity_request, clip_link_request, events_request,
        recording_days_request, recording_segments_request, review_request,
    };

    // The url the browser issues from a builder: `?` then `&`-joined pairs.
    fn issued(query: &RequestQuery) -> String {
        let (path, params) = query;
        let query: Vec<String> = params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("{path}?{}", query.join("&"))
    }

    #[test]
    fn no_request_url_has_an_empty_query_segment() {
        let requests = [
            activity_request(1000.0, 2000.0, "reviews"),
            activity_camera_request("front yard", 1000.0, 2000.0, "reviews"),
            clip_link_request("front yard", 100.0, 130.0, 360),
            events_request(),
            review_request("front", 1000.0, 2000.0),
            recording_days_request("front", "Europe/Brussels"),
            recording_segments_request("front%20yard", 1000.0, 2000.0),
        ];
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
    fn clip_link_url_names_the_window_and_still_height() {
        assert_eq!(
            issued(&clip_link_request("front yard", 100.0, 130.0, 360)),
            "/corvette/api/v1/clip-link?camera=front yard&start=100&end=130&height=360"
        );
    }
}
