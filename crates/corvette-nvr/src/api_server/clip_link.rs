//! Query parsing and the reads behind `GET /corvette/api/v1/clip-link`.

use crate::api_server::activity::{
    check_range, parse_parameters, parse_timestamp, percent_encode_segment,
};
use crate::api_server::events::CLIP_EXISTS_SQL;
use crate::api_server::recordings::to_millis;
use crate::strip_store;
use rusqlite::{OptionalExtension, params};
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClipLinkQuery {
    pub(crate) camera: String,
    pub(crate) start: f64,
    pub(crate) end: f64,
}

impl ClipLinkQuery {
    pub(crate) fn parse(query: &str) -> Result<Self, String> {
        let params = parse_parameters(query, &["camera", "start", "end"])?;
        let camera = params
            .get("camera")
            .map(String::as_str)
            .ok_or_else(|| "missing query parameter `camera`".to_owned())?;
        if camera.is_empty() {
            return Err("`camera` must name one camera".to_owned());
        }
        let start = params
            .get("start")
            .map(String::as_str)
            .ok_or_else(|| "missing query parameter `start`".to_owned())
            .and_then(|value| parse_timestamp("start", value))?;
        let end = params
            .get("end")
            .map(String::as_str)
            .ok_or_else(|| "missing query parameter `end`".to_owned())
            .and_then(|value| parse_timestamp("end", value))?;
        check_range("start", "end", start, end)?;
        Ok(Self {
            camera: camera.to_owned(),
            start,
            end,
        })
    }
}

const WINDOW_LOOKBACK_MS: i64 = 1_000;
const WINDOW_READ_SPAN_MS: i64 = 120_000;

/// Whether stored pieces overlap `[start, end)`; the query binds `end` to the first placeholder.
pub(crate) fn has_recorded_footage(
    connection: &rusqlite::Connection,
    camera: &str,
    start: f64,
    end: f64,
) -> rusqlite::Result<bool> {
    connection.query_row(
        CLIP_EXISTS_SQL,
        params![camera, to_millis(end), to_millis(start)],
        |row| row.get(0),
    )
}

fn motion_in_range(
    connection: &rusqlite::Connection,
    camera: &str,
    start: f64,
    end: f64,
) -> rusqlite::Result<bool> {
    connection
        .query_row(
            "SELECT 1 FROM motion WHERE camera = ?1 AND second >= ?2 AND second < ?3 LIMIT 1",
            params![camera, start, end],
            |_| Ok(true),
        )
        .optional()
        .map(|row| row.is_some())
}

/// The window picture's address; an unreadable store answers like an empty window, so the link plays.
pub(crate) fn window_still(
    connection: &rusqlite::Connection,
    store_root: &Path,
    camera: &str,
    start: f64,
    end: f64,
) -> rusqlite::Result<Option<String>> {
    let lookback = if motion_in_range(connection, camera, start, end)? {
        WINDOW_LOOKBACK_MS
    } else {
        0
    };
    let window = strip_store::read_range(
        store_root,
        camera,
        to_millis(start).saturating_sub(lookback),
        to_millis(end).min(to_millis(start).saturating_add(WINDOW_READ_SPAN_MS)),
    );
    Ok(window.ok().and_then(|records| {
        records
            .get(records.len().saturating_sub(1) / 2)
            .map(|record| picture_address(camera, record.wall_ms))
    }))
}

fn picture_address(camera: &str, wall_ms: i64) -> String {
    format!(
        "/corvette/api/v1/pictures/{}/{}",
        percent_encode_segment(camera),
        wall_ms
    )
}
