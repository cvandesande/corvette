use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::detect::camera_events::transition_event;
use crate::detect::camera_thread::CameraChannels;
use crate::detect::candidate_stage::Infer;
use crate::detect::frame_ring::{FrameRing, RingFrame, RingObject};
use crate::detect::frame_slot::{SlotEvent, SlotReceiver};
use crate::detect::live_pipeline::{FrameOutcome, LiveError, LivePipeline, PipelineCounters};
use crate::detect::log_event;
use crate::detect::object_events::ObjectLog;
use crate::detect::object_stage::{CameraObjects, FrameObjects};
use crate::detect::rate_window::RateWindow;
use crate::detect::reader::Frame;
use crate::detect::shared_link::LinkTimings;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CameraState {
    Running,
    WaitingForFrames,
    InferenceUnavailable,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CameraStatus {
    pub state: CameraState,
    pub counters: PipelineCounters,
    pub source_gaps: u64,
    pub frames_dropped: u64,
    pub runner_restarts: u32,
    pub fps_in_tenths: u32,
    pub fps_processed_tenths: u32,
    pub worker_us: u32,
    pub roundtrip_ms: u32,
    pub lock_wait_ms: u32,
}

#[derive(Clone, Debug)]
pub struct CameraHandle {
    pub status: watch::Receiver<CameraStatus>,
    pub objects: watch::Receiver<CameraObjects>,
}

/// Frame progress the runner publishes for the track-line publisher to report on; latest-value, replaced on every processed frame.
///
/// Written by the runner thread and read by the publisher at its own pace, so a late read describes an earlier window; a `Cleared` publish writes nothing here, so processed counters hold while the camera is down.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CameraHealth {
    /// Whole wall-clock second the `*_in_window` fields describe.
    pub window_second: u64,
    pub processed_in_window: u64,
    /// Bounds of the skipped span within the window; `0,0` when nothing was skipped.
    pub skipped_from_ms: u64,
    pub skipped_to_ms: u64,
    /// Highest frame number produced since this camera's threads started; a decode-child restart continues the numbering, a camera restart begins it again.
    pub produced_through: u64,
    /// Frame number of the most recent frame the pipeline processed.
    pub processed_through: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StepEnd {
    Frame,
    Gap,
    Stopped,
}

#[derive(Debug)]
pub enum RunnerError {
    Pipeline(LiveError),
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pipeline(error) => write!(f, "camera runner: {error}"),
        }
    }
}

impl std::error::Error for RunnerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pipeline(error) => Some(error),
        }
    }
}

impl From<LiveError> for RunnerError {
    fn from(error: LiveError) -> Self {
        Self::Pipeline(error)
    }
}

#[derive(Debug)]
pub struct CameraRunner<'a, E: Infer> {
    slot: SlotReceiver,
    pipeline: LivePipeline<'a, E>,
    frame_timeout: Duration,
    source_gaps: u64,
    runner_restarts: u32,
    status: watch::Sender<CameraStatus>,
    objects: watch::Sender<CameraObjects>,
    health_tx: watch::Sender<CameraHealth>,
    health: CameraHealth,
    last_frame: Option<(u64, u64)>,
    window: RateWindow,
    timings: Option<LinkTimings>,
    log_unit: Option<String>,
    object_log: ObjectLog,
    last_state: Option<CameraState>,
    left_running: Option<Instant>,
    frames: Arc<FrameRing>,
}

impl<'a, E: Infer> CameraRunner<'a, E> {
    #[must_use]
    pub fn new(
        slot: SlotReceiver,
        pipeline: LivePipeline<'a, E>,
        frame_timeout: Duration,
    ) -> (Self, CameraHandle) {
        let initial = CameraStatus {
            state: CameraState::WaitingForFrames,
            counters: PipelineCounters::default(),
            source_gaps: 0,
            frames_dropped: 0,
            runner_restarts: 0,
            fps_in_tenths: 0,
            fps_processed_tenths: 0,
            worker_us: 0,
            roundtrip_ms: 0,
            lock_wait_ms: 0,
        };
        let (status, status_rx) = watch::channel(initial);
        let (objects, objects_rx) = watch::channel(CameraObjects::Cleared);
        let (health_tx, _health_rx) = watch::channel(CameraHealth::default());
        let arrived_at_start = slot.arrived();
        (
            Self {
                slot,
                pipeline,
                frame_timeout,
                source_gaps: 0,
                runner_restarts: 0,
                status,
                objects,
                health_tx,
                health: CameraHealth::default(),
                last_frame: None,
                window: RateWindow::new(Instant::now(), 0, arrived_at_start),
                timings: None,
                log_unit: None,
                object_log: ObjectLog::new(),
                last_state: None,
                left_running: None,
                frames: Arc::new(FrameRing::new()),
            },
            CameraHandle {
                status: status_rx,
                objects: objects_rx,
            },
        )
    }

    /// Carries this link's timings into every published status; without it the timings publish as zero.
    #[must_use]
    pub fn with_timings(mut self, timings: LinkTimings) -> Self {
        self.timings = Some(timings);
        self
    }

    /// Publishes the waiting status once on the camera's channels, which outlive every thread; every status this runner publishes carries `restarts`.
    #[must_use]
    pub fn publishing_to(mut self, channels: &CameraChannels, restarts: u32) -> Self {
        self.status = channels.status.clone();
        self.objects = channels.objects.clone();
        self.health_tx = channels.health.clone();
        self.frames = channels.frames();
        self.runner_restarts = restarts;
        self.publish(CameraState::WaitingForFrames);
        self
    }

    /// Emits a lifecycle log line for each state transition this runner publishes, under `unit`; without it no line is emitted.
    #[must_use]
    pub fn logged_as(mut self, unit: &str) -> Self {
        self.log_unit = Some(unit.to_string());
        self
    }

    /// # Errors
    /// A slot timeout or gap is reported as a gap, not an error; only a fatal stage error is returned, wrapped in [`RunnerError::Pipeline`], and it leaves the published status and objects untouched.
    pub fn step_once(&mut self) -> Result<StepEnd, RunnerError> {
        match self.slot.take(self.frame_timeout) {
            SlotEvent::Timeout | SlotEvent::Gap => Ok(self.record_gap()),
            SlotEvent::Closed => Ok(StepEnd::Stopped),
            SlotEvent::Frame(frame) => {
                match self.pipeline.step(frame.time.as_secs_f64(), &frame.data) {
                    Ok(FrameOutcome::Objects(objects)) => {
                        let object_lines = self.object_log.observe(&objects);
                        if let Some(unit) = self.log_unit.as_deref() {
                            for (event, detail) in object_lines {
                                log_event(unit, event, detail);
                            }
                        }
                        let time_ms = u64::try_from(frame.time.as_millis()).unwrap_or(u64::MAX);
                        self.observe(frame.index, time_ms);
                        let ring_time_ms = i64::try_from(time_ms).unwrap_or(i64::MAX);
                        self.retain_frame(frame, ring_time_ms, &objects);
                        let _ = self.objects.send_replace(CameraObjects::Frame(objects));
                        self.publish(CameraState::Running);
                        Ok(StepEnd::Frame)
                    }
                    Ok(FrameOutcome::InferenceUnavailable) => {
                        let _ = self.objects.send_replace(CameraObjects::Cleared);
                        self.publish(CameraState::InferenceUnavailable);
                        Ok(StepEnd::Frame)
                    }
                    Err(error) => Err(RunnerError::Pipeline(error)),
                }
            }
        }
    }

    /// # Errors
    /// The first fatal pipeline error, wrapped in [`RunnerError::Pipeline`].
    pub fn run(mut self) -> Result<(), RunnerError> {
        loop {
            match self.step_once() {
                Ok(StepEnd::Stopped) => return Ok(()),
                Ok(StepEnd::Frame | StepEnd::Gap) => {}
                Err(error) => {
                    self.publish(CameraState::Failed);
                    return Err(error);
                }
            }
        }
    }

    /// Accounts one processed frame into the health window the track-line publisher reads.
    fn observe(&mut self, index: u64, time_ms: u64) {
        let second = time_ms / 1_000;
        if self.last_frame.is_none() || self.health.window_second != second {
            self.health.window_second = second;
            self.health.processed_in_window = 0;
            self.health.skipped_from_ms = 0;
            self.health.skipped_to_ms = 0;
        }
        if let Some((previous_index, previous_ms)) = self.last_frame
            && index > previous_index.saturating_add(1)
        {
            if self.health.skipped_from_ms == 0 || previous_ms < self.health.skipped_from_ms {
                self.health.skipped_from_ms = previous_ms;
            }
            if time_ms > self.health.skipped_to_ms {
                self.health.skipped_to_ms = time_ms;
            }
        }
        self.health.processed_in_window = self.health.processed_in_window.saturating_add(1);
        self.health.processed_through = self.health.processed_through.max(index);
        self.health.produced_through = self.slot.arrived().saturating_sub(1);
        self.last_frame = Some((index, time_ms));
        let _ = self.health_tx.send_replace(self.health);
    }

    /// Keeps every frame as the newest, moving the buffer in rather than copying it, so a fresh frame is always one beat away; the age bound is pruned with the frame's own time on every call, so an idle stretch keeps only the newest. Motion in the frame or a confirmed object seen in it marks the camera's activity second for the strip cadence. An unseen tracked object keeps its older `last_seen`, so `last_seen` matching this frame's time means "seen now".
    fn retain_frame(&self, frame: Frame, time_ms: i64, observed: &FrameObjects) {
        self.frames.prune(time_ms);
        let mut confirmed: Vec<RingObject> = Vec::new();
        for object in &observed.objects {
            if object.confirmed && object.last_seen.to_bits() == observed.frame_time.to_bits() {
                confirmed.push(RingObject {
                    label: object.label.clone(),
                    score: object.score,
                    edges: object.edges,
                });
            }
        }
        if observed.motion_triggered || !confirmed.is_empty() {
            self.frames.mark_active(time_ms.div_euclid(1_000));
        }
        let shape = self.pipeline.frame_shape();
        self.frames.push(RingFrame {
            time_ms,
            width: u32::try_from(shape.width()).unwrap_or(u32::MAX),
            height: u32::try_from(shape.height()).unwrap_or(u32::MAX),
            data: Arc::new(frame.data),
            objects: confirmed,
        });
    }

    fn record_gap(&mut self) -> StepEnd {
        self.source_gaps = self.source_gaps.saturating_add(1);
        let _ = self.objects.send_replace(CameraObjects::Cleared);
        self.publish(CameraState::WaitingForFrames);
        StepEnd::Gap
    }

    fn publish(&mut self, state: CameraState) {
        let counters = self.pipeline.counters();
        self.window
            .observe(Instant::now(), counters.frames_in, self.slot.arrived());
        let rates = self.window.rates();
        let (worker_us, roundtrip_ms, lock_wait_ms) =
            self.timings.as_ref().map_or((0, 0, 0), |timings| {
                (
                    timings.worker_us(),
                    timings.roundtrip_ms(),
                    timings.lock_wait_ms(),
                )
            });
        self.status.send_replace(CameraStatus {
            state,
            counters,
            source_gaps: self.source_gaps,
            frames_dropped: self.slot.dropped(),
            runner_restarts: self.runner_restarts,
            fps_in_tenths: rates.fps_in_tenths,
            fps_processed_tenths: rates.fps_processed_tenths,
            worker_us,
            roundtrip_ms,
            lock_wait_ms,
        });
        let down_ms = self
            .left_running
            .map(|left| u64::try_from(left.elapsed().as_millis()).unwrap_or(u64::MAX));
        let timeout_ms = u64::try_from(self.frame_timeout.as_millis()).unwrap_or(u64::MAX);
        let transition = transition_event(self.last_state, state, down_ms, timeout_ms);
        if let Some((unit, (event, detail))) = self.log_unit.as_deref().zip(transition) {
            log_event(unit, event, detail);
        }
        if state == CameraState::Running {
            self.left_running = None;
        } else if self.last_state == Some(CameraState::Running) {
            self.left_running = Some(Instant::now());
        }
        self.last_state = Some(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::ffmpeg::{Decode, FrameSpec};
    use crate::detect::frame_slot::{SlotSender, frame_slot};
    use crate::detect::reader::Frame;
    use crate::detect::{
        CandidateStage, EngineError, Labels, LivePipeline, ObjectStage, RegionStage,
        RegionStageSettings,
    };
    use crate::motion::{MotionSettings, Shape, SizeGrid};
    use crate::track::{IdSource, ObjectFilter, ObjectFilters, TrackerSettings, ZoneSet};
    use corvette_detect_proto::{Row, TENSOR_BYTES};
    use std::cell::Cell;
    use std::rc::Rc;

    fn black_frame(index: u64) -> Frame {
        let d = FrameSpec::new(160, 120, 10, Decode::Cpu)
            .unwrap()
            .frame_bytes();
        Frame {
            index,
            time: Duration::from_millis(100 * (index + 1)),
            data: vec![0; d],
        }
    }

    struct QuietEngine;

    impl Infer for QuietEngine {
        fn infer(&mut self, _tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
            Ok(Vec::new())
        }
    }

    fn pipeline() -> LivePipeline<'static, QuietEngine> {
        pipeline_with_engine(QuietEngine)
    }

    fn pipeline_with_engine<E: Infer>(engine: E) -> LivePipeline<'static, E> {
        let stage = RegionStage::new(
            RegionStageSettings {
                motion: MotionSettings::default(),
                floor: 32,
                grid: SizeGrid::empty(),
                model: Shape::new(640, 640).expect("model shape"),
                motion_enabled: true,
            },
            Shape::new(160, 120).expect("frame shape"),
            None,
        )
        .expect("region stage");
        let mut filters = std::collections::BTreeMap::new();
        filters.insert("person".to_owned(), ObjectFilter::default());
        let candidates = CandidateStage::new(
            Labels::parse("0 person").expect("labels"),
            ObjectFilters::new(vec!["person".to_owned()], filters),
            160,
            120,
        )
        .expect("candidate stage");
        let ids: &'static mut IdSource = Box::leak(Box::new(IdSource::default()));
        let tracker = TrackerSettings {
            width: 160,
            height: 120,
            min_initialized: 0,
            max_disappeared: 5,
            stationary_threshold: 100,
            max_frames_default: None,
            max_frames_overrides: Vec::new(),
            own_labels: Vec::new(),
        };
        let objects = ObjectStage::new(tracker, ids, ZoneSet::new(Vec::new()), 0.5).unwrap();
        LivePipeline::new(stage, candidates, objects, engine)
    }

    fn drive(runner: &mut CameraRunner<'_, QuietEngine>, sender: &SlotSender) {
        sender.put(black_frame(0));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        sender.gap();
        assert!(matches!(runner.step_once(), Ok(StepEnd::Gap)));
        sender.put(black_frame(1));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
    }

    fn camera_sentences(
        captured: &[corvette_log::Triple],
        unit: &str,
    ) -> Vec<(corvette_log::Level, String)> {
        captured
            .iter()
            .filter(|(_level, component, sentence)| {
                *component == corvette_log::Component::Detect
                    && sentence.starts_with(&format!("{unit}: "))
            })
            .map(|(level, _, sentence)| (*level, sentence.clone()))
            .collect()
    }

    #[test]
    fn camera_runner_logs_its_transitions_through_publish() {
        let (sender, receiver) = frame_slot();
        let (runner, _handle) = CameraRunner::new(receiver, pipeline(), Duration::from_millis(250));
        let mut runner = runner.logged_as("wiring-cam");
        let ((), captured) = crate::startup::captured_during(|| drive(&mut runner, &sender));
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let lines = camera_sentences(&captured, "wiring-cam");
        assert_eq!(lines.len(), 3, "one line per transition: {lines:?}");
        assert_eq!(
            lines[0],
            (
                corvette_log::Level::Info,
                "wiring-cam: connected first_frame".to_owned()
            )
        );
        assert_eq!(
            lines[1],
            (
                corvette_log::Level::Warn,
                "wiring-cam: source-gap no_frames_for_ms=250".to_owned()
            )
        );
        assert_eq!(lines[2].0, corvette_log::Level::Info);
        let down_ms = lines[2]
            .1
            .strip_prefix("wiring-cam: connected down_ms=")
            .unwrap_or_else(|| panic!("expected a reconnect line: {}", lines[2].1));
        assert!(
            down_ms.parse::<u64>().is_ok(),
            "{down_ms} is not an integer"
        );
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

    struct PersonEngine {
        person: Rc<Cell<bool>>,
    }

    impl Infer for PersonEngine {
        fn infer(&mut self, _tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
            if self.person.get() {
                Ok(vec![person_row()])
            } else {
                Ok(Vec::new())
            }
        }
    }

    fn flat_frame(index: u64) -> Frame {
        let d = FrameSpec::new(160, 120, 10, Decode::Cpu)
            .unwrap()
            .frame_bytes();
        Frame {
            index,
            time: Duration::from_millis(100 * (index + 1)),
            data: vec![0x80; d],
        }
    }

    #[test]
    fn object_lines_reach_the_log_through_step_once() {
        let (sender, receiver) = frame_slot();
        let person = Rc::new(Cell::new(true));
        let engine = PersonEngine {
            person: Rc::clone(&person),
        };
        let (runner, _handle) = CameraRunner::new(
            receiver,
            pipeline_with_engine(engine),
            Duration::from_millis(250),
        );
        let mut runner = runner.logged_as("objects-cam");
        let ((), captured) = crate::startup::captured_during(|| {
            corvette_log::set_level(corvette_log::Component::Detect, corvette_log::Level::Debug);
            sender.put(flat_frame(0));
            assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
            person.set(false);
            for index in 1..5 {
                sender.put(flat_frame(index));
                assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
            }
            corvette_log::set_level(corvette_log::Component::Detect, corvette_log::Level::Info);
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert_eq!(
            camera_sentences(&captured, "objects-cam"),
            [
                (
                    corvette_log::Level::Debug,
                    "objects-cam: object-confirmed id=1 label=person score_pct=90 zones=0"
                        .to_owned(),
                ),
                (
                    corvette_log::Level::Info,
                    "objects-cam: connected first_frame".to_owned(),
                ),
                (
                    corvette_log::Level::Debug,
                    "objects-cam: object-ended id=1 label=person seconds=0".to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn object_lines_stay_below_the_default_level() {
        let (sender, receiver) = frame_slot();
        let person = Rc::new(Cell::new(true));
        let engine = PersonEngine {
            person: Rc::clone(&person),
        };
        let (runner, _handle) = CameraRunner::new(
            receiver,
            pipeline_with_engine(engine),
            Duration::from_millis(250),
        );
        let mut runner = runner.logged_as("quiet-cam");
        let ((), captured) = crate::startup::captured_during(|| {
            sender.put(flat_frame(0));
            assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
            person.set(false);
            for index in 1..5 {
                sender.put(flat_frame(index));
                assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
            }
        });
        assert!(
            !captured.is_empty(),
            "the connected line must show at the default level: {captured:?}"
        );
        let lines = camera_sentences(&captured, "quiet-cam");
        assert!(
            lines
                .iter()
                .all(|(_, sentence)| !sentence.contains("object-")),
            "object lines are debug, not info: {lines:?}"
        );
    }

    fn person_runner(
        person: &Rc<Cell<bool>>,
    ) -> (SlotSender, CameraRunner<'_, PersonEngine>, CameraChannels) {
        let (sender, receiver) = frame_slot();
        let engine = PersonEngine {
            person: Rc::clone(person),
        };
        let (runner, _handle) = CameraRunner::new(
            receiver,
            pipeline_with_engine(engine),
            Duration::from_millis(250),
        );
        let channels = CameraChannels::new();
        let runner = runner.publishing_to(&channels, 0);
        (sender, runner, channels)
    }

    #[test]
    fn a_frame_with_a_confirmed_object_lands_in_the_channels_ring_with_its_own_buffer() {
        let person = Rc::new(Cell::new(true));
        let (sender, mut runner, channels) = person_runner(&person);
        let frame = flat_frame(0);
        let original = frame.data.clone();
        let original_ptr = frame.data.as_ptr();
        sender.put(frame);
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        let kept = channels.frames().since(i64::MIN);
        assert_eq!(kept.len(), 1, "the confirmed frame is kept");
        let kept = &kept[0];
        assert_eq!(kept.time_ms, 100);
        assert_eq!(kept.width, 160);
        assert_eq!(kept.height, 120);
        assert_eq!(kept.data.as_slice(), &original[..]);
        assert_eq!(
            kept.data.as_slice().as_ptr(),
            original_ptr,
            "the frame buffer moved into the ring, not a copy of it"
        );
        assert_eq!(kept.objects.len(), 1);
        assert_eq!(kept.objects[0].label, "person");
        let published = match &*channels.objects.borrow() {
            CameraObjects::Frame(observed) => observed.clone(),
            CameraObjects::Cleared | CameraObjects::Stopped => {
                panic!("the runner's last publish is a frame")
            }
        };
        let seen: Vec<_> = published
            .objects
            .iter()
            .filter(|object| {
                object.confirmed && object.last_seen.to_bits() == published.frame_time.to_bits()
            })
            .collect();
        assert_eq!(seen.len(), 1, "the frame has one confirmed seen object");
        assert_eq!(kept.objects[0].edges, seen[0].edges);
        assert!(
            (kept.objects[0].score - seen[0].score).abs() < 1e-9,
            "score was {}",
            kept.objects[0].score
        );
    }

    #[test]
    fn the_newest_plain_frame_stays_in_the_ring_and_marks_nothing() {
        let person = Rc::new(Cell::new(false));
        let (sender, mut runner, channels) = person_runner(&person);
        for index in 0..3 {
            sender.put(black_frame(index));
            assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        }
        let kept = channels.frames().since(i64::MIN);
        assert_eq!(
            kept.len(),
            3,
            "plain frames stay until the age bound takes them"
        );
        assert!(kept.iter().all(|frame| frame.objects.is_empty()));
        assert_eq!(
            channels.frames().last_active_seconds(),
            i64::MIN,
            "plain frames mark no activity"
        );
        person.set(true);
        sender.put(flat_frame(3));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        let kept = channels.frames().since(i64::MIN);
        assert_eq!(kept.len(), 4);
        assert_eq!(kept[3].time_ms, 400);
        assert_eq!(kept[3].objects.len(), 1, "the confirmed object is kept");
        assert_eq!(channels.frames().last_active_seconds(), 0);
    }

    #[test]
    fn a_motion_only_frame_is_kept_and_marks_activity() {
        let person = Rc::new(Cell::new(false));
        let (sender, mut runner, channels) = person_runner(&person);
        sender.put(black_frame(0));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        sender.put(flat_frame(1));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        let kept = channels.frames().since(i64::MIN);
        assert_eq!(
            kept.len(),
            2,
            "the motion-flagged frame is kept with no confirmed object"
        );
        assert_eq!(kept[1].time_ms, 200);
        assert!(kept.iter().all(|frame| frame.objects.is_empty()));
        assert_eq!(channels.frames().last_active_seconds(), 0);
    }

    #[test]
    fn mark_stopped_empties_the_ring() {
        let person = Rc::new(Cell::new(true));
        let (sender, mut runner, channels) = person_runner(&person);
        sender.put(flat_frame(0));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        assert_eq!(channels.frames().since(i64::MIN).len(), 1);
        channels.mark_stopped();
        assert!(channels.frames().since(i64::MIN).is_empty());
    }

    #[test]
    fn an_idle_stretch_keeps_only_frames_inside_the_age_bound() {
        let person = Rc::new(Cell::new(true));
        let (sender, mut runner, channels) = person_runner(&person);
        sender.put(flat_frame(0));
        assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        assert_eq!(channels.frames().since(i64::MIN).len(), 1);
        person.set(false);
        for index in 1..170 {
            sender.put(flat_frame(index));
            assert!(matches!(runner.step_once(), Ok(StepEnd::Frame)));
        }
        let kept = channels.frames().since(i64::MIN);
        assert_eq!(kept.first().map(|frame| frame.time_ms), Some(2_000));
        assert_eq!(kept.last().map(|frame| frame.time_ms), Some(17_000));
        assert_eq!(kept.len(), 151);
    }
    #[test]
    fn the_frame_at_the_review_start_is_chosen_over_a_later_confirmed_frame() {
        let ring = FrameRing::new();
        let start_ms = 1_765_459_200_000i64;
        ring.push(RingFrame {
            time_ms: start_ms,
            width: 160,
            height: 120,
            data: Arc::new(Vec::new()),
            objects: Vec::new(),
        });
        ring.push(RingFrame {
            time_ms: start_ms + 800,
            width: 160,
            height: 120,
            data: Arc::new(Vec::new()),
            objects: vec![RingObject {
                label: "person".to_owned(),
                score: 0.9,
                edges: [10, 20, 60, 120],
            }],
        });
        let chosen = ring
            .nearest(start_ms, 2_000)
            .expect("a frame at the review start");
        assert_eq!(chosen.time_ms, start_ms);
        assert!(
            chosen.objects.is_empty(),
            "widened retention lets the start frame win the picture"
        );
    }
}
