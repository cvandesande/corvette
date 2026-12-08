//! The recording view of the camera TOML: which cameras record, at what piece
//! length, retention and storage root. Other programs own the rest of the file.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table};

pub const CAMERA_TOML_PATH_ENV_VAR: &str = "CORVETTE_CAMERA_TOML";

const DEFAULT_PIECE_SECONDS: u32 = 4;
const DEFAULT_RETENTION_DAYS: u32 = 7;
const DEFAULT_EVENT_RETENTION_DAYS: u32 = 30;
const MAX_PIECE_SECONDS: u32 = 60;
/// The longest a piece can run: the recorder closes at the first keyframe at or after the cut, so twice the 60-second `record.piece_seconds` parse ceiling bounds every storable piece.
pub const MAX_PIECE_SPAN_MS: u32 = MAX_PIECE_SECONDS * 2_000;
const MAX_RETENTION_DAYS: u32 = 3650;
const DEFAULT_PRE_ROLL_SECONDS: u32 = 5;
const MAX_PRE_ROLL_SECONDS: u32 = 60;
const DEFAULT_SCRUB_PICTURES_PER_SECOND: u32 = 5;
const MAX_SCRUB_PICTURES_PER_SECOND: u32 = 30;
const DEFAULT_RENDER_NODE: &str = "/dev/dri/renderD128";
const MIN_STAGING_MAX_MB: u32 = 16;
const MAX_STAGING_MAX_MB: u32 = 65536;
const DEFAULT_STAGING_MAX_MB: u32 = 640;
pub const DEFAULT_ALERT_LABELS: [&str; 2] = ["person", "car"];
const DEFAULT_ALERT_SECONDS: u32 = 40;
const DEFAULT_DETECTION_SECONDS: u32 = 30;
const DEFAULT_STATIONARY_SECONDS: u32 = 60;
const MAX_REVIEW_SECONDS: u32 = 3600;

fn default_alert_labels() -> Vec<String> {
    DEFAULT_ALERT_LABELS
        .iter()
        .map(|label| (*label).to_owned())
        .collect()
}

#[derive(Debug, Clone)]
pub struct RecordConfig {
    pub cameras: Vec<CameraRecord>,
    pub storage: Storage,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Streams {
    pub main: bool,
    pub sub: bool,
}

#[derive(Debug, Clone)]
pub struct CameraRecord {
    pub name: String,
    pub enabled: bool,
    pub record_enabled: bool,
    pub piece_seconds: u32,
    pub retention_days: u32,
    pub event_retention_days: u32,
    pub gating: Gating,
    pub scrub: Scrub,
    pub decode: Decode,
    pub render_node: String,
    pub streams: Streams,
    pub review: Review,
}

/// Which decoder the camera's `decode` key names; detection and the picture pass both ride this one choice, so no feature carries a decode default of its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Decode {
    #[default]
    Cpu,
    Vaapi,
}

/// What the gating decisions use: whether to gate at all, what a gate keeps, and for how long.
#[derive(Debug, Clone)]
pub struct Gating {
    pub mode: RecordMode,
    pub keep: RecordKeep,
    pub keep_motion: bool,
    pub pre_roll_seconds: u32,
    pub when_detection_down: WhenDetectionDown,
    pub gate_enforce: bool,
}

/// What a camera writes: every piece to disk, or only pieces around events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordMode {
    #[default]
    All,
    Events,
}

/// Which review rows decide that footage is kept: alerts and detections, or alerts only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordKeep {
    #[default]
    Detections,
    Alerts,
}

/// What staged footage does while detection is down: wait, or drop without proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WhenDetectionDown {
    #[default]
    Keep,
    Drop,
}

/// One camera's review config: its event and alert labels and its review cutoffs.
#[derive(Debug, Clone)]
pub struct Review {
    pub alert_labels: Vec<String>,
    pub detection_labels: Option<Vec<String>>,
    pub alert_seconds: u32,
    pub detection_seconds: u32,
    pub stationary_seconds: u32,
}

impl Default for Review {
    fn default() -> Self {
        Self {
            alert_labels: default_alert_labels(),
            detection_labels: None,
            alert_seconds: DEFAULT_ALERT_SECONDS,
            detection_seconds: DEFAULT_DETECTION_SECONDS,
            stationary_seconds: DEFAULT_STATIONARY_SECONDS,
        }
    }
}

impl Review {
    /// The camera's review cutoffs in milliseconds, the form the review state machine reads.
    #[must_use]
    pub const fn cutoffs_ms(&self) -> crate::reviews::ReviewCutoffs {
        crate::reviews::ReviewCutoffs {
            alert_ms: self.alert_seconds as i64 * 1_000,
            detection_ms: self.detection_seconds as i64 * 1_000,
        }
    }
}

/// The camera's scrub picture settings; the parser defaults retention to the camera's own record retention.
#[derive(Debug, Clone)]
pub struct Scrub {
    pub enabled: bool,
    pub retention_days: u32,
    pub pictures_per_second: u32,
}

impl Default for Scrub {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: DEFAULT_RETENTION_DAYS,
            pictures_per_second: DEFAULT_SCRUB_PICTURES_PER_SECOND,
        }
    }
}

impl CameraRecord {
    #[must_use]
    pub const fn records(&self) -> bool {
        self.enabled && self.record_enabled && self.streams.main
    }
}

#[derive(Debug, Clone)]
pub struct Storage {
    pub block_path: Option<PathBuf>,
    pub retention_enforce: bool,
    pub staging_path: Option<PathBuf>,
    pub staging_max_mb: u32,
}

#[derive(Debug)]
pub enum RecordConfigError {
    Read {
        path: String,
        source: std::io::Error,
    },
    EnvValue(&'static str),
    Syntax {
        line: usize,
        column: usize,
    },
    Field {
        camera: String,
        key: String,
        rule: String,
    },
}

fn field(camera: &str, key: &str, rule: &str) -> RecordConfigError {
    RecordConfigError::Field {
        camera: camera.to_owned(),
        key: key.to_owned(),
        rule: rule.to_owned(),
    }
}

impl std::fmt::Display for RecordConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "reading camera TOML {path}: {source}"),
            Self::EnvValue(name) => write!(f, "environment variable {name} is not valid unicode"),
            Self::Syntax { line, column } => {
                write!(
                    f,
                    "camera TOML is not valid TOML at line {line} column {column}"
                )
            }
            Self::Field { camera, key, rule } => {
                write!(f, "camera TOML {camera}: {key}: {rule}")
            }
        }
    }
}

impl std::error::Error for RecordConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::EnvValue(_) | Self::Syntax { .. } | Self::Field { .. } => None,
        }
    }
}

/// # Errors
/// See [`load_from_path`].
pub fn load_from_env() -> Result<Option<RecordConfig>, RecordConfigError> {
    match std::env::var(CAMERA_TOML_PATH_ENV_VAR) {
        Ok(path) => load_from_path(path).map(Some),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(RecordConfigError::EnvValue(CAMERA_TOML_PATH_ENV_VAR))
        }
    }
}

/// # Errors
/// See [`parse`], plus [`RecordConfigError::Read`] when the file cannot be read.
pub fn load_from_path(path: impl AsRef<Path>) -> Result<RecordConfig, RecordConfigError> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path).map_err(|source| RecordConfigError::Read {
        path: path.display().to_string(),
        source,
    })?;
    parse(&text)
}

/// # Errors
/// [`RecordConfigError`] naming the first rule violation; a syntax failure names line and column.
pub fn parse(text: &str) -> Result<RecordConfig, RecordConfigError> {
    let doc = match text.parse::<DocumentMut>() {
        Ok(doc) => doc,
        Err(error) => {
            let start = error
                .span()
                .filter(|span| text.get(span.start..).is_some())
                .map_or(0, |span| span.start);
            let before = text.get(..start).unwrap_or_default();
            let line = before.matches('\n').count() + 1;
            let column = start - before.rfind('\n').map_or(0, |index| index + 1) + 1;
            return Err(RecordConfigError::Syntax { line, column });
        }
    };
    let root = doc.as_table();

    let mut cameras = Vec::new();
    let mut warnings = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(item) = root.get("cameras") {
        let tables = item
            .as_array_of_tables()
            .ok_or_else(|| field("file", "cameras", "expected an array of camera tables"))?;
        for (index, table) in tables.iter().enumerate() {
            let record = camera_from(table, index, &mut seen)?;
            if record.enabled && record.record_enabled && !record.streams.main {
                warnings.push(format!(
                    "camera {} has no main stream; recording stays off",
                    record.name
                ));
            }
            cameras.push(record);
        }
    }

    let storage = Storage {
        block_path: match lookup(root, "storage.block.path", "file")? {
            None => None,
            Some(item) => Some(PathBuf::from(
                item.as_str()
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| {
                        field("file", "storage.block.path", "expected a non-empty string")
                    })?,
            )),
        },
        retention_enforce: bool_at(root, "storage.retention_enforce", false, "file")?,
        staging_path: match lookup(root, "storage.staging.path", "file")? {
            None => None,
            Some(item) => Some(PathBuf::from(
                item.as_str()
                    .filter(|path| Path::new(path).is_absolute())
                    .ok_or_else(|| {
                        field(
                            "file",
                            "storage.staging.path",
                            "expected a non-empty absolute path",
                        )
                    })?,
            )),
        },
        staging_max_mb: match int_at(root, "storage.staging.max_mb", "file")? {
            None => DEFAULT_STAGING_MAX_MB,
            Some(value) => u32::try_from(value)
                .ok()
                .filter(|mb| (MIN_STAGING_MAX_MB..=MAX_STAGING_MAX_MB).contains(mb))
                .ok_or_else(|| {
                    field(
                        "file",
                        "storage.staging.max_mb",
                        "expected an integer in 16 to 65536",
                    )
                })?,
        },
    };
    if cameras.iter().any(CameraRecord::records) && storage.block_path.is_none() {
        return Err(field(
            "file",
            "storage.block.path",
            "required when a camera records",
        ));
    }
    if storage.staging_path.is_none()
        && let Some(events) = cameras
            .iter()
            .find(|camera| camera.gating.mode == RecordMode::Events)
    {
        return Err(field(
            &events.name,
            "record.mode",
            "events requires storage.staging.path",
        ));
    }
    Ok(RecordConfig {
        cameras,
        storage,
        warnings,
    })
}

fn camera_from(
    table: &Table,
    index: usize,
    seen: &mut HashSet<String>,
) -> Result<CameraRecord, RecordConfigError> {
    let name_key = format!("cameras[{index}].name");
    let raw_name = match lookup(table, "name", "file")? {
        None => return Err(field("file", &name_key, "expected a required string name")),
        Some(item) => item
            .as_str()
            .ok_or_else(|| field("file", &name_key, "expected a string name"))?,
    };
    if raw_name.is_empty()
        || !raw_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(field(
            "file",
            &name_key,
            "expected a non-empty name of ASCII letters, digits, '_' and '-'",
        ));
    }
    let name = raw_name.to_owned();
    if !seen.insert(name.clone()) {
        return Err(field(&name, "name", "declared more than once"));
    }
    let enabled = bool_at(table, "enabled", true, &name)?;
    let record_enabled = bool_at(table, "record.enabled", true, &name)?;
    let piece_seconds = match int_at(table, "record.piece_seconds", &name)? {
        None => DEFAULT_PIECE_SECONDS,
        Some(value) => u32::try_from(value)
            .ok()
            .filter(|seconds| *seconds >= 1 && *seconds <= MAX_PIECE_SECONDS)
            .ok_or_else(|| {
                field(
                    &name,
                    "record.piece_seconds",
                    "expected an integer in 1 to 60",
                )
            })?,
    };
    let retention_days = match int_at(table, "record.retention_days", &name)? {
        None => DEFAULT_RETENTION_DAYS,
        Some(value) => u32::try_from(value)
            .ok()
            .filter(|days| *days <= MAX_RETENTION_DAYS)
            .ok_or_else(|| {
                field(
                    &name,
                    "record.retention_days",
                    "expected an integer in 0 to 3650",
                )
            })?,
    };
    let event_retention_days = match int_at(table, "record.event_retention_days", &name)? {
        None => DEFAULT_EVENT_RETENTION_DAYS,
        Some(value) => u32::try_from(value)
            .ok()
            .filter(|days| *days <= MAX_RETENTION_DAYS)
            .ok_or_else(|| {
                field(
                    &name,
                    "record.event_retention_days",
                    "expected an integer in 0 to 3650",
                )
            })?,
    };
    let gating = gating_at(table, &name)?;
    let scrub = scrub_at(table, &name, retention_days)?;
    let (decode, render_node) = decode_at(table, &name)?;
    let review = review_at(table, &name)?;
    Ok(CameraRecord {
        name,
        enabled,
        record_enabled,
        piece_seconds,
        retention_days,
        event_retention_days,
        gating,
        scrub,
        decode,
        render_node,
        streams: Streams {
            main: has_stream(table, "main"),
            sub: has_stream(table, "sub"),
        },
        review,
    })
}

/// Parses one camera's `review` keys; an absent key takes its default.
fn review_at(table: &Table, name: &str) -> Result<Review, RecordConfigError> {
    Ok(Review {
        alert_labels: string_array_at(table, "review.alert_labels", name)?
            .unwrap_or_else(default_alert_labels),
        detection_labels: string_array_at(table, "review.detection_labels", name)?,
        alert_seconds: review_seconds_at(
            table,
            "review.alert_seconds",
            DEFAULT_ALERT_SECONDS,
            name,
        )?,
        detection_seconds: review_seconds_at(
            table,
            "review.detection_seconds",
            DEFAULT_DETECTION_SECONDS,
            name,
        )?,
        stationary_seconds: review_seconds_at(
            table,
            "review.stationary_seconds",
            DEFAULT_STATIONARY_SECONDS,
            name,
        )?,
    })
}

fn review_seconds_at(
    table: &Table,
    path: &str,
    default: u32,
    camera: &str,
) -> Result<u32, RecordConfigError> {
    int_at(table, path, camera)?.map_or(Ok(default), |value| {
        u32::try_from(value)
            .ok()
            .filter(|seconds| (1..=MAX_REVIEW_SECONDS).contains(seconds))
            .ok_or_else(|| field(camera, path, "expected an integer in 1 to 3600"))
    })
}

fn decode_at(table: &Table, name: &str) -> Result<(Decode, String), RecordConfigError> {
    let decode = match choice_at(table, "decode", name, &["cpu", "vaapi"])? {
        None => Decode::default(),
        Some("vaapi") => Decode::Vaapi,
        Some(_) => Decode::Cpu,
    };
    let render_node = match lookup(table, "render_node", name)? {
        None => DEFAULT_RENDER_NODE.to_owned(),
        Some(item) => item
            .as_str()
            .filter(|node| !node.is_empty())
            .ok_or_else(|| field(name, "render_node", "expected a non-empty path"))?
            .to_owned(),
    };
    Ok((decode, render_node))
}

/// Parses one camera's `record` gating keys; an absent key takes its default.
fn gating_at(table: &Table, name: &str) -> Result<Gating, RecordConfigError> {
    let mode = match choice_at(table, "record.mode", name, &["all", "events"])? {
        None => RecordMode::default(),
        Some("events") => RecordMode::Events,
        Some(_) => RecordMode::All,
    };
    let keep = match choice_at(table, "record.keep", name, &["detections", "alerts"])? {
        None => RecordKeep::default(),
        Some("alerts") => RecordKeep::Alerts,
        Some(_) => RecordKeep::Detections,
    };
    let keep_motion = bool_at(table, "record.keep_motion", false, name)?;
    let pre_roll_seconds = match int_at(table, "record.pre_roll_seconds", name)? {
        None => DEFAULT_PRE_ROLL_SECONDS,
        Some(value) => u32::try_from(value)
            .ok()
            .filter(|seconds| *seconds <= MAX_PRE_ROLL_SECONDS)
            .ok_or_else(|| {
                field(
                    name,
                    "record.pre_roll_seconds",
                    "expected an integer in 0 to 60",
                )
            })?,
    };
    let when_detection_down =
        match choice_at(table, "record.when_detection_down", name, &["keep", "drop"])? {
            None => WhenDetectionDown::default(),
            Some("drop") => WhenDetectionDown::Drop,
            Some(_) => WhenDetectionDown::Keep,
        };
    let gate_enforce = bool_at(table, "record.gate_enforce", false, name)?;
    Ok(Gating {
        mode,
        keep,
        keep_motion,
        pre_roll_seconds,
        when_detection_down,
        gate_enforce,
    })
}

fn scrub_at(table: &Table, name: &str, retention_default: u32) -> Result<Scrub, RecordConfigError> {
    let defaults = Scrub::default();
    let enabled = bool_at(table, "scrub.enabled", defaults.enabled, name)?;
    let retention_days = match int_at(table, "scrub.retention_days", name)? {
        None => retention_default,
        Some(value) => u32::try_from(value)
            .ok()
            .filter(|days| *days <= MAX_RETENTION_DAYS)
            .ok_or_else(|| {
                field(
                    name,
                    "scrub.retention_days",
                    "expected an integer in 0 to 3650",
                )
            })?,
    };
    let pictures_per_second = match int_at(table, "scrub.pictures_per_second", name)? {
        None => defaults.pictures_per_second,
        Some(value) => u32::try_from(value)
            .ok()
            .filter(|rate| *rate >= 1 && *rate <= MAX_SCRUB_PICTURES_PER_SECOND)
            .ok_or_else(|| {
                field(
                    name,
                    "scrub.pictures_per_second",
                    "expected an integer in 1 to 30",
                )
            })?,
    };
    Ok(Scrub {
        enabled,
        retention_days,
        pictures_per_second,
    })
}

fn lookup<'a>(
    root: &'a Table,
    path: &str,
    camera: &str,
) -> Result<Option<&'a Item>, RecordConfigError> {
    let mut segments = path.split('.');
    let Some(first) = segments.next() else {
        unreachable!("a lookup path names at least one key")
    };
    let Some(mut item) = root.get(first) else {
        return Ok(None);
    };
    for segment in segments {
        let table = item
            .as_table_like()
            .ok_or_else(|| field(camera, path, "expected a table"))?;
        let Some(next) = table.get(segment) else {
            return Ok(None);
        };
        item = next;
    }
    Ok(Some(item))
}

fn bool_at(
    table: &Table,
    path: &str,
    default: bool,
    camera: &str,
) -> Result<bool, RecordConfigError> {
    lookup(table, path, camera)?.map_or(Ok(default), |item| {
        item.as_bool()
            .ok_or_else(|| field(camera, path, "expected a boolean"))
    })
}

fn int_at(table: &Table, path: &str, camera: &str) -> Result<Option<i64>, RecordConfigError> {
    match lookup(table, path, camera)? {
        None => Ok(None),
        Some(item) => {
            Ok(Some(item.as_integer().ok_or_else(|| {
                field(camera, path, "expected an integer")
            })?))
        }
    }
}

fn string_array_at(
    table: &Table,
    path: &str,
    camera: &str,
) -> Result<Option<Vec<String>>, RecordConfigError> {
    let Some(item) = lookup(table, path, camera)? else {
        return Ok(None);
    };
    let array = item
        .as_array()
        .ok_or_else(|| field(camera, path, "expected an array of strings"))?;
    let mut values = Vec::with_capacity(array.len());
    for value in array {
        let value = value
            .as_str()
            .ok_or_else(|| field(camera, path, "expected an array of strings"))?;
        if value.is_empty() {
            return Err(field(camera, path, "expected non-empty strings"));
        }
        values.push(value.to_owned());
    }
    Ok(Some(values))
}

/// Reads one optional string key that must be one of `allowed`.
fn choice_at<'a>(
    table: &'a Table,
    path: &str,
    camera: &str,
    allowed: &[&str],
) -> Result<Option<&'a str>, RecordConfigError> {
    let Some(item) = lookup(table, path, camera)? else {
        return Ok(None);
    };
    let text = item
        .as_str()
        .ok_or_else(|| field(camera, path, "expected a string"))?;
    if !allowed.contains(&text) {
        let options = allowed
            .iter()
            .map(|option| format!("\"{option}\""))
            .collect::<Vec<_>>()
            .join(" or ");
        let rule = format!("expected {options}");
        return Err(field(camera, path, &rule));
    }
    Ok(Some(text))
}

fn has_stream(camera: &Table, stream: &str) -> bool {
    camera
        .get("source")
        .and_then(Item::as_table_like)
        .is_some_and(|source| source.contains_key(stream))
}
