//! Parsing and reads for `GET /corvette/api/v1/activity`.

use corvette_api::{MediaLink, MotionBucket};
use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

pub const MAX_RANGE_SECONDS: f64 = 2_678_400.0;

pub const MOTION_BUCKET_SECONDS: u32 = 30;

pub const MEDIA_ROOT_ENV: &str = "CORVETTE_API_MEDIA_ROOT";

pub const DEFAULT_MEDIA_ROOT: &str = "/media/frigate";

#[derive(Clone, Debug, PartialEq)]
pub struct ActivityQuery {
    pub after: f64,
    pub before: f64,
    pub cameras: Option<Vec<String>>,
    pub include_reviews: bool,
    pub include_motion: bool,
}

impl ActivityQuery {
    /// Parses the raw query of an activity request: the text after `?`,
    /// without the `?`, and empty when the request has none.
    ///
    /// The error is a message naming the offending parameter or the failing text.
    pub(crate) fn parse(query: &str) -> Result<Self, String> {
        let params = parse_parameters(query, &["after", "before", "cameras", "include"])?;
        let after = params
            .get("after")
            .map(String::as_str)
            .ok_or_else(|| "missing query parameter `after`".to_owned())
            .and_then(|value| parse_timestamp("after", value))?;
        let before = params
            .get("before")
            .map(String::as_str)
            .ok_or_else(|| "missing query parameter `before`".to_owned())
            .and_then(|value| parse_timestamp("before", value))?;
        check_range("after", "before", after, before)?;

        let cameras = params.get("cameras").map(|value| parse_camera_list(value));

        let mut include_reviews = true;
        let mut include_motion = true;
        if let Some(value) = params.get("include") {
            include_reviews = false;
            include_motion = false;
            for piece in value.split(',') {
                match piece {
                    "" => {}
                    "reviews" => include_reviews = true,
                    "motion" => include_motion = true,
                    other => return Err(format!("`include` does not accept `{other}`")),
                }
            }
            if !include_reviews && !include_motion {
                return Err("`include` must name `reviews`, `motion`, or both".to_owned());
            }
        }

        Ok(Self {
            after,
            before,
            cameras,
            include_reviews,
            include_motion,
        })
    }
}

pub(crate) fn parse_camera_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter(|camera| !camera.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn check_range(
    from_name: &str,
    to_name: &str,
    from: f64,
    to: f64,
) -> Result<(), String> {
    if from >= to {
        return Err(format!("`{to_name}` must be greater than `{from_name}`"));
    }
    if to - from > MAX_RANGE_SECONDS {
        return Err(format!(
            "`{to_name}` is more than {MAX_RANGE_SECONDS} seconds after `{from_name}`"
        ));
    }
    Ok(())
}

pub(crate) fn parse_parameters(
    query: &str,
    allowed: &[&str],
) -> Result<BTreeMap<String, String>, String> {
    let mut params = BTreeMap::new();
    if query.is_empty() {
        return Ok(params);
    }
    for segment in query.split('&') {
        if segment.is_empty() {
            return Err("empty query parameter".to_owned());
        }
        let Some((raw_name, raw_value)) = segment.split_once('=') else {
            let name = percent_decode(segment)?;
            return Err(format!("query parameter `{name}` is missing its value"));
        };
        let name = percent_decode(raw_name)?;
        if !allowed.contains(&name.as_str()) {
            return Err(format!("unknown query parameter `{name}`"));
        }
        if params.contains_key(name.as_str()) {
            return Err(format!("repeated query parameter `{name}`"));
        }
        params.insert(name, percent_decode(raw_value)?);
    }
    Ok(params)
}

pub(crate) fn parse_timestamp(name: &str, value: &str) -> Result<f64, String> {
    value
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .ok_or_else(|| format!("`{name}` must be a finite number of seconds, at least 0"))
}

/// `+` stays `+`: this grammar has no plus-as-space convention.
pub(crate) fn percent_decode(text: &str) -> Result<String, String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.as_bytes().iter();
    while let Some(&byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let (Some(&first), Some(&second)) = (bytes.next(), bytes.next()) else {
            return Err(format!("`{text}` ends in an incomplete percent escape"));
        };
        let (Some(high), Some(low)) = (hex_digit(first), hex_digit(second)) else {
            return Err(format!(
                "`{text}` has a percent escape that is not two hex digits"
            ));
        };
        decoded.push(high * 16 + low);
    }
    String::from_utf8(decoded).map_err(|_| format!("`{text}` is not valid UTF-8"))
}

const fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// One bound `?` per camera: camera names never enter the SQL text.
fn camera_placeholders(cameras: &[String]) -> String {
    cameras
        .iter()
        .map(|_| "?")
        .collect::<Vec<&str>>()
        .join(", ")
}

fn read_motion_from_index(
    connection: &Connection,
    query: &ActivityQuery,
    cameras: &[String],
) -> rusqlite::Result<Vec<MotionBucket>> {
    let placeholders = camera_placeholders(cameras);
    let sql = format!(
        "SELECT CAST(second / {MOTION_BUCKET_SECONDS} AS INTEGER) * {MOTION_BUCKET_SECONDS}, \
         camera, COUNT(*) FROM motion WHERE camera IN ({placeholders}) \
         AND second >= ? AND second < ? \
         GROUP BY 1, camera ORDER BY 1, camera"
    );
    let mut parameters: Vec<Value> = cameras
        .iter()
        .map(|camera| Value::Text(camera.clone()))
        .collect();
    parameters.extend([
        Value::Real(ceil30(query.after)),
        Value::Real(ceil30(query.before)),
    ]);

    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(&parameters))?;
    fold_motion_rows(&mut rows)
}

/// Folds `(bucket start, camera, level)` rows ordered by bucket start into buckets.
fn fold_motion_rows(rows: &mut rusqlite::Rows<'_>) -> rusqlite::Result<Vec<MotionBucket>> {
    let mut buckets: Vec<MotionBucket> = Vec::new();
    let mut open: Option<MotionBucket> = None;
    while let Some(row) = rows.next()? {
        let start: i64 = row.get(0)?;
        let camera: String = row.get(1)?;
        let level: i64 = row.get(2)?;
        match open {
            Some(mut bucket) if bucket.start == start => {
                bucket.cameras.push(camera);
                bucket.level = bucket.level.max(level);
                open = Some(bucket);
            }
            finished => {
                if let Some(bucket) = finished {
                    buckets.push(sorted_cameras(bucket));
                }
                open = Some(MotionBucket {
                    start,
                    level,
                    cameras: vec![camera],
                });
            }
        }
    }
    if let Some(bucket) = open {
        buckets.push(sorted_cameras(bucket));
    }
    Ok(buckets)
}

fn ceil30(x: f64) -> f64 {
    let width = f64::from(MOTION_BUCKET_SECONDS);
    (x / width).ceil() * width
}

fn sorted_cameras(mut bucket: MotionBucket) -> MotionBucket {
    bucket.cameras.sort_unstable();
    bucket.cameras.dedup();
    bucket
}

/// Builds the activity body from the Corvette index: reviews through the shared
/// review read and motion buckets from the `motion` table.
pub(crate) fn corvette_body(
    connection: &Connection,
    storage_root: &Path,
    query: &ActivityQuery,
    cameras: &[String],
    now: f64,
) -> rusqlite::Result<Vec<u8>> {
    let reviews = if query.include_reviews {
        crate::api_server::events::reviews_in_range(
            connection,
            storage_root,
            cameras,
            query.after,
            query.before,
            now,
        )?
    } else {
        Vec::new()
    };
    let motion = if query.include_motion {
        read_motion_from_index(connection, query, cameras)?
    } else {
        Vec::new()
    };
    let body = json!({
        "after": query.after,
        "before": query.before,
        "motion_bucket_seconds": MOTION_BUCKET_SECONDS,
        "reviews": reviews,
        "motion": serde_json::to_value(motion).expect("motion buckets serialize"),
    });
    Ok(serde_json::to_vec(&body).expect("activity body serializes"))
}

/// Empty envelope for a role with no readable camera; no database opens.
pub(crate) fn empty_body(query: &ActivityQuery) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "after": query.after,
        "before": query.before,
        "motion_bucket_seconds": MOTION_BUCKET_SECONDS,
        "reviews": [],
        "motion": [],
    }))
    .expect("activity body serializes")
}

/// Seconds added to every clip link: before a start and after a stored end.
pub(crate) const CLIP_PADDING_SECONDS: f64 = 4.0;

/// A clip start with its lead-in, clamped at zero.
#[must_use]
pub(crate) fn padded_clip_start(start: f64) -> f64 {
    (start - CLIP_PADDING_SECONDS).max(0.0)
}

/// A stored clip end with its tail, capped at the request moment.
#[must_use]
pub(crate) fn padded_clip_end(end: f64, now: f64) -> f64 {
    end.max((end + CLIP_PADDING_SECONDS).min(now))
}

pub(crate) fn playlist_link(camera: &str, start: f64, end: f64) -> MediaLink {
    // `{}` prints the shortest round-trip form, so whole seconds show as `1500`.
    MediaLink {
        url: format!(
            "/corvette/api/v1/media/{}/start/{}/end/{}/master.m3u8",
            percent_encode_segment(camera),
            start,
            end
        ),
    }
}

/// Percent-encodes every byte outside the unreserved set as upper-case `%XX`.
pub(crate) fn percent_encode_segment(segment: &str) -> String {
    const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX_DIGITS[usize::from(byte & 0x0F)]));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: f64 = 1_950.0;

    #[test]
    fn full_query_parses_every_parameter() {
        let query = ActivityQuery::parse(
            "after=1760227200&before=1760313600.5&cameras=front,back&include=reviews",
        )
        .expect("valid");
        assert_eq!(
            query,
            ActivityQuery {
                after: 1_760_227_200.0,
                before: 1_760_313_600.5,
                cameras: Some(vec!["front".to_owned(), "back".to_owned()]),
                include_reviews: true,
                include_motion: false,
            }
        );
    }

    #[test]
    fn absent_cameras_and_include_take_their_defaults() {
        let query = ActivityQuery::parse("after=100&before=200").expect("valid");
        assert_eq!(query.cameras, None);
        assert!(query.include_reviews);
        assert!(query.include_motion);
    }

    #[test]
    fn missing_after_or_before_is_named() {
        let err = ActivityQuery::parse("before=200").unwrap_err();
        assert!(err.contains("`after`"), "{err}");
        let err = ActivityQuery::parse("after=100").unwrap_err();
        assert!(err.contains("`before`"), "{err}");
        let err = ActivityQuery::parse("").unwrap_err();
        assert!(err.contains("`after`"), "{err}");
    }

    #[test]
    fn timestamps_must_be_finite_and_non_negative() {
        for value in ["abc", "inf", "NaN", "-5"] {
            let err = ActivityQuery::parse(&format!("after={value}&before=200")).unwrap_err();
            assert!(err.contains("`after`"), "{value}: {err}");
            let err = ActivityQuery::parse(&format!("after=100&before={value}")).unwrap_err();
            assert!(err.contains("`before`"), "{value}: {err}");
        }
    }

    #[test]
    fn range_requires_after_below_before() {
        let err = ActivityQuery::parse("after=200&before=200").unwrap_err();
        assert!(err.contains("`before`"), "{err}");
        let err = ActivityQuery::parse("after=300&before=200").unwrap_err();
        assert!(err.contains("`before`"), "{err}");
    }

    #[test]
    fn range_is_at_most_31_days() {
        ActivityQuery::parse("after=1000000&before=3678400").expect("exactly 31 days accepted");
        let err = ActivityQuery::parse("after=1000000&before=3678400.001").unwrap_err();
        assert!(err.contains("`before`"), "{err}");
    }

    #[test]
    fn camera_list_is_decoded_split_and_pruned() {
        let query = ActivityQuery::parse("after=100&before=200&cameras=front%2Cback%20yard")
            .expect("valid");
        assert_eq!(
            query.cameras,
            Some(vec!["front".to_owned(), "back yard".to_owned()])
        );
        let query = ActivityQuery::parse("after=100&before=200&cameras=").expect("valid");
        assert_eq!(query.cameras, Some(vec![]));
        let query = ActivityQuery::parse("after=100&before=200&cameras=a,,b").expect("valid");
        assert_eq!(query.cameras, Some(vec!["a".to_owned(), "b".to_owned()]));
    }

    #[test]
    fn include_values_select_their_flags() {
        let query = ActivityQuery::parse("after=100&before=200&include=motion").expect("valid");
        assert!(!query.include_reviews);
        assert!(query.include_motion);
        let query = ActivityQuery::parse("after=100&before=200&include=reviews,motion,reviews")
            .expect("valid");
        assert!(query.include_reviews);
        assert!(query.include_motion);
        let err = ActivityQuery::parse("after=100&before=200&include=").unwrap_err();
        assert!(err.contains("`include`"), "{err}");
        let err = ActivityQuery::parse("after=100&before=200&include=reviews,alerts").unwrap_err();
        assert!(err.contains("`include`"), "{err}");
    }

    #[test]
    fn malformed_segments_are_named() {
        let err = ActivityQuery::parse("after=100&before=200&limit=10").unwrap_err();
        assert!(err.contains("`limit`"), "{err}");
        let err = ActivityQuery::parse("after=100&after=150&before=200").unwrap_err();
        assert!(err.contains("`after`"), "{err}");
        let err = ActivityQuery::parse("after=100&before=200&oops").unwrap_err();
        assert!(err.contains("`oops`"), "{err}");
        let err = ActivityQuery::parse("after=100&before=200&").unwrap_err();
        assert!(err.contains("empty query parameter"), "{err}");
    }

    #[test]
    fn percent_decoding_needs_two_hex_digits() {
        assert_eq!(
            percent_decode("front%2cback%20yard").expect("valid"),
            "front,back yard"
        );
        assert!(percent_decode("%2").is_err());
        assert!(percent_decode("%zz").is_err());
        assert_eq!(percent_decode("a+b").expect("plus kept"), "a+b");
        assert!(percent_decode("%FF").is_err());
        let query = ActivityQuery::parse("%61fter=100&before=200").expect("valid");
        assert_eq!(
            query,
            ActivityQuery {
                after: 100.0,
                before: 200.0,
                cameras: None,
                include_reviews: true,
                include_motion: true,
            }
        );
    }

    #[test]
    fn a_stored_range_links_four_seconds_on_each_side() {
        assert_eq!(
            playlist_link(
                "front",
                padded_clip_start(1_000.0),
                padded_clip_end(1_010.0, NOW)
            )
            .url,
            "/corvette/api/v1/media/front/start/996/end/1014/master.m3u8"
        );
    }

    #[test]
    fn a_start_inside_the_lead_in_clamps_to_zero() {
        assert_eq!(
            playlist_link("front", padded_clip_start(2.0), padded_clip_end(10.0, NOW)).url,
            "/corvette/api/v1/media/front/start/0/end/14/master.m3u8"
        );
    }

    fn assert_seconds(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 0.001, "{actual} vs {expected}");
    }

    #[test]
    fn a_stored_end_within_the_tail_clamps_to_the_request_moment() {
        assert_seconds(padded_clip_end(1_948.0, NOW), NOW);
        assert_seconds(padded_clip_end(1_010.0, NOW), 1_014.0);
    }

    #[test]
    fn an_ongoing_clip_pads_the_start_but_not_the_request_moment_end() {
        assert_seconds(padded_clip_start(100.0), 96.0);
        assert_eq!(
            playlist_link("front", padded_clip_start(100.0), NOW).url,
            "/corvette/api/v1/media/front/start/96/end/1950/master.m3u8"
        );
    }

    #[test]
    fn playlist_links_encode_camera_names_outside_the_unreserved_set() {
        assert_eq!(
            playlist_link("two words/100%", 1.0, 2.0).url,
            "/corvette/api/v1/media/two%20words%2F100%25/start/1/end/2/master.m3u8"
        );
    }
}
