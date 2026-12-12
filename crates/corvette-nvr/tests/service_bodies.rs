use corvette_nvr::detect::{
    CameraState, CameraStatus, FrameObjects, OFF_STATE, ObjectsAnswer, PipelineCounters,
    RecordError, RecordHeader, RecordWriter, Status, TrackedObject, WorkerReport, objects_answer,
    off_entry, state_name, status_entry,
};
use serde_json::Value;

fn header() -> RecordHeader {
    RecordHeader {
        camera: "yard".to_owned(),
        segment: "2026-11-18-00-00-00.mp4".to_owned(),
        frame_width: 640,
        frame_height: 480,
        detect_fps: 5.0,
    }
}

fn object(id: &str, stationary: bool) -> TrackedObject {
    TrackedObject {
        id: id.to_owned(),
        label: "person".to_owned(),
        score: 0.9,
        confirmed: true,
        bounds: [0.1, 0.2, 0.3, 0.4],
        edges: [10, 20, 30, 40],
        first_seen: 5.0,
        last_seen: 6.0,
        zones_now: if stationary {
            vec!["gate".to_owned()]
        } else {
            Vec::new()
        },
        zones_entered: vec!["gate".to_owned()],
        stationary,
    }
}

const fn frame_of(objects: Vec<TrackedObject>) -> FrameObjects {
    FrameObjects {
        frame_time: 1.0,
        objects,
        ended: Vec::new(),
        motion_triggered: false,
    }
}

fn body(frame: Option<&FrameObjects>) -> String {
    match objects_answer(frame).expect("answer builds") {
        ObjectsAnswer::Objects(body) => body,
        ObjectsAnswer::Unknown => panic!("expected an objects body"),
    }
}

#[test]
fn two_objects_parse_in_order() {
    let frame = frame_of(vec![object("7", true), object("8", false)]);
    let text = body(Some(&frame));
    let value: Value = serde_json::from_str(&text).expect("body parses");
    let objects = value["objects"].as_array().expect("objects array");
    assert_eq!(objects.len(), 2);
    let first = &objects[0];
    assert_eq!(first["id"].as_str().expect("id string"), "7");
    assert_eq!(first["label"].as_str().expect("label string"), "person");
    assert_eq!(first["score"].to_string(), "0.9");
    assert_eq!(first["confirmed"], Value::Bool(true));
    let edges = first["box"].as_array().expect("box array");
    assert_eq!(edges.len(), 4);
    for edge in edges {
        assert!(edge.is_number());
    }
    assert!(first["first_seen"].is_number());
    assert!(first["last_seen"].is_number());
    assert_eq!(first["zones_now"].as_array().expect("zones_now").len(), 1);
    assert!(first["zones_entered"].is_array());
    assert_eq!(first["state"].as_str().expect("state string"), "stationary");
    assert_eq!(objects[1]["id"].as_str().expect("second id"), "8");
    assert_eq!(
        objects[1]["state"].as_str().expect("second state"),
        "moving"
    );
}

#[test]
fn camera_b_ids_never_enter_camera_a_body() {
    let frame_a = frame_of(vec![object("a7", false)]);
    let frame_b = frame_of(vec![object("b7", false)]);
    let text_a = body(Some(&frame_a));
    assert!(text_a.contains("a7"));
    assert!(!text_a.contains("b7"));
    let text_b = body(Some(&frame_b));
    assert!(text_b.contains("b7"));
    assert!(!text_b.contains("a7"));
}

#[test]
fn no_frame_is_unknown_and_empty_frame_is_seen() {
    assert_eq!(
        objects_answer(None).expect("none builds"),
        ObjectsAnswer::Unknown
    );
    let empty = frame_of(Vec::new());
    assert_eq!(body(Some(&empty)), "{\"objects\":[]}");
    assert_ne!(
        objects_answer(Some(&empty)).expect("empty builds"),
        ObjectsAnswer::Unknown
    );
}

#[test]
fn entry_matches_the_record_frame_line() {
    let frame = frame_of(vec![object("7", true)]);
    let mut writer = RecordWriter::new(Vec::new(), &header()).expect("record header");
    writer.write_frame(&frame).expect("record frame");
    let line = String::from_utf8(writer.finish()).expect("utf8 line");
    let start = line.find("\"objects\":[").expect("objects start") + "\"objects\":[".len();
    let end = line.find("],\"ended\"").expect("objects end");
    assert!(start < end);
    assert_eq!(
        body(Some(&frame)),
        format!("{{\"objects\":[{}]}}", &line[start..end])
    );
}

#[test]
fn non_finite_score_is_an_error() {
    let mut nan_object = object("7", false);
    nan_object.score = f64::NAN;
    let frame = frame_of(vec![nan_object]);
    assert!(matches!(
        objects_answer(Some(&frame)),
        Err(RecordError::NonFinite(_))
    ));
}

const fn status(state: CameraState) -> CameraStatus {
    CameraStatus {
        state,
        counters: PipelineCounters {
            frames_in: 11,
            frames_tracked: 10,
            frames_inference_failed: 2,
            inferences_run: 7,
            frames_without_region: 3,
        },
        source_gaps: 3,
        frames_dropped: 0,
        runner_restarts: 0,
        fps_in_tenths: 0,
        fps_processed_tenths: 0,
        worker_us: 0,
        roundtrip_ms: 0,
        lock_wait_ms: 0,
    }
}

#[test]
fn status_entries_parse_with_exact_names_and_counters() {
    for (state, name) in [
        (CameraState::Running, "running"),
        (CameraState::WaitingForFrames, "waiting_for_frames"),
        (CameraState::InferenceUnavailable, "inference_unavailable"),
        (CameraState::Failed, "failed"),
    ] {
        assert_eq!(state_name(state), name);
        let text = status_entry("yard", &status(state), None);
        let parsed: Value = serde_json::from_str(&text).expect("status parses");
        assert_eq!(parsed["camera"].as_str().expect("camera string"), "yard");
        assert_eq!(parsed["state"].as_str().expect("state string"), name);
        assert_eq!(parsed["frames_in"].as_u64().expect("frames_in number"), 11);
        assert_eq!(
            parsed["frames_tracked"]
                .as_u64()
                .expect("frames_tracked number"),
            10
        );
        assert_eq!(
            parsed["frames_inference_failed"]
                .as_u64()
                .expect("frames_inference_failed number"),
            2
        );
        assert_eq!(
            parsed["inferences_run"]
                .as_u64()
                .expect("inferences_run number"),
            7
        );
        assert_eq!(
            parsed["frames_without_region"]
                .as_u64()
                .expect("frames_without_region number"),
            3
        );
        assert!(
            text.contains("\"frames_inference_failed\":2,\"inferences_run\":7,\"frames_without_region\":3,\"source_gaps\":3"),
            "{text}"
        );
        assert_eq!(
            parsed["source_gaps"].as_u64().expect("source_gaps number"),
            3
        );
        assert_eq!(
            parsed["frames_dropped"]
                .as_u64()
                .expect("frames_dropped number"),
            0
        );
        assert_eq!(
            parsed["runner_restarts"]
                .as_u64()
                .expect("runner_restarts number"),
            0
        );
        assert_eq!(parsed["fps_in"].to_string(), "0.0");
        assert_eq!(parsed["fps_processed"].to_string(), "0.0");
        assert_eq!(parsed["worker_ms"].as_u64().expect("worker_ms number"), 0);
        assert_eq!(
            parsed["roundtrip_ms"]
                .as_u64()
                .expect("roundtrip_ms number"),
            0
        );
        assert_eq!(
            parsed["lock_wait_ms"]
                .as_u64()
                .expect("lock_wait_ms number"),
            0
        );
    }
}

const fn rates_status(fps_in_tenths: u32, fps_processed_tenths: u32) -> CameraStatus {
    CameraStatus {
        state: CameraState::Running,
        counters: PipelineCounters {
            frames_in: 30,
            frames_tracked: 29,
            frames_inference_failed: 1,
            inferences_run: 7,
            frames_without_region: 3,
        },
        source_gaps: 3,
        frames_dropped: 9,
        runner_restarts: 0,
        fps_in_tenths,
        fps_processed_tenths,
        worker_us: 12_000,
        roundtrip_ms: 34,
        lock_wait_ms: 5,
    }
}

#[test]
fn status_entry_carries_every_new_member_with_its_own_value() {
    let text = status_entry("yard", &rates_status(300, 7), None);
    let parsed: Value = serde_json::from_str(&text).expect("status parses");
    assert_eq!(
        parsed["frames_dropped"]
            .as_u64()
            .expect("frames_dropped number"),
        9
    );
    assert_eq!(
        parsed["inferences_run"]
            .as_u64()
            .expect("inferences_run number"),
        7
    );
    assert_eq!(
        parsed["frames_without_region"]
            .as_u64()
            .expect("frames_without_region number"),
        3
    );
    assert!(
        text.contains("\"frames_inference_failed\":1,\"inferences_run\":7,\"frames_without_region\":3,\"source_gaps\":3"),
        "{text}"
    );
    assert_eq!(parsed["fps_in"].to_string(), "30.0");
    assert_eq!(parsed["fps_processed"].to_string(), "0.7");
    assert_eq!(parsed["worker_ms"].as_u64().expect("worker_ms number"), 12);
    assert_eq!(
        parsed["roundtrip_ms"]
            .as_u64()
            .expect("roundtrip_ms number"),
        34
    );
    assert_eq!(
        parsed["lock_wait_ms"]
            .as_u64()
            .expect("lock_wait_ms number"),
        5
    );
}

#[test]
fn runner_restarts_prints_after_frames_dropped_and_before_fps_in() {
    let mut status = rates_status(300, 7);
    status.runner_restarts = 4;
    let text = status_entry("yard", &status, None);
    assert!(
        text.contains("\"frames_dropped\":9,\"runner_restarts\":4,\"fps_in\":30.0"),
        "{text}"
    );
}

#[test]
fn fps_members_print_their_tenths_with_exactly_one_decimal_digit() {
    for (tenths, want) in [
        (0u32, "0.0"),
        (7, "0.7"),
        (300, "30.0"),
        (4_294_967_295, "429496729.5"),
    ] {
        let text = status_entry("yard", &rates_status(tenths, tenths), None);
        let parsed: Value = serde_json::from_str(&text).expect("status parses");
        assert_eq!(parsed["fps_in"].to_string(), want);
        assert_eq!(parsed["fps_processed"].to_string(), want);
    }
}

#[test]
fn off_entry_parses_with_off_state() {
    assert_eq!(OFF_STATE, "off");
    let parsed: Value = serde_json::from_str(&off_entry("living")).expect("off entry parses");
    assert_eq!(parsed["camera"].as_str().expect("camera string"), "living");
    assert_eq!(parsed["state"].as_str().expect("state string"), "off");
    assert_eq!(parsed["state"].as_str().expect("state string"), OFF_STATE);
}

#[test]
fn entry_with_no_worker_carries_no_worker_members() {
    let parsed: Value =
        serde_json::from_str(&status_entry("yard", &status(CameraState::Running), None))
            .expect("status parses");
    assert!(parsed.get("worker_state").is_none());
    assert!(parsed.get("worker_restarts").is_none());
}

#[test]
fn entry_with_worker_carries_its_state_and_restarts() {
    for (report, want_state, want_restarts) in [
        (
            WorkerReport {
                running: true,
                restarts: 0,
            },
            "running",
            0u64,
        ),
        (
            WorkerReport {
                running: false,
                restarts: 3,
            },
            "exited",
            3,
        ),
    ] {
        let text = status_entry("yard", &status(CameraState::Running), Some(report));
        let parsed: Value = serde_json::from_str(&text).expect("status parses");
        assert_eq!(
            parsed["worker_state"]
                .as_str()
                .expect("worker_state string"),
            want_state
        );
        assert_eq!(
            parsed["worker_restarts"]
                .as_u64()
                .expect("worker_restarts number"),
            want_restarts
        );
    }
}

#[test]
fn from_status_maps_starts_to_restarts_and_carries_running_through() {
    for (starts, exits, running, want_restarts) in [
        (0, 7, false, 0u64),
        (1, 7, true, 0),
        (4, 7, true, 3),
        (4, 7, false, 3),
    ] {
        let sup = Status {
            starts,
            exits,
            running,
            ..Status::default()
        };
        let report = WorkerReport::from_status(&sup);
        assert_eq!(report.restarts, want_restarts, "starts {starts}");
        assert_eq!(report.running, running, "starts {starts}");
    }
}

#[test]
fn status_entry_publishes_milliseconds_from_microseconds() {
    let mut status = status(CameraState::Running);
    status.worker_us = 2_500;
    let parsed: Value =
        serde_json::from_str(&status_entry("yard", &status, None)).expect("status parses");
    assert_eq!(parsed["worker_ms"].as_u64().expect("worker_ms number"), 2);
}
