//! Starts one operating-system child process, watches it, restarts it with a doubling delay, and kills it when the guard is dropped.

mod backoff;
pub mod camera_events;
mod camera_plan;
mod camera_runner;
mod camera_thread;
mod candidate_stage;
mod clock;
mod config;
mod config_change;
mod config_file;
mod config_routes;
mod config_schema;
mod enabled;
mod enabled_state;
mod engine;
mod ffmpeg;
mod frame_ring;
mod frame_slot;
mod live_pipeline;
pub mod object_events;
mod object_stage;
mod rate_window;
mod reader;
mod record;
mod region_stage;
mod replay;
mod replay_segment;
mod revision;
mod segment;
mod service_bodies;
mod service_socket;
mod shared_link;
mod source;
mod source_url;
mod supervised;
mod track_events;
mod worker_link;

pub use backoff::{BACKOFF_INITIAL, BACKOFF_MAX, Backoff, DEFAULT_POLICY, HEALTHY_RUN, Policy};
pub use camera_plan::{CameraPlan, PlanError, StreamAddress, stream_address};
pub use camera_runner::{
    CameraHandle, CameraHealth, CameraRunner, CameraState, CameraStatus, RunnerError, StepEnd,
};
pub use camera_thread::{
    CameraChannels, CameraThreadSettings, CameraThreads, JoinReport, ProducerPlan, StartError,
    ThreadEnd,
};
pub use candidate_stage::{CandidateError, CandidateStage, Infer};
pub use clock::FrameClock;
pub use config::{
    ACCESS_KEYS, AREA_KEYS, AccessConfig, CAMERA_KEYS, CONFIG_KEYS, CONFIRM_MAX,
    CONFIRM_MIN_EXCLUSIVE, CREDENTIAL_KEYS, CameraConfig, CameraSource, Config, ConfigError,
    DEFAULT_CONFIRM_THRESHOLD, DEFAULT_MQTT_CLIENT_ID, DEFAULT_MQTT_DISCOVERY_PREFIX,
    DEFAULT_MQTT_EVENT_QOS, DEFAULT_MQTT_MAX_SNAPSHOT_BYTES, DEFAULT_MQTT_PORT,
    DEFAULT_MQTT_PREFIX, DEFAULT_MQTT_STATS_INTERVAL, DEFAULT_MQTT_STILL_INTERVAL_SECONDS,
    DEFAULT_PAD_PIXELS, DEFAULT_STREAM_PATH, DEFAULT_STREAM_PORT, LogConfig, MAX_CAMERA_NAME,
    MAX_DEADLINE_MS, MAX_EDGE, MAX_FPS, MAX_MQTT_MAX_SNAPSHOT_BYTES, MAX_MQTT_PORT,
    MAX_MQTT_STILL_INTERVAL_SECONDS, MAX_PAD_PIXELS, MAX_POLYGON_COORD, MAX_STREAM_PORT,
    MEDIA_KEYS, MIN_CAMERA_NAME, MIN_CAMERAS, MIN_DEADLINE_MS, MIN_EDGE, MIN_FPS,
    MIN_MQTT_MAX_SNAPSHOT_BYTES, MIN_MQTT_PORT, MIN_MQTT_STATS_INTERVAL,
    MIN_MQTT_STILL_INTERVAL_SECONDS, MIN_PAD_PIXELS, MIN_POLYGON_COORD, MIN_POLYGON_POINTS,
    MIN_STREAM_PORT, MQTT_KEYS, MQTT_TLS_KEYS, MediaConfig, MqttConfig, MqttTls, POINT_COORDINATES,
    REQUIRED_ACCESS_KEYS, REQUIRED_AREA_KEYS, REQUIRED_CAMERA_KEYS, REQUIRED_CONFIG_KEYS,
    REQUIRED_STREAM_KEYS, RESERVED_STREAM_KEYS, SOURCE_KEYS, STREAM_KEYS, StreamSource, Violation,
    convert_item, syntax_error,
};
pub use config_change::classify;
pub use config_file::render;
pub use config_routes::{header, remote_user_is_auditable, unauthorized};
pub use config_schema::{SCHEMA_ID, SCHEMA_JSON};
pub use enabled::{
    CameraRecipe, CameraSlot, CameraStartup, DEFAULT_TOGGLE_JOIN_TIMEOUT, EnabledOutcome,
    RestartFailure, SlotState, ToggleError, ToggleService, slot_state,
};
pub use enabled_state::{ENABLED_STATE_FILE, EnabledState, read_enabled_state, state_path_in};
pub use engine::{EngineError, LabelError, Labels, WorkerClient};
pub use ffmpeg::{
    DEFAULT_RENDER_NODE, Decode, FrameSpec, Input, MAX_FRAME_BYTES, SpecError, decode_command,
    decode_command_with_render_node,
};
pub use frame_ring::{FrameRing, RingFrame, RingObject};
pub use frame_slot::{SlotCloser, SlotEvent, SlotReceiver, SlotSender, frame_slot};
pub use live_pipeline::{FrameOutcome, LiveError, LivePipeline, PipelineCounters};
pub use object_stage::{CameraObjects, FrameObjects, ObjectStage, ObjectStageError, TrackedObject};
pub use rate_window::{RateWindow, Rates};
pub use reader::{Frame, FrameReader, ReadError};
pub use record::{RecordError, RecordHeader, RecordWriter, json_string, object_entries};
pub use region_stage::{RegionStage, RegionStageError, RegionStageSettings, RegionTensor};
pub use replay::{ReplayError, ReplayPipeline};
pub use replay_segment::{Area, ReplayConfig, ReplaySegmentError, ReplaySummary, replay_segment};
pub use revision::revision;
pub use segment::{SegmentError, SegmentName};
pub use service_bodies::{
    OFF_STATE, ObjectsAnswer, WorkerReport, objects_answer, off_entry, state_name, status_entry,
};
pub use service_socket::{
    CameraEntry, ServiceState, http_response, method_not_allowed, not_found, serve,
    serve_with_timeout,
};
pub use shared_link::{LinkTimings, SharedInfer, SharedLink};
pub use source::{FrameSource, STREAM_QUEUE_CAPACITY, SourceError};
pub use source_url::{
    MqttSecretError, StreamAddressError, StreamKind, mode_readable_beyond_owner,
    resolve_mqtt_password, resolve_stream_credentials, resolve_stream_url,
};
pub use supervised::{Status, Supervised};
pub use track_events::{
    EventFeed, EventStream, TRACK_EVENTS_ACCEPT_BACKOFF, TRACK_EVENTS_MAX_SUBSCRIBERS,
    TRACK_EVENTS_QUEUE_LINES, TrackAccept, serve_track_events,
};
pub use worker_link::{LinkState, WorkerLink};

/// Lines `log_event` printed this process; in-process stderr cannot be captured otherwise, and the apply audit test reads it here.
#[cfg(test)]
pub(crate) static TEST_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn log_event(unit: &str, event: &str, detail: impl std::fmt::Display) {
    let line = format!("corvette-detect unit=\"{unit}\" event={event} detail=\"{detail}\"");
    eprintln!("{line}");
    #[cfg(test)]
    TEST_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(line);
}
