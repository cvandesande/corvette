//! Turns the camera TOML's recording intent into a running recorder.

use crate::coverage::Coverage;
use crate::event_consumer::{self, EventWriter};
use crate::expiry::{self, ExpiryError};
use crate::gate_pass::{self, CapturedBytes, GatePass, WriterDeath};
use crate::index::{self, Index, IndexError, IndexWrite, PIECE_CHANNEL_CAPACITY, SeqAllocator};
use crate::record_config::{CameraRecord, Gating, RecordConfig, RecordMode, Review};
use crate::recorder::{PieceRecorder, RecorderSettings};
use crate::recovery::{self, RecoveryError};
use crate::review_picture;
use crate::review_transitions::{self, ReviewReceiver};
use crate::reviews::ReviewCutoffs;
use crate::scrub_pictures::{self, CameraPictures, ScrubSender, ScrubSettings, ScrubStore};
use crate::startup;
use crate::supervise::{self, Supervised, log_event};
use corvette_rtsp_client::client::Client;
use corvette_rtsp_client::depacketize::Frame as ClientFrame;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{broadcast, watch};

/// Silence that closes the open piece short in `run_record`. RTSP reconnects are invisible to subscribers, so frame arrival is the only liveness signal here.
pub const WATCHDOG_SILENCE: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub enum RecordSetupError {
    MissingBlockPath,
    StagingPathRequired,
    StagingNotTmpfs {
        path: PathBuf,
    },
    StagingUnreachable {
        path: PathBuf,
        source: std::io::Error,
    },
    CreateRoot {
        source: std::io::Error,
    },
    Index {
        source: IndexError,
    },
    Scan {
        source: RecoveryError,
    },
    Expiry {
        source: ExpiryError,
    },
}

impl std::fmt::Display for RecordSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingBlockPath => {
                write!(f, "storage.block.path is required when a camera records")
            }
            Self::StagingPathRequired => {
                write!(
                    f,
                    "storage.staging.path is required when a camera records in events mode"
                )
            }
            Self::StagingNotTmpfs { path } => write!(
                f,
                "storage.staging.path {} is not on a tmpfs; events mode refuses to start without a memory-backed staging directory",
                path.display()
            ),
            Self::StagingUnreachable { path, source } => write!(
                f,
                "storage.staging.path {} cannot be checked for a tmpfs: {source}",
                path.display()
            ),
            Self::CreateRoot { source } => {
                write!(
                    f,
                    "recording storage could not be prepared: {}",
                    source.kind()
                )
            }
            Self::Index { .. } => write!(f, "recording index could not be opened"),
            Self::Scan { source } => match source {
                RecoveryError::Io { source: cause, .. } => {
                    write!(f, "recording recovery scan failed: {}", cause.kind())
                }
                RecoveryError::Index { .. } => write!(f, "recording recovery scan failed"),
            },
            Self::Expiry { .. } => write!(f, "recording startup expiry pass failed"),
        }
    }
}

impl std::error::Error for RecordSetupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::MissingBlockPath | Self::StagingPathRequired | Self::StagingNotTmpfs { .. } => {
                None
            }
            Self::StagingUnreachable { source, .. } | Self::CreateRoot { source } => Some(source),
            Self::Index { source } => Some(source),
            Self::Scan { source } => Some(source),
            Self::Expiry { source } => Some(source),
        }
    }
}

#[derive(Debug)]
pub struct RecordingRuntime {
    seqs: SeqAllocator,
    rows: SyncSender<IndexWrite>,
    writer: JoinHandle<Index>,
    root: PathBuf,
    staging_dirs: HashMap<String, PathBuf>,
    piece_seconds: HashMap<String, u32>,
    review: HashMap<String, Review>,
    open_events: i64,
    review_transitions: Mutex<Option<ReviewReceiver>>,
    coverage: Coverage,
    captured: Option<CapturedBytes>,
    scrub_senders: HashMap<String, crate::scrub_pictures::ScrubSender>,
}

impl RecordingRuntime {
    /// The covered time ranges detection proves, shared with the index writer thread and every events consumer of this runtime.
    #[must_use]
    pub fn coverage(&self) -> Coverage {
        self.coverage.clone()
    }

    #[must_use]
    pub fn storage_root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub const fn review_settings(&self) -> &HashMap<String, Review> {
        &self.review
    }

    pub fn close_reviews_at_switch_off(&self, camera: &str) {
        let review = self.review.get(camera);
        let cutoffs = review.map_or(ReviewCutoffs::DEFAULT, Review::cutoffs_ms);
        let write = IndexWrite::CloseCameraReviews {
            camera: camera.to_owned(),
            cutoffs,
        };
        if self.rows.try_send(write).is_err() {
            log_event(camera, "reviews-off", "queue full; the sweep closes it");
        }
    }

    /// Starts an events consumer on `transport` writing into this runtime's index writer; the contract comments live on [`event_consumer::run`] and [`event_consumer::run_http`].
    #[must_use]
    pub fn spawn_event_consumer(
        self: &Arc<Self>,
        socket: std::path::PathBuf,
        transport: event_consumer::Transport,
        stop: &crate::shutdown::Shutdown,
    ) -> tokio::task::JoinHandle<()> {
        let runtime = Arc::clone(self);
        let stop = stop.clone();
        tokio::spawn(async move {
            let writer = EventWriter::new(runtime.review.clone());
            let consuming = async {
                match transport {
                    event_consumer::Transport::TrackEvents => {
                        event_consumer::run(
                            socket,
                            runtime.rows.clone(),
                            writer,
                            runtime.coverage.clone(),
                            runtime.open_events,
                            PieceRecorder::wall_clock_ms,
                            event_consumer::EVENT_RECONNECT_BACKOFF,
                        )
                        .await;
                    }
                    event_consumer::Transport::EventsHttp => {
                        event_consumer::run_http(
                            socket,
                            runtime.rows.clone(),
                            writer,
                            runtime.coverage.clone(),
                            runtime.open_events,
                            PieceRecorder::wall_clock_ms,
                            event_consumer::EVENT_RECONNECT_BACKOFF,
                        )
                        .await;
                    }
                }
            };
            tokio::select! {
                () = consuming => {}
                () = stop.wait() => {} // releasing this task releases the rows sender for the writer thread
            }
        })
    }
}

impl RecordingRuntime {
    /// Returns a fresh recorder for `camera` if this runtime records it.
    #[must_use]
    pub fn recorder_for(&self, camera: &str) -> Option<PieceRecorder> {
        let piece_seconds = *self.piece_seconds.get(camera)?;
        let mut recorder = PieceRecorder::new(
            RecorderSettings {
                camera: camera.to_owned(),
                root: self.root.clone(),
                piece_seconds,
                staging: self.staging_dirs.get(camera).cloned(),
            },
            self.seqs.clone(),
            self.rows.clone(),
            Box::new(PieceRecorder::wall_clock_ms),
        );
        if let Some(captured) = self.staging_dirs.get(camera).and(self.captured.as_ref()) {
            recorder = recorder.with_captured(captured.clone());
        }
        if let Some(scrub) = self.scrub_senders.get(camera) {
            recorder = recorder.with_scrub(scrub.clone());
        }
        Some(recorder)
    }

    #[must_use]
    pub fn maybe_spawn_record(
        self: &Arc<Self>,
        camera: &str,
        client: &Arc<Client>,
        stop: &crate::shutdown::Shutdown,
        camera_stop: crate::shutdown::Shutdown,
    ) -> Option<(Supervised, watch::Receiver<bool>)> {
        self.recorder_for(camera)?;
        let camera = camera.to_owned();
        let client = Arc::clone(client);
        let runtime = Arc::clone(self);
        let worker_stop = stop.clone();
        let (settled_tx, settled_rx) = watch::channel(false);
        let supervised = supervise::spawn_supervised_with(format!("{camera}/record"), move || {
            record_task(
                Arc::clone(&runtime),
                camera.clone(),
                client.subscribe(),
                worker_stop.clone(),
                camera_stop.clone(),
                settled_tx.clone(),
            )
        });
        Some((supervised, settled_rx)) // the drain waits on this watch before dropping the role
    }

    pub fn warn_unknown_cameras<'a>(&self, dialled: impl Iterator<Item = &'a str>) {
        let dialled: HashSet<&str> = dialled.collect();
        for camera in self.piece_seconds.keys().map(String::as_str) {
            if !dialled.contains(camera) {
                log_event(
                    camera,
                    "record-camera-unknown",
                    "in the record config, not among the cameras to dial",
                );
            }
        }
    }

    #[must_use]
    pub fn into_writer(self) -> JoinHandle<Index> {
        self.writer
    }

    /// Takes the receiver of committed review-row transitions, once per runtime; a second call and a runtime whose writer got no sink both give `None`.
    #[must_use]
    pub fn take_review_transition_receiver(&self) -> Option<ReviewReceiver> {
        self.review_transitions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// The `statfs(2)` tmpfs magic; ramfs is deliberately absent because it has no size limit to check staging use against.
const TMPFS_MAGIC: u64 = 0x0102_1994;

/// True when `path`'s filesystem is tmpfs, the only backing events-mode staging accepts; the operating-system error when `path` cannot be statted.
fn is_on_tmpfs(path: &Path) -> std::io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated C string and `stat` is writable, aligned storage of the exact size `statfs` fills; the value is read only after the call returned zero.
    let stat = unsafe {
        if libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        stat.assume_init()
    };
    Ok(u64::try_from(stat.f_type).is_ok_and(|magic| magic == TMPFS_MAGIC))
}

/// The staging directory per events-mode recording camera, empty when no recording camera gates to events; a refused path names `storage.staging.path`.
fn staging_dirs_for(record: &RecordConfig) -> Result<HashMap<String, PathBuf>, RecordSetupError> {
    let events_cameras: Vec<String> = record
        .cameras
        .iter()
        .filter(|camera| camera.records() && camera.gating.mode == RecordMode::Events)
        .map(|camera| camera.name.clone())
        .collect();
    let mut staging_dirs: HashMap<String, PathBuf> = HashMap::new();
    if events_cameras.is_empty() {
        return Ok(staging_dirs);
    }
    let Some(staging_path) = &record.storage.staging_path else {
        return Err(RecordSetupError::StagingPathRequired);
    };
    match is_on_tmpfs(staging_path) {
        Ok(true) => {}
        Ok(false) => {
            return Err(RecordSetupError::StagingNotTmpfs {
                path: staging_path.clone(),
            });
        }
        Err(source) => {
            return Err(RecordSetupError::StagingUnreachable {
                path: staging_path.clone(),
                source,
            });
        }
    }
    for camera in events_cameras {
        staging_dirs.insert(camera, staging_path.clone());
    }
    Ok(staging_dirs)
}

/// Runs one record pass for `name` on a freshly built recorder, up to a closed feed or a stop signal.
pub async fn record_task(
    runtime: Arc<RecordingRuntime>,
    name: String,
    frames: broadcast::Receiver<ClientFrame>,
    stop: crate::shutdown::Shutdown,
    camera_stop: crate::shutdown::Shutdown,
    settled: watch::Sender<bool>,
) {
    let Some(recorder) = runtime.recorder_for(&name) else {
        return;
    };
    drop(runtime);
    run_record(
        name,
        frames,
        recorder,
        WATCHDOG_SILENCE,
        stop,
        camera_stop,
        settled,
    )
    .await;
}

fn run_startup_recovery(root: &Path, index: &mut Index) -> Result<(), RecordSetupError> {
    let report = recovery::scan(root, index).map_err(|source| RecordSetupError::Scan { source })?;
    corvette_log::info(
        corvette_log::Component::Recorder,
        format_args!(
            "record recovery inserted={} rows-dropped={} parts-removed={} trash-removed={} quarantined={} skipped-dirs={} rows-refused={}",
            report.inserted,
            report.rows_dropped,
            report.part_removed,
            report.trash_removed,
            report.quarantined,
            report.skipped_dirs,
            report.rows_refused
        ),
    );
    Ok(())
}

/// # Errors
pub fn prepare(record: &RecordConfig) -> Result<Option<RecordingRuntime>, RecordSetupError> {
    let cameras: Vec<(String, u32)> = record
        .cameras
        .iter()
        .filter(|camera| camera.records())
        .map(|camera| (camera.name.clone(), camera.piece_seconds))
        .collect();
    if cameras.is_empty() {
        return Ok(None);
    }
    let Some(block_path) = &record.storage.block_path else {
        return Err(RecordSetupError::MissingBlockPath);
    };
    let staging_dirs = staging_dirs_for(record)?;
    let root = block_path.clone();
    std::fs::create_dir_all(root.join("recordings"))
        .map_err(|source| RecordSetupError::CreateRoot { source })?;
    let index_step = startup::Step::begin("index", "index-open");
    let mut index = Index::open(&root.join("index.sqlite"), &cameras)
        .map_err(|source| RecordSetupError::Index { source })?;
    index_step.end("");
    run_startup_recovery(&root, &mut index)?;
    let retention_days = per_recording_camera(record, video_days);
    let event_retention_days = per_recording_camera(record, event_days);
    let enforce = record.storage.retention_enforce;
    let expiry_step = startup::Step::begin("storage", "expiry");
    let expiry_report = expiry::run_pass(
        &root,
        &mut index,
        PieceRecorder::wall_clock_ms(),
        &retention_days,
        &event_retention_days,
        enforce,
        &mut PieceRecorder::wall_clock_ms,
    )
    .map_err(|source| RecordSetupError::Expiry { source })?;
    note_startup_expiry(&expiry_report);
    expiry_step.end(expiry_report.startup_counts());
    let review: HashMap<String, Review> = record
        .cameras
        .iter()
        .map(|camera| (camera.name.clone(), camera.review.clone()))
        .collect();
    let open_events = index
        .open_event_count()
        .map_err(|source| RecordSetupError::Index { source })?;
    let seqs = index.allocator();
    let (review_sink, review_transitions) = review_transitions::review_channel();
    index.attach_review_sink(review_sink);
    let coverage = Coverage::new();
    let captured = CapturedBytes::default();
    let events_active = !staging_dirs.is_empty();
    let (pictures, ledger) = pictures_setup(record, &root, &mut index);
    let gate = start_up_gate(
        record,
        &staging_dirs,
        &root,
        &mut index,
        &seqs,
        &captured,
        ledger,
    );
    let (rows, writer) = gate_pass::spawn_writer_with_gating(
        index,
        PIECE_CHANNEL_CAPACITY,
        index::ExpiryWiring {
            root: root.clone(),
            retention_days,
            event_retention_days,
            enforce,
            clock: Box::new(PieceRecorder::wall_clock_ms),
            recording_cameras: cameras.len(),
            free_space: Box::new(crate::disk_free::free_bytes),
        },
        coverage.clone(),
        gate,
        WriterDeath::exit_process(),
    );
    let scrub_senders = start_pictures(pictures);
    sweep_review_pictures(&root);
    Ok(Some(RecordingRuntime {
        seqs,
        rows,
        writer,
        root,
        staging_dirs,
        piece_seconds: cameras.into_iter().collect(),
        review,
        open_events,
        review_transitions: Mutex::new(Some(review_transitions)),
        coverage,
        captured: events_active.then(|| captured.clone()),
        scrub_senders,
    }))
}

fn per_recording_camera<T>(
    record: &RecordConfig,
    pick: impl Fn(&CameraRecord) -> T,
) -> HashMap<String, T> {
    record
        .cameras
        .iter()
        .filter(|camera| camera.records())
        .map(|camera| (camera.name.clone(), pick(camera)))
        .collect()
}

/// The class triple's smallest non-zero window, `0` when all three are `0`: the interim video and scrub clock.
fn video_days(camera: &CameraRecord) -> u32 {
    [
        camera.motion_retention_days,
        camera.detection_retention_days,
        camera.alert_retention_days,
    ]
    .into_iter()
    .filter(|days| *days > 0)
    .min()
    .unwrap_or(0)
}

/// The class triple's longest window, `0` when any is `0`: the interim row clock.
fn event_days(camera: &CameraRecord) -> u32 {
    let days = [
        camera.motion_retention_days,
        camera.detection_retention_days,
        camera.alert_retention_days,
    ];
    if days.contains(&0) {
        0
    } else {
        days.into_iter().max().unwrap_or(0)
    }
}

/// Sweeps the leftover temp names, starts the picture thread, and hands back one queue sender per qualifying camera; `None` wiring means no camera pictures and starts nothing.
fn start_pictures(wiring: Option<PictureWiring>) -> HashMap<String, ScrubSender> {
    let Some(wiring) = wiring else {
        return HashMap::new();
    };
    let removed = scrub_pictures::sweep_parts(&wiring.settings.root);
    if removed > 0 {
        log_event("scrub", "scrub-sweep", format_args!("removed={removed}"));
    }
    let PictureWiring {
        senders,
        receiver,
        settings,
        ledger,
    } = wiring;
    std::thread::spawn(move || scrub_pictures::run(&receiver, &settings, &ledger));
    senders
}

/// Sweeps the leftover staging names of stored review pictures at startup and logs what it removed.
fn sweep_review_pictures(root: &Path) {
    let removed = review_picture::sweep_parts(root);
    if removed > 0 {
        log_event(
            "reviews",
            "picture-sweep",
            format_args!("removed={removed}"),
        );
    }
}

struct PictureWiring {
    senders: HashMap<String, ScrubSender>,
    receiver: Receiver<scrub_pictures::ScrubJob>,
    settings: ScrubSettings,
    ledger: scrub_pictures::ScrubLedger,
}

/// Builds the picture wiring when any camera keeps pictures, attaches its store to the index for hour planning, and hands back the ledger the gate waits on.
fn pictures_setup(
    record: &RecordConfig,
    root: &Path,
    index: &mut Index,
) -> (Option<PictureWiring>, Option<scrub_pictures::ScrubLedger>) {
    let pictures = pictures_for(record, root);
    let ledger = pictures.as_ref().map(|wiring| wiring.ledger.clone());
    if let Some(wiring) = &pictures {
        index.attach_scrub_store(wiring.settings.store.clone());
    }
    (pictures, ledger)
}

/// The queue, ledger and settings for every recording camera whose pictures are enabled, in either mode, or `None` when no camera qualifies.
fn pictures_for(record: &RecordConfig, root: &Path) -> Option<PictureWiring> {
    let cameras: HashMap<String, CameraPictures> = record
        .cameras
        .iter()
        .filter(|camera| camera.records() && camera.scrub.enabled)
        .map(|camera| {
            (
                camera.name.clone(),
                CameraPictures {
                    pictures_per_second: camera.scrub.pictures_per_second,
                    retention_days: video_days(camera),
                    decode: camera.decode,
                    render_node: camera.render_node.clone(),
                },
            )
        })
        .collect();
    if cameras.is_empty() {
        return None;
    }
    let (sender, receiver) = scrub_pictures::queue();
    let ledger = sender.ledger().clone();
    let senders = cameras
        .keys()
        .map(|name| (name.clone(), sender.clone()))
        .collect();
    let scrub_retention_days: HashMap<String, u32> = cameras
        .iter()
        .map(|(name, camera)| (name.clone(), camera.retention_days))
        .collect();
    let mut settings = ScrubSettings::new(root.to_path_buf(), cameras);
    settings.enforce = record.storage.retention_enforce;
    settings.store = ScrubStore::new(scrub_retention_days);
    Some(PictureWiring {
        senders,
        receiver,
        settings,
        ledger,
    })
}

fn start_up_gate(
    record: &RecordConfig,
    staging_dirs: &HashMap<String, PathBuf>,
    root: &Path,
    index: &mut Index,
    seqs: &SeqAllocator,
    captured: &CapturedBytes,
    picture_ledger: Option<scrub_pictures::ScrubLedger>,
) -> Option<GatePass> {
    let gating: HashMap<String, Gating> = record
        .cameras
        .iter()
        .filter(|camera| camera.records() && camera.gating.mode == RecordMode::Events)
        .map(|camera| (camera.name.clone(), camera.gating.clone()))
        .collect();
    let staging_root = staging_dirs.values().next().cloned()?;
    if let Some(warning) = gate_pass::swap_warning_at(&staging_root) {
        log_event("storage", "gate-swap", warning);
    }
    let pass = GatePass::new(
        staging_root,
        root.to_path_buf(),
        gating,
        u64::from(record.storage.staging_max_mb).saturating_mul(1_048_576),
        captured.clone(),
    );
    let pass = match picture_ledger {
        Some(ledger) => pass.with_scrub_ledger(ledger),
        None => pass,
    };
    // The leftover move is the only piece-row writer before the writer thread starts.
    pass.startup_sweep(index, seqs);
    Some(pass)
}

fn note_startup_expiry(report: &expiry::PassReport) {
    corvette_log::info(
        corvette_log::Component::Storage,
        format_args!(
            "expiry startup pass would-delete={} deleted={} held={} refused-cameras={} step-failures={}",
            report.would_delete,
            report.deleted,
            report.held,
            report.refused_cameras,
            report.step_failures.iter().sum::<usize>()
        ),
    );
}

/// Streams one camera's frames into `recorder`, parking a worker for its blocking I/O.
///
/// The process stop or this camera's switch-off stop finalizes the open piece, flips
/// `settled` and parks the task until the stop drain or the switch drops it, so no
/// respawn reopens a piece after a stop.
pub async fn run_record(
    name: String,
    mut frames: broadcast::Receiver<ClientFrame>,
    mut recorder: PieceRecorder,
    silence: Duration,
    stop: crate::shutdown::Shutdown,
    camera_stop: crate::shutdown::Shutdown,
    settled: watch::Sender<bool>,
) {
    let mut silent = false;
    loop {
        tokio::select! {
            biased;
            received = tokio::time::timeout(silence, frames.recv()) => {
                match received {
                    Ok(Ok(frame)) => {
                        silent = false;
                        tokio::task::block_in_place(|| recorder.push(&frame));
                    }
                    Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                        silent = false;
                        tokio::task::block_in_place(|| recorder.close_short());
                        log_event(&name, "record-lagged", format_args!("skipped={skipped}"));
                    }
                    Ok(Err(broadcast::error::RecvError::Closed)) => {
                        tokio::task::block_in_place(|| recorder.finish());
                        settled.send_replace(true);
                        if stop.is_triggered() {
                            break; // a stop raced the feed closing; stay parked like the stop arm
                        }
                        return;
                    }
                    Err(_elapsed) => {
                        if !silent {
                            silent = true;
                            tokio::task::block_in_place(|| recorder.close_short());
                            log_event(&name, "record-watchdog", "");
                        }
                    }
                }
            }
            () = stop.wait() => { // buffered frames go in first (biased): a stop racing a burst still records what the camera last sent
                tokio::task::block_in_place(|| recorder.finish());
                settled.send_replace(true);
                break;
            }
            () = camera_stop.wait() => {
                tokio::task::block_in_place(|| recorder.finish());
                settled.send_replace(true);
                break;
            }
        }
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod days_tests {
    use super::{event_days, video_days};
    use crate::record_config;

    fn triple(motion: u32, detection: u32, alert: u32) -> record_config::CameraRecord {
        let text = format!(
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nmotion_retention_days = {motion}\ndetection_retention_days = {detection}\nalert_retention_days = {alert}\n"
        );
        record_config::parse(&text)
            .expect("the class keys parse")
            .cameras
            .into_iter()
            .next()
            .expect("one camera")
    }

    #[test]
    fn the_interim_clocks_follow_the_class_triple() {
        let cases = [
            ((1, 30, 30), (1, 30)),
            ((7, 30, 30), (7, 30)),
            ((0, 30, 30), (30, 0)),
            ((0, 0, 0), (0, 0)),
        ];
        for ((motion, detection, alert), (video, event)) in cases {
            let camera = triple(motion, detection, alert);
            assert_eq!(video_days(&camera), video, "{motion}/{detection}/{alert}");
            assert_eq!(event_days(&camera), event, "{motion}/{detection}/{alert}");
        }
    }
}
