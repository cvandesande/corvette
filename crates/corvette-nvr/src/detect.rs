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
mod gpu_usage;
mod host_usage;
mod live_pipeline;
pub mod object_events;
mod object_stage;
mod performance;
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
pub use camera_plan::{CameraPlan, PlanError, StreamAddress, stream_address, track_filters};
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
pub use engine::{EngineError, LabelError, Labels, WorkerClient, WorkerHealth};
pub use ffmpeg::{
    DEFAULT_RENDER_NODE, Decode, FrameSpec, Input, MAX_FRAME_BYTES, SpecError, decode_command,
    decode_command_with_render_node,
};
pub use frame_ring::{FrameRing, RingFrame, RingObject};
pub use frame_slot::{SlotCloser, SlotEvent, SlotReceiver, SlotSender, frame_slot};
pub use gpu_usage::GpuFiles;
pub use host_usage::{HostFiles, HostUsage, MemLimit};
pub use live_pipeline::{FrameOutcome, LiveError, LivePipeline, PipelineCounters};
pub use object_stage::{CameraObjects, FrameObjects, ObjectStage, ObjectStageError, TrackedObject};
pub use performance::{
    CameraSample, Performance, PerformanceSnapshot, SAMPLE_INTERVAL, Sample, Sources, spawn_sampler,
};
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
pub use shared_link::{LinkTimings, RequestTotals, SharedInfer, SharedLink};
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

/// How the family table of one event word says to write its line.
enum Word {
    Sentence(corvette_log::Level, corvette_log::Component, String),
    /// A repeating fault: the first occurrence warns, the shared window closes counted.
    CountedFault(String),
}

fn classify_word(unit: &str, event: &str, detail: &str) -> Word {
    use corvette_log::Component::Detect;
    match event {
        "connected" | "inference-restored" | "config-applied" | "camera-toggled"
        | "cameras-stopped" => Word::Sentence(
            corvette_log::Level::Info,
            Detect,
            format!("{unit}: {event} {detail}"),
        ),
        "exit" | "restart" => Word::Sentence(
            corvette_log::Level::Warn,
            if unit == "worker" {
                corvette_log::Component::Worker
            } else {
                Detect
            },
            format!("{unit}: {event} {detail}"),
        ),
        "object-confirmed" | "object-ended" => Word::Sentence(
            corvette_log::Level::Debug,
            Detect,
            format!("{unit}: {event} {detail}"),
        ),
        "head-read-error"
        | "response-write-error"
        | "request-timeout"
        | "body-timeout"
        | "body-read-error"
        | "objects-serialisation"
        | "event-stream-limit"
        | "refusal-write-error"
        | "event-stream-write"
        | "queue-full"
        | "queue-drop"
        | "subscriber-limit"
        | "accept-failed"
        | "subscriber-write-failed" => Word::CountedFault(format!("{unit}: {event} {detail}")),
        "config-apply-render-failed"
        | "config-apply-write-failed"
        | "enabled-state-write-failed"
        | "enabled-state-fail-closed"
        | "toggle-state-broken"
        | "join-task-failed"
        | "toggle-stop-task-failed"
        | "toggle-start-task-failed"
        | "camera-thread-panicked" => Word::Sentence(
            corvette_log::Level::Error,
            Detect,
            format!("{unit}: {event} {detail}"),
        ),
        "spawn_failed" | "wait_failed" => Word::Sentence(
            corvette_log::Level::Error,
            if unit == "worker" {
                corvette_log::Component::Worker
            } else {
                Detect
            },
            format!("{unit}: {event} {detail}"),
        ),
        // Warn answers the family's fault rows and any word no row tabled.
        _ => Word::Sentence(
            corvette_log::Level::Warn,
            Detect,
            format!("{unit}: {event} {detail}"),
        ),
    }
}

/// The one shared fault window: no camera is in scope at these sites, so the key is the component alone.
static SERVICE_FAULTS: std::sync::OnceLock<std::sync::Mutex<corvette_log::RateWindow>> =
    std::sync::OnceLock::new();

fn service_faults() -> &'static std::sync::Mutex<corvette_log::RateWindow> {
    SERVICE_FAULTS.get_or_init(std::sync::Mutex::default)
}

/// Closes every open fault window as the clock would at `now`, so a burst's summary line arrives inside a test.
#[cfg(test)]
pub(crate) fn close_service_faults_at(now: u64) {
    service_faults()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .close_expired(now);
}

fn entry_point(level: corvette_log::Level) -> fn(corvette_log::Component, String) {
    match level {
        corvette_log::Level::Error => corvette_log::error,
        corvette_log::Level::Warn => corvette_log::warn,
        corvette_log::Level::Info => corvette_log::info,
        corvette_log::Level::Debug => corvette_log::debug,
        corvette_log::Level::Trace => corvette_log::trace,
    }
}

pub(crate) fn log_event(unit: &str, event: &str, detail: impl std::fmt::Display) {
    let detail = detail.to_string();
    match classify_word(unit, event, &detail) {
        Word::Sentence(level, component, sentence) => entry_point(level)(component, sentence),
        Word::CountedFault(sentence) => {
            let now = corvette_log::now_epoch_seconds();
            let first = service_faults()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(now, corvette_log::Component::Detect, None, event)
                == corvette_log::Occurrence::First;
            if first {
                corvette_log::warn(corvette_log::Component::Detect, sentence);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{close_service_faults_at, log_event};

    #[test]
    fn a_service_fault_burst_warns_once_then_closes_with_one_count() {
        let ((), captured) = crate::startup::captured_during(|| {
            close_service_faults_at(corvette_log::now_epoch_seconds() + 61);
            for _ in 0..412 {
                log_event("service", "head-read-error", "connection reset");
            }
            close_service_faults_at(corvette_log::now_epoch_seconds() + 61);
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let immediate = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Warn
                    && *component == corvette_log::Component::Detect
                    && sentence.starts_with("service: head-read-error")
                    && !sentence.contains("lines rejected")
            })
            .count();
        assert_eq!(
            immediate, 1,
            "the first faulty request warns at once and the rest stay quiet: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Detect,
                "head-read-error 412 lines rejected in 60 s".to_string(),
            )),
            "the closed window counts the burst without naming a camera: {captured:?}"
        );
    }

    #[test]
    fn supervision_words_follow_the_unit_worker_or_camera() {
        let ((), captured) = crate::startup::captured_during(|| {
            log_event("worker", "exit", "exit status: 1");
            log_event("worker", "restart", "delay_ms=250");
            log_event("front", "exit", "exit status: 1");
            log_event("front", "restart", "delay_ms=250");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Worker,
                "worker: exit exit status: 1".to_string(),
            )),
            "the worker supervisor's exit line belongs to the worker: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Worker,
                "worker: restart delay_ms=250".to_string(),
            )),
            "the worker supervisor's restart line belongs to the worker: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Detect,
                "front: exit exit status: 1".to_string(),
            )),
            "a camera supervisor's exit line stays under detect: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Detect,
                "front: restart delay_ms=250".to_string(),
            )),
            "a camera supervisor's restart line stays under detect: {captured:?}"
        );
    }

    #[test]
    fn a_word_no_family_tabled_warns_with_unit_event_and_detail() {
        let ((), captured) = crate::startup::captured_during(|| {
            log_event("front", "no-family-word", "not in any table");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertion below would be vacuous"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Detect,
                "front: no-family-word not in any table".to_string(),
            )),
            "a word absent from the table warns instead of vanishing: {captured:?}"
        );
    }
}
