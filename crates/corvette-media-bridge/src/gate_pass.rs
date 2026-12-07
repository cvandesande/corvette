//! Runs the gating decisions on the index-writer thread: the 5 s pass over the staging directory, the start-up leftover move, the captured-bytes counter the pressure sizing reads, and the swap warning that guards the memory staging mount.

use crate::coverage::Coverage;
use crate::expiry::PassReport;
use crate::gate::{self, Decision, GateInputs, StagedPiece};
use crate::index::{
    self, EXPIRY_PASS_INTERVAL_MS, ExpiryWiring, Index, IndexWrite, PieceRow, ReviewOverlap,
    SeqAllocator,
};
use crate::pressure::{self, PressureBudget};
use crate::record_config::{Gating, RecordKeep};
use crate::scrub_pictures::{RunState, ScrubLedger};
use crate::staging_move::{self, MoveError, MoveOutcome, StagedFile};
use crate::startup;
use crate::supervise::log_event;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

const WRITER_TICK: Duration = Duration::from_secs(5);
const GATE_TICK_MS: i64 = 5_000;
const PRESSURE_TICK_MS: i64 = 60_000;
const HOUR_MS: i64 = 3_600_000;

/// Runs the writer loop's panic notice on the process: the writer owns every move and drop, so a dead writer would stall recording without ending the process for the platform to restart.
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

    /// Builds the production notice: log and exit nonzero so the platform restarts the process.
    #[must_use]
    pub fn exit_process() -> Self {
        Self::new(|| {
            log_event(
                "index",
                "writer-panic-exit",
                "index writer panicked; exiting",
            );
            std::process::exit(1);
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

/// Minimum time between two summary lines for one camera, in milliseconds.
pub const GATE_SUMMARY_INTERVAL_MS: i64 = 300_000;

/// One camera's cumulative gate counters, the counters as of its last line, and its would-drop sample bookkeeping.
#[derive(Debug, Default)]
struct CameraSummary {
    totals: (u64, u64, u64, u64, u64),
    last_line: (u64, u64, u64, u64, u64),
    last_line_ms: Option<i64>,
    would_drop_since_line: u64,
    sample_logged: bool,
}

/// The staged tree, the block root, one camera's gating and the staging byte cap: everything one writer-thread pass reads and moves.
#[derive(Debug)]
pub struct GatePass {
    staging_root: PathBuf,
    block_root: PathBuf,
    gating: HashMap<String, Gating>,
    max_staged_bytes: u64,
    captured: CapturedBytes,
    scrub_ledger: Option<ScrubLedger>,
    staging_unreadable: Mutex<HashSet<String>>,
    summaries: Mutex<HashMap<String, CameraSummary>>,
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
            scrub_ledger: None,
            staging_unreadable: Mutex::new(HashSet::new()),
            summaries: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn with_scrub_ledger(mut self, ledger: ScrubLedger) -> Self {
        self.scrub_ledger = Some(ledger);
        self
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

    /// One gating tick over every events camera, oldest staged piece first; returns the counts for the caller's logs and tests.
    pub fn run(&self, index: &mut Index, coverage: &Coverage, now_ms: i64) -> GateTickReport {
        let mut report = GateTickReport::default();
        let mut remaining: Vec<StagedEntry> = Vec::new();
        for (camera, gating) in &self.gating {
            let (camera_report, staged) = self.run_camera(index, coverage, now_ms, camera, gating);
            remaining.extend(staged);
            report.moved += camera_report.moved;
            report.dropped += camera_report.dropped;
            report.would_drop += camera_report.would_drop;
            report.waiting += camera_report.waiting;
            report.failed += camera_report.failed;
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
        let step = startup::Step::begin("staging", "staging-sweep", startup::STAGING_SWEEP_DOING);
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
            files_seen += total;
            let mut progress = startup::PassProgress::new(
                "staging",
                "staging-sweep-progress",
                startup::STAGING_SWEEP_DOING,
                progress_interval,
            );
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
        let mut would_drop_first: Option<(u64, i64)> = None;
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
            if self.defer_for_picture(decision, &entry.piece, gating, now_ms) {
                report.waiting += 1;
                continue;
            }
            match decision {
                Decision::Keep(_) => {
                    self.act_move(index, &mut report, entry, None);
                }
                Decision::WouldDrop => {
                    report.would_drop += 1;
                    if would_drop_first.is_none() {
                        would_drop_first = Some((entry.piece.seq, entry.piece.start_ms));
                    }
                    self.act_move(index, &mut report, entry, None);
                }
                Decision::Drop => match fs::remove_file(&entry.path) {
                    Ok(()) => {
                        report.dropped += 1;
                        log_event(
                            camera,
                            "gate-drop",
                            format!("seq={} start={}", entry.piece.seq, entry.piece.start_ms),
                        );
                    }
                    Err(error) => {
                        report.failed += 1;
                        log_event(
                            camera,
                            "gate-drop-failed",
                            format!("{}: {error}", entry.path.display()),
                        );
                    }
                },
                Decision::Wait => report.waiting += 1,
            }
        }
        let remaining: Vec<StagedEntry> = staged
            .into_iter()
            .filter(|entry| entry.path.is_file())
            .collect();
        self.log_gate_summary(camera, now_ms, &report, would_drop_first);
        (report, remaining)
    }

    /// One ledger check or flip per piece: a piece whose decision takes it out of staging waits while its picture run is `pending`, and past the grace deadline the pass marks the entry failed and lets the piece go, so the wait can never extend staging time past settle plus grace.
    fn defer_for_picture(
        &self,
        decision: Decision,
        piece: &StagedPiece,
        gating: &Gating,
        now_ms: i64,
    ) -> bool {
        if matches!(decision, Decision::Wait) {
            return false;
        }
        let Some(ledger) = &self.scrub_ledger else {
            return false;
        };
        if ledger.state(&piece.camera, piece.seq) != Some(RunState::Pending) {
            return false;
        }
        if now_ms < piece.grace_deadline(gating) {
            return true;
        }
        if ledger.mark_failed(&piece.camera, piece.seq) {
            let detail = format!("seq={} start={}", piece.seq, piece.start_ms);
            log_event(&piece.camera, "scrub-picture-timeout", detail);
        }
        false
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

    /// Updates the camera's cumulative gate counters and logs the rate-limited summary and would-drop sample lines.
    fn log_gate_summary(
        &self,
        camera: &str,
        now_ms: i64,
        report: &GateTickReport,
        would_drop_first: Option<(u64, i64)>,
    ) {
        let mut summaries = self
            .summaries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let state = summaries.entry(camera.to_owned()).or_default();
        state.totals = (
            state.totals.0 + report.dropped as u64,
            state.totals.1 + report.moved as u64,
            state.totals.2 + report.would_drop as u64,
            state.totals.3 + report.waiting as u64,
            state.totals.4 + report.failed as u64,
        );
        let changed = state.totals != state.last_line;
        let failed_rose = state.totals.4 > state.last_line.4;
        let due = state
            .last_line_ms
            .is_none_or(|t| now_ms >= t.saturating_add(GATE_SUMMARY_INTERVAL_MS));
        if changed && (due || failed_rose) {
            let interval_s = state.last_line_ms.map_or(0, |t| (now_ms - t).max(0) / 1000);
            log_event(
                camera,
                "gate",
                format!(
                    "dropped={} moved={} would_drop={} waiting={} failed={} interval_s={}",
                    state.totals.0,
                    state.totals.1,
                    state.totals.2,
                    state.totals.3,
                    state.totals.4,
                    interval_s
                ),
            );
            state.last_line_ms = Some(now_ms);
            state.last_line = state.totals;
            state.sample_logged = false;
            state.would_drop_since_line = 0;
        }
        if report.would_drop > 0 {
            state.would_drop_since_line += report.would_drop as u64;
            if !state.sample_logged {
                state.sample_logged = true;
                if let Some((seq, start_ms)) = would_drop_first {
                    log_event(
                        camera,
                        "gate-would-drop",
                        format!(
                            "seq={seq} start={start_ms} count={}",
                            state.would_drop_since_line
                        ),
                    );
                }
            }
        }
        drop(summaries);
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
            Ok(MoveOutcome::Moved | MoveOutcome::AlreadyPresent) => report.moved += 1,
            Err(error) => {
                report.failed += 1;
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
}

// The index writer thread and the start-up leftover move are the only callers, so only that thread ever inserts a piece row here.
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

/// Runs [`crate::index::spawn_writer_with_expiry`]'s loop with the gating pass and a panic notice for the writer thread; `gate: None` keeps the ungated expiry-and-pressure loop byte for byte.
#[must_use]
pub fn spawn_writer_with_gating(
    index: Index,
    capacity: usize,
    wiring: ExpiryWiring,
    coverage: Coverage,
    gate: Option<GatePass>,
    writer_death: WriterDeath,
) -> (SyncSender<IndexWrite>, JoinHandle<Index>) {
    let (sender, receiver) = sync_channel(capacity);
    let handle = std::thread::spawn(move || {
        let _death = writer_death;
        writer_loop(index, &receiver, &wiring, &coverage, gate.as_ref())
    });
    (sender, handle)
}

fn writer_loop(
    mut index: Index,
    receiver: &Receiver<IndexWrite>,
    wiring: &ExpiryWiring,
    coverage: &Coverage,
    gate: Option<&GatePass>,
) -> Index {
    let mut next_pass_ms = (wiring.clock)().saturating_add(EXPIRY_PASS_INTERVAL_MS);
    let mut next_pressure_ms = (wiring.clock)();
    let mut next_gate_ms = (wiring.clock)();
    let mut free_unreadable = false;
    loop {
        match receiver.recv_timeout(WRITER_TICK) {
            Ok(write) => index::apply_write(&mut index, coverage, write),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now_ms = (wiring.clock)();
        if now_ms >= next_pass_ms {
            next_pass_ms = now_ms.saturating_add(EXPIRY_PASS_INTERVAL_MS);
            if let Err(error) = crate::expiry::run_pass(
                &wiring.root,
                &mut index,
                now_ms,
                &wiring.retention_days,
                &wiring.event_retention_days,
                wiring.enforce,
            ) {
                log_event("storage", "expiry-pass-failed", error);
            }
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
                            &wiring.retention_days,
                            &wiring.event_retention_days,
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
    }
    index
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
    let picture_floor = index
        .scrub_store()
        .map_or(0, |store| store.last_hour_bytes(now_ms));
    let floor = gate
        .events_floor_bytes(now_ms)
        .saturating_add(ungated_floor)
        .saturating_add(picture_floor);
    pressure::run_pass_with_floor(
        &wiring.root,
        index,
        now_ms,
        &wiring.retention_days,
        &wiring.event_retention_days,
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
        if fields.get(sep + 1) != Some(&"tmpfs") {
            continue;
        }
        let mut options: Vec<String> = mount_options.split(',').map(str::to_owned).collect();
        if let Some(super_options) = fields.get(sep + 3) {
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
    fn the_staging_sweep_logs_begin_then_end_and_rate_limits_progress() {
        let root =
            std::env::temp_dir().join(format!("corvette-startup-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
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
        let logs_before = crate::supervise::captured_logs();
        pass.startup_sweep_with_interval(&mut index, &seqs, Duration::ZERO);
        pass.startup_sweep_with_interval(&mut index, &seqs, Duration::from_secs(100_000));
        let logs: Vec<String> = crate::supervise::captured_logs()
            .into_iter()
            .skip(logs_before.len())
            .collect();
        let begin = logs
            .iter()
            .position(|l| l.contains("event=staging-sweep-begin "))
            .expect("begin");
        let end = logs
            .iter()
            .rposition(|l| l.contains("event=staging-sweep-end "))
            .expect("end");
        assert!(begin < end);
        assert!(
            logs[begin].contains("staged") && logs[begin].contains("recording volume"),
            "{}",
            logs[begin]
        );
        assert!(
            logs[end].contains("elapsed_ms=") && logs[end].contains("files=3"),
            "{}",
            logs[end]
        );
        assert_eq!(
            logs.iter()
                .filter(|l| l.contains("event=staging-sweep-progress "))
                .count(),
            3,
            "three files at the zero interval, none at the huge one"
        );
        assert!(logs.iter().any(|l| l.contains("done=3 ")
            && l.contains("total=3")
            && l.contains("remaining_estimate_s=")));
        fs::remove_dir_all(&root).expect("temp root removed");
    }

    fn summary_field(
        camera: &str,
    ) -> (
        GatePass,
        index::Index,
        crate::coverage::Coverage,
        std::path::PathBuf,
    ) {
        use crate::coverage::Coverage;
        use crate::record_config::{Gating, RecordKeep, RecordMode, WhenDetectionDown};
        let root = std::env::temp_dir().join(format!(
            "corvette-gate-summary-{camera}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root created");
        let mut gating = Gating {
            mode: RecordMode::Events,
            keep: RecordKeep::Detections,
            keep_motion: false,
            pre_roll_seconds: 5,
            when_detection_down: WhenDetectionDown::Keep,
            gate_enforce: true,
        };
        if camera != "gatesumwait" {
            gating.when_detection_down = WhenDetectionDown::Drop;
            gating.gate_enforce = false;
        }
        let mut gating_map = HashMap::new();
        gating_map.insert(camera.to_owned(), gating);
        let pass = GatePass::new(
            root.join("staging"),
            root.join("block"),
            gating_map,
            1 << 30,
            CapturedBytes::default(),
        );
        let index = index::Index::open(&root.join("index.sqlite"), &[(camera.to_owned(), 4)])
            .expect("index opens");
        (pass, index, Coverage::new(), root)
    }

    fn stage_junk_piece(
        root: &std::path::Path,
        camera: &str,
        seq: u64,
        start_ms: i64,
        end_ms: i64,
    ) {
        let dir = root.join("staging").join(camera);
        fs::create_dir_all(&dir).expect("staging dir created");
        fs::write(
            dir.join(format!("{start_ms}-{seq}-{end_ms}.mp4")),
            b"not-mp4",
        )
        .expect("junk piece written");
    }

    fn gate_lines(unit: &str) -> Vec<String> {
        crate::supervise::captured_logs()
            .into_iter()
            .filter(|line| line.contains(&format!("unit=\"{unit}\" event=gate ")))
            .collect()
    }

    #[test]
    fn waiting_only_changes_log_once_per_interval_and_silently_between() {
        let (pass, mut index, coverage, root) = summary_field("gatesumwait");
        stage_junk_piece(&root, "gatesumwait", 1, 1_000_000, 1_600_000);
        let _ = pass.run_camera(
            &mut index,
            &coverage,
            1_100_000,
            "gatesumwait",
            pass.gating.get("gatesumwait").expect("gating present"),
        );
        assert_eq!(
            gate_lines("gatesumwait").len(),
            1,
            "the first waiting tick logs"
        );
        let _ = pass.run_camera(
            &mut index,
            &coverage,
            1_160_000,
            "gatesumwait",
            pass.gating.get("gatesumwait").expect("gating present"),
        );
        assert_eq!(
            gate_lines("gatesumwait").len(),
            1,
            "a waiting change inside the interval is silent"
        );
        let _ = pass.run_camera(
            &mut index,
            &coverage,
            1_410_000,
            "gatesumwait",
            pass.gating.get("gatesumwait").expect("gating present"),
        );
        let lines = gate_lines("gatesumwait");
        assert_eq!(
            lines.len(),
            2,
            "the pending waiting change surfaces after the interval"
        );
        assert!(
            lines[1].contains("waiting=3") && lines[1].contains("interval_s=310"),
            "{}",
            lines[1]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_rise_logs_immediately_inside_the_interval() {
        let (pass, mut index, coverage, root) = summary_field("gatesumfail");
        stage_junk_piece(&root, "gatesumfail", 2, 1_000_000, 1_100_000);
        let _ = pass.run_camera(
            &mut index,
            &coverage,
            1_050_000,
            "gatesumfail",
            pass.gating.get("gatesumfail").expect("gating present"),
        );
        let _ = pass.run_camera(
            &mut index,
            &coverage,
            1_256_000,
            "gatesumfail",
            pass.gating.get("gatesumfail").expect("gating present"),
        );
        let lines = gate_lines("gatesumfail");
        assert_eq!(
            lines.len(),
            2,
            "the failed rise logs its own line inside the interval"
        );
        assert!(
            lines[1].contains("failed=1") && lines[1].contains("interval_s=206"),
            "{}",
            lines[1]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn would_drop_pieces_log_one_sample_with_the_running_count() {
        let (pass, mut index, coverage, root) = summary_field("gatesumwd");
        stage_junk_piece(&root, "gatesumwd", 3, 1_000_000, 1_100_000);
        stage_junk_piece(&root, "gatesumwd", 4, 1_010_000, 1_110_000);
        let _ = pass.run_camera(
            &mut index,
            &coverage,
            1_266_000,
            "gatesumwd",
            pass.gating.get("gatesumwd").expect("gating present"),
        );
        let samples: Vec<String> = crate::supervise::captured_logs()
            .into_iter()
            .filter(|l| l.contains("unit=\"gatesumwd\" event=gate-would-drop "))
            .collect();
        assert_eq!(samples.len(), 1, "two pieces, one sample line");
        assert!(
            samples[0].contains("seq=3")
                && samples[0].contains("start=1000000")
                && samples[0].contains("count=2"),
            "{}",
            samples[0]
        );
        let lines = gate_lines("gatesumwd");
        assert!(
            lines.last().is_some_and(|l| l.contains("would_drop=2")),
            "{lines:?}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
