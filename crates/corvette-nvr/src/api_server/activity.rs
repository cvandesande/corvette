//! Parsing and reads for `GET /corvette/api/v1/activity`.

use corvette_api::{
    ActivityResponse, ActivityReview, MediaLink, MotionBucket, ReviewMedia, ReviewSeverity,
};
use rusqlite::types::{Type, Value};
use rusqlite::{Connection, params, params_from_iter};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Component, Path};

/// Longest accepted range: 31 days in seconds.
pub const MAX_RANGE_SECONDS: f64 = 2_678_400.0;

pub const MOTION_BUCKET_SECONDS: u32 = 30;

pub const MEDIA_ROOT_ENV: &str = "CORVETTE_API_MEDIA_ROOT";

pub const DEFAULT_MEDIA_ROOT: &str = "/media/frigate";

pub const ACTIVITY_BACKING_ENV: &str = "CORVETTE_API_ACTIVITY_BACKING";

/// Which store answers the activity route; `frigate` is the default.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ActivityBacking {
    #[default]
    Frigate,
    Corvette,
}

impl ActivityBacking {
    /// Reads the backing setting; `None` is the absent setting.
    ///
    /// # Errors
    ///
    /// Names the accepted values when the text is neither backing.
    pub fn from_setting(value: Option<&str>) -> Result<Self, String> {
        match value {
            None => Ok(Self::default()),
            Some("frigate") => Ok(Self::Frigate),
            Some("corvette") => Ok(Self::Corvette),
            Some(other) => Err(format!(
                "{ACTIVITY_BACKING_ENV} must be `frigate` or `corvette`, not `{other}`"
            )),
        }
    }
}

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
    /// # Errors
    ///
    /// Returns a message naming the offending parameter or the failing text.
    pub fn parse(query: &str) -> Result<Self, String> {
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

/// Splits a comma-separated camera list, dropping empty entries.
pub(crate) fn parse_camera_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter(|camera| !camera.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Rejects a range whose end is not after its start, or longer than [`MAX_RANGE_SECONDS`].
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

#[derive(Clone, Debug, PartialEq)]
pub struct ReviewRow {
    pub id: String,
    pub camera: String,
    pub severity: ReviewSeverity,
    pub start: f64,
    pub end: Option<f64>,
    pub thumb_path: String,
    pub objects: Vec<String>,
    pub zones: Vec<String>,
    pub detections: Vec<String>,
    pub sub_labels: Vec<String>,
    pub audio: Vec<String>,
    pub has_recording: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityRows {
    pub reviews: Vec<ReviewRow>,
    pub motion: Vec<MotionBucket>,
}

/// Reads the reviews and motion of `query`'s range for `cameras`.
///
/// # Errors
///
/// [`rusqlite::Error::SqliteFailure`] if the transaction or a query fails,
/// and [`rusqlite::Error::FromSqlConversionFailure`] if a row's `severity`
/// or `data` column holds a value Frigate never writes.
pub fn read_activity(
    connection: &mut Connection,
    query: &ActivityQuery,
    cameras: &[String],
    now: f64,
) -> rusqlite::Result<ActivityRows> {
    if cameras.is_empty() || !(query.include_reviews || query.include_motion) {
        return Ok(ActivityRows::default());
    }
    let transaction = connection.transaction()?;
    let reviews = if query.include_reviews {
        read_reviews(&transaction, query, cameras, now)?
    } else {
        Vec::new()
    };
    let motion = if query.include_motion {
        read_motion(&transaction, query, cameras)?
    } else {
        Vec::new()
    };
    transaction.commit()?;
    Ok(ActivityRows { reviews, motion })
}

/// One bound `?` per camera: camera names never enter the SQL text.
fn camera_placeholders(cameras: &[String]) -> String {
    cameras
        .iter()
        .map(|_| "?")
        .collect::<Vec<&str>>()
        .join(", ")
}

fn read_motion(
    transaction: &rusqlite::Transaction<'_>,
    query: &ActivityQuery,
    cameras: &[String],
) -> rusqlite::Result<Vec<MotionBucket>> {
    let placeholders = camera_placeholders(cameras);
    let sql = format!(
        "SELECT CAST(start_time / {MOTION_BUCKET_SECONDS} AS INTEGER) * {MOTION_BUCKET_SECONDS}, \
         camera, motion FROM recordings WHERE camera IN ({placeholders}) \
         AND motion > 0 AND start_time >= ? AND start_time < ? \
         ORDER BY start_time"
    );
    let mut parameters: Vec<Value> = cameras
        .iter()
        .map(|camera| Value::Text(camera.clone()))
        .collect();
    parameters.extend([
        Value::Real(ceil30(query.after)),
        Value::Real(ceil30(query.before)),
    ]);

    let mut statement = transaction.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(&parameters))?;
    fold_motion_rows(&mut rows)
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

/// Folds `(bucket start, camera, level)` rows ordered by bucket start into buckets:
/// one per bucket, `level` the maximum across the bucket's rows, cameras sorted.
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

pub(crate) const RECORDING_OVERLAP_SQL: &str = "SELECT EXISTS(SELECT 1 FROM recordings \
     WHERE camera = ? AND start_time < ? AND end_time > ?)";

fn read_reviews(
    transaction: &rusqlite::Transaction<'_>,
    query: &ActivityQuery,
    cameras: &[String],
    now: f64,
) -> rusqlite::Result<Vec<ReviewRow>> {
    let placeholders = camera_placeholders(cameras);
    let sql = format!(
        "SELECT id, camera, severity, start_time, end_time, thumb_path, data \
         FROM reviewsegment WHERE camera IN ({placeholders}) \
         AND start_time < ? \
         AND (end_time IS NULL OR end_time > ? OR start_time >= ?) \
         ORDER BY start_time, id"
    );
    let mut parameters: Vec<Value> = cameras
        .iter()
        .map(|camera| Value::Text(camera.clone()))
        .collect();
    parameters.extend([
        Value::Real(query.before),
        Value::Real(query.after),
        Value::Real(query.after),
    ]);

    let mut reviews = transaction
        .prepare(&sql)?
        .query_map(params_from_iter(&parameters), review_from_row)?
        .collect::<rusqlite::Result<Vec<ReviewRow>>>()?;

    let mut overlaps = transaction.prepare(RECORDING_OVERLAP_SQL)?;
    for review in &mut reviews {
        review.has_recording = match review.end {
            // `EXISTS` always returns one row holding 0 or 1, so the value is
            // read rather than asking whether a row came back.
            Some(end) => overlaps
                .query_row(params![review.camera.as_str(), end, review.start], |row| {
                    row.get(0)
                })?,
            None if now > review.start => overlaps
                .query_row(params![review.camera.as_str(), now, review.start], |row| {
                    row.get(0)
                })?,
            None => false,
        };
    }
    Ok(reviews)
}

fn review_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReviewRow> {
    let id: String = row.get(0)?;
    let camera: String = row.get(1)?;
    let severity_text: String = row.get(2)?;
    let severity = match severity_text.as_str() {
        "alert" => ReviewSeverity::Alert,
        "detection" => ReviewSeverity::Detection,
        "significant_motion" => ReviewSeverity::SignificantMotion,
        other => {
            return Err(text_conversion_error(
                2,
                "severity",
                &format!("unknown value `{other}`"),
            ));
        }
    };
    let start: f64 = row.get(3)?;
    let end: Option<f64> = row.get(4)?;
    let thumb_path: String = row.get(5)?;
    let data_text: String = row.get(6)?;
    let data = parse_review_data(&data_text)
        .map_err(|reason| text_conversion_error(6, "data", &reason))?;
    Ok(ReviewRow {
        id,
        camera,
        severity,
        start,
        end,
        thumb_path,
        objects: data.objects,
        zones: data.zones,
        detections: data.detections,
        sub_labels: data.sub_labels,
        audio: data.audio,
        has_recording: false,
    })
}

/// The five string lists of a review's `data` JSON; any other key is ignored.
struct ReviewData {
    objects: Vec<String>,
    zones: Vec<String>,
    detections: Vec<String>,
    sub_labels: Vec<String>,
    audio: Vec<String>,
}

/// # Errors
///
/// Returns a message on invalid or non-object JSON, or a non-string-list key.
fn parse_review_data(text: &str) -> Result<ReviewData, String> {
    let parsed: serde_json::Value = serde_json::from_str(text).map_err(|err| err.to_string())?;
    if !parsed.is_object() {
        return Err("value is not a JSON object".to_owned());
    }
    Ok(ReviewData {
        objects: string_list(&parsed, "objects")?,
        zones: string_list(&parsed, "zones")?,
        detections: string_list(&parsed, "detections")?,
        sub_labels: string_list(&parsed, "sub_labels")?,
        audio: string_list(&parsed, "audio")?,
    })
}

/// Sorted strings; an absent key gives an empty list because older rows
/// may lack it.
///
/// # Errors
///
/// Returns a message naming `key` when its value is not a list of strings.
fn string_list(parsed: &serde_json::Value, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = parsed.get(key) else {
        return Ok(Vec::new());
    };
    let mut list = value
        .as_array()
        .ok_or_else(|| format!("`{key}` is not a list"))?
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("`{key}` has a non-string entry"))
        })
        .collect::<Result<Vec<String>, String>>()?;
    list.sort_unstable();
    Ok(list)
}

fn text_conversion_error(column_index: usize, column_name: &str, reason: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column_index,
        Type::Text,
        Box::new(std::io::Error::other(format!("`{column_name}`: {reason}"))),
    )
}

/// Builds the `GET /corvette/api/v1/activity` body from `rows`.
#[must_use]
pub fn activity_response(
    query: &ActivityQuery,
    rows: ActivityRows,
    media_root: &Path,
    now: f64,
) -> ActivityResponse {
    ActivityResponse {
        after: query.after,
        before: query.before,
        motion_bucket_seconds: MOTION_BUCKET_SECONDS,
        reviews: rows
            .reviews
            .into_iter()
            .map(|row| ActivityReview {
                id: row.id,
                camera: row.camera.clone(),
                severity: row.severity,
                start: row.start,
                end: row.end,
                objects: row.objects,
                zones: row.zones,
                detections: row.detections,
                sub_labels: row.sub_labels,
                audio: row.audio,
                media: ReviewMedia {
                    thumbnail: thumbnail_link(&row.thumb_path, media_root),
                    clip: clip_link(&row.camera, row.start, row.end, row.has_recording, now),
                },
            })
            .collect(),
        motion: rows.motion,
    }
}

/// Builds the activity body from the Corvette index: reviews through the shared
/// review read and motion buckets from the `motion` table, in the response
/// envelope `activity_response` writes.
pub(crate) fn corvette_body(
    connection: &Connection,
    query: &ActivityQuery,
    cameras: &[String],
    now: f64,
) -> rusqlite::Result<Vec<u8>> {
    let reviews = if query.include_reviews {
        crate::api_server::events::reviews_in_range(
            connection,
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

/// The prefix Frigate stores in `reviewsegment.thumb_path`, its own mount.
const THUMB_PATH_PREFIX: &str = "/media/frigate/";

fn thumbnail_link(thumb_path: &str, media_root: &Path) -> Option<MediaLink> {
    let rel = thumb_path.strip_prefix(THUMB_PATH_PREFIX)?;
    let escaped = rel.is_empty()
        || !Path::new(rel)
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if escaped || !media_root.join(rel).is_file() {
        return None;
    }
    Some(MediaLink {
        url: format!(
            "/{}",
            rel.split('/')
                .map(percent_encode_segment)
                .collect::<Vec<String>>()
                .join("/")
        ),
    })
}

/// Seconds every clip link adds before a start and after a stored end, the
/// figure the current backing's own interface plays a review with.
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

fn clip_link(
    camera: &str,
    start: f64,
    end: Option<f64>,
    has_recording: bool,
    now: f64,
) -> Option<MediaLink> {
    if !has_recording {
        return None;
    }
    // The request moment stands in for an unfinished review's end and takes no tail.
    let end = end.map_or(now, |end| padded_clip_end(end, now));
    Some(playlist_link(camera, padded_clip_start(start), end))
}

pub(crate) fn playlist_link(camera: &str, start: f64, end: f64) -> MediaLink {
    // `{}` on an f64 is Rust's shortest round-trip form, so stored whole
    // seconds come back as `1500`, not `1500.0`.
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
    use rusqlite::Connection;
    use std::collections::BTreeSet;

    const REVIEWSEGMENT_DDL: &str = r#"CREATE TABLE "reviewsegment" ("id" VARCHAR(30) NOT NULL PRIMARY KEY, "camera" VARCHAR(20) NOT NULL, "start_time" DATETIME NOT NULL, "end_time" DATETIME, "severity" VARCHAR(30) NOT NULL, "thumb_path" VARCHAR(255) NOT NULL, "data" JSON NOT NULL)"#;
    const RECORDINGS_DDL: &str = r#"CREATE TABLE "recordings" ("id" VARCHAR(30) NOT NULL PRIMARY KEY, "camera" VARCHAR(20) NOT NULL, "path" VARCHAR(255) NOT NULL, "start_time" DATETIME NOT NULL, "end_time" DATETIME NOT NULL, "duration" REAL NOT NULL, "motion" INTEGER)"#;

    /// The request moment every test in this module fixes the clock to.
    const NOW: f64 = 1_950.0;

    /// An in-memory database with the two Frigate tables this read uses.
    fn frigate_database() -> Connection {
        let connection = Connection::open_in_memory().expect("open in-memory database");
        connection
            .execute(REVIEWSEGMENT_DDL, params![])
            .expect("create reviewsegment");
        connection
            .execute(RECORDINGS_DDL, params![])
            .expect("create recordings");
        connection
    }

    fn insert_review(
        connection: &Connection,
        id: &str,
        camera: &str,
        severity: &str,
        start: f64,
        end: Option<f64>,
    ) {
        insert_review_with_data(connection, id, camera, severity, start, end, "{}");
    }

    fn insert_review_with_data(
        connection: &Connection,
        id: &str,
        camera: &str,
        severity: &str,
        start: f64,
        end: Option<f64>,
        data: &str,
    ) {
        connection
            .execute(
                "INSERT INTO reviewsegment \
                 (id, camera, start_time, end_time, severity, thumb_path, data) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    id,
                    camera,
                    start,
                    end,
                    severity,
                    format!("/media/{camera}/{start}.jpg"),
                    data
                ],
            )
            .expect("insert review");
    }

    fn insert_recording(connection: &Connection, id: &str, camera: &str, start: f64, end: f64) {
        connection
            .execute(
                "INSERT INTO recordings \
                 (id, camera, path, start_time, end_time, duration, motion) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    id,
                    camera,
                    format!("/{camera}/{start}.mp4"),
                    start,
                    end,
                    1.0,
                    0
                ],
            )
            .expect("insert recording");
    }

    fn range_query(after: f64, before: f64) -> ActivityQuery {
        ActivityQuery {
            after,
            before,
            cameras: None,
            include_reviews: true,
            include_motion: false,
        }
    }

    fn camera_list(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn review_ids(rows: &ActivityRows) -> Vec<&str> {
        rows.reviews
            .iter()
            .map(|review| review.id.as_str())
            .collect()
    }

    fn insert_motion_recording(
        connection: &Connection,
        id: &str,
        camera: &str,
        start: f64,
        motion: Option<i64>,
    ) {
        connection
            .execute(
                "INSERT INTO recordings \
                 (id, camera, path, start_time, end_time, duration, motion) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![
                    id,
                    camera,
                    format!("/{camera}/{start}.mp4"),
                    start,
                    start + 30.0,
                    30.0,
                    motion
                ],
            )
            .expect("insert motion recording");
    }

    fn motion_query(after: f64, before: f64) -> ActivityQuery {
        ActivityQuery {
            include_motion: true,
            ..range_query(after, before)
        }
    }

    fn full_query(after: f64, before: f64) -> ActivityQuery {
        ActivityQuery {
            include_reviews: true,
            include_motion: true,
            ..range_query(after, before)
        }
    }

    struct Lcg(u32);

    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            self.0
        }

        /// A fractional value in `[0, max)`.
        fn fraction(&mut self, max: f64) -> f64 {
            f64::from(self.next() >> 8) * max / f64::from(1_u32 << 24)
        }

        fn index(&mut self, len: usize) -> usize {
            let len = u32::try_from(len).expect("list length fits u32");
            usize::try_from(self.next() % len).expect("remainder fits usize")
        }
    }

    /// Splitting `[a, c)` at `b` must lose or duplicate no motion bucket and
    /// drop no review.
    fn assert_split_loses_nothing(
        connection: &mut Connection,
        a: f64,
        b: f64,
        c: f64,
        cameras: &[String],
    ) {
        let whole =
            read_activity(connection, &full_query(a, c), cameras, NOW).expect("whole range");
        let first = read_activity(connection, &full_query(a, b), cameras, NOW).expect("first half");
        let second =
            read_activity(connection, &full_query(b, c), cameras, NOW).expect("second half");

        let concatenated: Vec<MotionBucket> =
            first.motion.into_iter().chain(second.motion).collect();
        assert_eq!(
            concatenated, whole.motion,
            "a={a} b={b} c={c}: bucket lists differ"
        );

        let half_ids = first
            .reviews
            .iter()
            .chain(&second.reviews)
            .map(|review| review.id.as_str())
            .collect::<BTreeSet<&str>>();
        for review in &whole.reviews {
            assert!(
                half_ids.contains(review.id.as_str()),
                "a={a} b={b} c={c}: review `{}` in the whole range is in neither half",
                review.id
            );
        }
    }

    #[test]
    fn motion_rows_group_into_their_bucket_by_start_time() {
        let mut connection = frigate_database();
        insert_motion_recording(&connection, "rec-1000", "front", 1_000.0, Some(3));
        insert_motion_recording(&connection, "rec-1010", "back", 1_010.0, Some(7));
        insert_motion_recording(&connection, "rec-1031", "front", 1_031.0, Some(2));

        let rows = read_activity(
            &mut connection,
            &motion_query(990.0, 1_100.0),
            &camera_list(&["front", "back"]),
            NOW,
        )
        .expect("read");
        assert_eq!(
            rows.motion,
            [
                MotionBucket {
                    start: 990,
                    level: 7,
                    cameras: camera_list(&["back", "front"]),
                },
                MotionBucket {
                    start: 1_020,
                    level: 2,
                    cameras: camera_list(&["front"]),
                },
            ]
        );
    }

    #[test]
    fn zero_and_null_motion_are_never_bucketed() {
        let mut connection = frigate_database();
        insert_motion_recording(&connection, "rec-zero", "front", 1_000.0, Some(0));
        insert_motion_recording(&connection, "rec-null", "front", 1_010.0, None);

        let rows = read_activity(
            &mut connection,
            &motion_query(990.0, 1_100.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert!(rows.motion.is_empty());
    }

    #[test]
    fn partly_covered_end_bucket_keeps_rows_past_the_range() {
        let mut connection = frigate_database();
        insert_motion_recording(&connection, "rec-1000", "front", 1_000.0, Some(3));
        insert_motion_recording(&connection, "rec-1040", "front", 1_040.0, Some(5));

        let rows = read_activity(
            &mut connection,
            &motion_query(990.0, 1_025.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert_eq!(
            rows.motion,
            [
                MotionBucket {
                    start: 990,
                    level: 3,
                    cameras: camera_list(&["front"]),
                },
                MotionBucket {
                    start: 1_020,
                    level: 5,
                    cameras: camera_list(&["front"]),
                },
            ]
        );
    }

    #[test]
    fn bucket_starting_before_the_range_is_excluded() {
        let mut connection = frigate_database();
        insert_motion_recording(&connection, "rec-1005", "front", 1_005.0, Some(9));
        insert_motion_recording(&connection, "rec-1031", "front", 1_031.0, Some(2));

        let rows = read_activity(
            &mut connection,
            &motion_query(1_000.0, 1_100.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert_eq!(
            rows.motion,
            [MotionBucket {
                start: 1_020,
                level: 2,
                cameras: camera_list(&["front"]),
            }]
        );
    }

    #[test]
    fn camera_filter_applies_to_motion() {
        let mut connection = frigate_database();
        insert_motion_recording(&connection, "rec-front", "front", 1_000.0, Some(4));
        insert_motion_recording(&connection, "rec-back", "back", 1_010.0, Some(8));

        let rows = read_activity(
            &mut connection,
            &motion_query(990.0, 1_100.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert_eq!(
            rows.motion,
            [MotionBucket {
                start: 990,
                level: 4,
                cameras: camera_list(&["front"]),
            }]
        );
    }

    #[test]
    fn include_motion_false_reads_no_motion() {
        let mut connection = frigate_database();
        insert_motion_recording(&connection, "rec", "front", 1_500.0, Some(4));

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert!(rows.motion.is_empty());
    }

    #[test]
    fn including_neither_kind_needs_no_tables() {
        let mut connection = Connection::open_in_memory().expect("open in-memory database");
        let query = ActivityQuery {
            include_reviews: false,
            include_motion: false,
            ..range_query(1_000.0, 2_000.0)
        };

        let rows =
            read_activity(&mut connection, &query, &camera_list(&["front"]), NOW).expect("read");
        assert_eq!(rows, ActivityRows::default());
    }

    #[test]
    fn aligned_and_unaligned_splits_keep_every_activity() {
        let mut connection = frigate_database();
        insert_motion_recording(&connection, "rec-before", "front", 1_490.0, Some(3));
        insert_motion_recording(&connection, "rec-after", "back", 1_510.0, Some(5));

        for (n, boundary) in [1_500.0, 1_515.25].into_iter().enumerate() {
            insert_review(
                &connection,
                &format!("straddles-{n}"),
                "front",
                "alert",
                1_400.0,
                Some(1_600.0),
            );
            insert_review(
                &connection,
                &format!("zero-length-at-{n}"),
                "back",
                "detection",
                boundary,
                Some(boundary),
            );
            assert_split_loses_nothing(
                &mut connection,
                1_000.0,
                boundary,
                2_000.0,
                &camera_list(&["front", "back"]),
            );
        }
    }

    #[test]
    fn random_range_splits_lose_no_bucket_and_drop_no_review() {
        let mut connection = frigate_database();
        let cameras = camera_list(&["front", "back", "side"]);
        let mut lcg = Lcg(0x5EED_1234);
        for n in 0..300 {
            let camera = cameras[lcg.index(cameras.len())].clone();
            insert_motion_recording(
                &connection,
                &format!("rec-{n}"),
                &camera,
                lcg.fraction(20_000.0),
                Some(i64::from(lcg.next() % 6)),
            );
        }
        for n in 0..100 {
            let camera = cameras[lcg.index(cameras.len())].clone();
            let start = lcg.fraction(20_000.0);
            let end = match lcg.next() % 10 {
                0 => None,
                1 => Some(start),
                _ => Some(start + lcg.fraction(300.0)),
            };
            insert_review(
                &connection,
                &format!("rev-{n}"),
                &camera,
                "detection",
                start,
                end,
            );
        }

        for _ in 0..2_000 {
            let mut points: Vec<f64> = (0..3).map(|_| lcg.fraction(20_000.0)).collect();
            points.sort_by(f64::total_cmp);
            if points[0] < points[1] && points[1] < points[2] {
                assert_split_loses_nothing(
                    &mut connection,
                    points[0],
                    points[1],
                    points[2],
                    &cameras,
                );
            }
        }
    }

    #[test]
    fn range_boundaries_include_only_overlapping_reviews() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "before-range",
            "front",
            "alert",
            800.0,
            Some(900.0),
        );
        insert_review(
            &connection,
            "crosses-after",
            "front",
            "alert",
            900.0,
            Some(1_100.0),
        );
        insert_review(
            &connection,
            "ends-at-after",
            "front",
            "alert",
            900.0,
            Some(1_000.0),
        );
        insert_review(
            &connection,
            "zero-length-at-after",
            "front",
            "alert",
            1_000.0,
            Some(1_000.0),
        );
        insert_review(&connection, "ongoing", "front", "detection", 1_500.0, None);
        insert_review(
            &connection,
            "crosses-before",
            "front",
            "alert",
            1_900.0,
            Some(2_100.0),
        );
        insert_review(
            &connection,
            "ongoing-at-before",
            "front",
            "alert",
            2_000.0,
            None,
        );
        insert_review(
            &connection,
            "starts-at-before",
            "front",
            "detection",
            2_000.0,
            Some(2_100.0),
        );
        insert_review(
            &connection,
            "zero-length-at-before",
            "front",
            "alert",
            2_000.0,
            Some(2_000.0),
        );

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert_eq!(
            review_ids(&rows),
            [
                "crosses-after",
                "zero-length-at-after",
                "ongoing",
                "crosses-before"
            ]
        );
    }

    #[test]
    fn adjacent_ranges_share_only_overlapping_reviews() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "spanning",
            "front",
            "alert",
            1_400.0,
            Some(1_600.0),
        );
        insert_review(
            &connection,
            "zero-length-at-1500",
            "front",
            "alert",
            1_500.0,
            Some(1_500.0),
        );

        let first = read_activity(
            &mut connection,
            &range_query(1_000.0, 1_500.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("first range");
        assert_eq!(review_ids(&first), ["spanning"]);
        let second = read_activity(
            &mut connection,
            &range_query(1_500.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("second range");
        assert_eq!(review_ids(&second), ["spanning", "zero-length-at-1500"]);
    }

    #[test]
    fn only_allowed_cameras_are_returned() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "row-back",
            "back",
            "alert",
            1_500.0,
            Some(1_600.0),
        );
        insert_review(
            &connection,
            "row-front",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
        );
        insert_review(
            &connection,
            "row-side",
            "side",
            "alert",
            1_500.0,
            Some(1_600.0),
        );

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front", "side"]),
            NOW,
        )
        .expect("read");
        assert_eq!(review_ids(&rows), ["row-front", "row-side"]);
    }

    #[test]
    fn empty_camera_list_reads_nothing() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "front-row",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
        );

        let rows =
            read_activity(&mut connection, &range_query(1_000.0, 2_000.0), &[], NOW).expect("read");
        assert!(rows.reviews.is_empty());
    }

    #[test]
    fn equal_start_times_order_by_id() {
        let mut connection = frigate_database();
        insert_review(&connection, "bbb", "front", "alert", 1_500.0, Some(1_600.0));
        insert_review(&connection, "aaa", "front", "alert", 1_500.0, Some(1_600.0));
        insert_review(&connection, "ccc", "front", "alert", 1_500.0, Some(1_600.0));

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert_eq!(review_ids(&rows), ["aaa", "bbb", "ccc"]);
    }

    #[test]
    fn review_data_lists_come_back_sorted_and_extra_keys_are_ignored() {
        let mut connection = frigate_database();
        insert_review_with_data(
            &connection,
            "rich",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
            r#"{"objects":["cat","bird"],"zones":["driveway","door"],
               "detections":["car","person"],"sub_labels":["zebra","apple"],
               "audio":["siren","beep"],"thumb_time":1550,"metadata":{"x":1}}"#,
        );

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        let review = &rows.reviews[0];
        assert_eq!(review.objects, ["bird", "cat"]);
        assert_eq!(review.zones, ["door", "driveway"]);
        assert_eq!(review.detections, ["car", "person"]);
        assert_eq!(review.sub_labels, ["apple", "zebra"]);
        assert_eq!(review.audio, ["beep", "siren"]);
    }

    #[test]
    fn review_data_without_known_keys_gives_empty_lists() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "empty",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
        );

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert_eq!(
            rows.reviews,
            vec![ReviewRow {
                id: "empty".to_owned(),
                camera: "front".to_owned(),
                severity: ReviewSeverity::Alert,
                start: 1_500.0,
                end: Some(1_600.0),
                thumb_path: "/media/front/1500.jpg".to_owned(),
                objects: vec![],
                zones: vec![],
                detections: vec![],
                sub_labels: vec![],
                audio: vec![],
                has_recording: false,
            }]
        );
    }

    #[test]
    fn invalid_json_in_data_is_a_conversion_error() {
        let mut connection = frigate_database();
        insert_review_with_data(
            &connection,
            "broken",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
            "{not json",
        );

        let error = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                rusqlite::Error::FromSqlConversionFailure(6, Type::Text, _)
            ),
            "{error}"
        );
    }

    #[test]
    fn review_data_with_wrong_shape_is_a_conversion_error() {
        for data in [
            "[]",
            r#"{"objects": "person"}"#,
            r#"{"objects": ["person", 3]}"#,
        ] {
            let mut connection = frigate_database();
            insert_review_with_data(
                &connection,
                "strict",
                "front",
                "alert",
                1_500.0,
                Some(1_600.0),
                data,
            );

            let error = read_activity(
                &mut connection,
                &range_query(1_000.0, 2_000.0),
                &camera_list(&["front"]),
                NOW,
            )
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    rusqlite::Error::FromSqlConversionFailure(6, Type::Text, _)
                ),
                "{data}: {error}"
            );
        }
    }

    #[test]
    fn severity_text_maps_to_variants() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "sev-alert",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
        );
        insert_review(
            &connection,
            "sev-detection",
            "front",
            "detection",
            1_500.0,
            Some(1_600.0),
        );
        insert_review(
            &connection,
            "sev-motion",
            "front",
            "significant_motion",
            1_500.0,
            Some(1_600.0),
        );

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        assert_eq!(
            rows.reviews
                .iter()
                .map(|review| review.severity)
                .collect::<Vec<_>>(),
            [
                ReviewSeverity::Alert,
                ReviewSeverity::Detection,
                ReviewSeverity::SignificantMotion
            ]
        );
    }

    #[test]
    fn unknown_severity_is_a_conversion_error() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "bogus",
            "front",
            "bogus",
            1_500.0,
            Some(1_600.0),
        );

        let error = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                rusqlite::Error::FromSqlConversionFailure(2, Type::Text, _)
            ),
            "{error}"
        );
    }

    #[test]
    fn has_recording_requires_an_overlapping_recording_of_the_same_camera() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "overlap",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
        );
        insert_recording(&connection, "rec-overlap", "front", 1_550.0, 1_580.0);
        insert_review(
            &connection,
            "other-camera",
            "back",
            "alert",
            1_700.0,
            Some(1_800.0),
        );
        insert_review(
            &connection,
            "recording-ends-at-start",
            "front",
            "alert",
            1_800.0,
            Some(1_900.0),
        );
        insert_recording(&connection, "rec-before", "front", 1_700.0, 1_800.0);
        insert_review(
            &connection,
            "recording-starts-at-end",
            "side",
            "alert",
            1_500.0,
            Some(1_600.0),
        );
        insert_recording(&connection, "rec-after", "side", 1_600.0, 1_700.0);
        insert_review(&connection, "ongoing", "front", "alert", 1_900.0, None);
        insert_recording(&connection, "rec-ongoing", "front", 1_910.0, 1_920.0);

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front", "back", "side"]),
            NOW,
        )
        .expect("read");
        let has_recording = |id: &str| {
            rows.reviews
                .iter()
                .find(|review| review.id == id)
                .unwrap_or_else(|| panic!("review `{id}` missing"))
                .has_recording
        };
        assert!(has_recording("overlap"));
        assert!(!has_recording("other-camera"));
        assert!(!has_recording("recording-ends-at-start"));
        assert!(!has_recording("recording-starts-at-end"));
        assert!(has_recording("ongoing"));
    }

    #[test]
    fn an_ongoing_review_links_a_clip_up_to_the_request_moment() {
        let mut connection = frigate_database();
        insert_review(&connection, "live", "front", "alert", 1_500.0, None);
        insert_recording(&connection, "rec-live", "front", 1_550.0, 1_600.0);

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front"]),
            NOW,
        )
        .expect("read");
        let live = rows
            .reviews
            .iter()
            .find(|review| review.id == "live")
            .expect("review present");
        assert!(live.has_recording);
        assert_eq!(
            clip_link("front", live.start, live.end, live.has_recording, NOW),
            Some(MediaLink {
                url: "/corvette/api/v1/media/front/start/1496/end/1950/master.m3u8".to_owned()
            })
        );
    }

    #[test]
    fn an_ongoing_review_with_no_overlapping_recording_row_has_no_link() {
        let mut connection = frigate_database();
        insert_review(&connection, "other-camera", "back", "alert", 1_500.0, None);
        insert_recording(&connection, "rec-front", "front", 1_550.0, 1_600.0);
        insert_review(
            &connection,
            "ends-at-start",
            "end-edge",
            "alert",
            1_950.0,
            None,
        );
        insert_recording(&connection, "rec-ends", "end-edge", 1_900.0, 1_950.0);
        insert_review(
            &connection,
            "starts-at-now",
            "start-edge",
            "alert",
            1_500.0,
            None,
        );
        insert_recording(&connection, "rec-starts", "start-edge", 1_950.0, 2_000.0);
        insert_review(&connection, "no-rows", "bare", "alert", 1_500.0, None);

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front", "back", "end-edge", "start-edge", "bare"]),
            NOW,
        )
        .expect("read");
        for id in ["other-camera", "ends-at-start", "starts-at-now", "no-rows"] {
            let found = rows
                .reviews
                .iter()
                .find(|review| review.id == id)
                .unwrap_or_else(|| panic!("review `{id}` missing"));
            assert!(!found.has_recording, "review `{id}` has a link");
        }
    }

    #[test]
    fn a_request_at_or_before_an_ongoing_review_start_has_no_link() {
        let mut connection = frigate_database();
        insert_review(&connection, "at-now", "front", "alert", 1_950.0, None);
        insert_recording(&connection, "rec-at", "front", 1_940.0, 1_960.0);
        insert_review(&connection, "after-now", "side", "alert", 1_960.0, None);
        insert_recording(&connection, "rec-after-now", "side", 1_940.0, 1_970.0);

        let rows = read_activity(
            &mut connection,
            &range_query(1_000.0, 2_000.0),
            &camera_list(&["front", "side"]),
            NOW,
        )
        .expect("read");
        for id in ["at-now", "after-now"] {
            let found = rows
                .reviews
                .iter()
                .find(|review| review.id == id)
                .unwrap_or_else(|| panic!("review `{id}` missing"));
            assert!(!found.has_recording, "review `{id}` has a link");
        }
    }

    #[test]
    fn include_reviews_false_reads_no_reviews() {
        let mut connection = frigate_database();
        insert_review(
            &connection,
            "front-row",
            "front",
            "alert",
            1_500.0,
            Some(1_600.0),
        );

        let query = ActivityQuery {
            include_reviews: false,
            include_motion: true,
            ..range_query(1_000.0, 2_000.0)
        };
        let rows =
            read_activity(&mut connection, &query, &camera_list(&["front"]), NOW).expect("read");
        assert!(rows.reviews.is_empty());
    }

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

    /// A unique writable temp dir; removed again by the caller's cleanup.
    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "corvette-media-test-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_file(root: &Path, rel: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("file parent")).expect("create dirs");
        std::fs::write(&path, "bytes").expect("write file");
    }

    #[test]
    fn a_file_under_the_media_prefix_gets_a_serving_url() {
        let root = temp_dir("thumb-present");
        write_file(&root, "clips/review/thumb-front-1.5-ab.webp");
        assert_eq!(
            thumbnail_link("/media/frigate/clips/review/thumb-front-1.5-ab.webp", &root),
            Some(MediaLink {
                url: "/clips/review/thumb-front-1.5-ab.webp".to_owned()
            })
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stored_path_outside_the_media_prefix_is_not_linked() {
        assert_eq!(
            thumbnail_link("/media/elsewhere/thumb.webp", Path::new("/media/frigate")),
            None
        );
    }

    #[test]
    fn an_empty_remainder_or_absent_file_is_not_linked() {
        let root = temp_dir("thumb-absent");
        assert_eq!(thumbnail_link("/media/frigate/", &root), None);
        assert_eq!(thumbnail_link("/media/frigate/absent.webp", &root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_thumbnail_path_with_a_parent_or_current_dir_is_not_linked() {
        let dir = temp_dir("thumb-escape");
        let root = dir.join("media");
        std::fs::create_dir_all(&root).expect("create media root");
        // Both files exist where the escaped path would resolve, so only the
        // component rule can refuse the link.
        write_file(&dir, "secret.webp");
        write_file(&root, "inner.webp");
        assert_eq!(thumbnail_link("/media/frigate/../secret.webp", &root), None);
        assert_eq!(thumbnail_link("/media/frigate/./inner.webp", &root), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumbnail_url_segments_encode_everything_outside_the_unreserved_set() {
        let root = temp_dir("thumb-encoded");
        write_file(&root, "two words/100%.webp");
        assert_eq!(
            thumbnail_link("/media/frigate/two words/100%.webp", &root),
            Some(MediaLink {
                url: "/two%20words/100%25.webp".to_owned()
            })
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_clip_link_needs_a_recording() {
        assert_eq!(
            clip_link("front door", 1.5, Some(2.0), true, NOW).expect("clip link"),
            MediaLink {
                url: "/corvette/api/v1/media/front%20door/start/0/end/6/master.m3u8".to_owned()
            }
        );
        assert_eq!(clip_link("front", 1.5, Some(2.0), false, NOW), None);
        assert_eq!(clip_link("front", 1.5, None, false, NOW), None);
    }

    #[test]
    fn an_ongoing_review_with_a_recording_links_to_the_request_moment() {
        assert_eq!(
            clip_link("front", 1.5, None, true, NOW).expect("clip link"),
            MediaLink {
                url: "/corvette/api/v1/media/front/start/0/end/1950/master.m3u8".to_owned()
            }
        );
    }

    #[test]
    fn a_stored_range_links_four_seconds_on_each_side() {
        assert_eq!(
            clip_link("front", 1_000.0, Some(1_010.0), true, NOW).expect("clip link"),
            MediaLink {
                url: "/corvette/api/v1/media/front/start/996/end/1014/master.m3u8".to_owned()
            }
        );
    }

    #[test]
    fn a_start_inside_the_lead_in_clamps_to_zero() {
        assert_eq!(
            clip_link("front", 2.0, Some(10.0), true, NOW).expect("clip link"),
            MediaLink {
                url: "/corvette/api/v1/media/front/start/0/end/14/master.m3u8".to_owned()
            }
        );
    }

    #[test]
    fn a_stored_end_within_the_tail_clamps_to_the_request_moment() {
        assert_eq!(
            clip_link("front", 1_000.0, Some(1_948.0), true, NOW).expect("clip link"),
            MediaLink {
                url: "/corvette/api/v1/media/front/start/996/end/1950/master.m3u8".to_owned()
            }
        );
    }

    #[test]
    fn an_ongoing_clip_pads_the_start_but_not_the_request_moment_end() {
        assert_eq!(
            clip_link("front", 100.0, None, true, NOW).expect("clip link"),
            MediaLink {
                url: "/corvette/api/v1/media/front/start/96/end/1950/master.m3u8".to_owned()
            }
        );
    }

    #[test]
    fn the_response_echoes_the_range_and_links_each_review() {
        let root = temp_dir("response");
        write_file(&root, "thumb.webp");
        let rows = ActivityRows {
            reviews: vec![ReviewRow {
                id: "r-1".to_owned(),
                camera: "front".to_owned(),
                severity: ReviewSeverity::Alert,
                start: 1_500.0,
                end: Some(1_600.0),
                thumb_path: "/media/frigate/thumb.webp".to_owned(),
                objects: vec!["cat".to_owned()],
                zones: vec![],
                detections: vec![],
                sub_labels: vec![],
                audio: vec![],
                has_recording: true,
            }],
            motion: vec![MotionBucket {
                start: 1_500,
                level: 3,
                cameras: vec!["front".to_owned()],
            }],
        };
        assert_eq!(
            activity_response(&range_query(1_000.0, 2_000.0), rows, &root, NOW),
            ActivityResponse {
                after: 1_000.0,
                before: 2_000.0,
                motion_bucket_seconds: MOTION_BUCKET_SECONDS,
                reviews: vec![ActivityReview {
                    id: "r-1".to_owned(),
                    camera: "front".to_owned(),
                    severity: ReviewSeverity::Alert,
                    start: 1_500.0,
                    end: Some(1_600.0),
                    objects: vec!["cat".to_owned()],
                    zones: vec![],
                    detections: vec![],
                    sub_labels: vec![],
                    audio: vec![],
                    media: ReviewMedia {
                        thumbnail: Some(MediaLink {
                            url: "/thumb.webp".to_owned()
                        }),
                        clip: Some(MediaLink {
                            url: "/corvette/api/v1/media/front/start/1496/end/1604/master.m3u8"
                                .to_owned()
                        }),
                    },
                }],
                motion: vec![MotionBucket {
                    start: 1_500,
                    level: 3,
                    cameras: vec!["front".to_owned()],
                }],
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
