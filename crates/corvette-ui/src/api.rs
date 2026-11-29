//! Failure and empty-result rules: `docs/design/api-contracts.md`.

// Browser fetch futures live on the WASM thread and cannot implement `Send`.
#![allow(clippy::future_not_send)]

use crate::activity::MotionWindow;
use crate::calendar::recording_day_flags;
use crate::local_time::{CalendarDay, next_local_day};
use corvette_api::{
    Camera, CameraEntry, CameraList, CameraStatus, CameraStatusList, ClipLinkAnswer, MediaLink,
    PreviewClip, PreviewEntry, PreviewList, ReviewSeverity,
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
const EVENTS_PATH: &str = "/corvette/api/v1/events";
const RECORDINGS_PATH: &str = "/corvette/api/v1/recordings";
const PREVIEWS_PATH: &str = "/corvette/api/v1/previews";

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

/// The reviews the recent list shows: those with footage, alerts ahead of the
/// rest, newest first inside each group, capped at the shown count.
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

fn clip_link_request(camera: &str, start: f64, end: f64, height: u32) -> RequestQuery {
    let params = vec![
        ("camera", camera.to_string()),
        ("start", start.to_string()),
        ("end", end.to_string()),
        ("height", height.to_string()),
    ];
    (CLIP_LINK_PATH.to_string(), params)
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

fn previews_request(camera: &str, start: f64, end: f64) -> RequestQuery {
    let params = vec![
        ("camera", camera.to_string()),
        ("start", start.to_string()),
        ("end", end.to_string()),
    ];
    (PREVIEWS_PATH.to_string(), params)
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

pub(super) async fn fetch_preview_clips(
    camera: &str,
    after: f64,
    before: f64,
) -> Result<Vec<PreviewClip>, String> {
    let (request, path) = get_with_query(previews_request(camera, after, before));
    let answer: PreviewList = fetch_json(request, &path).await?;
    Ok(answer.previews.into_iter().map(preview_clip).collect())
}

fn preview_clip(entry: PreviewEntry) -> PreviewClip {
    PreviewClip {
        camera: entry.camera,
        src: entry.url,
        media_type: "video/mp4".to_owned(),
        start: entry.start,
        end: entry.end,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EVENTS_WINDOW_SECONDS, EventReview, EventReviewList, RecordedRange, RecordedRanges,
        RequestQuery, activity_camera_request, activity_request, clip_link_request,
        event_detail_path, events_request, preview_clip, previews_request, recent_reviews,
        recordings_calendar_requests, recordings_camera_request, review_title,
    };
    use crate::api::ActivityReviewMedia;
    use corvette_api::{MediaLink, PreviewClip, PreviewList, ReviewSeverity};

    // The url the browser issues from a builder: `?` then `&`-joined pairs.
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
            clip_link_request("front yard", 100.0, 130.0, 360),
            events_request(1000.0, 87400.0),
            recordings_camera_request("front", 1000.0, 2000.0),
            previews_request("front", 1000.0, 2000.0),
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
    fn clip_link_url_names_the_window_and_still_height() {
        assert_eq!(
            issued(&clip_link_request("front yard", 100.0, 130.0, 360)),
            "/corvette/api/v1/clip-link?camera=front yard&start=100&end=130&height=360"
        );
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
    fn previews_url_names_one_camera_and_its_window() {
        assert_eq!(
            issued(&previews_request("front", 1_000.0, 2_000.0)),
            "/corvette/api/v1/previews?camera=front&start=1000&end=2000"
        );
    }

    #[test]
    fn previews_camera_with_a_space_and_an_ampersand_stays_one_query_value() {
        let (path, params) = previews_request("front & yard", 100.0, 130.0);
        assert!(!path.contains('?'), "query left the path: {path}");
        assert_eq!(
            params,
            [
                ("camera", "front & yard".to_owned()),
                ("start", "100".to_owned()),
                ("end", "130".to_owned()),
            ],
            "the camera name stays one value, not path text"
        );
    }

    #[test]
    fn preview_entries_decode_the_contract_body_and_map_to_clips() {
        let answer: PreviewList = serde_json::from_str(
            r#"{"previews":[{"camera":"front","start":1000.0,"end":1060.0,
                "url":"/corvette/api/v1/previews/front/1000.0-1060.0.mp4"}]}"#,
        )
        .expect("contract body decodes");
        assert_eq!(answer.previews.len(), 1);
        let clips: Vec<PreviewClip> = answer.previews.into_iter().map(preview_clip).collect();
        assert_eq!(
            clips,
            [PreviewClip {
                camera: "front".to_owned(),
                src: "/corvette/api/v1/previews/front/1000.0-1060.0.mp4".to_owned(),
                media_type: "video/mp4".to_owned(),
                start: 1000.0,
                end: 1060.0,
            }]
        );
    }

    #[test]
    fn empty_previews_list_maps_to_no_clips() {
        let answer: PreviewList =
            serde_json::from_str(r#"{"previews":[]}"#).expect("empty contract body decodes");
        assert!(
            answer
                .previews
                .into_iter()
                .map(preview_clip)
                .next()
                .is_none()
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
}
