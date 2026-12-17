//! Detection configuration file: TOML on disk, a `serde_json::Value` as the validated in-memory form.

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use corvette_log::{Component, Level};
use serde_json::{Map, Value};

use crate::api_server::activity::percent_decode;
use crate::detect::ffmpeg::{DEFAULT_RENDER_NODE, Decode};
use crate::detect::replay_segment::Area;

pub const MIN_EDGE: u32 = 16;
pub const MAX_EDGE: u32 = 8192;
pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 60;
pub const MIN_DEADLINE_MS: u32 = 1;
pub const MAX_DEADLINE_MS: u32 = 600_000;
pub const MIN_PAD_PIXELS: u32 = 0;
pub const MAX_PAD_PIXELS: u32 = 200;
pub const DEFAULT_PAD_PIXELS: u32 = 16;
pub const DEFAULT_CONFIRM_THRESHOLD: f64 = 0.7;
pub const CONFIRM_MIN_EXCLUSIVE: f64 = 0.0;
pub const CONFIRM_MAX: f64 = 1.0;
pub const MIN_CAMERAS: usize = 1;
pub const MIN_POLYGON_POINTS: usize = 3;
pub const POINT_COORDINATES: usize = 2;
pub const MIN_POLYGON_COORD: f64 = 0.0;
pub const MAX_POLYGON_COORD: f64 = 1.0;

pub const CONFIG_KEYS: &[&str] = &[
    "worker_socket",
    "labels",
    "deadline_ms",
    "access",
    "media",
    "mqtt",
    "web",
    "cameras",
];
pub const REQUIRED_CONFIG_KEYS: &[&str] = &["worker_socket", "labels", "deadline_ms", "cameras"];
pub const ACCESS_KEYS: &[&str] = &["roles"];
pub const REQUIRED_ACCESS_KEYS: &[&str] = &["roles"];
pub const MEDIA_KEYS: &[&str] = &["rtsp_bind", "fmp4_ws_bind", "hls_bind"];
pub const MQTT_KEYS: &[&str] = &[
    "enabled",
    "host",
    "port",
    "prefix",
    "client_id",
    "username",
    "password",
    "secret_env",
    "secret_file",
    "commands",
    "discovery_prefix",
    "stats_interval",
    "event_qos",
    "max_snapshot_bytes",
    "still_interval_seconds",
    "tls",
];
pub const MQTT_TLS_KEYS: &[&str] = &["ca_file", "client_cert", "client_key"];
const WEB_KEYS: &[&str] = &["public_url"];
const PUBLIC_URL_RULE: &str = "expected an absolute http or https URL with a host, no path, query, fragment or trailing slash";
pub(super) const SOURCE_NEEDS_MAIN_OR_SUB_RULE: &str = "expected main or sub";
const LOG_LEVELS: [Level; 5] = [
    Level::Error,
    Level::Warn,
    Level::Info,
    Level::Debug,
    Level::Trace,
];
const LOG_COMPONENTS: [Component; 15] = [
    Component::Nvr,
    Component::Cameras,
    Component::Api,
    Component::Detect,
    Component::Worker,
    Component::Mqtt,
    Component::Rtsp,
    Component::Recorder,
    Component::Gate,
    Component::Staging,
    Component::Storage,
    Component::Scrub,
    Component::Index,
    Component::Events,
    Component::Serve,
];
pub const CAMERA_KEYS: &[&str] = &[
    "name",
    "display",
    "order",
    "width",
    "height",
    "fps",
    "enabled",
    "confirm_threshold",
    "area",
    "source",
    "review",
    "objects",
];
const RECORD_KEYS: &[&str] = &[
    "enabled",
    "mode",
    "keep",
    "keep_motion",
    "pre_roll_seconds",
    "motion_retention_days",
    "detection_retention_days",
    "alert_retention_days",
    "piece_seconds",
    "when_detection_down",
    "gate_enforce",
];
const SCRUB_KEYS: &[&str] = &["enabled"];
const RETIRED_RETENTION_RULE: &str = "replaced by record.motion_retention_days, record.detection_retention_days and record.alert_retention_days";
const RETIRED_PACING_RULE: &str = "replaced by activity pacing: the picture rate follows detection activity and no key configures it";
const REVIEW_KEYS: &[&str] = &[
    "alert_labels",
    "detection_labels",
    "alert_seconds",
    "detection_seconds",
    "stationary_seconds",
];
const OBJECTS_KEYS: &[&str] = &["track"];
const STORAGE_KEYS: &[&str] = &["staging", "block", "index", "retention_enforce"];
const SAVED_KEYS: &[&str] = &["max_disk_percent", "warn_disk_percent"];
const STAGING_KEYS: &[&str] = &["path", "max_mb"];
pub const REQUIRED_CAMERA_KEYS: &[&str] = &["name", "width", "height", "fps"];
pub const AREA_KEYS: &[&str] = &["name", "polygon", "pad_pixels"];
pub const REQUIRED_AREA_KEYS: &[&str] = &["name", "polygon"];
pub const SOURCE_KEYS: &[&str] = &["main", "sub"];
pub const STREAM_KEYS: &[&str] = &[
    "host",
    "port",
    "path",
    "username",
    "password",
    "secret_env",
    "secret_file",
    "url",
];
pub const REQUIRED_STREAM_KEYS: &[&str] = &["host"];
// A stream written as `url` carries these in the url itself, so a field key beside it is a contradiction.
const URL_EXCLUSIVE_KEYS: &[&str] = &["host", "port", "path", "username"];
const PERCENT_RULE: &str = "expected the user and password percent-encoded";
pub const RESERVED_STREAM_KEYS: &[&str] = &["tls_fingerprint", "tls_ca_file", "tls_verify"];
pub const CREDENTIAL_KEYS: &[&str] = &["password", "secret_env", "secret_file"];
pub const MIN_CAMERA_NAME: usize = 1;
pub const MAX_CAMERA_NAME: usize = 64;
const DEFAULT_TRACK: &str = "person";
const DEFAULT_ALERT_LABELS: [&str; 2] = ["person", "car"];
pub const MIN_STREAM_PORT: u32 = 1;
pub const MAX_STREAM_PORT: u32 = 65535;
pub const DEFAULT_STREAM_PORT: u32 = 554;
pub const DEFAULT_STREAM_PATH: &str = "/";
pub const MIN_MQTT_PORT: u32 = 1;
pub const MAX_MQTT_PORT: u32 = 65535;
pub const DEFAULT_MQTT_PORT: u32 = 1883;
pub const DEFAULT_MQTT_PREFIX: &str = "corvette";
pub const DEFAULT_MQTT_CLIENT_ID: &str = "corvette";
pub const DEFAULT_MQTT_DISCOVERY_PREFIX: &str = "homeassistant";
pub const MIN_MQTT_STATS_INTERVAL: u32 = 1;
pub const DEFAULT_MQTT_STATS_INTERVAL: u32 = 60;
pub const DEFAULT_MQTT_EVENT_QOS: u8 = 0;
pub const MIN_MQTT_MAX_SNAPSHOT_BYTES: u32 = 1024;
pub const MAX_MQTT_MAX_SNAPSHOT_BYTES: u32 = 16_777_216;
pub const DEFAULT_MQTT_MAX_SNAPSHOT_BYTES: u32 = 1_048_576;
// The still interval accepts `0` (off) or this range; the off value is a sentinel, not a bound.
pub const MIN_MQTT_STILL_INTERVAL_SECONDS: u32 = 2;
pub const MAX_MQTT_STILL_INTERVAL_SECONDS: u32 = 300;
pub const DEFAULT_MQTT_STILL_INTERVAL_SECONDS: u32 = 10;

#[derive(Clone, Debug)]
pub struct Config {
    pub worker_socket: PathBuf,
    pub labels: PathBuf,
    pub deadline: Duration,
    pub access: Option<AccessConfig>,
    pub media: Option<MediaConfig>,
    pub mqtt: Option<MqttConfig>,
    pub web: Option<WebConfig>,
    pub log: LogConfig,
    pub cameras: Vec<CameraConfig>,
}

/// The `[access]` table: the role-to-camera-name table, stored verbatim.
#[derive(Clone, Debug)]
pub struct AccessConfig {
    pub roles: Value,
}

/// The `[media]` table: the three process binds, each optional.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaConfig {
    pub rtsp_bind: Option<SocketAddr>,
    pub fmp4_ws_bind: Option<SocketAddr>,
    pub hls_bind: Option<SocketAddr>,
}

/// The `[mqtt]` table: broker address, login and the Home Assistant surface.
#[derive(Clone)]
pub struct MqttConfig {
    pub enabled: bool,
    pub host: Option<String>,
    pub port: u32,
    pub prefix: String,
    pub client_id: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub secret_env: Option<String>,
    pub secret_file: Option<String>,
    pub commands: bool,
    pub discovery_prefix: String,
    pub stats_interval: u32,
    pub event_qos: u8,
    pub max_snapshot_bytes: u32,
    pub still_interval_seconds: u32,
    pub tls: Option<MqttTls>,
}

impl MqttConfig {
    /// True when inbound commands are on and the connection carries no login.
    #[must_use]
    pub fn commands_without_login(&self) -> bool {
        self.commands && self.username.as_deref().is_none_or(str::is_empty)
    }
}

/// The `[mqtt.tls]` subtable: client TLS files, the certificate and key only as a pair.
#[derive(Clone, Debug)]
pub struct MqttTls {
    pub ca_file: Option<String>,
    pub client_cert: Option<String>,
    pub client_key: Option<String>,
}

// Hand-written so a debug line never carries the inline broker password.
impl fmt::Debug for MqttConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MqttConfig")
            .field("enabled", &self.enabled)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("prefix", &self.prefix)
            .field("client_id", &self.client_id)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("secret_env", &self.secret_env)
            .field("secret_file", &self.secret_file)
            .field("commands", &self.commands)
            .field("discovery_prefix", &self.discovery_prefix)
            .field("stats_interval", &self.stats_interval)
            .field("event_qos", &self.event_qos)
            .field("max_snapshot_bytes", &self.max_snapshot_bytes)
            .field("still_interval_seconds", &self.still_interval_seconds)
            .field("tls", &self.tls)
            .finish()
    }
}

/// The `[web]` table: the absolute site root the deployment answers on.
#[derive(Clone, Debug)]
pub struct WebConfig {
    pub public_url: String,
}

/// The `[log]` table: the default level and every component's effective level, resolved at load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogConfig {
    pub default_level: Level,
    pub levels: Vec<(Component, Level)>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            default_level: Level::Info,
            levels: LOG_COMPONENTS
                .map(|component| (component, Level::Info))
                .to_vec(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CameraConfig {
    pub name: String,
    pub display: String,
    pub order: i64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub decode: Decode,
    pub render_node: String,
    pub enabled: bool,
    pub confirm_threshold: f64,
    pub area: Option<Area>,
    pub source: Option<CameraSource>,
    pub track: Vec<String>,
    pub alert_labels: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CameraSource {
    pub main: Option<StreamSource>,
    pub sub: Option<StreamSource>,
}

#[derive(Clone)]
pub struct StreamSource {
    pub host: String,
    pub port: u32,
    pub path: String,
    pub username: String,
    pub password: Option<String>,
    pub secret_env: Option<String>,
    pub secret_file: Option<String>,
}

// Hand-written so a debug line never carries an inline password.
impl fmt::Debug for StreamSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamSource")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path", &self.path)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("secret_env", &self.secret_env)
            .field("secret_file", &self.secret_file)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    Field {
        path: String,
        rule: String,
    },
    Syntax {
        message: String,
        line: usize,
        column: usize,
    },
}

/// One rule violation: the loader's path, the rule's message, and what was found
/// together with what was allowed where a closed set or range applies.
#[derive(Clone, Debug)]
pub struct Violation {
    pub path: String,
    pub rule: String,
    pub found: Option<Value>,
    pub allowed: Option<Value>,
}

impl Violation {
    const fn new(path: String, rule: String) -> Self {
        Self {
            path,
            rule,
            found: None,
            allowed: None,
        }
    }
}

impl Config {
    /// Reads TOML text and validates it as a file: every `validate_all` rule plus the
    /// source rule — the file is the only place a stream is written.
    /// # Errors
    /// `ConfigError` if the text does not parse or any rule is violated.
    pub fn from_toml(text: &str) -> Result<Self, ConfigError> {
        let doc = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| syntax_error(text, &error))?;
        let value = convert_item(doc.as_item(), "")?;
        Self::validate_file_all(&value).map_err(first_error)
    }

    /// Validates a value from any source; every rule of the format lives here.
    /// # Errors
    /// `ConfigError` naming the path of the first rule violation.
    pub fn from_value(value: &Value) -> Result<Self, ConfigError> {
        Self::validate_all(value).map_err(first_error)
    }

    /// # Errors
    /// Every violation, or one naming a parse failure; this collects them all, where `from_toml` returns the first.
    pub fn validate_file_text(text: &str) -> Result<(), Vec<Violation>> {
        let doc = text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| vec![violation_of(syntax_error(text, &error))])?;
        let value = convert_item(doc.as_item(), "").map_err(|error| vec![violation_of(error)])?;
        Self::validate_file_all(&value)?;
        Ok(())
    }

    /// Like `validate_all` plus the file-only source rule: one violation naming each
    /// enabled camera that has no `source`.
    /// # Errors
    /// Every violation; `validate_all`'s order, then the source rule's per camera.
    pub fn validate_file_all(value: &Value) -> Result<Self, Vec<Violation>> {
        let config = Self::validate_all(value)?;
        let missing: Vec<Violation> = config
            .cameras
            .iter()
            .filter(|camera| camera.enabled && camera.source.is_none())
            .map(|camera| {
                Violation::new(
                    format!("camera {}: source", camera.name),
                    "missing".to_owned(),
                )
            })
            .collect();
        if missing.is_empty() {
            return Ok(config);
        }
        Err(missing)
    }

    /// Validates every rule in one pass and collects each violation in document order.
    /// # Errors
    /// Every violation found, in the loader's check order; never an empty list.
    pub fn validate_all(value: &Value) -> Result<Self, Vec<Violation>> {
        let mut out: Vec<Violation> = Vec::new();
        let Some(root) = object_at(value, "", &mut out) else {
            return Err(out);
        };
        let at = Locator {
            base: "",
            link: dotted,
        };
        reject_unknown(root, at, &file_config_keys(), &mut out);
        require_present(root, at, REQUIRED_CONFIG_KEYS, &mut out);
        if let Some(storage) = root.get("storage") {
            storage_at(storage, "storage", &mut out);
        }
        if let Some(saved) = root.get("saved") {
            named_table_at(saved, "saved", SAVED_KEYS, &mut out);
        }
        let worker_socket = text_at(root, at, "worker_socket", &mut out).map(PathBuf::from);
        let labels = text_at(root, at, "labels", &mut out).map(PathBuf::from);
        let deadline = integer_at(
            root,
            at,
            "deadline_ms",
            MIN_DEADLINE_MS,
            MAX_DEADLINE_MS,
            None,
            &mut out,
        )
        .map(|millis| Duration::from_millis(u64::from(millis)));
        let access = root.get("access").map_or(Some(None), |access| {
            Some(access_at(access, "access", &mut out))
        });
        let media = root
            .get("media")
            .map_or(Some(None), |media| Some(media_at(media, "media", &mut out)));
        let mqtt = root
            .get("mqtt")
            .map_or(Some(None), |mqtt| Some(mqtt_at(mqtt, "mqtt", &mut out)));
        let web = root
            .get("web")
            .map_or(Some(None), |web| Some(web_at(web, "web", &mut out)));
        let log = log_table(root, &mut out);
        let cameras = match root.get("cameras") {
            Some(Value::Array(list)) => {
                if list.len() < MIN_CAMERAS {
                    let rule = format!(
                        "expected at least {MIN_CAMERAS} camera, found {}",
                        list.len()
                    );
                    out.push(ranged(
                        "cameras".to_owned(),
                        rule,
                        count_value(list.len()),
                        at_least(count_value(MIN_CAMERAS)),
                    ));
                }
                Some(list)
            }
            Some(other) => {
                out.push(wrong_type_at("cameras".to_owned(), "an array", other));
                None
            }
            None => None,
        };
        let mut cameras_ok: Vec<CameraConfig> = Vec::new();
        if let Some(list) = cameras {
            let mut names: HashSet<String> = HashSet::new();
            for (index, camera) in list.iter().enumerate() {
                let base = indexed("", "cameras", index);
                if let Some(camera) = camera_at(camera, &base, &mut names, &mut out) {
                    cameras_ok.push(camera);
                }
            }
        }
        match (worker_socket, labels, deadline, access, media, mqtt, web) {
            (
                Some(worker_socket),
                Some(labels),
                Some(deadline),
                Some(access),
                Some(media),
                Some(mqtt),
                Some(web),
            ) if out.is_empty() => Ok(Self {
                worker_socket,
                labels,
                deadline,
                access,
                media,
                mqtt,
                web,
                log,
                cameras: cameras_ok,
            }),
            _ => Err(out),
        }
    }

    /// The deadline in whole milliseconds, saturating at the u64 limit.
    #[must_use]
    pub(crate) fn deadline_millis(&self) -> u64 {
        self.deadline
            .as_secs()
            .saturating_mul(1_000)
            .saturating_add(u64::from(self.deadline.subsec_millis()))
    }

    /// The detection view: union-only keys and stream sources stay out of served bodies.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut root = Map::new();
        root.insert(
            "worker_socket".to_owned(),
            Value::String(self.worker_socket.display().to_string()),
        );
        root.insert(
            "labels".to_owned(),
            Value::String(self.labels.display().to_string()),
        );
        root.insert(
            "deadline_ms".to_owned(),
            Value::from(self.deadline_millis()),
        );
        let cameras: Vec<Value> = self.cameras.iter().map(camera_to_value).collect();
        root.insert("cameras".to_owned(), Value::Array(cameras));
        Value::Object(root)
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Field { path, rule } => write!(f, "{path}: {rule}"),
            Self::Syntax {
                message,
                line,
                column,
            } => {
                write!(f, "toml line {line} column {column}: {message}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// Builds the syntax error for a parse failure, locating line and column in `text`.
#[must_use]
pub fn syntax_error(text: &str, error: &toml_edit::TomlError) -> ConfigError {
    let start = error
        .span()
        .filter(|span| text.get(span.start..).is_some())
        .map_or(0, |span| span.start);
    let before = text.get(..start).unwrap_or_default();
    let line = before.matches('\n').count().saturating_add(1);
    let line_start = before
        .rfind('\n')
        .map_or(0, |index| index.saturating_add(1));
    ConfigError::Syntax {
        message: error.message().to_owned(),
        line,
        column: start.saturating_sub(line_start).saturating_add(1),
    }
}

#[must_use]
pub(super) fn plain_value_refusal(found: &str) -> String {
    format!("expected a plain value, found {found}")
}

/// Converts a loaded TOML item into the loader's `serde_json` value form.
///
/// # Errors
/// `ConfigError::Field` if a datetime, a non-finite number, or an absent value appears.
pub fn convert_item(item: &toml_edit::Item, path: &str) -> Result<Value, ConfigError> {
    match item {
        toml_edit::Item::Table(table) => convert_entries(table.iter(), path),
        toml_edit::Item::ArrayOfTables(tables) => {
            let mut entries = Vec::with_capacity(tables.len());
            for (index, table) in tables.iter().enumerate() {
                let base = indexed(path, "", index);
                entries.push(convert_entries(table.iter(), &base)?);
            }
            Ok(Value::Array(entries))
        }
        toml_edit::Item::Value(value) => convert_value(value, path),
        toml_edit::Item::None => Err(field_error(path.to_owned(), "no value".to_owned())),
    }
}

fn convert_entries<'t>(
    entries: impl Iterator<Item = (&'t str, &'t toml_edit::Item)>,
    path: &str,
) -> Result<Value, ConfigError> {
    let mut object = Map::new();
    for (key, item) in entries {
        let entry_path = dotted(path, key);
        object.insert(key.to_owned(), convert_item(item, &entry_path)?);
    }
    Ok(Value::Object(object))
}

fn convert_value(value: &toml_edit::Value, path: &str) -> Result<Value, ConfigError> {
    match value {
        toml_edit::Value::String(text) => Ok(Value::String(text.value().to_owned())),
        toml_edit::Value::Integer(number) => Ok(Value::from(*number.value())),
        toml_edit::Value::Float(number) => serde_json::Number::from_f64(*number.value())
            .map(Value::Number)
            .ok_or_else(|| field_error(path.to_owned(), "not a finite number".to_owned())),
        toml_edit::Value::Boolean(flag) => Ok(Value::Bool(*flag.value())),
        toml_edit::Value::Array(array) => {
            let mut entries = Vec::with_capacity(array.len());
            for (index, entry) in array.iter().enumerate() {
                let entry_path = indexed(path, "", index);
                entries.push(convert_value(entry, &entry_path)?);
            }
            Ok(Value::Array(entries))
        }
        toml_edit::Value::InlineTable(table) => {
            let mut object = Map::new();
            for (key, entry) in table {
                let entry_path = dotted(path, key);
                object.insert(key.to_owned(), convert_value(entry, &entry_path)?);
            }
            Ok(Value::Object(object))
        }
        other @ toml_edit::Value::Datetime(_) => Err(field_error(
            path.to_owned(),
            plain_value_refusal(other.type_name()),
        )),
    }
}

fn camera_at(
    value: &Value,
    base: &str,
    names: &mut HashSet<String>,
    out: &mut Vec<Violation>,
) -> Option<CameraConfig> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, &file_camera_keys(), out);
    require_present(object, at, REQUIRED_CAMERA_KEYS, out);
    let mut name = text_at(object, at, "name", out).map(str::to_owned);
    if name.as_deref() == Some("") {
        out.push(Violation {
            found: Some(Value::String(String::new())),
            ..Violation::new(dotted(base, "name"), "empty".to_owned())
        });
        name = None;
    }
    // The name reaches every log line as the quoted unit name, URLs and secret file names,
    // so only a slug is accepted: typeable, link-safe, and never quote-forging.
    if let Some(found) = name.clone().filter(|name| !is_slug(name)) {
        out.push(Violation {
            found: Some(Value::String(found)),
            ..Violation::new(dotted(base, "name"), slug_rule())
        });
        name = None;
    }
    let display = match object.get("display") {
        None => name.clone(),
        Some(_) => text_at(object, at, "display", out).map(str::to_owned),
    };
    let order = object.get("order").map_or(Some(0), |value| {
        value.as_i64().or_else(|| {
            out.push(wrong_type_at(at.key("order"), "an integer", value));
            None
        })
    });
    let width = integer_at(object, at, "width", MIN_EDGE, MAX_EDGE, None, out);
    let height = integer_at(object, at, "height", MIN_EDGE, MAX_EDGE, None, out);
    let fps = integer_at(object, at, "fps", MIN_FPS, MAX_FPS, None, out);
    let enabled = object.get("enabled").map_or(Some(true), |flag| match flag {
        Value::Bool(flag) => Some(*flag),
        other => {
            out.push(wrong_type_at(dotted(base, "enabled"), "a boolean", other));
            None
        }
    });
    let confirm_threshold = confirm_at(object, base, out);
    let decode = decode_at(object, at, out);
    let render_node = render_node_at(object, at, out);
    let area = object.get("area").map_or(Some(None), |area| {
        Some(area_at(area, &dotted(base, "area"), out))
    });
    let source_label = name
        .as_ref()
        .map_or_else(|| base.to_owned(), |name| format!("camera {name}"));
    let source_base = format!("{source_label}: source");
    let source = object.get("source").map_or(Some(None), |source| {
        Some(source_at(source, &source_base, out))
    });
    let track = object.get("objects").map_or_else(
        || Some(vec![DEFAULT_TRACK.to_owned()]),
        |objects| objects_at(objects, &dotted(base, "objects"), out),
    );
    if let Some(record) = object.get("record") {
        named_table_at(record, &dotted(base, "record"), RECORD_KEYS, out);
    }
    if let Some(scrub) = object.get("scrub") {
        named_table_at(scrub, &dotted(base, "scrub"), SCRUB_KEYS, out);
    }
    let alert_labels = review_at(object.get("review"), &dotted(base, "review"), out);
    if let Some(name) = &name
        && !names.insert(name.clone())
    {
        out.push(Violation {
            found: Some(Value::String(name.clone())),
            ..Violation::new(
                dotted(base, "name"),
                format!("duplicate camera name \"{name}\""),
            )
        });
    }
    Some(CameraConfig {
        name: name?,
        display: display?,
        order: order?,
        width: width?,
        height: height?,
        fps: fps?,
        decode: decode?,
        render_node: render_node?,
        enabled: enabled?,
        confirm_threshold: confirm_threshold?,
        area: area?,
        source: source?,
        track: track?,
        alert_labels,
    })
}

fn is_slug(name: &str) -> bool {
    (MIN_CAMERA_NAME..=MAX_CAMERA_NAME).contains(&name.chars().count())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn slug_rule() -> String {
    format!(
        "expected a slug: lower-case letters, digits, - and _, first a letter or digit, {MIN_CAMERA_NAME} to {MAX_CAMERA_NAME} characters"
    )
}

/// Parses one camera's `objects` table: the `track` list of class names to follow,
/// each a slug, no duplicates; an absent table means the default.
fn objects_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<Vec<String>> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, OBJECTS_KEYS, out);
    require_present(object, at, OBJECTS_KEYS, out);
    let found = object.get("track")?;
    let path = dotted(base, "track");
    let Value::Array(entries) = found else {
        out.push(wrong_type_at(path, "an array", found));
        return None;
    };
    if entries.is_empty() {
        out.push(ranged(
            path,
            format!(
                "expected at least {} class name, found {}",
                1,
                entries.len()
            ),
            count_value(0),
            at_least(count_value(1)),
        ));
        return None;
    }
    let mut listed: HashSet<String> = HashSet::new();
    let mut track: Vec<String> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = indexed(&path, "", index);
        let Some(text) = entry.as_str() else {
            out.push(wrong_type_at(entry_path, "a string", entry));
            continue;
        };
        if !is_slug(text) {
            out.push(Violation {
                found: Some(entry.clone()),
                ..Violation::new(entry_path, slug_rule())
            });
            continue;
        }
        if !listed.insert(text.to_owned()) {
            out.push(Violation {
                found: Some(entry.clone()),
                ..Violation::new(entry_path, format!("duplicate track name \"{text}\""))
            });
            continue;
        }
        track.push(text.to_owned());
    }
    (track.len() == entries.len()).then_some(track)
}

fn default_alert_labels() -> Vec<String> {
    DEFAULT_ALERT_LABELS
        .iter()
        .map(|label| (*label).to_owned())
        .collect()
}

/// Parses one camera's `review` table, keeping the unknown-key refusal, and returns its `alert_labels`: an array of non-empty strings, the default when the key or table is absent.
fn review_at(review: Option<&Value>, base: &str, out: &mut Vec<Violation>) -> Vec<String> {
    let Some(value) = review else {
        return default_alert_labels();
    };
    let Some(object) = object_at(value, base, out) else {
        return default_alert_labels();
    };
    reject_unknown(object, Locator { base, link: dotted }, REVIEW_KEYS, out);
    let Some(found) = object.get("alert_labels") else {
        return default_alert_labels();
    };
    let path = dotted(base, "alert_labels");
    let Value::Array(entries) = found else {
        out.push(wrong_type_at(path, "an array", found));
        return default_alert_labels();
    };
    let mut labels: Vec<String> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = indexed(&path, "", index);
        let Some(text) = entry.as_str() else {
            out.push(wrong_type_at(entry_path, "a string", entry));
            continue;
        };
        if text.is_empty() {
            out.push(Violation {
                found: Some(entry.clone()),
                ..Violation::new(entry_path, "empty".to_owned())
            });
            continue;
        }
        labels.push(text.to_owned());
    }
    labels
}

fn access_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<AccessConfig> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, ACCESS_KEYS, out);
    require_present(object, at, REQUIRED_ACCESS_KEYS, out);
    let roles = object.get("roles")?;
    let roles_path = dotted(base, "roles");
    let roles_object = object_at(roles, &roles_path, out)?;
    for (role, cameras) in roles_object {
        let name_list = cameras
            .as_array()
            .is_some_and(|list| list.iter().all(Value::is_string));
        if !name_list {
            out.push(Violation::new(
                dotted(&roles_path, role),
                "expected an array of camera names".to_owned(),
            ));
        }
    }
    Some(AccessConfig {
        roles: roles.clone(),
    })
}

fn media_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<MediaConfig> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, MEDIA_KEYS, out);
    let rtsp_bind = bind_at(object, at, "rtsp_bind", out);
    let fmp4_ws_bind = bind_at(object, at, "fmp4_ws_bind", out);
    let hls_bind = bind_at(object, at, "hls_bind", out);
    Some(MediaConfig {
        rtsp_bind,
        fmp4_ws_bind,
        hls_bind,
    })
}

fn bind_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    key: &str,
    out: &mut Vec<Violation>,
) -> Option<SocketAddr> {
    let found = object.get(key)?;
    let Some(text) = found.as_str() else {
        out.push(wrong_type_at(at.key(key), "a socket address string", found));
        return None;
    };
    text.parse::<SocketAddr>().ok().or_else(|| {
        out.push(Violation::new(
            at.key(key),
            "expected a socket address such as 0.0.0.0:8554".to_owned(),
        ));
        None
    })
}

fn mqtt_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<MqttConfig> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, MQTT_KEYS, out);
    let enabled = flag_at(object, at, "enabled", false, out);
    let commands = flag_at(object, at, "commands", false, out);
    let host = mqtt_host_at(object, at, enabled, out);
    let port = integer_at(
        object,
        at,
        "port",
        MIN_MQTT_PORT,
        MAX_MQTT_PORT,
        Some(DEFAULT_MQTT_PORT),
        out,
    );
    let prefix = prefix_at(object, at, "prefix", DEFAULT_MQTT_PREFIX, out);
    let discovery_prefix = prefix_at(
        object,
        at,
        "discovery_prefix",
        DEFAULT_MQTT_DISCOVERY_PREFIX,
        out,
    );
    let client_id = match object.get("client_id") {
        None => Some(DEFAULT_MQTT_CLIENT_ID.to_owned()),
        Some(_) => text_at(object, at, "client_id", out).map(str::to_owned),
    };
    let username = text_at(object, at, "username", out).map(str::to_owned);
    let (password, secret_env, secret_file) =
        mqtt_credentials_at(object, at, base, username.as_deref(), out);
    let stats_interval = integer_at(
        object,
        at,
        "stats_interval",
        MIN_MQTT_STATS_INTERVAL,
        u32::MAX,
        Some(DEFAULT_MQTT_STATS_INTERVAL),
        out,
    );
    let event_qos = object
        .get("event_qos")
        .map_or(Some(DEFAULT_MQTT_EVENT_QOS), |found| {
            let Some(raw) = found.as_i64() else {
                out.push(wrong_type_at(at.key("event_qos"), "an integer", found));
                return None;
            };
            if let Ok(qos @ (0 | 1)) = u8::try_from(raw) {
                return Some(qos);
            }
            let allowed = Value::Array(vec![Value::from(0), Value::from(1)]);
            out.push(ranged(
                at.key("event_qos"),
                format!("expected 0 or 1, found {raw}"),
                found.clone(),
                allowed,
            ));
            None
        });
    let max_snapshot_bytes = integer_at(
        object,
        at,
        "max_snapshot_bytes",
        MIN_MQTT_MAX_SNAPSHOT_BYTES,
        MAX_MQTT_MAX_SNAPSHOT_BYTES,
        Some(DEFAULT_MQTT_MAX_SNAPSHOT_BYTES),
        out,
    );
    let still_interval_seconds = mqtt_still_interval_at(object, at, out);
    let tls = object.get("tls").map_or(Some(None), |tls| {
        Some(mqtt_tls_at(tls, &dotted(base, "tls"), out))
    });
    Some(MqttConfig {
        enabled: enabled?,
        host,
        port: port?,
        prefix: prefix?,
        client_id: client_id?,
        username,
        password,
        secret_env,
        secret_file,
        commands: commands?,
        discovery_prefix: discovery_prefix?,
        stats_interval: stats_interval?,
        event_qos: event_qos?,
        max_snapshot_bytes: max_snapshot_bytes?,
        still_interval_seconds: still_interval_seconds?,
        tls: tls?,
    })
}

/// The `[web]` table: one key, the site root; with it absent nothing carries a link.
fn web_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<WebConfig> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, WEB_KEYS, out);
    require_present(object, at, WEB_KEYS, out);
    let public_url = text_at(object, at, "public_url", out)?;
    if !public_url_is_site_root(public_url) {
        out.push(Violation::new(
            at.key("public_url"),
            PUBLIC_URL_RULE.to_owned(),
        ));
        return None;
    }
    Some(WebConfig {
        public_url: public_url.to_owned(),
    })
}

fn log_keys() -> Vec<&'static str> {
    let mut keys = vec!["level"];
    keys.extend(LOG_COMPONENTS.map(Component::name));
    keys
}

fn log_table(root: &Map<String, Value>, out: &mut Vec<Violation>) -> LogConfig {
    root.get("log").map_or_else(LogConfig::default, |value| {
        log_at(value, "log", out).unwrap_or_default()
    })
}

fn level_names() -> Value {
    Value::Array(
        LOG_LEVELS
            .iter()
            .map(|level| Value::String(level.name().to_owned()))
            .collect(),
    )
}

fn level_at(found: &Value, path: String, out: &mut Vec<Violation>) -> Option<Level> {
    let Some(text) = found.as_str() else {
        out.push(wrong_type_at(path, "a string", found));
        return None;
    };
    let Ok(level) = Level::from_key(text) else {
        out.push(Violation {
            allowed: Some(level_names()),
            ..Violation::new(path, "unknown log level name".to_owned())
        });
        return None;
    };
    Some(level)
}

/// The `[log]` table: `level` defaults to `info`; each component's effective level is the
/// default or its own key. Refusals name the key and never echo the value.
fn log_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<LogConfig> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, &log_keys(), out);
    let default_level = object.get("level").map_or(Some(Level::Info), |found| {
        level_at(found, at.key("level"), out)
    })?;
    let mut levels = Vec::with_capacity(LOG_COMPONENTS.len());
    for component in LOG_COMPONENTS {
        let name = component.name();
        let level = object.get(name).map_or(Some(default_level), |found| {
            level_at(found, at.key(name), out)
        })?;
        levels.push((component, level));
    }
    Some(LogConfig {
        default_level,
        levels,
    })
}

/// True when the text is an absolute http or https URL carrying only a host and an optional port.
fn public_url_is_site_root(text: &str) -> bool {
    if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some(authority) = text
        .strip_prefix("http://")
        .or_else(|| text.strip_prefix("https://"))
    else {
        return false;
    };
    if authority.is_empty() || authority.contains(['/', '?', '#', '@']) {
        return false;
    }
    let port = match authority.strip_prefix('[') {
        Some(literal) => {
            let Some(end) = literal.find(']') else {
                return false;
            };
            if end == 0 {
                return false;
            }
            let tail = literal.get(end.saturating_add(1)..).unwrap_or_default();
            if tail.is_empty() {
                None
            } else {
                let Some(port) = tail.strip_prefix(':') else {
                    return false;
                };
                Some(port)
            }
        }
        None => match authority.split_once(':') {
            Some((host, port)) if !host.is_empty() => Some(port),
            Some(_) => return false,
            None => None,
        },
    };
    port.is_none_or(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
}

fn mqtt_still_interval_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    out: &mut Vec<Violation>,
) -> Option<u32> {
    let key = "still_interval_seconds";
    let Some(found) = object.get(key) else {
        return Some(DEFAULT_MQTT_STILL_INTERVAL_SECONDS);
    };
    let Some(raw) = found.as_i64() else {
        out.push(wrong_type_at(at.key(key), "an integer", found));
        return None;
    };
    if raw == 0 {
        return Some(0);
    }
    let seconds = u32::try_from(raw).ok().filter(|seconds| {
        (MIN_MQTT_STILL_INTERVAL_SECONDS..=MAX_MQTT_STILL_INTERVAL_SECONDS).contains(seconds)
    });
    if let Some(seconds) = seconds {
        return Some(seconds);
    }
    let allowed = Value::Array(vec![
        Value::from(0),
        bounds(
            Value::from(i64::from(MIN_MQTT_STILL_INTERVAL_SECONDS)),
            Value::from(i64::from(MAX_MQTT_STILL_INTERVAL_SECONDS)),
        ),
    ]);
    out.push(ranged(
        at.key(key),
        format!(
            "expected 0 (off) or {MIN_MQTT_STILL_INTERVAL_SECONDS}-{MAX_MQTT_STILL_INTERVAL_SECONDS}, found {raw}"
        ),
        found.clone(),
        allowed,
    ));
    None
}

fn mqtt_host_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    enabled: Option<bool>,
    out: &mut Vec<Violation>,
) -> Option<String> {
    let host = text_at(object, at, "host", out).map(str::to_owned);
    if host.as_deref().is_some_and(str::is_empty) {
        out.push(Violation {
            found: Some(Value::String(String::new())),
            ..Violation::new(at.key("host"), "empty".to_owned())
        });
    }
    if enabled.is_some_and(|enabled| enabled) && !object.contains_key("host") {
        out.push(Violation::new(
            at.key("host"),
            "required when mqtt is enabled".to_owned(),
        ));
    }
    host
}

fn mqtt_credentials_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    base: &str,
    username: Option<&str>,
    out: &mut Vec<Violation>,
) -> (Option<String>, Option<String>, Option<String>) {
    let chosen: Vec<&str> = CREDENTIAL_KEYS
        .iter()
        .copied()
        .filter(|key| object.contains_key(*key))
        .collect();
    if chosen.len() > 1 {
        out.push(Violation::new(
            base.to_owned(),
            format!(
                "expected at most one of {}, found {}",
                CREDENTIAL_KEYS.join(", "),
                chosen.join(", ")
            ),
        ));
    }
    let has_username = username.is_some_and(|name| !name.is_empty());
    if !chosen.is_empty() && !has_username {
        for key in &chosen {
            out.push(Violation::new(
                at.key(key),
                "requires mqtt.username to be set".to_owned(),
            ));
        }
    }
    (
        credential_at(object, at, "password", out),
        credential_at(object, at, "secret_env", out),
        credential_at(object, at, "secret_file", out),
    )
}

fn mqtt_tls_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<MqttTls> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, MQTT_TLS_KEYS, out);
    let ca_file = credential_at(object, at, "ca_file", out);
    let client_cert = credential_at(object, at, "client_cert", out);
    let client_key = credential_at(object, at, "client_key", out);
    if client_cert.is_some() ^ client_key.is_some() {
        let present = if client_cert.is_some() {
            "client_cert"
        } else {
            "client_key"
        };
        let missing = if present == "client_cert" {
            "client_key"
        } else {
            "client_cert"
        };
        out.push(Violation::new(
            at.key(present),
            format!("expected {missing} beside {present}"),
        ));
    }
    Some(MqttTls {
        ca_file,
        client_cert,
        client_key,
    })
}

fn flag_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    key: &str,
    default: bool,
    out: &mut Vec<Violation>,
) -> Option<bool> {
    match object.get(key) {
        None => Some(default),
        Some(Value::Bool(flag)) => Some(*flag),
        Some(other) => {
            out.push(wrong_type_at(at.key(key), "a boolean", other));
            None
        }
    }
}

fn prefix_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    key: &str,
    default: &str,
    out: &mut Vec<Violation>,
) -> Option<String> {
    let Some(found) = object.get(key) else {
        return Some(default.to_owned());
    };
    let text = found.as_str().map(str::to_owned).or_else(|| {
        out.push(Violation::new(
            at.key(key),
            format!("expected a string, found {}", kind(found)),
        ));
        None
    })?;
    if text.is_empty()
        || text.contains(['+', '#', '\0'])
        || text.starts_with('/')
        || text.ends_with('/')
        || text.contains("//")
    {
        out.push(Violation::new(
            at.key(key),
            "expected a topic root: not empty, without + # or NUL, without a leading, trailing or doubled /"
                .to_owned(),
        ));
        return None;
    }
    Some(text)
}

fn area_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<Area> {
    let object = object_at(value, base, out)?;
    let at = Locator { base, link: dotted };
    reject_unknown(object, at, AREA_KEYS, out);
    require_present(object, at, REQUIRED_AREA_KEYS, out);
    let name = text_at(object, at, "name", out);
    let polygon = polygon_at(object, base, out);
    let pad_pixels = integer_at(
        object,
        at,
        "pad_pixels",
        MIN_PAD_PIXELS,
        MAX_PAD_PIXELS,
        Some(DEFAULT_PAD_PIXELS),
        out,
    );
    Some(Area {
        name: name?.to_owned(),
        polygon: polygon?,
        pad_pixels: pad_pixels?,
    })
}

/// Parses one camera's `source` table. `base` names the camera in refusal text,
/// by name when usable and by indexed path otherwise.
fn source_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<CameraSource> {
    let object = object_at(value, base, out)?;
    let at = Locator {
        base,
        link: colonic,
    };
    reject_unknown(object, at, SOURCE_KEYS, out);
    if !object.contains_key("main") && !object.contains_key("sub") {
        out.push(Violation::new(
            base.to_owned(),
            SOURCE_NEEDS_MAIN_OR_SUB_RULE.to_owned(),
        ));
        return None;
    }
    let main = object.get("main").map_or(Some(None), |main| {
        Some(stream_at(main, &format!("{base} main"), out))
    });
    let sub = object.get("sub").map_or(Some(None), |sub| {
        Some(stream_at(sub, &format!("{base} sub"), out))
    });
    Some(CameraSource {
        main: main?,
        sub: sub?,
    })
}

fn stream_at(value: &Value, base: &str, out: &mut Vec<Violation>) -> Option<StreamSource> {
    let object = object_at(value, base, out)?;
    let at = Locator {
        base,
        link: colonic,
    };
    let mut known = STREAM_KEYS.to_vec();
    known.extend_from_slice(RESERVED_STREAM_KEYS);
    reject_unknown(object, at, &known, out);
    for key in RESERVED_STREAM_KEYS {
        if object.contains_key(*key) {
            out.push(Violation::new(
                at.key(key),
                "reserved for camera TLS in a later release".to_owned(),
            ));
        }
    }
    let chosen: Vec<&str> = CREDENTIAL_KEYS
        .iter()
        .copied()
        .filter(|key| object.contains_key(*key))
        .collect();
    if chosen.len() > 1 {
        out.push(Violation::new(
            base.to_owned(),
            format!(
                "expected at most one of {}, found {}",
                CREDENTIAL_KEYS.join(", "),
                chosen.join(", ")
            ),
        ));
    }
    let password = credential_at(object, at, "password", out);
    let secret_env = credential_at(object, at, "secret_env", out);
    let secret_file = credential_at(object, at, "secret_file", out);
    if object.contains_key("url") {
        return url_stream_at(
            object,
            at,
            &chosen,
            StreamSource {
                host: String::new(),
                port: DEFAULT_STREAM_PORT,
                path: String::new(),
                username: String::new(),
                password,
                secret_env,
                secret_file,
            },
            out,
        );
    }
    require_present(object, at, REQUIRED_STREAM_KEYS, out);
    let mut host = text_at(object, at, "host", out).map(str::to_owned);
    if host.as_deref() == Some("") {
        out.push(Violation {
            found: Some(Value::String(String::new())),
            ..Violation::new(at.key("host"), "empty".to_owned())
        });
        host = None;
    }
    if host.as_deref().is_some_and(|host| host.contains('/')) {
        out.push(Violation::new(
            at.key("host"),
            "expected a host without /".to_owned(),
        ));
        host = None;
    }
    let port = integer_at(
        object,
        at,
        "port",
        MIN_STREAM_PORT,
        MAX_STREAM_PORT,
        Some(DEFAULT_STREAM_PORT),
        out,
    );
    let mut path = match object.get("path") {
        None => Some(DEFAULT_STREAM_PATH.to_owned()),
        Some(_) => text_at(object, at, "path", out).map(str::to_owned),
    };
    if path.as_deref().is_some_and(|path| !path.starts_with('/')) {
        out.push(Violation::new(
            at.key("path"),
            "expected a path starting with /".to_owned(),
        ));
        path = None;
    }
    let username = match object.get("username") {
        None => Some(String::new()),
        Some(_) => text_at(object, at, "username", out).map(str::to_owned),
    };
    Some(StreamSource {
        host: host?,
        port: port?,
        path: path?,
        username: username?,
        password,
        secret_env,
        secret_file,
    })
}

/// A stream written as `url`: the credential keys still apply, every other part comes from the url.
fn url_stream_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    chosen: &[&str],
    mut credential: StreamSource,
    out: &mut Vec<Violation>,
) -> Option<StreamSource> {
    let paired: Vec<&str> = URL_EXCLUSIVE_KEYS
        .iter()
        .copied()
        .filter(|key| object.contains_key(*key))
        .collect();
    if !paired.is_empty() {
        out.push(Violation::new(
            at.base.to_owned(),
            format!(
                "expected url or the field keys {}, found url with {}",
                URL_EXCLUSIVE_KEYS.join(", "),
                paired.join(", ")
            ),
        ));
        return None;
    }
    let text = text_at(object, at, "url", out)?;
    let found = parse_stream_url(text, at, out)?;
    if found.password.is_some() && !chosen.is_empty() {
        out.push(Violation::new(
            at.base.to_owned(),
            format!(
                "expected one password, found the url and {}",
                chosen.join(", ")
            ),
        ));
        return None;
    }
    found.host.clone_into(&mut credential.host);
    credential.port = found.port;
    found.path.clone_into(&mut credential.path);
    credential.username = found.username;
    credential.password = found.password.or(credential.password);
    Some(credential)
}

/// One stream address split out of a `url`, in the same parts the field keys spell.
struct StreamUrl<'a> {
    host: &'a str,
    port: u32,
    path: &'a str,
    username: String,
    password: Option<String>,
}

/// Splits a stream `url` into those parts; a refusal names the rule, never the url, its user or its password.
fn parse_stream_url<'u>(
    text: &'u str,
    at: Locator<'_>,
    out: &mut Vec<Violation>,
) -> Option<StreamUrl<'u>> {
    let Some(rest) = rtsp_rest(text) else {
        let named = text.split_once("://").is_some_and(|(scheme, _)| {
            scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        });
        let rule = if named {
            let scheme = text.split_once("://").map_or("", |(scheme, _)| scheme);
            format!("only the rtsp scheme is supported, found \"{scheme}\"")
        } else {
            "expected a url with scheme rtsp".to_owned()
        };
        out.push(Violation::new(at.key("url"), rule));
        return None;
    };
    if rest.contains('#') {
        out.push(Violation::new(
            at.key("url"),
            "expected a url without a fragment".to_owned(),
        ));
        return None;
    }
    let (authority, path) = rest
        .find('/')
        .and_then(|index| rest.split_at_checked(index))
        .unwrap_or((rest, DEFAULT_STREAM_PATH));
    // A `?` before the last `@` or an `@` in the path means a raw separator sat in the userinfo.
    let raw_separator = path.contains('@')
        || authority
            .find('?')
            .is_some_and(|query| authority.rfind('@').is_some_and(|user| query < user));
    if raw_separator {
        out.push(Violation::new(at.key("url"), PERCENT_RULE.to_owned()));
        return None;
    }
    if authority.contains('?') {
        out.push(Violation::new(
            at.key("url"),
            "expected a path starting with /".to_owned(),
        ));
        return None;
    }
    let (userinfo, host_part) = authority
        .rfind('@')
        .and_then(|index| {
            Some((
                authority.get(..index)?,
                authority.get(index.saturating_add(1)..)?,
            ))
        })
        .unwrap_or(("", authority));
    let (username, password) = url_userinfo(userinfo, at, out)?;
    let (host, port) = url_host_port(host_part, at, out)?;
    Some(StreamUrl {
        host,
        port,
        path,
        username,
        password,
    })
}

/// The user and optional password of a url userinfo part, percent-decoded; refusals quote nothing.
fn url_userinfo(
    userinfo: &str,
    at: Locator<'_>,
    out: &mut Vec<Violation>,
) -> Option<(String, Option<String>)> {
    let (user_text, secret_text) = userinfo
        .split_once(':')
        .map_or((userinfo, None), |(user, secret)| (user, Some(secret)));
    let Some(username) = percent_decode(user_text).ok() else {
        out.push(Violation::new(at.key("url"), PERCENT_RULE.to_owned()));
        return None;
    };
    let password = match secret_text.map(|secret| percent_decode(secret).ok()) {
        None => None,
        Some(Some(decoded)) => Some(decoded),
        Some(None) => {
            out.push(Violation::new(at.key("url"), PERCENT_RULE.to_owned()));
            return None;
        }
    };
    Some((username, password))
}

/// The host and port a url authority names; an IPv6 host only in brackets, the port defaulting to 554.
fn url_host_port<'h>(
    host_part: &'h str,
    at: Locator<'_>,
    out: &mut Vec<Violation>,
) -> Option<(&'h str, u32)> {
    let after_host = match host_part.strip_prefix('[') {
        Some(bracketed) => {
            let refusal = "expected a bracketed IPv6 host".to_owned();
            let Some((host, after)) = bracketed.split_once(']') else {
                out.push(Violation::new(at.key("url"), refusal));
                return None;
            };
            if host.parse::<std::net::Ipv6Addr>().is_err() {
                out.push(Violation::new(at.key("url"), refusal));
                return None;
            }
            match after.strip_prefix(':') {
                Some(port) => (host, Some(port)),
                None if after.is_empty() => (host, None),
                None => {
                    out.push(Violation::new(
                        at.key("url"),
                        "expected only :port after the host".to_owned(),
                    ));
                    return None;
                }
            }
        }
        None => match host_part.rsplit_once(':') {
            Some((_, "")) => {
                out.push(Violation::new(
                    at.key("url"),
                    "expected only :port after the host".to_owned(),
                ));
                return None;
            }
            Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, Some(port)),
            Some((_, _)) => {
                out.push(Violation::new(
                    at.key("url"),
                    "expected a port of digits after the host".to_owned(),
                ));
                return None;
            }
            None => (host_part, None),
        },
    };
    let (host, port_text) = after_host;
    if host.is_empty() {
        out.push(Violation::new(at.key("url"), "expected a host".to_owned()));
        return None;
    }
    if !host_part.starts_with('[') && host.contains(':') {
        out.push(Violation::new(
            at.key("url"),
            "expected one host; write an IPv6 address in brackets".to_owned(),
        ));
        return None;
    }
    let Some(port_text) = port_text else {
        return Some((host, DEFAULT_STREAM_PORT));
    };
    match port_text.parse::<u32>() {
        Ok(port) if (MIN_STREAM_PORT..=MAX_STREAM_PORT).contains(&port) => Some((host, port)),
        _ => {
            out.push(Violation::new(
                at.key("url"),
                format!("expected a port within {MIN_STREAM_PORT}-{MAX_STREAM_PORT}"),
            ));
            None
        }
    }
}

/// Returns the text after the scheme, only for the `rtsp` scheme the dialers can actually dial today.
fn rtsp_rest(text: &str) -> Option<&str> {
    let (scheme, rest) = text.split_once("://")?;
    scheme.eq_ignore_ascii_case("rtsp").then_some(rest)
}

/// Reads an optional credential key; a wrong type is refused without carrying the value.
fn credential_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    key: &str,
    out: &mut Vec<Violation>,
) -> Option<String> {
    let found = object.get(key)?;
    found.as_str().map(str::to_owned).or_else(|| {
        out.push(Violation::new(
            at.key(key),
            format!("expected a string, found {}", kind(found)),
        ));
        None
    })
}

fn polygon_at(
    object: &Map<String, Value>,
    base: &str,
    out: &mut Vec<Violation>,
) -> Option<Vec<(f64, f64)>> {
    let path = dotted(base, "polygon");
    let found = object.get("polygon")?;
    let Value::Array(points) = found else {
        out.push(wrong_type_at(path, "an array", found));
        return None;
    };
    if points.len() < MIN_POLYGON_POINTS {
        let rule = format!(
            "expected at least {MIN_POLYGON_POINTS} points, found {}",
            points.len()
        );
        out.push(ranged(
            path,
            rule,
            count_value(points.len()),
            at_least(count_value(MIN_POLYGON_POINTS)),
        ));
        return None;
    }
    let mut polygon = Vec::with_capacity(points.len());
    for (index, point) in points.iter().enumerate() {
        polygon.extend(point_at(point, indexed(&path, "", index), out));
    }
    (polygon.len() == points.len()).then_some(polygon)
}

fn point_at(point: &Value, point_path: String, out: &mut Vec<Violation>) -> Option<(f64, f64)> {
    let Value::Array(coords) = point else {
        out.push(wrong_type_at(point_path, "an array", point));
        return None;
    };
    if coords.len() != POINT_COORDINATES {
        let rule = format!(
            "expected {POINT_COORDINATES} numbers, found {}",
            coords.len()
        );
        let allowed = bounds(
            count_value(POINT_COORDINATES),
            count_value(POINT_COORDINATES),
        );
        out.push(ranged(point_path, rule, count_value(coords.len()), allowed));
        return None;
    }
    let mut pair = VecDeque::with_capacity(POINT_COORDINATES);
    for coordinate in coords {
        let Some(raw) = coordinate.as_f64() else {
            out.push(wrong_type_at(point_path.clone(), "a number", coordinate));
            continue;
        };
        if !raw.is_finite() {
            out.push(Violation {
                found: Some(coordinate.clone()),
                ..Violation::new(point_path.clone(), format!("{raw} is not a finite number"))
            });
            continue;
        }
        let allowed = bounds(
            number_value(MIN_POLYGON_COORD),
            number_value(MAX_POLYGON_COORD),
        );
        if raw < MIN_POLYGON_COORD {
            let rule = format!("{raw} is below {MIN_POLYGON_COORD}");
            out.push(ranged(
                point_path.clone(),
                rule,
                coordinate.clone(),
                allowed,
            ));
            continue;
        }
        if raw > MAX_POLYGON_COORD {
            let rule = format!("{raw} is above {MAX_POLYGON_COORD}");
            out.push(ranged(
                point_path.clone(),
                rule,
                coordinate.clone(),
                allowed,
            ));
            continue;
        }
        pair.push_back(raw);
    }
    let (Some(x), Some(y)) = (pair.pop_front(), pair.pop_front()) else {
        return None;
    };
    Some((x, y))
}

fn confirm_at(object: &Map<String, Value>, base: &str, out: &mut Vec<Violation>) -> Option<f64> {
    let path = dotted(base, "confirm_threshold");
    let Some(found) = object.get("confirm_threshold") else {
        return Some(DEFAULT_CONFIRM_THRESHOLD);
    };
    let Some(raw) = found.as_f64() else {
        out.push(wrong_type_at(path, "a number", found));
        return None;
    };
    if !raw.is_finite() {
        out.push(Violation {
            found: Some(found.clone()),
            ..Violation::new(path, format!("{raw} is not a finite number"))
        });
        return None;
    }
    let allowed = bounds(
        number_value(CONFIRM_MIN_EXCLUSIVE),
        number_value(CONFIRM_MAX),
    );
    if raw <= CONFIRM_MIN_EXCLUSIVE {
        let rule = format!("{raw} is not above {CONFIRM_MIN_EXCLUSIVE}");
        out.push(ranged(path, rule, found.clone(), allowed));
        return None;
    }
    if raw > CONFIRM_MAX {
        let rule = format!("{raw} is above {CONFIRM_MAX}");
        out.push(ranged(path, rule, found.clone(), allowed));
        return None;
    }
    Some(raw)
}

fn decode_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    out: &mut Vec<Violation>,
) -> Option<Decode> {
    let Some(found) = object.get("decode") else {
        return Some(Decode::Cpu);
    };
    let Some(text) = found.as_str() else {
        out.push(wrong_type_at(at.key("decode"), "a string", found));
        return None;
    };
    match text {
        "cpu" => Some(Decode::Cpu),
        "vaapi" => Some(Decode::Vaapi),
        _ => {
            let rule = format!("expected \"cpu\" or \"vaapi\", found \"{text}\"");
            let allowed = Value::Array(vec![Value::from("cpu"), Value::from("vaapi")]);
            out.push(ranged(at.key("decode"), rule, found.clone(), allowed));
            None
        }
    }
}

fn render_node_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    out: &mut Vec<Violation>,
) -> Option<String> {
    match object.get("render_node") {
        None => Some(DEFAULT_RENDER_NODE.to_owned()),
        Some(_) => match text_at(object, at, "render_node", out) {
            Some(text) if text.trim().is_empty() => {
                out.push(Violation {
                    found: Some(Value::String(text.to_owned())),
                    ..Violation::new(at.key("render_node"), "empty".to_owned())
                });
                None
            }
            other => other.map(str::to_owned),
        },
    }
}

fn integer_at(
    object: &Map<String, Value>,
    at: Locator<'_>,
    key: &str,
    min: u32,
    max: u32,
    default: Option<u32>,
    out: &mut Vec<Violation>,
) -> Option<u32> {
    let path = at.key(key);
    let Some(found) = object.get(key) else {
        return default;
    };
    let Some(raw) = found.as_i64() else {
        out.push(wrong_type_at(path, "an integer", found));
        return None;
    };
    let allowed = bounds(Value::from(i64::from(min)), Value::from(i64::from(max)));
    if raw < i64::from(min) {
        let rule = format!("{raw} is below {min}");
        out.push(ranged(path, rule, found.clone(), allowed));
        return None;
    }
    if raw > i64::from(max) {
        let rule = format!("{raw} is above {max}");
        out.push(ranged(path, rule, found.clone(), allowed));
        return None;
    }
    let Ok(value) = u32::try_from(raw) else {
        let rule = format!("{raw} is outside {min}..={max}");
        out.push(ranged(path, rule, found.clone(), allowed));
        return None;
    };
    Some(value)
}

fn text_at<'v>(
    object: &'v Map<String, Value>,
    at: Locator<'_>,
    key: &str,
    out: &mut Vec<Violation>,
) -> Option<&'v str> {
    let found = object.get(key)?;
    let Some(text) = found.as_str() else {
        out.push(wrong_type_at(at.key(key), "a string", found));
        return None;
    };
    Some(text)
}

fn object_at<'v>(
    value: &'v Value,
    base: &str,
    out: &mut Vec<Violation>,
) -> Option<&'v Map<String, Value>> {
    match value {
        Value::Object(object) => Some(object),
        other => {
            out.push(wrong_type_at(base.to_owned(), "a table", other));
            None
        }
    }
}

/// The root keys of the camera file: the served keys plus `storage`, `log` and `saved`, the
/// file-only tables the detection API and its schema leave out.
fn file_config_keys() -> Vec<&'static str> {
    let mut keys = CONFIG_KEYS.to_vec();
    keys.push("storage");
    keys.push("log");
    keys.push("saved");
    keys
}

/// A camera table's keys: the served keys, the decode choice and its render node, plus `record` and `scrub`.
fn file_camera_keys() -> Vec<&'static str> {
    let mut keys = CAMERA_KEYS.to_vec();
    keys.extend_from_slice(&["decode", "render_node"]);
    keys.extend_from_slice(&["record", "scrub"]);
    keys
}

/// Accepts the recorder's `storage` table and its `staging` subtable by name only.
/// `block` and `index` are accepted as tables; their keys are the record parser's rules,
/// validated by `record_config::parse` when the same file loads for recording.
fn storage_at(value: &Value, base: &str, out: &mut Vec<Violation>) {
    let Some(object) = object_at(value, base, out) else {
        return;
    };
    reject_unknown(object, Locator { base, link: dotted }, STORAGE_KEYS, out);
    if let Some(block) = object.get("block") {
        object_at(block, &dotted(base, "block"), out);
    }
    if let Some(index) = object.get("index") {
        object_at(index, &dotted(base, "index"), out);
    }
    let Some(staging) = object.get("staging") else {
        return;
    };
    let staging_base = dotted(base, "staging");
    let Some(staging) = object_at(staging, &staging_base, out) else {
        return;
    };
    reject_unknown(
        staging,
        Locator {
            base: &staging_base,
            link: dotted,
        },
        STAGING_KEYS,
        out,
    );
}

fn named_table_at(value: &Value, base: &str, keys: &[&str], out: &mut Vec<Violation>) {
    let Some(object) = object_at(value, base, out) else {
        return;
    };
    reject_unknown(object, Locator { base, link: dotted }, keys, out);
}

/// True for the three retired retention keys, which get a replacement message instead of the unknown-key list.
fn retired_retention_key(base: &str, key: &str) -> bool {
    let table = base.rsplit('.').next().unwrap_or(base);
    (table == "record" && matches!(key, "retention_days" | "event_retention_days"))
        || (table == "scrub" && key == "retention_days")
}

/// True for the retired picture-rate key, whose message names activity pacing.
fn retired_pacing_key(base: &str, key: &str) -> bool {
    base.rsplit('.').next().unwrap_or(base) == "scrub" && key == "pictures_per_second"
}

fn reject_unknown(
    object: &Map<String, Value>,
    at: Locator<'_>,
    known: &[&str],
    out: &mut Vec<Violation>,
) {
    let names: Vec<Value> = known
        .iter()
        .map(|key| Value::String((*key).to_owned()))
        .collect();
    for (key, value) in object {
        if known.contains(&key.as_str()) {
            continue;
        }
        if retired_retention_key(at.base, key) {
            out.push(Violation::new(
                at.key(key),
                RETIRED_RETENTION_RULE.to_owned(),
            ));
            continue;
        }
        if retired_pacing_key(at.base, key) {
            out.push(Violation::new(at.key(key), RETIRED_PACING_RULE.to_owned()));
            continue;
        }
        let scalar = value.is_string() || value.is_number() || value.as_bool().is_some();
        out.push(Violation {
            found: scalar.then(|| value.clone()),
            allowed: Some(Value::Array(names.clone())),
            ..Violation::new(at.key(key), "unknown key".to_owned())
        });
    }
}

fn require_present(
    object: &Map<String, Value>,
    at: Locator<'_>,
    required: &[&str],
    out: &mut Vec<Violation>,
) {
    for key in required {
        if !object.contains_key(*key) {
            out.push(Violation::new(at.key(key), "missing".to_owned()));
        }
    }
}

fn bounds(min: Value, max: Value) -> Value {
    let mut allowed = Map::new();
    allowed.insert("min".to_owned(), min);
    allowed.insert("max".to_owned(), max);
    Value::Object(allowed)
}

fn at_least(min: Value) -> Value {
    let mut allowed = Map::new();
    allowed.insert("min".to_owned(), min);
    Value::Object(allowed)
}

fn count_value(count: usize) -> Value {
    u64::try_from(count).map_or(Value::Null, Value::from)
}

fn number_value(raw: f64) -> Value {
    serde_json::Number::from_f64(raw).map_or(Value::Null, Value::Number)
}

fn wrong_type_at(path: String, expected: &str, found: &Value) -> Violation {
    Violation {
        found: Some(found.clone()),
        ..Violation::new(path, format!("expected {expected}, found {}", kind(found)))
    }
}

fn ranged(path: String, rule: String, found: Value, allowed: Value) -> Violation {
    Violation {
        found: Some(found),
        allowed: Some(allowed),
        ..Violation::new(path, rule)
    }
}

fn camera_to_value(camera: &CameraConfig) -> Value {
    // `source` stays out on purpose: no route reads or serves stream sources.
    let mut object = Map::new();
    object.insert("name".to_owned(), Value::String(camera.name.clone()));
    object.insert("width".to_owned(), Value::from(u64::from(camera.width)));
    object.insert("height".to_owned(), Value::from(u64::from(camera.height)));
    object.insert("fps".to_owned(), Value::from(u64::from(camera.fps)));
    if !camera.enabled {
        object.insert("enabled".to_owned(), Value::Bool(false));
    }
    object.insert(
        "confirm_threshold".to_owned(),
        Value::from(camera.confirm_threshold),
    );
    if let Some(area) = &camera.area {
        object.insert("area".to_owned(), area_to_value(area));
    }
    let track: Vec<Value> = camera.track.iter().cloned().map(Value::String).collect();
    let mut objects = Map::new();
    objects.insert("track".to_owned(), Value::Array(track));
    object.insert("objects".to_owned(), Value::Object(objects));
    Value::Object(object)
}

fn area_to_value(area: &Area) -> Value {
    let polygon: Vec<Value> = area
        .polygon
        .iter()
        .map(|(x, y)| Value::Array(vec![Value::from(*x), Value::from(*y)]))
        .collect();
    let mut object = Map::new();
    object.insert("name".to_owned(), Value::String(area.name.clone()));
    object.insert("polygon".to_owned(), Value::Array(polygon));
    object.insert(
        "pad_pixels".to_owned(),
        Value::from(u64::from(area.pad_pixels)),
    );
    Value::Object(object)
}

fn dotted(base: &str, key: &str) -> String {
    if base.is_empty() {
        key.to_owned()
    } else {
        format!("{base}.{key}")
    }
}

fn colonic(base: &str, key: &str) -> String {
    format!("{base}: {key}")
}

/// Where a key sits in the document: the table's path and how a key appends to it.
#[derive(Clone, Copy)]
struct Locator<'a> {
    base: &'a str,
    link: fn(&str, &str) -> String,
}

impl Locator<'_> {
    fn key(self, key: &str) -> String {
        (self.link)(self.base, key)
    }
}

fn indexed(base: &str, key: &str, index: usize) -> String {
    if base.is_empty() {
        format!("{key}[{index}]")
    } else if key.is_empty() {
        format!("{base}[{index}]")
    } else {
        format!("{base}.{key}[{index}]")
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "a table",
        Value::Number(number) if number.is_i64() || number.is_u64() => "an integer",
        Value::Number(_) => "a float",
    }
}

const fn field_error(path: String, rule: String) -> ConfigError {
    ConfigError::Field { path, rule }
}

fn violation_of(error: ConfigError) -> Violation {
    let (path, rule) = match error {
        ConfigError::Field { path, rule } => (path, rule),
        ConfigError::Syntax {
            message,
            line,
            column,
        } => (format!("toml line {line} column {column}"), message),
    };
    Violation {
        path,
        rule,
        found: None,
        allowed: None,
    }
}

fn first_error(violations: Vec<Violation>) -> ConfigError {
    match violations.into_iter().next() {
        Some(first) => ConfigError::Field {
            path: first.path,
            rule: first.rule,
        },
        // The loaders never build an empty list; a hand-built one is refused rather than crashing.
        None => field_error(
            "config".to_owned(),
            "expected at least one violation".to_owned(),
        ),
    }
}
