//! Runs the gating decisions on the index maintenance thread: the 5 s pass over the staging directory, the start-up leftover move, the captured-bytes counter the pressure sizing reads, and the swap warning that guards the memory staging mount.

use crate::coverage::Coverage;
use crate::expiry::PassReport;
use crate::gate::{self, Decision, GateInputs, StagedPiece};
use crate::index::{
    self, EXPIRY_PASS_INTERVAL_MS, ExpiryWiring, Index, IndexSenders, IndexWrite, PieceRow,
    ReviewOverlap, SeqAllocator,
};
use crate::pressure::{self, PressureBudget};
use crate::record_config::{Gating, RecordKeep};
use crate::staging_move::{self, MoveError, MoveOutcome, StagedFile};
use crate::startup;
use crate::supervise::log_event;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

const WRITER_TICK: Duration = Duration::from_secs(5);
const GATE_TICK_MS: i64 = 5_000;
const PRESSURE_TICK_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

/// Runs an index thread's panic notice on the process: a writer thread that died silently would stall recording and a maintenance thread that died silently would stall retention, in both cases without ending the process for the platform to restart.
pub struct WriterDeath(Box<dyn FnOnce() + Send>);

impl std::fmt::Debug for WriterDeath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriterDeath").finish_non_exhaustive()
    }
}

impl WriterDeath {
    /// Builds a notice running `hook` when its thread unwinds through a panic.
    #[must_use]
    pub fn new(hook: impl FnOnce() + Send + 'static) -> Self {
        Self(Box::new(hook))
    }

    /// Ends the process after `notice` has written its line: nonzero so the platform restarts it.
    fn exiting_after(notice: impl FnOnce() + Send + 'static) -> Self {
        Self::new(move || {
            notice();
            std::process::exit(1);
        })
    }

    /// Builds the production notice: log and exit nonzero so the platform restarts the process.
    #[must_use]
    pub fn exit_process() -> Self {
        Self::exiting_after(|| {
            log_event(
                "index",
                "writer-panic-exit",
                "index writer panicked; exiting",
            );
        })
    }

    /// Builds the production notice for the maintenance thread: log and exit nonzero so the platform restarts the process.
    #[must_use]
    pub fn exit_process_maintenance() -> Self {
        Self::exiting_after(|| {
            corvette_log::error(
                corvette_log::Component::Index,
                "index maintenance panicked; exiting",
            );
        })
    }
}

impl Drop for WriterDeath {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let hook = std::mem::replace(&mut self.0, Box::new(|| {}));
            hook();
        }
    }
}

/// Rolling per-camera count of bytes written to staging, spanning the last hour: recorded when a staged piece closes and read by the gated pressure pass.
#[derive(Clone, Debug, Default)]
pub struct CapturedBytes {
    samples: SampleMap,
}

type SampleMap = Arc<Mutex<HashMap<String, VecDeque<(i64, u64)>>>>;

impl CapturedBytes {
    /// Adds one closed piece's bytes at `at_ms`, dropping samples older than an hour against the newest.
    pub fn record(&self, camera: &str, at_ms: i64, bytes: u64) {
        let mut samples = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        let series = samples.entry(camera.to_owned()).or_default();
        series.push_back((at_ms, bytes));
        let horizon = series
            .back()
            .map_or(at_ms, |(newest, _)| newest.saturating_sub(HOUR_MS));
        while series.front().is_some_and(|(ts, _)| *ts < horizon) {
            series.pop_front();
        }
        drop(samples);
    }

    /// Bytes captured inside the hour ending at `now_ms`, or `None` until the samples span a full hour: the caller's fallback rate applies until then.
    #[must_use]
    pub fn hour_bytes(&self, camera: &str, now_ms: i64) -> Option<u64> {
        let samples = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        let hour_start = now_ms.saturating_sub(HOUR_MS);
        let answer = samples.get(camera).and_then(|series| {
            series
                .front()
                .filter(|(oldest, _)| *oldest <= hour_start)
                .map(|_| {
                    series
                        .iter()
                        .filter(|(ts, _)| *ts > hour_start)
                        .map(|(_, bytes)| *bytes)
                        .fold(0u64, u64::saturating_add)
                })
        });
        drop(samples);
        answer
    }
}

/// What one gating pass did, counted per piece.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GateTickReport {
    pub moved: usize,
    pub dropped: usize,
    pub would_drop: usize,
    pub waiting: usize,
    pub failed: usize,
}

/// The staged tree, the block root, one camera's gating and the staging byte cap: everything one writer-thread pass reads and moves.
#[derive(Debug)]
pub struct GatePass {
    staging_root: PathBuf,
    block_root: PathBuf,
    gating: HashMap<String, Gating>,
    max_staged_bytes: u64,
    captured: CapturedBytes,
    staging_unreadable: Mutex<HashSet<String>>,
}

impl GatePass {
    #[must_use]
    pub fn new(
        staging_root: PathBuf,
        block_root: PathBuf,
        gating: HashMap<String, Gating>,
        max_staged_bytes: u64,
        captured: CapturedBytes,
    ) -> Self {
        Self {
            staging_root,
            block_root,
            gating,
            max_staged_bytes,
            captured,
            staging_unreadable: Mutex::new(HashSet::new()),
        }
    }

    #[must_use]
    pub fn captured(&self) -> CapturedBytes {
        self.captured.clone()
    }

    /// The one-hour captured reserve for the events cameras, camera by camera, each falling back to the fallback rate until its counter spans an hour.
    #[must_use]
    pub fn events_floor_bytes(&self, now_ms: i64) -> u64 {
        self.gating
            .keys()
            .map(|camera| {
                self.captured
                    .hour_bytes(camera, now_ms)
                    .unwrap_or(pressure::FALLBACK_BYTES_PER_HOUR)
            })
            .fold(0u64, u64::saturating_add)
    }

    /// One gating tick over every events camera, oldest staged piece first; returns the per-decision counts for tests and callers.
    pub fn run(&self, index: &mut Index, coverage: &Coverage, now_ms: i64) -> GateTickReport {
        let mut report = GateTickReport::default();
        let mut remaining: Vec<StagedEntry> = Vec::new();
        for (camera, gating) in &self.gating {
            let (camera_report, staged) = self.run_camera(index, coverage, now_ms, camera, gating);
            remaining.extend(staged);
            report.moved = report.moved.saturating_add(camera_report.moved);
            report.dropped = report.dropped.saturating_add(camera_report.dropped);
            report.would_drop = report.would_drop.saturating_add(camera_report.would_drop);
            report.waiting = report.waiting.saturating_add(camera_report.waiting);
            report.failed = report.failed.saturating_add(camera_report.failed);
        }
        self.enforce_cap(index, &mut report, remaining);
        report
    }

    /// Moves every leftover of a previous run onto the block volume before the writer spawns, raises each camera's sequence allocator past its leftovers and deletes the open `.mp4.part` captures no piece was cut from.
    pub fn startup_sweep(&self, index: &mut Index, seqs: &SeqAllocator) {
        self.startup_sweep_with_interval(index, seqs, startup::PROGRESS_INTERVAL);
    }

    /// [`Self::startup_sweep`] with the progress line interval set; the production entry passes the constant.
    pub(crate) fn startup_sweep_with_interval(
        &self,
        index: &mut Index,
        seqs: &SeqAllocator,
        progress_interval: Duration,
    ) {
        let step = startup::Step::begin("staging", "staging-sweep");
        let mut files_seen: u64 = 0;
        let mut cameras: Vec<&String> = self.gating.keys().collect();
        cameras.sort();
        for camera in cameras {
            let dir = self.staging_root.join(camera);
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(source) => {
                    if source.kind() != std::io::ErrorKind::NotFound {
                        let detail = format!("{} when=startup", source.kind());
                        log_event(camera, "gate-staging-unreadable", detail);
                    }
                    continue;
                }
            };
            let mut paths: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect();
            paths.sort();
            let total = paths.len() as u64;
            files_seen = files_seen.saturating_add(total);
            let mut progress =
                startup::PassProgress::new("staging", "staging-sweep-progress", progress_interval);
            let mut highest_seq: Option<u64> = None;
            for path in paths {
                progress.tick(Some(total));
                let name = path
                    .file_name()
                    .map_or(String::new(), |name| name.to_string_lossy().into_owned());
                if name.ends_with(".mp4.part") {
                    if let Err(source) = fs::remove_file(&path) {
                        log_event(camera, "gate-part-failed", format!("{name}: {source}"));
                    } else {
                        log_event(camera, "gate-part-removed", &name);
                    }
                    continue;
                }
                let Some(piece) = parse_staged_name(camera, &name) else {
                    log_event(camera, "gate-leftover-unreadable", &name);
                    continue;
                };
                highest_seq = Some(highest_seq.map_or(piece.seq, |seen| seen.max(piece.seq)));
                let outcome = move_to_disk(index, &self.block_root, &piece, &path);
                match outcome {
                    Ok(MoveOutcome::Moved) => log_event(camera, "gate-leftover", &name),
                    Ok(MoveOutcome::AlreadyPresent) => {
                        log_event(camera, "gate-leftover-present", &name);
                    }
                    Err(error) => {
                        log_event(camera, "gate-leftover-failed", format!("{name}: {error}"));
                    }
                }
            }
            if let Some(seq) = highest_seq {
                seqs.raise_to(camera, seq);
            }
        }
        step.end(format_args!("files={files_seen}"));
    }

    fn run_camera(
        &self,
        index: &mut Index,
        coverage: &Coverage,
        now_ms: i64,
        camera: &str,
        gating: &Gating,
    ) -> (GateTickReport, Vec<StagedEntry>) {
        let mut report = GateTickReport::default();
        let staged = self.staged_entries(camera);
        for entry in &staged {
            let inputs = GateInputs {
                now_ms,
                processed_ms: coverage.processed_through(camera).unwrap_or(i64::MIN),
                covered: coverage.is_covered(
                    camera,
                    entry.piece.proof_span(gating).0,
                    entry.piece.proof_span(gating).1,
                ),
                review_match: review_match(index, camera, &entry.piece, gating, now_ms),
                motion_match: gating.keep_motion
                    && index
                        .has_motion_overlap(
                            camera,
                            entry.piece.match_span(gating).0,
                            entry.piece.match_span(gating).1,
                        )
                        .unwrap_or_else(|error| {
                            log_event(camera, "gate-query-failed", format!("motion: {error}"));
                            true
                        }),
            };
            let decision = gate::decide(&entry.piece, &inputs, gating);
            match decision {
                Decision::Keep(_) => {
                    self.act_move(index, &mut report, entry, None);
                }
                Decision::WouldDrop => {
                    report.would_drop = report.would_drop.saturating_add(1);
                    self.act_move(index, &mut report, entry, None);
                }
                Decision::Drop => match fs::remove_file(&entry.path) {
                    Ok(()) => report.dropped = report.dropped.saturating_add(1),
                    Err(error) => {
                        report.failed = report.failed.saturating_add(1);
                        log_event(
                            camera,
                            "gate-drop-failed",
                            format!("{}: {error}", entry.path.display()),
                        );
                    }
                },
                Decision::Wait => report.waiting = report.waiting.saturating_add(1),
            }
        }
        let remaining: Vec<StagedEntry> = staged
            .into_iter()
            .filter(|entry| entry.path.is_file())
            .collect();
        (report, remaining)
    }

    fn staged_entries(&self, camera: &str) -> Vec<StagedEntry> {
        let dir = self.staging_root.join(camera);
        let mut unreadable = self
            .staging_unreadable
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => {
                if unreadable.remove(camera) {
                    log_event(camera, "gate-staging-readable", "");
                }
                entries
            }
            Err(source) => {
                // A staging directory that was never created is normal; a listing that fails another way hides the pieces from every rule.
                if source.kind() == std::io::ErrorKind::NotFound {
                    unreadable.remove(camera);
                } else if unreadable.insert(camera.to_owned()) {
                    log_event(camera, "gate-staging-unreadable", source.kind());
                }
                return Vec::new();
            }
        };
        drop(unreadable);
        let mut staged: Vec<StagedEntry> = entries
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let name = path.file_name()?.to_string_lossy().into_owned();
                let piece = parse_staged_name(camera, &name)?;
                Some(StagedEntry {
                    piece,
                    bytes: path.metadata().map_or(0, |meta| meta.len()),
                    path,
                })
            })
            .collect();
        staged.sort_by_key(|entry| (entry.piece.start_ms, entry.piece.seq));
        staged
    }

    // Open captures count toward the cap but are never moved: the recorder is still writing them.
    fn open_capture_bytes(&self) -> u64 {
        self.gating
            .keys()
            .map(|camera| {
                let dir = self.staging_root.join(camera);
                let Ok(entries) = fs::read_dir(&dir) else {
                    return 0;
                };
                entries
                    .filter_map(|entry| {
                        let path = entry.ok()?.path();
                        let name = path.file_name()?.to_string_lossy().into_owned();
                        if !name.ends_with(".mp4.part") {
                            return None;
                        }
                        Some(path.metadata().map_or(0, |meta| meta.len()))
                    })
                    .fold(0u64, u64::saturating_add)
            })
            .fold(0u64, u64::saturating_add)
    }

    // The cap moves the oldest staged pieces regardless of any decision, so staging memory stays inside storage.staging.max_mb.
    fn enforce_cap(
        &self,
        index: &mut Index,
        report: &mut GateTickReport,
        mut remaining: Vec<StagedEntry>,
    ) {
        let mut total: u64 = remaining
            .iter()
            .map(|entry| entry.bytes)
            .fold(0u64, u64::saturating_add)
            .saturating_add(self.open_capture_bytes());
        if total <= self.max_staged_bytes {
            return;
        }
        remaining.sort_by_key(|entry| (entry.piece.start_ms, entry.piece.seq));
        for entry in remaining {
            if total <= self.max_staged_bytes {
                break;
            }
            let before = report.moved;
            self.act_move(index, report, &entry, Some("gate-cap-move"));
            if report.moved > before {
                total = total.saturating_sub(entry.bytes);
            }
        }
    }

    fn act_move(
        &self,
        index: &mut Index,
        report: &mut GateTickReport,
        entry: &StagedEntry,
        reason: Option<&'static str>,
    ) {
        if let Some(word) = reason {
            log_event(
                entry.piece.camera.as_str(),
                word,
                format!("seq={} start={}", entry.piece.seq, entry.piece.start_ms),
            );
        }
        match move_to_disk(index, &self.block_root, &entry.piece, &entry.path) {
            Ok(MoveOutcome::Moved | MoveOutcome::AlreadyPresent) => {
                report.moved = report.moved.saturating_add(1);
            }
            Err(error) => {
                report.failed = report.failed.saturating_add(1);
                log_event(
                    &entry.piece.camera,
                    "gate-move-failed",
                    format!("{}: {error}", entry.path.display()),
                );
            }
        }
    }
}

struct StagedEntry {
    piece: StagedPiece,
    path: PathBuf,
    bytes: u64,
}

fn parse_staged_name(camera: &str, name: &str) -> Option<StagedPiece> {
    let stem = name.strip_suffix(".mp4")?;
    let mut parts = stem.split('-');
    let (Some(start), Some(seq), Some(end), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    Some(StagedPiece {
        camera: camera.to_owned(),
        start_ms: start.parse().ok()?,
        seq: seq.parse().ok()?,
        end_ms: end.parse().ok()?,
    })
    // A name whose end precedes its start describes no piece; its callers skip and log it.
    .filter(|piece| piece.start_ms <= piece.end_ms)
}

// The index thread pair and the start-up leftover move are the only callers, so no other thread ever inserts a piece row here.
fn move_to_disk(
    index: &mut Index,
    block_root: &Path,
    piece: &StagedPiece,
    path: &Path,
) -> Result<MoveOutcome, MoveError> {
    let staged = StagedFile {
        piece,
        path: path.to_path_buf(),
    };
    staging_move::move_staged_piece(&staged, block_root, index)
}

fn review_match(
    index: &Index,
    camera: &str,
    piece: &StagedPiece,
    gating: &Gating,
    now_ms: i64,
) -> bool {
    let (from_ms, to_ms) = piece.match_span(gating);
    index
        .has_review_overlap(&ReviewOverlap {
            camera,
            from_ms,
            to_ms,
            now_ms,
            alerts_only: gating.keep == RecordKeep::Alerts,
        })
        .unwrap_or_else(|error| {
            log_event(camera, "gate-query-failed", format!("review: {error}"));
            true
        })
}

/// Join handles for the index thread pair: `writer` receives and commits index writes, `maintenance` runs the passes on its own connection.
#[derive(Debug)]
pub struct IndexThreads {
    pub writer: JoinHandle<Index>,
    pub maintenance: JoinHandle<()>,
}

/// Spawns the index thread pair. The writer thread runs only [`crate::index`]'s receive loop and batch application on `index` and hands it back when its channels disconnect.
///
/// The maintenance thread, named `index-maintenance`, runs the expiry, strip-expiry, gate and disk-pressure passes on `maintenance`'s own connection to the same database. It stops when the writer's channels disconnect: the writer drops the stop sender when it exits and the maintenance wait wakes on that close; a stop landing while a pass runs is noticed after that pass finishes. `gate: None` keeps the ungated expiry-and-pressure loop byte for byte.
///
/// # Errors
/// Returns the operating system's error when either index thread cannot start. A thread's own failure is reported by the death notice its caller supplied.
pub fn spawn_writer_with_gating(
    index: Index,
    maintenance: Index,
    capacity: usize,
    wiring: ExpiryWiring,
    coverage: Coverage,
    gate: Option<GatePass>,
    writer_death: WriterDeath,
) -> Result<(IndexSenders, IndexThreads), std::io::Error> {
    let (droppable, droppable_rx) = sync_channel(capacity);
    let (guaranteed, guaranteed_rx) = channel();
    let senders = IndexSenders::from_parts(droppable, guaranteed);
    // The schedule baseline is read here, not in the maintenance thread, so it always precedes any send the caller makes after this call returns, as it did when one thread ran both loops.
    let boot_ms = (wiring.clock)();
    let (stop_tx, stop_rx) = channel();
    let maintenance_thread = spawn_maintenance_thread(
        maintenance,
        wiring,
        coverage.clone(),
        gate,
        stop_rx,
        boot_ms,
        None,
    )?;
    // A failed writer start drops its closure, closing the stop sender, so the maintenance thread ends and nothing else needs cleaning up.
    let writer = std::thread::Builder::new()
        .name("index-writer".to_owned())
        .spawn(move || {
            let _death = writer_death;
            writer_loop(index, &droppable_rx, &guaranteed_rx, &coverage, stop_tx)
        })?;
    Ok((
        senders,
        IndexThreads {
            writer,
            maintenance: maintenance_thread,
        },
    ))
}

/// Starts the `index-maintenance` thread running [`maintenance_loop`]; `stack` overrides the thread's stack size and exists so a start failure is reachable from tests, as production passes `None`.
///
/// # Errors
/// Returns the operating system's error when the thread cannot start.
fn spawn_maintenance_thread(
    maintenance: Index,
    wiring: ExpiryWiring,
    coverage: Coverage,
    gate: Option<GatePass>,
    stop: Receiver<()>,
    boot_ms: i64,
    stack: Option<usize>,
) -> std::io::Result<JoinHandle<()>> {
    let mut builder = std::thread::Builder::new().name("index-maintenance".to_owned());
    if let Some(size) = stack {
        builder = builder.stack_size(size);
    }
    builder.spawn(move || {
        let _death = WriterDeath::exit_process_maintenance();
        maintenance_loop(
            maintenance,
            &wiring,
            &coverage,
            gate.as_ref(),
            stop,
            boot_ms,
        );
    })
}

/// Cadence until the writer thread's next expiry pass: an enforcing pass that stopped on its budget retries at the pressure tick; a completed pass, a failed pass and a dry-run stop keep [`crate::index::EXPIRY_PASS_INTERVAL_MS`], because a dry run never drains and its retries would only repeat one hour of logging every minute.
#[must_use]
pub const fn next_expiry_pass_interval_ms(report: &crate::expiry::PassReport) -> i64 {
    if report.budget_hit && report.enforce {
        PRESSURE_TICK_MS
    } else {
        EXPIRY_PASS_INTERVAL_MS
    }
}

fn writer_loop(
    mut index: Index,
    droppable: &Receiver<IndexWrite>,
    guaranteed: &Receiver<IndexWrite>,
    coverage: &Coverage,
    stop_signal: Sender<()>,
) -> Index {
    loop {
        let first = match droppable.recv_timeout(WRITER_TICK) {
            Ok(write) => Some(write),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                let left = index::next_batch(None, droppable, guaranteed);
                index::apply_batch(&mut index, coverage, left);
                break;
            }
        };
        let batch = index::next_batch(first, droppable, guaranteed);
        index::apply_batch(&mut index, coverage, batch);
    }
    drop(stop_signal); // the maintenance thread wakes on this close and ends
    index
}

/// How long one maintenance turn waits for the writer to disconnect before re-checking the pass schedules; a pass never starts later than this tick past its schedule, and the stop itself arrives on the channel close, not on this tick.
const MAINTENANCE_TICK: Duration = Duration::from_secs(1);

fn maintenance_loop(
    mut index: Index,
    wiring: &ExpiryWiring,
    coverage: &Coverage,
    gate: Option<&GatePass>,
    stop: Receiver<()>,
    boot_ms: i64,
) {
    let mut next_pass_ms = boot_ms.saturating_add(EXPIRY_PASS_INTERVAL_MS);
    let mut next_strip_ms = boot_ms;
    let mut strip_shapes: HashSet<String> = HashSet::new();
    let mut next_pressure_ms = boot_ms;
    let mut next_gate_ms = boot_ms;
    let mut free_unreadable = false;
    loop {
        let now_ms = (wiring.clock)();
        if now_ms >= next_pass_ms {
            let outcome = crate::expiry::run_pass(
                &wiring.root,
                &mut index,
                now_ms,
                &wiring.class_days,
                wiring.enforce,
                &mut || (wiring.clock)(),
            );
            let interval_ms = outcome
                .as_ref()
                .map_or(EXPIRY_PASS_INTERVAL_MS, next_expiry_pass_interval_ms);
            next_pass_ms = now_ms.saturating_add(interval_ms);
            if let Err(error) = outcome {
                log_event("storage", "expiry-pass-failed", error);
            }
        }
        if now_ms >= next_strip_ms {
            next_strip_ms = now_ms.saturating_add(EXPIRY_PASS_INTERVAL_MS);
            // The pass logs every refusal and failure it hits; the maintenance loop has no reader for its counts.
            crate::strip_expiry::run_pass(
                &wiring.root,
                &index,
                wiring.enforce,
                now_ms,
                &wiring.class_days,
                &mut strip_shapes,
            );
        }
        if let Some(pass) = gate
            && now_ms >= next_gate_ms
        {
            next_gate_ms = now_ms.saturating_add(GATE_TICK_MS);
            pass.run(&mut index, coverage, now_ms);
        }
        if now_ms >= next_pressure_ms {
            next_pressure_ms = now_ms.saturating_add(PRESSURE_TICK_MS);
            match (wiring.free_space)(&wiring.root) {
                Err(source) => {
                    if !free_unreadable {
                        log_event("storage", "pressure-free-unreadable", source.kind());
                        free_unreadable = true;
                    }
                }
                Ok(free_bytes) => {
                    if free_unreadable {
                        log_event("storage", "pressure-free-readable", "");
                        free_unreadable = false;
                    }
                    let outcome = match gate {
                        Some(pass) => {
                            run_pressure_pass_gated(&mut index, now_ms, wiring, pass, free_bytes)
                        }
                        None => pressure::run_pressure_pass(
                            &wiring.root,
                            &mut index,
                            now_ms,
                            &wiring.class_days,
                            PressureBudget {
                                recording_cameras: wiring.recording_cameras,
                                free_bytes,
                            },
                            wiring.enforce,
                        ),
                    };
                    if let Err(error) = outcome {
                        log_event("storage", "pressure-pass-failed", error);
                    }
                }
            }
        }
        match stop.recv_timeout(MAINTENANCE_TICK) {
            Err(RecvTimeoutError::Disconnected) => break,
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
        }
    }
    drop(stop); // both halves of the stop channel are gone when this thread ends
}

/// One pressure pass with gating: the floor reserves captured event bytes, the recording cameras' ended-rows hour and the picture bytes of the last picture hour.
///
/// # Errors
/// [`crate::expiry::ExpiryError::ReadRows`] when the rows cannot be read.
pub fn run_pressure_pass_gated(
    index: &mut Index,
    now_ms: i64,
    wiring: &ExpiryWiring,
    gate: &GatePass,
    free_bytes: u64,
) -> Result<PassReport, crate::expiry::ExpiryError> {
    let events: HashSet<&str> = gate.gating.keys().map(String::as_str).collect();
    let rows = index
        .all_pieces()
        .map_err(|source| crate::expiry::ExpiryError::ReadRows { source })?;
    let ungated: Vec<PieceRow> = rows
        .iter()
        .filter(|row| !events.contains(row.camera.as_str()))
        .cloned()
        .collect();
    let ungated_floor = pressure::floor_bytes(
        &ungated,
        now_ms,
        wiring.recording_cameras.saturating_sub(events.len()),
    );
    let picture_floor = crate::strip_expiry::last_hour_bytes(
        &crate::strip_expiry::strip_hours(&wiring.root, &wiring.class_days),
        now_ms,
    );
    let floor = gate
        .events_floor_bytes(now_ms)
        .saturating_add(ungated_floor)
        .saturating_add(picture_floor);
    pressure::run_pass_with_floor(
        &wiring.root,
        index,
        now_ms,
        &wiring.class_days,
        PressureBudget {
            recording_cameras: wiring.recording_cameras,
            free_bytes,
        },
        pressure::PassControls {
            enforce: wiring.enforce,
            floor: Some(floor),
        },
    )
}

/// Warns when swap is enabled and the mount backing `staging_path` lacks `noswap`, naming the fix; a mount that cannot be identified stays quiet.
#[must_use]
pub fn swap_warning(staging_path: &Path, mountinfo: &str, swaps: &str) -> Option<String> {
    let swap_enabled = swaps.lines().skip(1).any(|line| !line.trim().is_empty());
    if !swap_enabled {
        return None;
    }
    let options = staging_mount_options(staging_path, mountinfo)?;
    if options.iter().any(|option| option == "noswap") {
        return None;
    }
    Some(
        "swap is enabled and the staging mount carries no noswap option: staged footage can be written to disk when the host swaps; mount storage.staging.path with noswap or disable swap"
            .to_owned(),
    )
}

/// [`swap_warning`] against the live `/proc/self/mountinfo` and `/proc/swaps`; a file the container cannot read answers `None`.
#[must_use]
pub fn swap_warning_at(staging_path: &Path) -> Option<String> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let swaps = fs::read_to_string("/proc/swaps").ok()?;
    swap_warning(staging_path, &mountinfo, &swaps)
}

fn staging_mount_options(staging: &Path, mountinfo: &str) -> Option<Vec<String>> {
    let staging = staging.to_string_lossy();
    let mut best: Option<(usize, Vec<String>)> = None;
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(mount_point), Some(mount_options)) = (fields.get(4), fields.get(5)) else {
            continue;
        };
        let prefix_match = if *mount_point == "/" {
            staging.starts_with('/')
        } else {
            staging.starts_with(&format!("{mount_point}/"))
        };
        if **mount_point != *staging && !prefix_match {
            continue;
        }
        let Some(sep) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        if fields.get(sep.saturating_add(1)) != Some(&"tmpfs") {
            continue;
        }
        let mut options: Vec<String> = mount_options.split(',').map(str::to_owned).collect();
        if let Some(super_options) = fields.get(sep.saturating_add(3)) {
            options.extend(super_options.split(',').map(str::to_owned));
        }
        if best
            .as_ref()
            .is_none_or(|(seen, _)| mount_point.len() > *seen)
        {
            best = Some((mount_point.len(), options));
        }
    }
    best.map(|(_, options)| options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn the_death_notice_fires_only_when_the_thread_unwinds() {
        let fired = Arc::new(AtomicBool::new(false));
        let hook = Arc::clone(&fired);
        let panicked = std::thread::spawn(move || {
            let _death = WriterDeath::new(move || hook.store(true, Ordering::SeqCst));
            panic!("the writer died");
        })
        .join()
        .is_err();
        assert!(panicked);
        assert!(fired.load(Ordering::SeqCst));

        let calm = Arc::new(AtomicBool::new(false));
        let hook = Arc::clone(&calm);
        std::thread::spawn(move || {
            let _death = WriterDeath::new(move || hook.store(true, Ordering::SeqCst));
        })
        .join()
        .expect("the thread ends normally");
        assert!(!calm.load(Ordering::SeqCst));
    }

    #[test]
    fn a_stalled_maintenance_pass_does_not_delay_index_writes() {
        let root =
            std::env::temp_dir().join(format!("corvette-writer-split-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).expect("temp root created");
        let path = root.join("index.sqlite");
        let index = Index::open(&path, &[("front".to_owned(), 4u32)]).expect("index opens");
        let maintenance = Index::open_secondary(&path).expect("the companion connection opens");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let wiring = ExpiryWiring {
            root: root.clone(),
            class_days: HashMap::new(),
            enforce: false,
            clock: Box::new(crate::recorder::PieceRecorder::wall_clock_ms),
            recording_cameras: 0,
            free_space: Box::new(move |_| {
                started_tx.send(()).expect("the test waits on this signal");
                std::thread::sleep(Duration::from_secs(2));
                Ok(u64::MAX)
            }),
        };
        let (rows, threads) = spawn_writer_with_gating(
            index,
            maintenance,
            64,
            wiring,
            Coverage::new(),
            None,
            WriterDeath::new(|| {}),
        )
        .expect("the index threads start");
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the pressure pass starts on the maintenance thread");
        let write_start = std::time::Instant::now();
        rows.send(IndexWrite::Piece(PieceRow {
            camera: "front".to_owned(),
            seq: 1,
            start_ms: 1_780_000_000_000,
            end_ms: 1_780_000_004_000,
            duration_s: 4.0,
            path: "recordings/front/1780000000000-1.mp4".to_owned(),
            size_bytes: 10,
            codec: "h264".to_owned(),
        }))
        .expect("the writer thread takes the piece while the pass sleeps");
        let observer = rusqlite::Connection::open(&path).expect("observer connection opens");
        let mut committed_ms = u128::MAX;
        loop {
            let count: i64 = observer
                .query_row(
                    "SELECT COUNT(*) FROM pieces WHERE camera = 'front'",
                    [],
                    |row| row.get(0),
                )
                .expect("pieces readable while the writer commits");
            if count > 0 {
                committed_ms = write_start.elapsed().as_millis();
                break;
            }
            if write_start.elapsed() >= Duration::from_millis(500) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            committed_ms < 500,
            "the piece committed after {committed_ms} ms; the writer thread must not wait for the maintenance pass",
        );
        drop(rows);
        threads
            .writer
            .join()
            .expect("the writer thread ends cleanly");
        threads
            .maintenance
            .join()
            .expect("the maintenance thread ends cleanly");
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dropping_the_senders_stops_and_joins_both_index_threads() {
        let root =
            std::env::temp_dir().join(format!("corvette-writer-stop-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).expect("temp root created");
        let path = root.join("index.sqlite");
        let index = Index::open(&path, &[("front".to_owned(), 4u32)]).expect("index opens");
        let maintenance = Index::open_secondary(&path).expect("the companion connection opens");
        let wiring = ExpiryWiring {
            root: root.clone(),
            class_days: HashMap::new(),
            enforce: false,
            clock: Box::new(crate::recorder::PieceRecorder::wall_clock_ms),
            recording_cameras: 0,
            free_space: Box::new(|_| Ok(u64::MAX)),
        };
        let (rows, threads) = spawn_writer_with_gating(
            index,
            maintenance,
            8,
            wiring,
            Coverage::new(),
            None,
            WriterDeath::new(|| {}),
        )
        .expect("the index threads start");
        drop(rows);
        threads
            .writer
            .join()
            .expect("the writer thread ends cleanly");
        // The join gets its own deadline so a stop that never arrives fails this test instead of hanging the suite.
        let (ended_tx, ended_rx) = std::sync::mpsc::channel();
        let maintenance = threads.maintenance;
        std::thread::spawn(move || {
            let ended_ok = maintenance.join().is_ok();
            ended_tx.send(ended_ok).ok();
        });
        assert!(
            ended_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the maintenance thread ends after the writer's senders drop"),
            "the maintenance thread ends cleanly"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_maintenance_start_failure_comes_back_as_an_error() {
        let root =
            std::env::temp_dir().join(format!("corvette-spawn-failure-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).expect("temp root created");
        let path = root.join("index.sqlite");
        let _index = Index::open(&path, &[("front".to_owned(), 4u32)]).expect("index opens");
        let maintenance = Index::open_secondary(&path).expect("the companion connection opens");
        let wiring = ExpiryWiring {
            root: root.clone(),
            class_days: HashMap::new(),
            enforce: false,
            clock: Box::new(crate::recorder::PieceRecorder::wall_clock_ms),
            recording_cameras: 0,
            free_space: Box::new(|_| Ok(u64::MAX)),
        };
        let (_stop_tx, stop_rx) = channel();
        let failure = spawn_maintenance_thread(
            maintenance,
            wiring,
            Coverage::new(),
            None,
            stop_rx,
            crate::recorder::PieceRecorder::wall_clock_ms(),
            Some(usize::MAX),
        )
        .expect_err("a maintenance stack no thread can take fails the start");
        assert_eq!(failure.kind(), std::io::ErrorKind::InvalidInput);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn captured_bytes_answer_only_once_an_hour_is_spanned() {
        let captured = CapturedBytes::default();
        captured.record("front", 10 * HOUR_MS, 5);
        assert_eq!(captured.hour_bytes("front", 10 * HOUR_MS + 1), None);
        captured.record("front", 11 * HOUR_MS, 7);
        assert_eq!(captured.hour_bytes("front", 11 * HOUR_MS), Some(7));
        assert_eq!(
            captured.hour_bytes("front", 11 * HOUR_MS + HOUR_MS / 2),
            Some(7)
        );
        captured.record("front", 12 * HOUR_MS, 9);
        assert_eq!(captured.hour_bytes("front", 12 * HOUR_MS), Some(9));
        assert_eq!(captured.hour_bytes("back", 12 * HOUR_MS), None);
    }

    #[test]
    fn the_staging_sweep_logs_one_end_line_per_sweep_and_rate_limits_progress() {
        let root =
            std::env::temp_dir().join(format!("corvette-startup-gate-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).expect("temp root created");
        let staging = root.join("staging");
        let cam_dir = staging.join("cam");
        fs::create_dir_all(&cam_dir).expect("camera staging dir created");
        for i in 0..3 {
            fs::write(cam_dir.join(format!("junk{i}")), b"x").expect("junk file written");
        }
        let mut index = index::Index::open(&root.join("index.sqlite"), &[("cam".to_string(), 10)])
            .expect("index opened");
        let seqs = index.allocator();
        let mut gating = HashMap::new();
        gating.insert(
            "cam".to_string(),
            crate::record_config::Gating {
                mode: crate::record_config::RecordMode::default(),
                keep: crate::record_config::RecordKeep::default(),
                keep_motion: false,
                pre_roll_seconds: 0,
                when_detection_down: crate::record_config::WhenDetectionDown::default(),
                gate_enforce: false,
            },
        );
        let pass = GatePass::new(
            staging,
            root.join("block"),
            gating,
            1 << 30,
            CapturedBytes::default(),
        );
        let ((), lines) = crate::supervise::captured_during(|| {
            pass.startup_sweep_with_interval(&mut index, &seqs, Duration::ZERO);
            pass.startup_sweep_with_interval(&mut index, &seqs, Duration::from_secs(100_000));
        });
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let ends: Vec<&String> = lines
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Info
                    && *component == corvette_log::Component::Staging
                    && sentence.starts_with("staging-sweep-end elapsed_ms=")
            })
            .map(|(_, _, sentence)| sentence)
            .collect();
        assert_eq!(ends.len(), 2, "one collapsed end line per sweep");
        assert!(
            ends.iter().all(|s| s.contains("files=3")),
            "both sweeps count the three files they found: {ends:?}"
        );
        assert!(
            lines
                .iter()
                .all(|(_, _, sentence)| !sentence.starts_with("staging-sweep-begin")),
            "the begin half is folded into the end line"
        );
        let progress: Vec<&String> = lines
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Info
                    && *component == corvette_log::Component::Staging
                    && sentence.starts_with("staging-sweep-progress ")
            })
            .map(|(_, _, sentence)| sentence)
            .collect();
        assert_eq!(
            progress.len(),
            3,
            "three files at the zero interval, none at the huge one"
        );
        assert!(progress.iter().any(|s| s.contains("done=3 ")
            && s.contains("total=3")
            && s.contains("remaining_estimate_s=")));
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_dry_run_logs_no_summary_no_would_drop_and_still_logs_a_move_failure() {
        use crate::record_config::{RecordMode, WhenDetectionDown};
        let camera = "gatenolog";
        let root = std::env::temp_dir().join(format!(
            "corvette-gate-nolog-{camera}-{}",
            std::process::id()
        ));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).expect("temp root created");
        let staging = root.join("staging");
        let dir = staging.join(camera);
        fs::create_dir_all(&dir).expect("staging dir created");
        for (seq, start_ms) in [(3u64, 1_000_000_i64), (4, 1_010_000)] {
            fs::write(
                dir.join(format!("{}-{seq}-{}.mp4", start_ms, start_ms + 100_000)),
                b"not-mp4",
            )
            .expect("junk piece written");
        }
        let mut gating_map = HashMap::new();
        gating_map.insert(
            camera.to_owned(),
            Gating {
                mode: RecordMode::Events,
                keep: RecordKeep::Detections,
                keep_motion: false,
                pre_roll_seconds: 5,
                when_detection_down: WhenDetectionDown::Drop,
                gate_enforce: false,
            },
        );
        let pass = GatePass::new(
            staging,
            root.join("block"),
            gating_map,
            1 << 30,
            CapturedBytes::default(),
        );
        let mut index = index::Index::open(&root.join("index.sqlite"), &[(camera.to_owned(), 4)])
            .expect("index opens");
        let (report, triples) =
            crate::supervise::captured_during(|| pass.run(&mut index, &Coverage::new(), 1_266_000));
        assert_eq!(
            report.would_drop, 2,
            "both pieces take the dry-run decision"
        );
        assert_eq!(report.failed, 2, "both junk pieces fail to move");
        assert!(
            !triples.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        assert!(
            triples.iter().any(
                |(level, component, sentence)| *level == corvette_log::Level::Error
                    && *component == corvette_log::Component::Gate
                    && sentence.starts_with(&format!("{camera}: gate-move-failed "))
            ),
            "a failing move still logs: {triples:?}"
        );
        assert!(
            triples
                .iter()
                .all(|(_, _, sentence)| !sentence.contains("gate-would-drop")
                    && !sentence.starts_with(&format!("{camera}: gate "))
                    && !sentence.starts_with("gate ")),
            "{triples:?}"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_cap_move_line_is_quiet_at_the_default_level_and_shown_at_debug() {
        use crate::record_config::{RecordMode, WhenDetectionDown};
        let camera = "gatecap";
        let root = std::env::temp_dir().join(format!(
            "corvette-gate-nolog-{camera}-{}",
            std::process::id()
        ));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).expect("temp root created");
        let staging = root.join("staging");
        let dir = staging.join(camera);
        fs::create_dir_all(&dir).expect("staging dir created");
        for (seq, start_ms) in [(3u64, 1_000_000_i64), (4, 1_010_000)] {
            fs::write(
                dir.join(format!("{}-{seq}-{}.mp4", start_ms, start_ms + 100_000)),
                b"not-mp4",
            )
            .expect("junk piece written");
        }
        let mut gating_map = HashMap::new();
        gating_map.insert(
            camera.to_owned(),
            Gating {
                mode: RecordMode::Events,
                keep: RecordKeep::Detections,
                keep_motion: false,
                pre_roll_seconds: 5,
                when_detection_down: WhenDetectionDown::Drop,
                gate_enforce: false,
            },
        );
        let pass = GatePass::new(
            staging,
            root.join("block"),
            gating_map,
            0,
            CapturedBytes::default(),
        );
        let mut index = index::Index::open(&root.join("index.sqlite"), &[(camera.to_owned(), 4)])
            .expect("index opens");
        let tick = |index: &mut index::Index| {
            crate::supervise::captured_during(|| pass.run(index, &Coverage::new(), 1_266_000))
        };
        let (quiet_report, quiet) = tick(&mut index);
        assert_eq!(quiet_report.would_drop, 2, "both pieces hit the cap");
        assert!(
            !quiet.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        assert!(
            quiet
                .iter()
                .all(|(_, _, sentence)| !sentence.contains("gate-cap-move")),
            "the per-piece cap move is a debug line: {quiet:?}"
        );
        corvette_log::set_level(corvette_log::Component::Gate, corvette_log::Level::Debug);
        let (loud_report, loud) = tick(&mut index);
        corvette_log::set_level(corvette_log::Component::Gate, corvette_log::Level::Info);
        assert_eq!(loud_report.would_drop, 2);
        assert!(
            !loud.is_empty(),
            "capture caught nothing at debug; the count below would be vacuous"
        );
        assert_eq!(
            loud.iter()
                .filter(
                    |(level, component, sentence)| *level == corvette_log::Level::Debug
                        && *component == corvette_log::Component::Gate
                        && sentence.starts_with(&format!("{camera}: gate-cap-move "))
                )
                .count(),
            2,
            "one debug line per capped piece"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_backwards_staged_name_is_refused_and_left_in_staging() {
        assert!(
            parse_staged_name("cam", "9-1-8.mp4").is_none(),
            "an end before its start is refused"
        );
        let root =
            std::env::temp_dir().join(format!("corvette-gate-backwards-{}", std::process::id()));
        fs::remove_dir_all(&root).ok();
        fs::create_dir_all(&root).expect("temp root created");
        let staging = root.join("staging");
        let cam_dir = staging.join("cam");
        fs::create_dir_all(&cam_dir).expect("camera staging dir created");
        fs::write(cam_dir.join("9-1-8.mp4"), b"x").expect("staged piece written");
        let mut index = index::Index::open(&root.join("index.sqlite"), &[("cam".to_string(), 10)])
            .expect("index opened");
        let seqs = index.allocator();
        let mut gating = HashMap::new();
        gating.insert(
            "cam".to_string(),
            crate::record_config::Gating {
                mode: crate::record_config::RecordMode::default(),
                keep: crate::record_config::RecordKeep::default(),
                keep_motion: false,
                pre_roll_seconds: 0,
                when_detection_down: crate::record_config::WhenDetectionDown::default(),
                gate_enforce: false,
            },
        );
        let pass = GatePass::new(
            staging,
            root.join("block"),
            gating,
            1 << 30,
            CapturedBytes::default(),
        );
        corvette_log::set_level(corvette_log::Component::Staging, corvette_log::Level::Debug);
        let ((), lines) = crate::supervise::captured_during(|| {
            pass.startup_sweep_with_interval(&mut index, &seqs, Duration::from_secs(100_000));
        });
        corvette_log::set_level(corvette_log::Component::Staging, corvette_log::Level::Info);
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        assert!(
            lines.iter().any(
                |(level, component, sentence)| *level == corvette_log::Level::Debug
                    && *component == corvette_log::Component::Staging
                    && *sentence == "cam: gate-leftover-unreadable 9-1-8.mp4"
            ),
            "the backwards name is refused with its skip line: {lines:?}"
        );
        assert!(
            cam_dir.join("9-1-8.mp4").is_file(),
            "the refused file stays in staging"
        );
        assert!(
            index.all_pieces().expect("rows read").is_empty(),
            "no row is stored"
        );
        fs::remove_dir_all(&root).expect("temp root removed");
    }
}
