//! Review-item reads for `GET /corvette/api/v1/events` and `/events/<id>` from the read-only index.

use crate::api_server::activity::{
    check_range, padded_clip_end, padded_clip_start, parse_parameters, parse_timestamp,
    playlist_link,
};
use crate::api_server::recordings::{seconds_number, seconds_value, to_millis};
use corvette_media_bridge::review_picture;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const REVIEW_ROW_SQL: &str =
    "SELECT camera, severity, start_ts, end_ts, last_activity_ts FROM reviews WHERE id = ?";

const PICTURE_ROW_SQL: &str = "SELECT camera, start_ts FROM reviews WHERE id = ?";

// `start_ts + 1` keeps a one-frame event visible under half-open overlap.
const REVIEW_EVENTS_SQL: &str = "SELECT label, box_json, zones_json, first_motion FROM events \
     WHERE camera = ?1 AND start_ts < ?3 \
     AND MAX(COALESCE(end_ts, last_motion_ts), start_ts + 1) > ?2 \
     ORDER BY start_ts, id";

pub(crate) const CLIP_EXISTS_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM pieces WHERE camera = ?1 AND start_ts < ?2 AND end_ts > ?3)";

// `REVIEW_EVENTS_SQL`'s membership rule as one query for a page of reviews.
const PAGE_LABELS_SQL_PREFIX: &str = "SELECT r.id, e.label FROM reviews r JOIN events e ON e.camera = r.camera \
     AND e.start_ts < COALESCE(r.end_ts, r.last_activity_ts) \
     AND MAX(COALESCE(e.end_ts, e.last_motion_ts), e.start_ts + 1) > r.start_ts \
     WHERE r.id IN (";
const PAGE_LABELS_SQL_SUFFIX: &str = ") ORDER BY r.id, e.start_ts, e.id";

static EMPTY_LABELS: BTreeSet<String> = BTreeSet::new();

struct Review {
    id: i64,
    camera: String,
    severity: String,
    start_ms: i64,
    end_ms: Option<i64>,
    last_activity_ms: i64,
}

pub(crate) fn review_id_segment(path: &str) -> Option<&str> {
    let prefix = format!("{}events/", crate::api_server::API_PREFIX);
    let rest = path.strip_prefix(prefix.as_str())?;
    (!rest.is_empty() && !rest.contains('/')).then_some(rest)
}

pub(crate) fn picture_id_segment(path: &str) -> Option<&str> {
    let prefix = format!("{}events/", crate::api_server::API_PREFIX);
    let segment = path
        .strip_prefix(prefix.as_str())?
        .strip_suffix("/picture.jpg")?;
    (!segment.is_empty() && !segment.contains('/')).then_some(segment)
}

pub(crate) fn picture_url(id: i64) -> String {
    format!("{}events/{id}/picture.jpg", crate::api_server::API_PREFIX)
}

/// The review's camera and start, what the picture route's camera grant and file path
/// need; `None` is no such review.
pub(crate) fn picture_row(
    connection: &Connection,
    id: i64,
) -> rusqlite::Result<Option<(String, i64)>> {
    connection
        .query_row(PICTURE_ROW_SQL, params![id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EventsQuery {
    pub(crate) after: f64,
    pub(crate) before: f64,
    pub(crate) cameras: Option<Vec<String>>,
    pub(crate) severities: Vec<String>,
}

impl EventsQuery {
    /// Parses the raw query of an events-list request; an error names the failing part.
    pub(crate) fn parse(query: &str) -> Result<Self, String> {
        let params = parse_parameters(query, &["after", "before", "cameras", "severity"])?;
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

        let cameras = params.get("cameras").map(|value| {
            value
                .split(',')
                .filter(|camera| !camera.is_empty())
                .map(str::to_owned)
                .collect()
        });

        let mut severities: Vec<String> = match params.get("severity") {
            None => vec!["alert".to_owned(), "detection".to_owned()],
            Some(value) => {
                let mut selected = Vec::new();
                for piece in value.split(',') {
                    match piece {
                        "" => {}
                        "alert" | "detection" => selected.push(piece.to_owned()),
                        other => return Err(format!("`severity` does not accept `{other}`")),
                    }
                }
                if selected.is_empty() {
                    return Err("`severity` must name `alert`, `detection`, or both".to_owned());
                }
                selected.sort();
                selected.dedup();
                selected
            }
        };
        severities.sort();

        Ok(Self {
            after,
            before,
            cameras,
            severities,
        })
    }
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<&str>>()
        .join(", ")
}

const fn review_has_begun(start_ms: i64, end_ms: Option<i64>, now_ms: i64) -> bool {
    end_ms.is_some() || now_ms > start_ms
}

fn clip_value(
    connection: &Connection,
    camera: &str,
    start_ms: i64,
    end_ms: Option<i64>,
    now_seconds: f64,
) -> rusqlite::Result<Value> {
    let now_ms = to_millis(now_seconds);
    if !review_has_begun(start_ms, end_ms, now_ms) {
        return Ok(Value::Null);
    }
    let overlap_end_ms = end_ms.unwrap_or(now_ms);
    let url_end_seconds = end_ms.map_or(now_seconds, |end| {
        padded_clip_end(seconds_value(end), now_seconds)
    });
    let has_footage: bool = connection.query_row(
        CLIP_EXISTS_SQL,
        params![camera, overlap_end_ms, start_ms],
        |row| row.get(0),
    )?;
    if !has_footage {
        return Ok(Value::Null);
    }
    Ok(json!(playlist_link(
        camera,
        padded_clip_start(seconds_value(start_ms)),
        url_end_seconds,
    )))
}

/// `media.snapshot`: the stored picture's URL exactly when that file is there, else null.
fn snapshot_value(media_root: &Path, camera: &str, start_ms: i64, id: i64) -> Value {
    if review_picture::exists(media_root, camera, start_ms, id) {
        json!({"url": picture_url(id)})
    } else {
        Value::Null
    }
}

fn review_value(
    connection: &Connection,
    media_root: &Path,
    review: &Review,
    labels: &BTreeSet<String>,
    now_seconds: f64,
) -> rusqlite::Result<Map<String, Value>> {
    let clip = clip_value(
        connection,
        &review.camera,
        review.start_ms,
        review.end_ms,
        now_seconds,
    )?;
    let snapshot = snapshot_value(media_root, &review.camera, review.start_ms, review.id);
    Ok(Map::from_iter([
        ("camera".to_owned(), Value::from(review.camera.as_str())),
        (
            "end".to_owned(),
            review.end_ms.map_or(Value::Null, seconds_number),
        ),
        ("id".to_owned(), Value::from(review.id)),
        ("labels".to_owned(), json!(labels)),
        (
            "media".to_owned(),
            json!({"clip": clip, "snapshot": snapshot}),
        ),
        ("severity".to_owned(), Value::from(review.severity.as_str())),
        ("start".to_owned(), seconds_number(review.start_ms)),
    ]))
}

fn page_labels(
    connection: &Connection,
    reviews: &[Review],
) -> rusqlite::Result<BTreeMap<i64, BTreeSet<String>>> {
    let mut labels = BTreeMap::new();
    if reviews.is_empty() {
        return Ok(labels);
    }
    let ids: Vec<i64> = reviews.iter().map(|review| review.id).collect();
    let sql = format!(
        "{PAGE_LABELS_SQL_PREFIX}{}{PAGE_LABELS_SQL_SUFFIX}",
        placeholders(ids.len()),
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(ids.iter()), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, label) = row?;
        labels.entry(id).or_default().insert(label);
    }
    Ok(labels)
}

fn stored_json(column: usize, text: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(text).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(err.to_string())),
        )
    })
}

/// The list route's body: reviews overlapping the half-open `[after, before)` window,
/// ordered by `start` then `id` like the activity route orders its reviews; the
/// error is a read failure or a corrupt stored JSON column.
pub(crate) fn list_body(
    connection: &Connection,
    media_root: &Path,
    query: &EventsQuery,
    cameras: &[String],
    now_seconds: f64,
) -> rusqlite::Result<Vec<u8>> {
    let reviews = reviews_values(
        connection,
        media_root,
        cameras,
        query.after,
        query.before,
        Some(&query.severities),
        now_seconds,
    )?;
    Ok(body_with("reviews", &reviews))
}

fn reviews_values(
    connection: &Connection,
    media_root: &Path,
    cameras: &[String],
    after_seconds: f64,
    before_seconds: f64,
    severities: Option<&[String]>,
    now_seconds: f64,
) -> rusqlite::Result<Vec<Value>> {
    let severity_filter = severities.map_or_else(String::new, |severities| {
        format!(" AND severity IN ({})", placeholders(severities.len()))
    });
    let sql = format!(
        "SELECT id, camera, severity, start_ts, end_ts, last_activity_ts FROM reviews \
         WHERE camera IN ({}) AND start_ts < ? AND (end_ts IS NULL OR end_ts > ? \
         OR start_ts >= ?){severity_filter} ORDER BY start_ts, id",
        placeholders(cameras.len()),
    );
    let mut parameters: Vec<SqlValue> = cameras
        .iter()
        .map(|camera| SqlValue::Text(camera.clone()))
        .collect();
    parameters.extend([
        SqlValue::Integer(to_millis(before_seconds)),
        SqlValue::Integer(to_millis(after_seconds)),
        SqlValue::Integer(to_millis(after_seconds)),
    ]);
    if let Some(severities) = severities {
        parameters.extend(
            severities
                .iter()
                .map(|severity| SqlValue::Text(severity.clone())),
        );
    }

    let mut reviews = Vec::new();
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query(rusqlite::params_from_iter(parameters.iter()))?;
    while let Some(row) = rows.next()? {
        reviews.push(Review {
            id: row.get(0)?,
            camera: row.get(1)?,
            severity: row.get(2)?,
            start_ms: row.get(3)?,
            end_ms: row.get(4)?,
            last_activity_ms: row.get(5)?,
        });
    }
    drop(rows);
    let labels = page_labels(connection, &reviews)?;
    reviews
        .iter()
        .map(|review| {
            review_value(
                connection,
                media_root,
                review,
                labels.get(&review.id).unwrap_or(&EMPTY_LABELS),
                now_seconds,
            )
            .map(Value::Object)
        })
        .collect()
}

pub(crate) fn reviews_in_range(
    connection: &Connection,
    media_root: &Path,
    cameras: &[String],
    after_seconds: f64,
    before_seconds: f64,
    now_seconds: f64,
) -> rusqlite::Result<Vec<Value>> {
    reviews_values(
        connection,
        media_root,
        cameras,
        after_seconds,
        before_seconds,
        None,
        now_seconds,
    )
}

pub(crate) fn empty_list_body() -> Vec<u8> {
    body_with("reviews", &[])
}

fn body_with(key: &str, entries: &[Value]) -> Vec<u8> {
    json!({ key: entries }).to_string().into_bytes()
}

/// One review plus the events whose active span overlaps its half-open window, from the
/// times rather than a stored link; `None` is not-found, the error a read or corrupt-JSON failure.
pub(crate) fn detail_body(
    connection: &Connection,
    media_root: &Path,
    id: i64,
    cameras: &[String],
    now_seconds: f64,
) -> rusqlite::Result<Option<Vec<u8>>> {
    let row = connection.query_row(REVIEW_ROW_SQL, params![id], |row| {
        Ok(Review {
            id,
            camera: row.get(0)?,
            severity: row.get(1)?,
            start_ms: row.get(2)?,
            end_ms: row.get(3)?,
            last_activity_ms: row.get(4)?,
        })
    });
    let Some(review) = row.optional()? else {
        return Ok(None);
    };
    if !cameras.contains(&review.camera) {
        return Ok(None);
    }
    let review_end_ms = review.end_ms.unwrap_or(review.last_activity_ms);
    let mut events = Vec::new();
    let mut labels = BTreeSet::new();
    let mut statement = connection.prepare(REVIEW_EVENTS_SQL)?;
    let mut rows = statement.query(params![review.camera, review.start_ms, review_end_ms])?;
    while let Some(row) = rows.next()? {
        let label: String = row.get(0)?;
        let box_json: String = row.get(1)?;
        let zones_json: String = row.get(2)?;
        let first_motion: Option<i64> = row.get(3)?;
        events.push(json!({
            "label": label,
            "box": stored_json(1, &box_json)?,
            "zones": stored_json(2, &zones_json)?,
            "first_motion": first_motion.map_or(Value::Null, seconds_number),
        }));
        labels.insert(label.clone());
    }
    let mut review = review_value(connection, media_root, &review, &labels, now_seconds)?;
    review.insert("events".to_owned(), Value::Array(events));
    Ok(Some(Value::Object(review).to_string().into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picture_id_segment_reads_the_id_before_the_suffix() {
        assert_eq!(
            picture_id_segment("/corvette/api/v1/events/42/picture.jpg"),
            Some("42")
        );
    }

    #[test]
    fn picture_id_segment_refuses_every_other_shape() {
        for path in [
            "/corvette/api/v1/events/picture.jpg",
            "/corvette/api/v1/events//picture.jpg",
            "/corvette/api/v1/events/42",
            "/corvette/api/v1/events/42/picture",
            "/corvette/api/v1/events/4/2/picture.jpg",
            "/corvette/api/v1/events/42/picture.jpg/",
            "/corvette/api/v1/cameras/42/picture.jpg",
        ] {
            assert_eq!(picture_id_segment(path), None, "{path}");
        }
    }

    #[test]
    fn the_built_picture_url_parses_back_to_its_id() {
        assert_eq!(picture_url(7), "/corvette/api/v1/events/7/picture.jpg");
        assert_eq!(picture_id_segment(&picture_url(7)), Some("7"));
    }
}
