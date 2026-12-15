//! Saved videos: copies of recording ranges held outside every retention window,
//! their catalog, and the routes that write and read them.

use crate::api_server::activity::{self, parse_parameters};
use crate::api_server::config::ConfigSource;
use crate::api_server::download;
use crate::api_server::playlist::{self, Answer, Plan, PlanError, RangeAnswer};
use crate::api_server::saved::catalog::{Catalog, Entry, NewSave, through_io};
use crate::api_server::{
    Clock, FileRange, Request, Response, ResponseStream, bad_request, config_unavailable,
    error_response, log_event, no_footage, not_found, recording_unavailable,
};
use corvette_api::{SavedList, SavedUsage, SavedVideo};
use corvette_media_bridge::disk_free::total_bytes;
use std::borrow::Cow;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

pub(crate) mod catalog;

/// The share of the volume the saved list may use, before the `[saved]` keys say otherwise.
pub(crate) const SHARE_MAX_PERCENT: u64 = 30;
pub(crate) const SHARE_WARN_PERCENT: u64 = 20;
const MAX_SAVE_SECONDS: u32 = 14_400;
const MAX_TITLE_CHARS: usize = 120;
const MAX_NOTE_CHARS: usize = 500;
const FULL_MESSAGE: &str =
    "the saved list is using its share of the disk; an admin needs to delete some";
// playlist.rs keeps its own private copy of this constant; this module holds its own.
const MEDIA_TYPE_MP4: &str = "video/mp4";

#[derive(Debug)]
pub(crate) enum SavedTarget<'a> {
    Collection,
    Entry {
        id: &'a str,
        file: Option<SavedFile>,
    },
}

#[derive(Debug)]
pub(crate) enum SavedFile {
    Inline { part: u64 },
    Attachment { part: u64 },
}

impl SavedFile {
    const fn part(&self) -> u64 {
        match self {
            Self::Inline { part } | Self::Attachment { part } => *part,
        }
    }
}

/// Splits an address under `saved` into its collection-or-entry shape, or `None`
/// when the path is not one of the saved routes.
#[must_use]
pub(crate) fn route_parts(path: &str) -> Option<SavedTarget<'_>> {
    let rest = path.strip_prefix(&format!("{}saved", crate::api_server::API_PREFIX))?;
    if rest.is_empty() {
        return Some(SavedTarget::Collection);
    }
    let rest = rest.strip_prefix('/')?;
    let (id, file) = match rest.split_once('/') {
        Some((id, file)) => (id, file),
        None => (rest, ""),
    };
    if id.is_empty() || file.contains('/') {
        return None;
    }
    if file.is_empty() {
        return Some(SavedTarget::Entry { id, file: None });
    }
    let file = match file {
        "video.mp4" => SavedFile::Inline { part: 1 },
        "download.mp4" => SavedFile::Attachment { part: 1 },
        name => part_file(name)?,
    };
    Some(SavedTarget::Entry {
        id,
        file: Some(file),
    })
}

fn part_file(name: &str) -> Option<SavedFile> {
    let digits = name.strip_prefix("part-")?;
    if let Some(number) = digits.strip_suffix(".download.mp4") {
        return parse_part(number).map(|part| SavedFile::Attachment { part });
    }
    digits
        .strip_suffix(".mp4")
        .and_then(parse_part)
        .map(|part| SavedFile::Inline { part })
}

fn parse_part(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse::<u64>().ok())
        .flatten()
}

/// The write methods the saved routes carry, so the request parser admits them the
/// way it admits the auth routes; GET needs no admission.
#[must_use]
pub(crate) fn method_served(method: &str, path: &str) -> bool {
    match route_parts(path) {
        Some(SavedTarget::Collection) => method == "POST",
        Some(SavedTarget::Entry { .. }) => matches!(method, "PUT" | "DELETE"),
        None => false,
    }
}

/// True when `saved_bytes + add_bytes` still fits strictly under `max_percent` of
/// `volume_bytes`: a save landing to or past the share is refused.
#[must_use]
pub(crate) fn share_check(
    saved_bytes: u64,
    add_bytes: u64,
    volume_bytes: u64,
    max_percent: u64,
) -> bool {
    let used = u128::from(saved_bytes)
        .saturating_add(u128::from(add_bytes))
        .saturating_mul(100);
    let share = u128::from(volume_bytes).saturating_mul(u128::from(max_percent));
    used < share
}

pub(crate) struct Store {
    dir: PathBuf,
    catalog: OnceLock<Option<Arc<Catalog>>>,
    max_percent: u64,
    warn_percent: u64,
}

impl Store {
    pub(crate) fn new(media_root: &Path, max_percent: u64, warn_percent: u64) -> Self {
        Self {
            dir: media_root.join("saved"),
            catalog: OnceLock::new(),
            max_percent,
            warn_percent,
        }
    }

    fn entry_dir(&self, id: i64) -> PathBuf {
        self.dir.join(id.to_string())
    }

    pub(crate) fn sweep_at_startup(&self) {
        let Some(catalog) = self.catalog() else {
            return;
        };
        match sweep(&catalog) {
            Ok(0) => {}
            Ok(removed) => log_event("saved", "startup-sweep", format!("{removed} removed")),
            Err(err) => log_event("saved", "startup-sweep-failed", err),
        }
    }

    fn catalog(&self) -> Option<Arc<Catalog>> {
        self.catalog
            .get_or_init(|| Catalog::open(&self.dir).ok().map(Arc::new))
            .clone()
    }
}

fn sweep(catalog: &Catalog) -> std::io::Result<usize> {
    let mut removed = 0_usize;
    for id in catalog.not_ready_ids().map_err(|err| through_io(&err))? {
        remove_dir_if_present(&catalog.dir.join(id.to_string()))?;
        removed += 1;
    }
    catalog.forget_not_ready().map_err(|err| through_io(&err))?;
    for entry in std::fs::read_dir(&catalog.dir)? {
        let entry = entry?;
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i64>().ok())
        else {
            continue;
        };
        if id > 0
            && entry.path().is_dir()
            && !catalog.has_row(id).map_err(|err| through_io(&err))?
        {
            remove_dir_if_present(&entry.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn remove_dir_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn handle(
    request: &Request,
    target: SavedTarget<'_>,
    user: &str,
    context: &crate::api_server::ConnectionContext,
) -> Response {
    let crate::api_server::ConnectionContext {
        config,
        index_path,
        media_root,
        clock,
        saved: store,
        ..
    } = context;
    match target {
        SavedTarget::Collection => match request.method.as_str() {
            "POST" => save(request, user, config, index_path, media_root, clock, store).await,
            _ => list(request, config, store).await,
        },
        SavedTarget::Entry { id, file } => entry(request, id, file, config, store).await,
    }
}

async fn entry(
    request: &Request,
    id: &str,
    file: Option<SavedFile>,
    config: &ConfigSource,
    store: &Store,
) -> Response {
    if let Err(reason) = parse_parameters(&request.query, &[]) {
        return bad_request(&reason);
    }
    let Ok(id) = id.parse::<i64>() else {
        return saved_not_found();
    };
    let Some(catalog) = store.catalog() else {
        return refused();
    };
    let entry = match catalog.ready_entry(id) {
        Ok(Some(entry)) => entry,
        Ok(None) => return saved_not_found(),
        Err(_) => return refused(),
    };
    let cameras = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    if !cameras.iter().any(|name| name == &entry.camera) {
        return saved_not_found();
    }
    match (file, request.method.as_str()) {
        (Some(file), "GET") => serve_file(request, &entry, &file, store),
        (None, "PUT") => put_entry(request, &catalog, &entry),
        (None, "DELETE") => delete_entry(request, &catalog, &entry, store),
        (Some(_), _) => saved_not_found(),
        (None, _) => not_found(),
    }
}

/// The whole part stays on disk: the open file and the chosen byte range ride along
/// in the response, and the response writer streams them in bounded chunks. A save
/// may run 4 hours (gigabytes), so a buffered body here would scale with the file.
fn serve_file(request: &Request, entry: &Entry, file: &SavedFile, store: &Store) -> Response {
    let part = file.part();
    if part == 0 || part > u64::try_from(entry.parts).unwrap_or(u64::MAX) {
        return saved_not_found();
    }
    let path = store.entry_dir(entry.id).join(format!("part-{part}.mp4"));
    let Ok(handle) = std::fs::File::open(&path) else {
        return saved_not_found();
    };
    let Ok(size) = handle.metadata() else {
        return saved_not_found();
    };
    let Ok(total) = usize::try_from(size.len()) else {
        return saved_not_found();
    };
    let mut response = match playlist::parse_range(request.range.as_deref(), total) {
        RangeAnswer::Whole => Response {
            status: Cow::Borrowed("200 OK"),
            body: Vec::new(),
            content_type: Cow::Borrowed(MEDIA_TYPE_MP4),
            cache_control: Cow::Borrowed("no-store"),
            extra: vec![(Cow::Borrowed("Accept-Ranges"), "bytes".to_owned())],
            stream: Some(ResponseStream::File(FileRange {
                file: handle,
                start: 0,
                length: size.len(),
            })),
        },
        RangeAnswer::Partial { start, end } => Response {
            status: Cow::Borrowed("206 Partial Content"),
            body: Vec::new(),
            content_type: Cow::Borrowed(MEDIA_TYPE_MP4),
            cache_control: Cow::Borrowed("no-store"),
            extra: vec![(
                Cow::Borrowed("Content-Range"),
                format!("bytes {start}-{end}/{total}"),
            )],
            stream: Some(ResponseStream::File(FileRange {
                file: handle,
                start: start as u64,
                length: (end - start + 1) as u64,
            })),
        },
        RangeAnswer::Unsatisfiable => {
            drop(handle);
            playlist::answer_response(Answer::Mp4Unsatisfiable { total }, &entry.camera)
        }
    };
    if matches!(file, SavedFile::Attachment { .. }) {
        response.extra.push((
            Cow::Borrowed("Content-Disposition"),
            format!(
                "attachment; filename=\"{}-{}-{}.mp4\"",
                entry.camera,
                entry.start_ms.div_euclid(1000),
                entry.end_ms.div_euclid(1000)
            ),
        ));
    }
    response
}

async fn list(request: &Request, config: &ConfigSource, store: &Store) -> Response {
    let Some(catalog) = store.catalog() else {
        return refused();
    };
    let cameras = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    let Ok(entries) = catalog.list_ready() else {
        return refused();
    };
    let videos = entries
        .into_iter()
        .filter(|entry| cameras.iter().any(|name| name == &entry.camera))
        .map(video_of)
        .collect();
    let Ok(saved_bytes) = catalog.sum_ready_bytes() else {
        return refused();
    };
    let usage = SavedUsage {
        saved_bytes: u64::try_from(saved_bytes).unwrap_or(0),
        volume_bytes: total_bytes(&store.dir).unwrap_or(0),
        max_percent: store.max_percent,
        warn_percent: store.warn_percent,
    };
    Response::json(
        "200 OK",
        serde_json::to_vec(&SavedList { videos, usage }).expect("saved list serializes"),
    )
}

async fn save(
    request: &Request,
    user: &str,
    config: &ConfigSource,
    index_path: &Path,
    media_root: &Path,
    clock: &Clock,
    store: &Store,
) -> Response {
    let save = match parse_body(&request.body) {
        Ok(save) => save,
        Err(reason) => return bad_request(&reason),
    };
    if !save.start.is_finite() || !save.end.is_finite() || save.start < 0.0 || save.end < 0.0 {
        return bad_request("`start` and `end` must be finite numbers of seconds, at least 0");
    }
    if let Err(reason) = activity::check_range("start", "end", save.start, save.end) {
        return bad_request(&reason);
    }
    if save.end - save.start > f64::from(MAX_SAVE_SECONDS) {
        return bad_request(&format!(
            "`end` is more than {MAX_SAVE_SECONDS} seconds after `start`"
        ));
    }
    let cameras = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    if !cameras.iter().any(|name| name == &save.camera) {
        return no_footage();
    }
    let start_ms = floor_millis(save.start);
    let end_ms = floor_millis(save.end);
    let plan = match plan_for_save(index_path, media_root, &save.camera, start_ms, end_ms).await {
        Ok(plan) => plan,
        Err(response) => return response,
    };
    let Some(catalog) = store.catalog() else {
        return refused();
    };
    let Ok(existing) = catalog.find_range(&save.camera, start_ms, end_ms) else {
        return refused();
    };
    if let Some(existing) = existing {
        return entry_response("200 OK", existing);
    }
    let saved_bytes = match catalog.sum_ready_bytes() {
        Ok(bytes) => u64::try_from(bytes).unwrap_or(u64::MAX),
        Err(_) => return refused(),
    };
    let add_bytes: u64 = plan
        .pieces
        .iter()
        .map(|piece| u64::try_from(piece.size_bytes).unwrap_or(u64::MAX))
        .sum();
    if !share_check(
        saved_bytes,
        add_bytes,
        total_bytes(&store.dir).unwrap_or(0),
        store.max_percent,
    ) {
        return error_response("409 Conflict", "saved_full", FULL_MESSAGE);
    }
    // No await may sit between next_id and begin: only begin's insert claims the id,
    // so a gap there lets a second save compute the same one.
    let Ok(id) = catalog.next_id() else {
        return refused();
    };
    let new = NewSave {
        camera: save.camera.clone(),
        start_ms,
        end_ms,
        event: save.event,
        title: save.title,
        note: save.note,
        saved_by: user.to_owned(),
        saved_at: clock(),
    };
    if catalog.begin(id, &new).is_err() {
        // A lost race against an equal range is that entry, not a refusal.
        return match catalog.find_range(&save.camera, start_ms, end_ms) {
            Ok(Some(existing)) => entry_response("200 OK", existing),
            _ => refused(),
        };
    }
    let duration_s = plan
        .pieces
        .iter()
        .fold(0_f64, |sum, piece| sum + piece.duration_s);
    let dir = store.dir.clone();
    let copy = tokio::task::spawn_blocking(move || copy_plan(&dir, id, &plan)).await;
    if let Ok(Ok(info)) = copy {
        if catalog
            .finish(id, duration_s, info.bytes, info.parts)
            .is_err()
        {
            return refused();
        }
        let Ok(Some(entry)) = catalog.ready_entry(id) else {
            return refused();
        };
        entry_response("201 Created", entry)
    } else {
        let dir_left = remove_dir_if_present(&store.entry_dir(id)).is_err();
        let row_left = catalog.forget(id).is_err();
        if dir_left || row_left {
            // A leftover is a not-ready row and its directory: the startup sweep removes it.
            log_event("saved", "cleanup-incomplete", format!("entry {id}"));
        }
        refused()
    }
}

async fn plan_for_save(
    index_path: &Path,
    media_root: &Path,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
) -> Result<Plan, Response> {
    let blocking_index = index_path.to_path_buf();
    let blocking_root = media_root.to_path_buf();
    let blocking_camera = camera.to_owned();
    let planned = tokio::task::spawn_blocking(move || {
        playlist::plan_blocking(
            &blocking_index,
            &blocking_root,
            &blocking_camera,
            start_ms,
            end_ms,
        )
    })
    .await;
    match planned {
        Ok(Ok(plan)) if !plan.pieces.is_empty() => Ok(plan),
        Ok(Ok(_)) => Err(no_footage()),
        Ok(Err(err)) => Err(playlist::answer_response(
            match err {
                PlanError::IndexUnreadable => Answer::IndexUnreadable,
                PlanError::TooManyPieces => Answer::NotFound,
                PlanError::PieceUnreadable { seq } => Answer::PieceUnreadable { seq },
                PlanError::PieceMalformed { seq } => Answer::PieceMalformed { seq },
            },
            camera,
        )),
        Err(_) => Err(recording_unavailable()),
    }
}

fn entry_response(status: &'static str, entry: Entry) -> Response {
    Response::json(
        status,
        serde_json::to_vec(&video_of(entry)).expect("saved entry serializes"),
    )
}

fn put_entry(request: &Request, catalog: &Catalog, entry: &Entry) -> Response {
    let value: serde_json::Value = match serde_json::from_slice(&request.body) {
        Ok(value) => value,
        Err(_) => return bad_request("the body is not JSON"),
    };
    let Some(object) = value.as_object() else {
        return bad_request("the body is not a JSON object");
    };
    for key in object.keys() {
        if !matches!(key.as_str(), "title" | "note") {
            return bad_request(&format!("unknown body key `{key}`"));
        }
    }
    let title = match text_field(object, "title", MAX_TITLE_CHARS) {
        Ok(title) => title,
        Err(reason) => return bad_request(&reason),
    };
    let note = match text_field(object, "note", MAX_NOTE_CHARS) {
        Ok(note) => note,
        Err(reason) => return bad_request(&reason),
    };
    if catalog
        .set_text(entry.id, title.as_deref(), note.as_deref())
        .is_err()
    {
        return refused();
    }
    match catalog.ready_entry(entry.id) {
        Ok(Some(updated)) => Response::json(
            "200 OK",
            serde_json::to_vec(&video_of(updated)).expect("saved entry serializes"),
        ),
        _ => refused(),
    }
}

fn delete_entry(request: &Request, catalog: &Catalog, entry: &Entry, store: &Store) -> Response {
    if request.remote_role != "admin" {
        return error_response(
            "403 Forbidden",
            "forbidden",
            "only an admin can delete a saved entry",
        );
    }
    if remove_dir_if_present(&store.entry_dir(entry.id)).is_err() {
        return apply_incomplete();
    }
    if catalog.forget(entry.id).is_err() {
        return apply_incomplete();
    }
    Response::json("204 No Content", Vec::new())
}

struct SaveBody {
    camera: String,
    start: f64,
    end: f64,
    title: Option<String>,
    note: Option<String>,
    event: Option<i64>,
}

fn parse_body(body: &[u8]) -> Result<SaveBody, String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "the body is not JSON".to_owned())?;
    let object = value
        .as_object()
        .ok_or_else(|| "the body is not a JSON object".to_owned())?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "camera" | "start" | "end" | "title" | "note" | "event"
        ) {
            return Err(format!("unknown body key `{key}`"));
        }
    }
    let camera = object
        .get("camera")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "`camera` must be text".to_owned())?;
    let camera = activity::percent_decode(camera)?;
    let start = number_field(object, "start")?;
    let end = number_field(object, "end")?;
    let title = text_field(object, "title", MAX_TITLE_CHARS)?;
    let note = text_field(object, "note", MAX_NOTE_CHARS)?;
    let event = match object.get("event") {
        Some(value) => Some(
            value
                .as_i64()
                .ok_or_else(|| "`event` must be a whole number".to_owned())?,
        ),
        None => None,
    };
    Ok(SaveBody {
        camera,
        start,
        end,
        title,
        note,
        event,
    })
}

fn number_field(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<f64, String> {
    object
        .get(key)
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("`{key}` must be a number of seconds"))
}

fn text_field(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    limit: usize,
) -> Result<Option<String>, String> {
    let Some(value) = object.get(key) else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| format!("`{key}` must be text"))?;
    if text.chars().count() > limit {
        return Err(format!("`{key}` is more than {limit} characters"));
    }
    Ok(Some(text.to_owned()))
}

/// The design's deduplication floor: seconds to whole milliseconds, never up.
fn floor_millis(seconds: f64) -> i64 {
    format!("{:.3}", seconds * 1000.0)
        .parse::<f64>()
        .ok()
        .map_or(i64::MAX, |millis| {
            format!("{}", millis.floor())
                .parse::<i64>()
                .unwrap_or(i64::MAX)
        })
}

/// Milliseconds back to the exact seconds number the entry body carries.
fn seconds(millis: i64) -> f64 {
    format!("{}.{:03}", millis.div_euclid(1000), millis.rem_euclid(1000))
        .parse::<f64>()
        .unwrap_or_default()
}

fn video_of(entry: Entry) -> SavedVideo {
    SavedVideo {
        id: entry.id,
        camera: entry.camera,
        start: seconds(entry.start_ms),
        end: seconds(entry.end_ms),
        duration: entry.duration_s,
        bytes: u64::try_from(entry.bytes).unwrap_or(0),
        parts: u64::try_from(entry.parts).unwrap_or(0),
        event: entry.event,
        title: entry.title,
        note: entry.note,
        saved_by: entry.saved_by,
        saved_at: entry.saved_at,
    }
}

struct CopyInfo {
    bytes: u64,
    parts: u64,
}

fn copy_plan(dir: &Path, id: i64, plan: &Plan) -> Result<CopyInfo, std::io::Error> {
    let entry_dir = dir.join(id.to_string());
    std::fs::create_dir_all(&entry_dir)?;
    let runs = download::run_bounds(plan);
    let mut bytes = 0_u64;
    for (index, (first, last)) in runs.iter().enumerate() {
        let part = index + 1;
        let temp = entry_dir.join(format!("part-{part}.mp4.tmp"));
        let landed = entry_dir.join(format!("part-{part}.mp4"));
        let written = write_part(plan, *first, *last, &temp)?;
        std::fs::rename(&temp, &landed)?;
        bytes = bytes.saturating_add(written);
    }
    Ok(CopyInfo {
        bytes,
        parts: runs.len() as u64,
    })
}

fn write_part(plan: &Plan, first: usize, last: usize, temp: &Path) -> Result<u64, std::io::Error> {
    let unreadable = || std::io::Error::other("a piece could not be read for the copy");
    let (head, tail) = download::stitch_run(plan, first, last).map_err(|_| unreadable())?;
    let mut file = std::fs::File::create(temp)?;
    let mut written = 0_u64;
    file.write_all(&head)?;
    written += head.len() as u64;
    for piece in &tail {
        let body =
            playlist::segment_body(&piece.path, piece.offset_ticks).map_err(|_| unreadable())?;
        file.write_all(&body)?;
        written += body.len() as u64;
    }
    file.sync_all()?;
    Ok(written)
}

fn refused() -> Response {
    log_event("saved", "write-refused", "");
    error_response(
        "507 Insufficient Storage",
        "no_space",
        "The filesystem refused to write the saved copy.",
    )
}

fn saved_not_found() -> Response {
    error_response("404 Not Found", "not_found", "No such saved video.")
}

fn apply_incomplete() -> Response {
    error_response(
        "500 Internal Server Error",
        "apply_incomplete",
        "The saved entry could not be fully removed.",
    )
}

#[cfg(test)]
mod tests {
    use super::{SHARE_MAX_PERCENT, route_parts, share_check};

    #[test]
    fn share_check_refuses_to_or_past_the_share_and_allows_one_byte_under() {
        assert!(share_check(29, 0, 100, SHARE_MAX_PERCENT));
        assert!(share_check(28, 1, 100, SHARE_MAX_PERCENT));
        assert!(!share_check(30, 0, 100, SHARE_MAX_PERCENT));
        assert!(!share_check(29, 1, 100, SHARE_MAX_PERCENT));
        assert!(!share_check(30, 1, 100, SHARE_MAX_PERCENT));
        assert!(!share_check(0, 0, 0, SHARE_MAX_PERCENT));
        assert!(!share_check(
            u64::MAX,
            u64::MAX,
            u64::MAX,
            SHARE_MAX_PERCENT
        ));
    }

    #[test]
    fn route_parts_splits_every_saved_address() {
        assert!(matches!(
            route_parts("/corvette/api/v1/saved"),
            Some(super::SavedTarget::Collection)
        ));
        assert!(route_parts("/corvette/api/v1/savedx").is_none());
        assert!(route_parts("/corvette/api/v1/saved/7").is_some());
        let entry = route_parts("/corvette/api/v1/saved/7/part-2.download.mp4");
        match entry {
            Some(super::SavedTarget::Entry {
                id,
                file: Some(super::SavedFile::Attachment { part }),
            }) => assert_eq!((id, part), ("7", 2)),
            other => panic!("unexpected {other:?}"),
        }
        assert!(route_parts("/corvette/api/v1/saved/7/other.mp4").is_none());
    }
}
