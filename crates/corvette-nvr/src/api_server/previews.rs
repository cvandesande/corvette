//! Query parsing, the Frigate `previews` read and the file answers of the scrub-preview routes.

use crate::api_server::activity::{
    MAX_RANGE_SECONDS, parse_parameters, parse_timestamp, percent_decode, percent_encode_segment,
};
use crate::api_server::config::ConfigSource;
use crate::api_server::{
    API_PREFIX, Request, Response, bad_request, config_unavailable, database_unavailable,
    error_response, log_event, playlist,
};
use corvette_api::{PreviewEntry, PreviewList};
use rusqlite::{Connection, params};
use std::path::Path;

/// The backing's overlap rule — start in range, end in range, or spanning — as two comparisons.
const PREVIEWS_SQL: &str = "SELECT camera, path, start_time, end_time FROM previews \
     WHERE camera = ?1 AND start_time <= ?2 AND end_time >= ?3 ORDER BY start_time";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PreviewsQuery {
    pub(crate) camera: String,
    pub(crate) start: f64,
    pub(crate) end: f64,
}

impl PreviewsQuery {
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
        if end < start {
            return Err("`end` must not be earlier than `start`".to_owned());
        }
        if end - start > MAX_RANGE_SECONDS {
            return Err(format!(
                "`end` is more than {MAX_RANGE_SECONDS} seconds after `start`"
            ));
        }
        Ok(Self {
            camera: camera.to_owned(),
            start,
            end,
        })
    }
}

pub(crate) fn read_previews(
    connection: &Connection,
    camera: &str,
    start: f64,
    end: f64,
) -> rusqlite::Result<Vec<PreviewEntry>> {
    let mut statement = connection.prepare(PREVIEWS_SQL)?;
    let rows = statement.query_map(params![camera, end, start], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
            row.get::<_, f64>(3)?,
        ))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (camera, path, start_time, end_time) = row?;
        let Some(name) = preview_file_name(&camera, &path) else {
            continue;
        };
        entries.push(PreviewEntry {
            url: format!(
                "{}previews/{}/{}",
                API_PREFIX,
                percent_encode_segment(&camera),
                name
            ),
            camera,
            start: start_time,
            end: end_time,
        });
    }
    Ok(entries)
}

/// The last path component when the stored path ends `/previews/<camera>/<name>`.
fn preview_file_name<'a>(camera: &str, path: &'a str) -> Option<&'a str> {
    let name = path.rsplit('/').next()?;
    if !plain_preview_name(name) {
        return None;
    }
    path.strip_suffix(name)?
        .ends_with(&format!("/previews/{camera}/"))
        .then_some(name)
}

/// `^[0-9]+(\.[0-9]+)?-[0-9]+(\.[0-9]+)?\.mp4$`, written out.
fn plain_preview_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".mp4") else {
        return false;
    };
    let Some((first, second)) = stem.split_once('-') else {
        return false;
    };
    plain_seconds(first) && plain_seconds(second)
}

fn plain_seconds(text: &str) -> bool {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    let digits = |run: &str| !run.is_empty() && run.bytes().all(|byte| byte.is_ascii_digit());
    digits(whole) && fraction.is_none_or(digits)
}

/// Splits a preview-file address into raw segments; the name is matched as written.
pub(crate) fn preview_parts(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix(&format!("{API_PREFIX}previews/"))?;
    let (camera, name) = rest.split_once('/')?;
    if camera.is_empty() || camera.contains('/') || !plain_preview_name(name) {
        return None;
    }
    Some((camera, name))
}

fn is_plain_camera_name(camera: &str) -> bool {
    !camera.is_empty()
        && !camera.contains('/')
        && !camera.contains("..")
        && !camera.starts_with('.')
}

enum PreviewRead {
    Missing,
    Unreadable,
}

/// The stored preview file's bytes; canonicalising confines the answer to the media root.
fn read_preview_file(media_root: &Path, camera: &str, name: &str) -> Result<Vec<u8>, PreviewRead> {
    let root = media_root.join("clips").join("previews");
    let Ok(target) = root.join(camera).join(name).canonicalize() else {
        return Err(PreviewRead::Missing);
    };
    let Ok(base) = root.canonicalize() else {
        return Err(PreviewRead::Missing);
    };
    if !target.starts_with(base) {
        return Err(PreviewRead::Missing);
    }
    std::fs::read(&target).map_err(|_| PreviewRead::Unreadable)
}

pub(crate) async fn list(request: &Request, config: &ConfigSource, db_path: &Path) -> Response {
    let query = match PreviewsQuery::parse(&request.query) {
        Ok(query) => query,
        Err(reason) => return bad_request(&reason),
    };
    let allowed = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    if !allowed.contains(&query.camera) {
        return empty_list();
    }
    let db_path = db_path.to_path_buf();
    let camera = query.camera;
    let (start, end) = (query.start, query.end);
    let read = tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<PreviewEntry>> {
        let connection = crate::api_server::database::open_read_only(&db_path)?;
        read_previews(&connection, &camera, start, end)
    })
    .await;
    let entries = match read {
        Ok(Ok(entries)) => entries,
        Ok(Err(err)) => {
            log_event("previews", "list-read-error", err);
            return database_unavailable();
        }
        Err(err) => {
            log_event("previews", "list-task-error", err);
            return database_unavailable();
        }
    };
    Response::json("200 OK", list_body(&entries))
}

pub(crate) async fn bytes(
    request: &Request,
    config: &ConfigSource,
    media_root: &Path,
    camera: &str,
    name: &str,
) -> Response {
    let camera = match percent_decode(camera) {
        Ok(camera) => camera,
        Err(reason) => return bad_request(&reason),
    };
    let allowed = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    if !is_plain_camera_name(&camera) || !allowed.contains(&camera) {
        return preview_not_found();
    }
    let media_root = media_root.to_path_buf();
    let read_camera = camera.clone();
    let read_name = name.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        read_preview_file(&media_root, &read_camera, &read_name)
    })
    .await;
    let served = match read {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(PreviewRead::Missing)) => return preview_not_found(),
        Ok(Err(PreviewRead::Unreadable)) => {
            log_event(
                "previews",
                "file-unreadable",
                format!("camera={camera} name={name}"),
            );
            return preview_unavailable();
        }
        Err(err) => {
            log_event("previews", "file-task-error", err);
            return preview_unavailable();
        }
    };
    let total = served.len();
    let answer = match playlist::parse_range(request.range.as_deref(), total) {
        playlist::RangeAnswer::Whole => playlist::Answer::Mp4(served),
        playlist::RangeAnswer::Partial { start, end } => playlist::Answer::Mp4Partial {
            content_range: format!("bytes {start}-{end}/{total}"),
            body: served[start..=end].to_vec(),
        },
        playlist::RangeAnswer::Unsatisfiable => playlist::Answer::Mp4Unsatisfiable { total },
    };
    playlist::answer_response(answer, &camera)
}

fn list_body(entries: &[PreviewEntry]) -> Vec<u8> {
    let list = PreviewList {
        previews: entries.to_vec(),
    };
    serde_json::to_vec(&list).expect("preview list serializes")
}

fn empty_list() -> Response {
    Response::json("200 OK", list_body(&[]))
}

fn preview_not_found() -> Response {
    error_response("404 Not Found", "not_found", "No such preview.")
}

fn preview_unavailable() -> Response {
    error_response(
        "503 Service Unavailable",
        "preview_unavailable",
        "The preview file could not be read.",
    )
}
