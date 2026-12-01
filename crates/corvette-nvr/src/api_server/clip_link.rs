//! Query parsing and the index reads behind `GET /corvette/api/v1/clip-link`.

use crate::api_server::activity::{check_range, parse_parameters, parse_timestamp};
use crate::api_server::events::CLIP_EXISTS_SQL;
use crate::api_server::range_still::{checked_height, piece_covers, still_address};
use crate::api_server::recordings::to_millis;
use crate::api_server::still::DEFAULT_HEIGHT;
use rusqlite::params;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClipLinkQuery {
    pub(crate) camera: String,
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) height: u32,
}

impl ClipLinkQuery {
    pub(crate) fn parse(query: &str) -> Result<Self, String> {
        let params = parse_parameters(query, &["camera", "start", "end", "height"])?;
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
        let height = params
            .get("height")
            .map_or(Ok(DEFAULT_HEIGHT), |value| checked_height(value))?;
        Ok(Self {
            camera: camera.to_owned(),
            start,
            end,
            height,
        })
    }
}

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

/// The range-still address over `[start, end)`, `None` when no piece covers its midpoint.
pub(crate) fn midpoint_still(
    connection: &rusqlite::Connection,
    camera: &str,
    start: f64,
    end: f64,
    height: u32,
) -> rusqlite::Result<Option<String>> {
    let midpoint_ms = to_millis(f64::midpoint(start, end));
    let covered = piece_covers(connection, camera, midpoint_ms)?;
    Ok(covered.then(|| still_address(camera, start, end, height)))
}
