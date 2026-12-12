// Tests may unwrap, expect and index: `docs/standards/STYLE.md` states
// "Tests may unwrap, expect and index", and `clippy.toml` does not forbid them.
//! The two-class fold: one camera tracks person and dog, both reach confirmed tracks, and the bridge
//! opens an alert review row for the person and a detection row for the dog.

use corvette_detect_proto::{
    Row, TENSOR_BYTES, TrackFrame, TrackInfo, decode_track_line, encode_track_line,
};
use corvette_media_bridge::coverage::Coverage;
use corvette_media_bridge::event_consumer::EventWriter;
use corvette_media_bridge::index::{self, Index, IndexWrite, PIECE_CHANNEL_CAPACITY};
use corvette_media_bridge::record_config::Review;
use corvette_nvr::detect::{
    CameraConfig, CameraPlan, CandidateStage, Config, DEFAULT_RENDER_NODE, Decode, EngineError,
    FrameOutcome, Infer, Labels, LivePipeline, LogConfig, ObjectStage, RegionStage,
    RegionStageSettings, TrackedObject, track_filters,
};
use corvette_nvr::motion::{MotionSettings, Shape, SizeGrid};
use corvette_nvr::track::{IdSource, ObjectFilters, TrackerSettings, ZoneSet};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::SyncSender;
use std::thread::JoinHandle;

const WIDTH: usize = 160;
const HEIGHT: usize = 120;
const FRAME_BYTES: usize = WIDTH * HEIGHT * 3 / 2;
const BASE_EPOCH_MS: i64 = 1_780_000_000_000;
const BASE_SECONDS: f64 = 1_780_000_000.0;

fn flat() -> Vec<u8> {
    vec![128; FRAME_BYTES]
}

const fn row(class_id: u32, y_min: f32, x_min: f32, y_max: f32, x_max: f32) -> Row {
    Row {
        class_id,
        score: 0.9,
        y_min,
        x_min,
        y_max,
        x_max,
    }
}

fn stage() -> RegionStage {
    let settings = RegionStageSettings {
        motion: MotionSettings::default(),
        floor: 32,
        grid: SizeGrid::empty(),
        model: Shape::new(640, 640).unwrap(),
        motion_enabled: true,
    };
    RegionStage::new(settings, Shape::new(WIDTH, HEIGHT).unwrap(), None).unwrap()
}

fn candidate_stage() -> CandidateStage {
    let track = vec!["person".to_owned(), "dog".to_owned()];
    CandidateStage::new(
        Labels::parse("0 person\n1 dog").unwrap(),
        ObjectFilters::new(track.clone(), track_filters(&track)),
        160,
        120,
    )
    .unwrap()
}

const fn tracker() -> TrackerSettings {
    TrackerSettings {
        width: 160,
        height: 120,
        min_initialized: 0,
        max_disappeared: 5,
        stationary_threshold: 100,
        max_frames_default: None,
        max_frames_overrides: Vec::new(),
        own_labels: Vec::new(),
    }
}

struct TwoClasses;

impl Infer for TwoClasses {
    fn infer(&mut self, _tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
        Ok(vec![
            row(0, 0.25, 0.5, 0.75, 0.875),
            row(1, 0.1, 0.1, 0.4, 0.3),
        ])
    }
}

fn plan_inputs(dir: &Path) -> (Config, CameraConfig) {
    let labels = dir.join("labels.txt");
    std::fs::write(&labels, "0 person\n1 dog\n").expect("labels written");
    let camera = CameraConfig {
        track: vec!["person".to_owned(), "dog".to_owned()],
        alert_labels: vec!["person".to_owned(), "car".to_owned()],
        name: "front".to_owned(),
        display: "front".to_owned(),
        order: 0,
        width: 640,
        height: 480,
        fps: 10,
        decode: Decode::Cpu,
        render_node: DEFAULT_RENDER_NODE.to_owned(),
        enabled: true,
        confirm_threshold: 0.7,
        source: None,
        area: None,
    };
    (
        Config {
            worker_socket: PathBuf::from("/no/such/dir/plan-worker.sock"),
            labels,
            deadline: std::time::Duration::from_secs(5),
            access: None,
            media: None,
            mqtt: None,
            web: None,
            log: LogConfig::default(),
            cameras: vec![camera.clone()],
        },
        camera,
    )
}

fn rig(name: &str) -> (PathBuf, SyncSender<IndexWrite>, JoinHandle<Index>) {
    let root = std::env::temp_dir().join(format!(
        "corvette-trackclasses-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("temp root created");
    let index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
        .expect("index opens");
    let (sender, handle) = index::spawn_writer(index, PIECE_CHANNEL_CAPACITY, Coverage::new());
    (root, sender, handle)
}

fn alert_labels_person_car() -> HashMap<String, Review> {
    let mut map = HashMap::new();
    map.insert(
        "front".to_owned(),
        Review {
            alert_labels: vec!["person".to_owned(), "car".to_owned()],
            ..Review::default()
        },
    );
    map
}

fn review_severities(root: &Path) -> Vec<(String, String)> {
    let raw =
        Connection::open_with_flags(root.join("index.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .expect("read-only reopen");
    let mut statement = raw
        .prepare("SELECT camera, severity FROM reviews ORDER BY id")
        .expect("reviews readable");
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("reviews query")
        .map(|row| row.expect("review row"))
        .collect()
}

fn start_line(object: &TrackedObject, at_seconds: f64) -> Vec<u8> {
    let info = TrackInfo {
        camera: "front".to_owned(),
        track_id: object.id.clone(),
        label: object.label.clone(),
        bounds: object.bounds,
        zones: Vec::new(),
        first_motion: Some(at_seconds),
        last_seen: at_seconds,
    };
    encode_track_line(&TrackFrame::Start(info), 1)
}

#[test]
fn a_person_track_makes_an_alert_row_and_a_dog_track_a_detection_row() {
    let dir =
        std::env::temp_dir().join(format!("corvette-trackclasses-plan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let (config, camera) = plan_inputs(&dir);
    let plan = CameraPlan::new(&config, &camera).expect("the plan takes the two tracked classes");
    assert_eq!(plan.name(), "front");

    let ids: &'static mut IdSource = Box::leak(Box::new(IdSource::default()));
    let objects = ObjectStage::new(tracker(), ids, ZoneSet::new(Vec::new()), 0.5).unwrap();
    let mut pipeline = LivePipeline::new(stage(), candidate_stage(), objects, TwoClasses);
    let mut confirmed: Vec<TrackedObject> = Vec::new();
    for time in 0u32..5 {
        let FrameOutcome::Objects(frame_objects) = pipeline.step(f64::from(time), &flat()).unwrap()
        else {
            panic!("frame {time} lost its tracking");
        };
        confirmed = frame_objects
            .objects
            .into_iter()
            .filter(|object| object.confirmed)
            .collect();
        if confirmed.len() == 2 {
            break;
        }
    }
    let person = confirmed
        .iter()
        .find(|object| object.label == "person")
        .expect("the person track is confirmed");
    let dog = confirmed
        .iter()
        .find(|object| object.label == "dog")
        .expect("the dog track is confirmed");

    let (root, sender, handle) = rig("rows");
    let mut writer = EventWriter::new(alert_labels_person_car());
    let lines = [
        (start_line(person, BASE_SECONDS), BASE_EPOCH_MS),
        (start_line(dog, BASE_SECONDS + 60.0), BASE_EPOCH_MS + 60_000),
    ];
    for (line, now_ms) in lines {
        let bare = line
            .strip_suffix(b"\n".as_slice())
            .expect("encoded lines end in a newline");
        let frame = decode_track_line(bare).expect("the encoded start line decodes");
        let (event_writes, activity, malformed) = writer.apply(&frame, now_ms);
        assert!(!malformed);
        for write in event_writes {
            sender.send(IndexWrite::Event(write)).expect("write queued");
        }
        if let Some(activity) = activity {
            sender
                .send(IndexWrite::Review(activity))
                .expect("activity queued");
        }
    }
    drop(sender);
    let index = handle.join().expect("writer thread returned the index");
    let events = index.events("front").expect("events read");
    let labels: Vec<&str> = events.iter().map(|event| event.label.as_str()).collect();
    assert_eq!(events.len(), 2, "both tracks opened event rows");
    assert!(
        labels.contains(&"person") && labels.contains(&"dog"),
        "the event rows carry the two labels: {labels:?}"
    );
    assert_eq!(
        review_severities(&root),
        vec![
            ("front".to_owned(), "alert".to_owned()),
            ("front".to_owned(), "detection".to_owned()),
        ],
        "the person review row is an alert and the dog row a detection"
    );
    let _ = std::fs::remove_dir_all(root);
}
