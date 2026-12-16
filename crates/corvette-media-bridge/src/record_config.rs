//! The recording view of the camera TOML: which cameras record, at what piece
//! length, retention and storage root. Other programs own the rest of the file.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table};

pub const CAMERA_TOML_PATH_ENV_VAR: &str = "CORVETTE_CAMERA_TOML";

const DEFAULT_PIECE_SECONDS: u32 = 4;
const DEFAULT_MOTION_RETENTION_DAYS: u32 = 7;
const DEFAULT_DETECTION_RETENTION_DAYS: u32 = 30;
const DEFAULT_ALERT_RETENTION_DAYS: u32 = 30;
const MAX_PIECE_SECONDS: u32 = 60;
/// The longest a piece can run: the recorder closes at the first keyframe at or after the cut, so twice the 60-second `record.piece_seconds` parse ceiling bounds every storable piece.
pub const MAX_PIECE_SPAN_MS: u32 = MAX_PIECE_SECONDS * 2_000;
const MAX_RETENTION_DAYS: u32 = 3650;
const RETIRED_RETENTION_KEYS: [&str; 3] = [
    "record.retention_days",
    "record.event_retention_days",
    "scrub.retention_days",
];
const RETIRED_RETENTION_RULE: &str = "replaced by record.motion_retention_days, record.detection_retention_days and record.alert_retention_days";
const RETIRED_PACING_RULE: &str = "replaced by activity pacing: the picture rate follows detection activity and no key configures it";
const DEFAULT_SAVED_MAX_PERCENT: u32 = 30;
const DEFAULT_SAVED_WARN_PERCENT: u32 = 20;
const MIN_SAVED_PERCENT: u32 = 1;
const MAX_SAVED_PERCENT: u32 = 90;
const DEFAULT_PRE_ROLL_SECONDS: u32 = 5;
const MAX_PRE_ROLL_SECONDS: u32 = 60;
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
    pub saved: Saved,
    pub warnings: Vec<String>,
}

/// The saved-video disk shares: the cap and the warning level, both percent of the block volume.
#[derive(Debug, Clone, Copy)]
pub struct Saved {
    pub max_percent: u32,
    pub warn_percent: u32,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            max_percent: DEFAULT_SAVED_MAX_PERCENT,
            warn_percent: DEFAULT_SAVED_WARN_PERCENT,
        }
    }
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
    pub motion_retention_days: u32,
    pub detection_retention_days: u32,
    pub alert_retention_days: u32,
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
            alert_ms: (self.alert_seconds as i64).saturating_mul(1_000),
            detection_ms: (self.detection_seconds as i64).saturating_mul(1_000),
        }
    }
}

/// The camera's scrub picture settings.
#[derive(Debug, Clone)]
pub struct Scrub {
    pub enabled: bool,
}

impl Default for Scrub {
    fn default() -> Self {
        Self { enabled: true }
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
    pub index_dir: Option<PathBuf>,
    pub retention_enforce: bool,
    pub staging_path: Option<PathBuf>,
    pub staging_max_mb: u32,
}

impl Storage {
    #[must_use]
    pub fn index_db_path(&self) -> Option<PathBuf> {
        let dir = self.index_dir.as_ref().or(self.block_path.as_ref())?;
        Some(dir.join("index.sqlite"))
    }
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
            let line = before.matches('\n').count().saturating_add(1);
            let column = start
                .saturating_sub(
                    before
                        .rfind('\n')
                        .map_or(0, |index| index.saturating_add(1)),
                )
                .saturating_add(1);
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

    let storage = storage_at(root)?;
    let saved = saved_at(root)?;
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
        saved,
        warnings,
    })
}

fn storage_at(root: &Table) -> Result<Storage, RecordConfigError> {
    Ok(Storage {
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
        index_dir: match lookup(root, "storage.index.dir", "file")? {
            None => None,
            Some(item) => Some(PathBuf::from(
                item.as_str()
                    .filter(|path| Path::new(path).is_absolute())
                    .ok_or_else(|| {
                        field(
                            "file",
                            "storage.index.dir",
                            "expected a non-empty absolute path",
                        )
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
    })
}

/// The `[saved]` shares: each key an integer in 1 to 90, and the warning below the cap.
fn saved_at(root: &Table) -> Result<Saved, RecordConfigError> {
    let saved = Saved {
        max_percent: saved_percent_at(root, "saved.max_disk_percent", DEFAULT_SAVED_MAX_PERCENT)?,
        warn_percent: saved_percent_at(
            root,
            "saved.warn_disk_percent",
            DEFAULT_SAVED_WARN_PERCENT,
        )?,
    };
    if saved.warn_percent >= saved.max_percent {
        return Err(field(
            "file",
            "saved.warn_disk_percent",
            "expected an integer below saved.max_disk_percent",
        ));
    }
    Ok(saved)
}

fn saved_percent_at(root: &Table, path: &str, default: u32) -> Result<u32, RecordConfigError> {
    int_at(root, path, "file")?.map_or(Ok(default), |value| {
        u32::try_from(value)
            .ok()
            .filter(|percent| (MIN_SAVED_PERCENT..=MAX_SAVED_PERCENT).contains(percent))
            .ok_or_else(|| field("file", path, "expected an integer in 1 to 90"))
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
    for key in RETIRED_RETENTION_KEYS {
        if lookup(table, key, &name)?.is_some() {
            return Err(field(&name, key, RETIRED_RETENTION_RULE));
        }
    }
    let motion_retention_days = days_at(
        table,
        "record.motion_retention_days",
        DEFAULT_MOTION_RETENTION_DAYS,
        &name,
    )?;
    let detection_retention_days = days_at(
        table,
        "record.detection_retention_days",
        DEFAULT_DETECTION_RETENTION_DAYS,
        &name,
    )?;
    let alert_retention_days = days_at(
        table,
        "record.alert_retention_days",
        DEFAULT_ALERT_RETENTION_DAYS,
        &name,
    )?;
    let gating = gating_at(table, &name)?;
    let scrub = scrub_at(table, &name)?;
    let (decode, render_node) = decode_at(table, &name)?;
    let review = review_at(table, &name)?;
    Ok(CameraRecord {
        name,
        enabled,
        record_enabled,
        piece_seconds,
        motion_retention_days,
        detection_retention_days,
        alert_retention_days,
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

fn days_at(
    table: &Table,
    path: &str,
    default: u32,
    camera: &str,
) -> Result<u32, RecordConfigError> {
    int_at(table, path, camera)?.map_or(Ok(default), |value| {
        u32::try_from(value)
            .ok()
            .filter(|days| *days <= MAX_RETENTION_DAYS)
            .ok_or_else(|| field(camera, path, "expected an integer in 0 to 3650"))
    })
}

fn scrub_at(table: &Table, name: &str) -> Result<Scrub, RecordConfigError> {
    if lookup(table, "scrub.pictures_per_second", name)?.is_some() {
        return Err(field(
            name,
            "scrub.pictures_per_second",
            RETIRED_PACING_RULE,
        ));
    }
    let defaults = Scrub::default();
    let enabled = bool_at(table, "scrub.enabled", defaults.enabled, name)?;
    Ok(Scrub { enabled })
}

fn lookup<'a>(
    root: &'a Table,
    path: &str,
    camera: &str,
) -> Result<Option<&'a Item>, RecordConfigError> {
    let Some((first, rest)) = path.split_once('.') else {
        return Ok(root.get(path));
    };
    let Some(mut item) = root.get(first) else {
        return Ok(None);
    };
    for segment in rest.split('.') {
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
