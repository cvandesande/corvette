// Tests may unwrap, expect and index: `docs/standards/STYLE.md` states
// "Tests may unwrap, expect and index", and the crate lints do not forbid them.
use corvette_detect_proto::{
    AliveLine, AliveState, HEADER_LEN, Reply, Request, Row, TENSOR_BYTES, decode_alive_line,
    parse_header,
};
use corvette_nvr::detect::{
    CameraChannels, CameraObjects, CameraRunner, CameraState, CandidateStage, DEFAULT_POLICY,
    Decode, EngineError, EventFeed, EventStream, Frame, FrameSpec, Infer, Labels, LiveError,
    LivePipeline, ObjectStage, RegionStage, RegionStageSettings, RunnerError, SharedLink, StepEnd,
    WorkerLink, frame_slot,
};
use corvette_nvr::motion::{MotionSettings, Shape, SizeGrid};
use corvette_nvr::track::{IdSource, ObjectFilter, ObjectFilters, TrackerSettings, ZoneSet};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

const WIDTH: usize = 160;
const HEIGHT: usize = 120;

fn spec() -> FrameSpec {
    FrameSpec::new(160, 120, 10, Decode::Cpu).expect("valid frame spec")
}

// 0x80-filled frames, as the motion stage fixture uses: an all-zero frame matches the
// detector's initial black background and produces no region, so nothing reaches inference.
fn flat_frame(index: u64) -> Frame {
    Frame {
        index,
        time: Duration::from_millis(100 * (index + 1)),
        data: vec![0x80; spec().frame_bytes()],
    }
}

fn black_frame(index: u64) -> Frame {
    Frame {
        index,
        time: Duration::from_millis(100 * (index + 1)),
        data: vec![0; spec().frame_bytes()],
    }
}

fn short_frame() -> Frame {
    Frame {
        index: 0,
        time: Duration::from_millis(100),
        data: vec![0; 288],
    }
}

const fn person_row() -> Row {
    Row {
        class_id: 0,
        score: 0.9,
        y_min: 0.25,
        x_min: 0.5,
        y_max: 0.75,
        x_max: 0.875,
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
    let mut filters = BTreeMap::new();
    filters.insert("person".to_owned(), ObjectFilter::default());
    let track = vec!["person".to_owned()];
    CandidateStage::new(
        Labels::parse("0 person").unwrap(),
        ObjectFilters::new(track, filters),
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

#[derive(Clone)]
struct Cells {
    person: Rc<Cell<bool>>,
    failing: Rc<Cell<bool>>,
    inferences: Rc<Cell<u32>>,
}

struct Engine {
    cells: Cells,
}

impl Infer for Engine {
    fn infer(&mut self, _tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
        self.cells.inferences.set(self.cells.inferences.get() + 1);
        if self.cells.failing.get() {
            return Err(EngineError::Io("scripted engine failure".to_owned()));
        }
        if self.cells.person.get() {
            Ok(vec![person_row()])
        } else {
            Ok(Vec::new())
        }
    }
}

fn pipeline_with(person: bool) -> (LivePipeline<'static, Engine>, Cells) {
    let cells = Cells {
        person: Rc::new(Cell::new(person)),
        failing: Rc::new(Cell::new(false)),
        inferences: Rc::new(Cell::new(0)),
    };
    let ids: &'static mut IdSource = Box::leak(Box::new(IdSource::default()));
    let objects = ObjectStage::new(tracker(), ids, ZoneSet::new(Vec::new()), 0.5).unwrap();
    let engine = Engine {
        cells: cells.clone(),
    };
    (
        LivePipeline::new(stage(), candidate_stage(), objects, engine),
        cells,
    )
}

#[test]
fn working_frames_publish_a_confirmed_object_and_running_state() {
    let (pipeline, cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    for index in 0..3 {
        sender.put(flat_frame(index));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    }
    let status = *handle.status.borrow();
    assert_eq!(status.state, CameraState::Running);
    assert_eq!(status.counters.frames_in, 3);
    assert_eq!(status.frames_dropped, 0, "one frame in, one frame out");
    let objects = match &*handle.objects.borrow() {
        CameraObjects::Frame(objects) => objects.clone(),
        other => panic!("objects published, got {other:?}"),
    };
    assert!(
        objects.objects.iter().any(|object| object.confirmed),
        "a confirmed person after three frames, cells said person={}",
        cells.person.get()
    );
}

#[test]
fn a_frame_with_no_rows_publishes_seen_empty_objects_not_unknown() {
    let (pipeline, _cells) = pipeline_with(false);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    sender.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    let objects = match &*handle.objects.borrow() {
        CameraObjects::Frame(objects) => objects.clone(),
        other => panic!("a seen frame publishes a frame, got {other:?}"),
    };
    assert!(objects.objects.is_empty(), "seen but nothing there");
}

#[test]
fn a_failing_inference_reports_unavailable_then_recovers() {
    let (pipeline, cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    cells.failing.set(true);
    sender.put(flat_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    let status = *handle.status.borrow();
    assert_eq!(status.state, CameraState::InferenceUnavailable);
    assert_eq!(status.counters.frames_inference_failed, 1);
    assert!(
        matches!(&*handle.objects.borrow(), CameraObjects::Cleared),
        "unknown, not empty"
    );
    cells.failing.set(false);
    sender.put(flat_frame(1));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    assert_eq!(handle.status.borrow().state, CameraState::Running);
    assert!(
        matches!(&*handle.objects.borrow(), CameraObjects::Frame(_)),
        "recovered to a frame"
    );
}

#[test]
fn a_quiet_source_past_the_timeout_reports_a_gap() {
    let (pipeline, _cells) = pipeline_with(true);
    let (_sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_millis(50));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Gap)));
    let status = *handle.status.borrow();
    assert_eq!(status.state, CameraState::WaitingForFrames);
    assert_eq!(status.source_gaps, 1);
    assert!(matches!(&*handle.objects.borrow(), CameraObjects::Cleared));
}

#[test]
fn a_gap_after_a_seen_frame_clears_the_objects() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_millis(500));
    sender.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    assert!(
        matches!(&*handle.objects.borrow(), CameraObjects::Frame(_)),
        "the frame was seen"
    );
    sender.gap();
    assert!(matches!(runner.step_once(), Ok(StepEnd::Gap)));
    let status = *handle.status.borrow();
    assert_eq!(status.state, CameraState::WaitingForFrames);
    assert_eq!(status.source_gaps, 1);
    assert!(
        matches!(&*handle.objects.borrow(), CameraObjects::Cleared),
        "the gap clears to unknown"
    );
}

#[test]
fn an_exiting_child_reports_a_gap_after_its_last_frame() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    sender.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    assert!(
        matches!(&*handle.objects.borrow(), CameraObjects::Frame(_)),
        "the frame was seen"
    );
    sender.gap();
    assert!(
        matches!(runner.step_once(), Ok(StepEnd::Gap)),
        "end of stream is a gap; the producer reconnects on its own"
    );
    let status = *handle.status.borrow();
    assert_eq!(status.source_gaps, 1, "the gap is counted");
    assert!(
        matches!(&*handle.objects.borrow(), CameraObjects::Cleared),
        "end of stream clears objects to unknown"
    );
}

#[test]
fn a_frame_of_the_wrong_length_is_a_fatal_pipeline_error() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    sender.put(short_frame());
    let error = runner.step_once().expect_err("wrong frame length");
    assert!(
        matches!(error, RunnerError::Pipeline(LiveError::Region(_))),
        "not a region error: {error:?}"
    );
    let status = *handle.status.borrow();
    assert_eq!(
        status.counters.frames_in, 0,
        "nothing published after a fatal error"
    );
    assert_eq!(status.state, CameraState::WaitingForFrames);
}

#[test]
fn run_publishes_failed_when_a_step_ends_on_a_fatal_error() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    sender.put(short_frame());
    let error = runner.run().expect_err("wrong frame length");
    assert!(
        matches!(error, RunnerError::Pipeline(LiveError::Region(_))),
        "not a region error: {error:?}"
    );
    assert_eq!(handle.status.borrow().state, CameraState::Failed);
}

#[test]
fn run_returns_ok_when_the_source_reports_stopped() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    sender.close();
    assert!(runner.run().is_ok());
    assert_eq!(
        handle.status.borrow().state,
        CameraState::WaitingForFrames,
        "a clean stop leaves the last published state, not failed"
    );
}

#[test]
fn a_runner_keeps_stepping_after_its_handle_is_dropped() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    drop(handle);
    sender.put(flat_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    sender.put(flat_frame(1));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
}

#[test]
fn a_slow_consumer_steps_the_newest_frame_and_counts_the_drops() {
    let (pipeline, cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    for index in 0..4 {
        sender.put(black_frame(index));
    }
    sender.put(flat_frame(4));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    assert_eq!(
        cells.inferences.get(),
        1,
        "the stepped frame is the newest, the flat one"
    );
    let status = *handle.status.borrow();
    assert_eq!(status.counters.frames_in, 1);
    assert_eq!(status.frames_dropped, 4);
}

struct QuietEngine;

impl Infer for QuietEngine {
    fn infer(&mut self, _tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
        Ok(Vec::new())
    }
}

#[test]
fn run_keeps_stepping_after_a_gap_and_ends_only_on_a_closed_slot() {
    let ids: &'static mut IdSource = Box::leak(Box::new(IdSource::default()));
    let objects = ObjectStage::new(tracker(), ids, ZoneSet::new(Vec::new()), 0.5).unwrap();
    let pipeline = LivePipeline::new(stage(), candidate_stage(), objects, QuietEngine);
    let (sender, receiver) = frame_slot();
    let (runner, mut handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    let thread = std::thread::spawn(move || runner.run());
    sender.gap();
    let gap_deadline = Instant::now() + Duration::from_secs(5);
    while handle.status.borrow_and_update().source_gaps != 1 {
        assert!(
            Instant::now() < gap_deadline,
            "the runner did not consume the gap"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    sender.put(flat_frame(0));
    let frame_deadline = Instant::now() + Duration::from_secs(5);
    while handle.status.borrow_and_update().counters.frames_in != 1 {
        assert!(
            Instant::now() < frame_deadline,
            "run ended at the gap without stepping the frame"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    sender.close();
    assert!(thread.join().expect("the runner thread finished").is_ok());
}

#[test]
fn a_closed_slot_with_an_untaken_frame_ends_the_run() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    sender.put(flat_frame(0));
    sender.close();
    assert!(runner.run().is_ok(), "closure outranks the queued frame");
    let status = *handle.status.borrow();
    assert_eq!(
        status.counters.frames_in, 0,
        "the untaken frame was never stepped"
    );
    assert_eq!(status.state, CameraState::WaitingForFrames);
}

fn temp_worker_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("camrunner-{tag}-{}", std::process::id()));
    fs::create_dir_all(&dir).expect("temp dir");
    let _ = fs::remove_file(dir.join("worker.sock"));
    dir
}

fn sample_tensor() -> Box<[u8; TENSOR_BYTES]> {
    let bytes = vec![0x5Au8; TENSOR_BYTES];
    <Box<[u8; TENSOR_BYTES]>>::try_from(bytes.into_boxed_slice()).expect("tensor length")
}

fn answer_one_infer(listener: UnixListener, worker_us: u32, delay: Duration) {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut header_bytes = [0u8; HEADER_LEN];
        if stream.read_exact(&mut header_bytes).is_err() {
            return;
        }
        let header = parse_header(&header_bytes).expect("header decodes");
        let mut body = vec![0u8; header.body_len];
        if stream.read_exact(&mut body).is_err() {
            return;
        }
        let mut frame = header_bytes.to_vec();
        frame.extend_from_slice(&body);
        let id = match Request::decode(&frame).expect("request decodes") {
            Request::InferRequest { id, .. } => id,
            other => panic!("expected an infer request, got {other:?}"),
        };
        std::thread::sleep(delay);
        let reply = Reply::Rows {
            id,
            worker_us,
            rows: vec![person_row()],
        };
        let _ = stream.write_all(&reply.encode().expect("reply encodes"));
    });
}

#[test]
fn a_runner_with_link_timings_publishes_the_values_recorded_on_that_link() {
    let dir = temp_worker_dir("timings");
    let listener = UnixListener::bind(dir.join("worker.sock")).expect("bind");
    answer_one_infer(listener, 41, Duration::from_millis(60));
    let shared = SharedLink::new(WorkerLink::new(
        dir.join("worker.sock"),
        Duration::from_secs(5),
        DEFAULT_POLICY,
    ));
    let mut infer = shared.infer_handle("front");
    let timings = infer.timings();
    infer.infer(&sample_tensor()).expect("one answered request");
    assert_eq!(timings.worker_us(), 41, "the fake worker carried its time");
    assert!(timings.roundtrip_ms() > 0, "the exchange was timed");
    let (pipeline, _cells) = pipeline_with(false);
    let (sender, receiver) = frame_slot();
    let (runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    let mut runner = runner.with_timings(timings.clone());
    sender.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    let status = *handle.status.borrow();
    assert_eq!(status.worker_us, timings.worker_us());
    assert_eq!(status.roundtrip_ms, timings.roundtrip_ms());
    assert_eq!(status.lock_wait_ms, timings.lock_wait_ms());
    fs::remove_dir_all(&dir).expect("remove temp dir");
}

#[test]
fn a_completed_window_publishes_more_arrivals_than_the_pipeline_processed() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    for index in 0..4 {
        sender.put(black_frame(index));
    }
    sender.put(flat_frame(4));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    std::thread::sleep(Duration::from_millis(1_100));
    sender.gap();
    assert!(matches!(runner.step_once(), Ok(StepEnd::Gap)));
    let status = *handle.status.borrow();
    assert!(
        status.fps_processed_tenths >= 1,
        "the completed window published the processed frame, got {}",
        status.fps_processed_tenths
    );
    assert!(
        status.fps_in_tenths > status.fps_processed_tenths,
        "five frames arrived while one was processed, got in {} processed {}",
        status.fps_in_tenths,
        status.fps_processed_tenths
    );
}

#[test]
fn a_restarted_runner_publishes_on_the_cameras_own_channels() {
    let channels = CameraChannels::new();
    let mut handle = channels.handle();
    let (sender, receiver) = frame_slot();
    let first_receiver = receiver.clone();
    // A regression that keeps run() from ending on its own closes the slot here, so the test fails instead of hanging.
    let watchdog = first_receiver.closer();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        watchdog.close();
    });

    let (pipeline, _cells) = pipeline_with(true);
    let (runner, _unused) = CameraRunner::new(first_receiver, pipeline, Duration::from_secs(1));
    let runner = runner.publishing_to(&channels, 0);
    sender.put(short_frame());
    let error = runner.run().expect_err("wrong frame length");
    assert!(
        matches!(error, RunnerError::Pipeline(LiveError::Region(_))),
        "not a region error: {error:?}"
    );
    assert_eq!(handle.status.borrow().state, CameraState::Failed);

    let (pipeline, _cells) = pipeline_with(true);
    let (runner, _unused) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    let mut runner = runner.publishing_to(&channels, 1);
    let status = *handle.status.borrow_and_update();
    assert_eq!(status.state, CameraState::WaitingForFrames);
    assert_eq!(status.runner_restarts, 1);
    assert_eq!(status.counters.frames_in, 0, "fresh counters at hand-over");
    sender.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    let status = *handle.status.borrow();
    assert_eq!(status.state, CameraState::Running);
    assert_eq!(status.runner_restarts, 1);
    assert_eq!(
        status.counters.frames_in, 1,
        "the restarted runner counts from zero"
    );
}

#[test]
fn a_runner_with_restarts_publishes_the_count_on_every_status() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (runner, _unused) = CameraRunner::new(receiver, pipeline, Duration::from_millis(50));
    let channels = CameraChannels::new();
    let handle = channels.handle();
    let mut runner = runner.publishing_to(&channels, 7);
    assert!(matches!(runner.step_once(), Ok(StepEnd::Gap)));
    assert_eq!(handle.status.borrow().runner_restarts, 7, "the gap status");
    sender.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    let status = *handle.status.borrow();
    assert_eq!(status.state, CameraState::Running);
    assert_eq!(status.runner_restarts, 7, "the frame status");
}

#[test]
fn a_first_window_publishes_no_arrivals_from_before_the_runner_was_built() {
    let (pipeline, _cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    for index in 0..5 {
        sender.put(black_frame(index));
    }
    let (mut runner, handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    std::thread::sleep(Duration::from_millis(1_100));
    assert!(
        matches!(runner.step_once(), Ok(StepEnd::Frame)),
        "the newest frame put before construction is taken"
    );
    let status = *handle.status.borrow();
    assert_eq!(
        status.fps_in_tenths, 0,
        "the five arrivals before construction must not enter the first window"
    );
}

async fn next_alive(stream: &EventStream) -> AliveLine {
    loop {
        let line = tokio::time::timeout(Duration::from_secs(3), stream.next_line())
            .await
            .expect("a line arrives")
            .expect("the stream is open");
        if let Ok(alive) = decode_alive_line(&line[..line.len() - 1]) {
            return alive;
        }
    }
}

#[tokio::test]
async fn a_frame_replaced_in_the_slot_shows_as_a_jump_in_the_next_alive_line() {
    let (pipeline, _cells) = pipeline_with(false);
    let (slot, receiver) = frame_slot();
    let (runner, _handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    let channels = CameraChannels::new();
    let mut runner = runner.publishing_to(&channels, 0);
    let feed = std::sync::Arc::new(EventFeed::new());
    feed.spawn_publishers(vec![(
        "front".to_owned(),
        channels.objects_receiver(),
        channels.health_receiver(),
        channels.clone(),
    )]);
    let stream = feed.admit_stream().expect("a stream admits");

    slot.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    let first = next_alive(&stream).await;
    assert_eq!(first.processed_through, 0, "the first frame processed");

    // Three frames arrive while the runner is elsewhere; the latest-value slot replaces the middle two before any consumer takes them.
    slot.put(black_frame(1));
    slot.put(black_frame(2));
    slot.put(black_frame(3));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    let second = next_alive(&stream).await;
    assert_eq!(
        second.processed_through, 3,
        "the replaced slot frames show as a jump to the taken frame's number"
    );
    assert_eq!(
        second.produced_through, 3,
        "every frame that reached the slot consumed a number"
    );
    assert_eq!(
        (second.skipped_from_ms, second.skipped_to_ms),
        (100, 400),
        "the skipped span runs from the last processed frame to the next one"
    );
    assert_eq!(second.state, AliveState::Ok);
}

#[tokio::test]
async fn when_the_runner_stops_processing_alive_lines_keep_producing_and_turn_unavailable() {
    let (pipeline, _cells) = pipeline_with(false);
    let (slot, receiver) = frame_slot();
    let channels = CameraChannels::new();
    channels.attach_frame_slot(&receiver);
    let (runner, _handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    let mut runner = runner.publishing_to(&channels, 0);
    let feed = std::sync::Arc::new(EventFeed::new());
    feed.spawn_publishers(vec![(
        "front".to_owned(),
        channels.objects_receiver(),
        channels.health_receiver(),
        channels.clone(),
    )]);
    let stream = feed.admit_stream().expect("a stream admits");

    slot.put(black_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    // The runner is now wedged: frames arrive and nothing takes them.
    for index in 1..4 {
        slot.put(black_frame(index));
    }
    let live = next_alive(&stream).await;
    assert_eq!(
        live.produced_through, 3,
        "produced_through reads the slot's live arrival count, not the last processed frame"
    );
    assert_eq!(
        live.processed_through, 0,
        "one frame processed, then nothing"
    );
    assert_eq!(
        live.state,
        AliveState::Ok,
        "inside the freshness window the camera still claims coverage"
    );

    tokio::time::sleep(Duration::from_millis(2_600)).await;
    let mut wedged = None;
    for _ in 0..4 {
        let tick = next_alive(&stream).await;
        if tick.state == AliveState::Unavailable {
            wedged = Some(tick);
            break;
        }
    }
    let wedged = wedged.expect("an alive line turns unavailable once processing stalls");
    assert_eq!(
        wedged.produced_through, 3,
        "produced_through keeps the count of every frame that arrived"
    );
    assert_eq!(
        wedged.processed_through, 0,
        "processed-through never advanced while the runner sat wedged"
    );
    assert_eq!(
        wedged.processed_in_second, 1,
        "the last window's counts stand"
    );
}

#[test]
fn a_cleared_batch_leaves_the_health_the_runner_published_last() {
    let (pipeline, cells) = pipeline_with(true);
    let (sender, receiver) = frame_slot();
    let (runner, _handle) = CameraRunner::new(receiver, pipeline, Duration::from_secs(1));
    let channels = CameraChannels::new();
    let mut health = channels.health_receiver();
    let mut runner = runner.publishing_to(&channels, 0);
    sender.put(flat_frame(0));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    assert_eq!(
        health.borrow_and_update().processed_through,
        0,
        "the processed frame was number 0"
    );
    cells.failing.set(true);
    sender.put(flat_frame(1));
    assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    assert!(
        matches!(&*channels.handle().objects.borrow(), CameraObjects::Cleared),
        "the inference failure clears the batch"
    );
    assert!(
        !health.has_changed().expect("the health sender stays open"),
        "a cleared batch sends no health, so processed-through cannot advance on it"
    );
}
