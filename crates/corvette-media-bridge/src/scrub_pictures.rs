//! One `ffmpeg` child at a time turns a closed piece into its scrub picture file, owns the queue and ledger of pending runs, keeps the byte tally pressure plans from, expires picture hours past retention, removes hours pressure handed off, and backfills missing pictures.

use crate::expiry::{ClassSeqs, class_membership, is_expired, visible_piece_path};
use crate::index::{ClassDays, Index, PieceRow};
use crate::piece_walk::{self, PieceSamples};
use crate::record_config::Decode;
use crate::recorder::PieceRecorder;
use crate::startup::{self, PassProgress};
use crate::supervise::log_event;
use crate::utc::{hour_start_ms, utc_parts};
use corvette_api::scrub;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::hash::BuildHasher;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError, sync_channel,
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// An offer past this bound is refused and the piece keeps no pictures.
pub const QUEUE_CAPACITY: usize = 256;
pub const CHILD_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_PROGRAM: &str = "ffmpeg";
/// The priority wrapper: a lower priority keeps a picture run from taking CPU from the recorder.
pub const NICE_PROGRAM: &str = "/usr/bin/nice";

const NICE_ADJUSTMENT: &str = "19";
const PICTURE_WIDTH: &str = "320";
const JPEG_QUALITY: &str = "10";
const PART_DIR: &str = ".part";
const TREE_DIR: &str = "scrub";
const CHILD_POLL: Duration = Duration::from_millis(25);
const QUEUE_POLL: Duration = Duration::from_millis(250);
const MAX_PICTURE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHILD_DETAIL_BYTES: usize = 4096;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const MILLIS_PER_SECOND: u64 = 1_000;
const HOUR_MS: i64 = 3_600_000;
/// The marker an hour carries in each class it touches, so [`crate::expiry::is_expired`] decides it by the piece rule.
pub(crate) const HOUR_KEEP_SEQ: u64 = u64::MAX;
const INDEX_NAME: &str = "index.sqlite";
const EXPIRY_PERIOD: Duration = Duration::from_hours(1);
const BACKFILL_REFILL_PERIOD: Duration = Duration::from_mins(5);

#[derive(Clone, Debug)]
pub struct ScrubJob {
    pub camera: String,
    pub seq: u64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub staged: Option<PathBuf>,
    pub block: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Pending,
    Failed,
}

/// `(camera, sequence)` to run state; the mutex is never held across a run.
#[derive(Clone, Debug, Default)]
pub struct ScrubLedger {
    runs: Arc<Mutex<HashMap<(String, u64), RunState>>>,
}

impl ScrubLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn runs(&self) -> MutexGuard<'_, HashMap<(String, u64), RunState>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn mark_pending(&self, camera: &str, seq: u64) {
        self.runs()
            .insert((camera.to_owned(), seq), RunState::Pending);
    }

    #[must_use]
    pub fn state(&self, camera: &str, seq: u64) -> Option<RunState> {
        self.runs().get(&(camera.to_owned(), seq)).copied()
    }

    #[must_use]
    pub fn mark_failed(&self, camera: &str, seq: u64) -> bool {
        let mut runs = self.runs();
        match runs.get(&(camera.to_owned(), seq)) {
            Some(RunState::Pending) => {
                runs.insert((camera.to_owned(), seq), RunState::Failed);
                true
            }
            Some(RunState::Failed) | None => false,
        }
    }

    pub fn remove(&self, camera: &str, seq: u64) {
        self.runs().remove(&(camera.to_owned(), seq));
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.runs().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug)]
pub struct ScrubSender {
    queue: SyncSender<ScrubJob>,
    ledger: ScrubLedger,
}

impl ScrubSender {
    #[must_use]
    pub const fn ledger(&self) -> &ScrubLedger {
        &self.ledger
    }

    /// A full queue means no job, no ledger entry and `false`.
    #[must_use]
    pub fn submit(&self, job: ScrubJob) -> bool {
        let key = (job.camera.clone(), job.seq);
        match self.queue.try_send(job) {
            Ok(()) => {
                // The entry lands after the send: a run that finishes first can leave one stale pending entry.
                self.ledger.runs().insert(key, RunState::Pending);
                true
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    }
}

#[must_use]
pub fn queue() -> (ScrubSender, Receiver<ScrubJob>) {
    let (queue, receiver) = sync_channel(QUEUE_CAPACITY);
    let sender = ScrubSender {
        queue,
        ledger: ScrubLedger::new(),
    };
    (sender, receiver)
}

#[derive(Clone, Debug)]
pub struct CameraPictures {
    pub pictures_per_second: u32,
    pub class_days: ClassDays,
    pub decode: Decode,
    pub render_node: String,
}

#[derive(Clone, Debug)]
pub struct ScrubSettings {
    pub root: PathBuf,
    pub cameras: HashMap<String, CameraPictures>,
    pub ffmpeg_program: PathBuf,
    pub nice_program: PathBuf,
    pub child_timeout: Duration,
    pub enforce: bool,
    pub clock: fn() -> i64,
    pub store: ScrubStore,
}

impl ScrubSettings {
    #[must_use]
    pub fn new(root: PathBuf, cameras: HashMap<String, CameraPictures>) -> Self {
        Self {
            root,
            cameras,
            ffmpeg_program: PathBuf::from(DEFAULT_PROGRAM),
            nice_program: PathBuf::from(NICE_PROGRAM),
            child_timeout: CHILD_TIMEOUT,
            enforce: false,
            clock: PieceRecorder::wall_clock_ms,
            store: ScrubStore::default(),
        }
    }
}

/// One picture hour with its bytes, shaped so a pressure plan can weigh it against pieces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureHour {
    pub camera: String,
    pub hour_start_ms: i64,
    pub hour_end_ms: i64,
    pub bytes: u64,
}

/// The view of the `scrub/` tree shared by the picture thread and the writer thread: picture bytes per camera per hour keyed by hour end, and the hours pressure handed off for the picture thread to remove. The picture thread tallies it (one walk at start, then every write and removal); the writer thread plans from it and hands off.
#[derive(Clone, Debug, Default)]
pub struct ScrubStore {
    hours: Arc<Mutex<HashMap<String, BTreeMap<i64, u64>>>>,
    planned: Arc<Mutex<BTreeSet<(String, i64)>>>,
    class_days: HashMap<String, ClassDays>,
    mismatch_lines: Arc<Mutex<HashMap<String, (i64, u64)>>>,
}

/// Minimum time between two mismatch lines for one camera, in milliseconds.
pub const MISMATCH_INTERVAL_MS: i64 = 300_000;

impl ScrubStore {
    #[must_use]
    pub fn new(class_days: HashMap<String, ClassDays>) -> Self {
        Self {
            hours: Arc::new(Mutex::new(HashMap::new())),
            planned: Arc::new(Mutex::new(BTreeSet::new())),
            class_days,
            mismatch_lines: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn hours(&self) -> MutexGuard<'_, HashMap<String, BTreeMap<i64, u64>>> {
        self.hours.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn planned(&self) -> MutexGuard<'_, BTreeSet<(String, i64)>> {
        self.planned.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn replace(&self, walked: Vec<(String, i64, u64)>) {
        let mut hours = self.hours();
        hours.clear();
        for (camera, hour_end, bytes) in walked {
            hours.entry(camera).or_default().insert(hour_end, bytes);
        }
    }

    pub fn record_write(&self, camera: &str, hour_end: i64, bytes: u64) {
        self.hours()
            .entry(camera.to_owned())
            .or_default()
            .entry(hour_end)
            .and_modify(|held| *held = held.saturating_add(bytes))
            .or_insert(bytes);
    }

    pub fn forget_hour(&self, camera: &str, hour_end: i64) {
        if let Some(hours) = self.hours().get_mut(camera) {
            hours.remove(&hour_end);
        }
        self.planned().remove(&(camera.to_owned(), hour_end));
    }

    #[must_use]
    pub fn hour_bytes(&self, camera: &str, hour_end: i64) -> Option<u64> {
        self.hours()
            .get(camera)
            .and_then(|hours| hours.get(&hour_end).copied())
    }

    /// Picture bytes in hours ending within the last hour, the amount every pressure reserve grows by.
    #[must_use]
    pub fn last_hour_bytes(&self, now_ms: i64) -> u64 {
        let since = now_ms.saturating_sub(HOUR_MS);
        self.hours()
            .values()
            .flat_map(|hours| hours.iter())
            .filter(|(hour_end, _)| **hour_end > since)
            .map(|(_, bytes)| *bytes)
            .fold(0, u64::saturating_add)
    }

    #[must_use]
    pub fn hours_snapshot(&self) -> Vec<PictureHour> {
        let mut hours: Vec<PictureHour> = self
            .hours()
            .iter()
            .flat_map(|(camera, by_end)| {
                by_end.iter().map(|(hour_end, bytes)| PictureHour {
                    camera: camera.clone(),
                    hour_start_ms: hour_end.saturating_sub(HOUR_MS),
                    hour_end_ms: *hour_end,
                    bytes: *bytes,
                })
            })
            .collect();
        hours.sort_by(|a, b| {
            (a.hour_end_ms, a.camera.as_str()).cmp(&(b.hour_end_ms, b.camera.as_str()))
        });
        hours
    }

    /// The per-camera class windows the hour rule is decided by.
    #[must_use]
    pub const fn class_days(&self) -> &HashMap<String, ClassDays> {
        &self.class_days
    }

    pub fn hand_off(&self, hours: impl IntoIterator<Item = PictureHour>) {
        let mut planned = self.planned();
        for hour in hours {
            planned.insert((hour.camera, hour.hour_end_ms));
        }
    }

    #[must_use]
    pub fn take_planned(&self) -> Vec<(String, i64)> {
        let mut planned = self.planned();
        let taken = planned.iter().cloned().collect();
        planned.clear();
        taken
    }
}

/// The picture thread: one job at a time until every queue sender is gone.
///
/// One child at a time, killed at `settings.child_timeout`; the only remover of ledger entries and
/// of anything under `scrub/`. Tallies the tree into `settings.store` at start, then keeps it true
/// on every publish and removal. Between runs it removes the hours pressure handed off, expires
/// picture hours every [`EXPIRY_PERIOD`], and, only while the live queue is empty, takes one
/// backfill piece at a time, newest first.
pub fn run(queue: &Receiver<ScrubJob>, settings: &ScrubSettings, ledger: &ScrubLedger) {
    settings
        .store
        .replace(tally_picture_bytes(&settings.root, &settings.cameras));
    let mut streaks: HashSet<String> = HashSet::new();
    let mut tree_shapes: HashSet<String> = HashSet::new();
    let mut backfill = Backfill::default();
    let mut next_expiry = Instant::now();
    loop {
        remove_planned_hours(&settings.root, &settings.store);
        let job = match queue.recv_timeout(QUEUE_POLL) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => {
                let now_ms = (settings.clock)();
                if Instant::now() >= next_expiry {
                    next_expiry = Instant::now() + EXPIRY_PERIOD;
                    let _ = run_expiry_pass(
                        &settings.root,
                        &settings.cameras,
                        &settings.store,
                        settings.enforce,
                        now_ms,
                        &mut tree_shapes,
                    );
                }
                match backfill.next_job(queue, settings, now_ms) {
                    Some(job) => job,
                    None => continue,
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if ledger.state(&job.camera, job.seq) == Some(RunState::Failed) {
            ledger.remove(&job.camera, job.seq);
            continue;
        }
        match run_job(&job, settings) {
            Ok(()) => {
                streaks.remove(&job.camera);
            }
            Err(detail) => {
                if streaks.insert(job.camera.clone()) {
                    log_event(&job.camera, "scrub-failed", detail);
                }
            }
        }
        ledger.remove(&job.camera, job.seq);
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExpiryReport {
    pub removed_hours: usize,
    pub refused_cameras: usize,
}

/// The classes touching each hour of the picture tree: a class touches every hour a piece it flags overlaps, so [`crate::expiry::is_expired`] decides the hour by the same rule as a piece; rows of cameras missing from `class_days` are skipped.
pub(crate) fn hour_keeps_by_class<S: BuildHasher, T: BuildHasher>(
    class_days: &HashMap<String, ClassDays, S>,
    class_seq: &HashMap<String, ClassSeqs, T>,
    rows: &[PieceRow],
) -> HashMap<String, BTreeMap<i64, ClassSeqs>> {
    let mut hour_keeps: HashMap<String, BTreeMap<i64, ClassSeqs>> = HashMap::new();
    for row in rows {
        let Some(seqs) = class_seq.get(row.camera.as_str()) else {
            continue;
        };
        if !(seqs.detection.contains(&row.seq)
            || seqs.alert.contains(&row.seq)
            || seqs.motion.contains(&row.seq))
            || !class_days.contains_key(row.camera.as_str())
        {
            continue;
        }
        let keeps = hour_keeps.entry(row.camera.clone()).or_default();
        let last_hour_end = hour_end_ms(row.end_ms.saturating_sub(1));
        let mut hour_end = hour_end_ms(row.start_ms);
        while hour_end <= last_hour_end {
            if seqs.detection.contains(&row.seq) {
                keeps
                    .entry(hour_end)
                    .or_default()
                    .detection
                    .insert(HOUR_KEEP_SEQ);
            }
            if seqs.alert.contains(&row.seq) {
                keeps
                    .entry(hour_end)
                    .or_default()
                    .alert
                    .insert(HOUR_KEEP_SEQ);
            }
            if seqs.motion.contains(&row.seq) {
                keeps
                    .entry(hour_end)
                    .or_default()
                    .motion
                    .insert(HOUR_KEEP_SEQ);
            }
            let Some(next_hour) = hour_end.checked_add(HOUR_MS) else {
                break;
            };
            hour_end = next_hour;
        }
    }
    hour_keeps
}

/// The hour keeps for the picture thread's cameras, read through [`crate::expiry::class_membership`] and the index's pieces. `None` when either read fails.
fn hour_class_keeps<S: BuildHasher>(
    index: &Index,
    now_ms: i64,
    cameras: &HashMap<String, CameraPictures, S>,
) -> Option<HashMap<String, BTreeMap<i64, ClassSeqs>>> {
    let class_days: HashMap<String, ClassDays> = cameras
        .iter()
        .map(|(name, settings)| (name.clone(), settings.class_days))
        .collect();
    let (class_seq, rows) = class_membership(index, now_ms, &class_days)
        .ok()
        .zip(index.all_pieces().ok())?;
    Some(hour_keeps_by_class(&class_days, &class_seq, &rows))
}

/// Removes whole hour directories under `scrub/` that no class still keeps over the hour's span — the shared keep-until rule through [`crate::expiry::is_expired`], with the hour touched by a class when one of its pieces is flagged by that class — keeping forever when every window is `0` and touching nothing while `enforce` is off; a pass removing more than 90 percent of a camera's hours is refused and logged so a clock jump cannot wipe the tree; cameras without picture settings and names that do not parse as the layout are left alone, and every removal is forgotten from `store`. An unreadable index ends the pass touching nothing: membership cannot be decided without it.
#[must_use]
pub fn run_expiry_pass<S: BuildHasher>(
    root: &Path,
    cameras: &HashMap<String, CameraPictures, S>,
    store: &ScrubStore,
    enforce: bool,
    now_ms: i64,
    tree_shapes: &mut HashSet<String, S>,
) -> ExpiryReport {
    let mut report = ExpiryReport::default();
    if !enforce {
        return report;
    }
    let tree = root.join(TREE_DIR);
    let camera_dirs = match fs::read_dir(&tree) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return report,
        Err(source) => {
            log_event(
                "scrub",
                "scrub-expiry-failed",
                format!("{}: {source}", tree.display()),
            );
            return report;
        }
    };
    let mut names: Vec<String> = Vec::new();
    for entry in camera_dirs {
        let entry = match entry {
            Ok(entry) => entry,
            Err(source) => {
                let detail = format!("entry {}: {source}", tree.display());
                log_event("scrub", "scrub-expiry-failed", detail);
                continue;
            }
        };
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
            Ok(_) => {}
            Err(source) => {
                let detail = format!("{}: {source}", entry.path().display());
                log_event("scrub", "scrub-expiry-failed", detail);
            }
        }
    }
    names.sort();
    let unreadable = || {
        log_event(
            "scrub",
            "scrub-expiry-failed",
            "the recording index could not be read",
        );
    };
    let Ok(index) = Index::open(&root.join(INDEX_NAME), &[]) else {
        unreadable();
        return report;
    };
    let Some(hour_keeps) = hour_class_keeps(&index, now_ms, cameras) else {
        unreadable();
        return report;
    };
    let no_touch = ClassSeqs::default();
    for camera in names {
        let Some(camera_settings) = cameras.get(&camera) else {
            continue;
        };
        let days = camera_settings.class_days;
        let hours = picture_hours(&tree.join(&camera), &camera, tree_shapes);
        let total = hours.len();
        let expired: Vec<(&PathBuf, i64)> = hours
            .iter()
            .filter(|(_, hour_end)| {
                let keeps = hour_keeps
                    .get(camera.as_str())
                    .and_then(|hours| hours.get(hour_end))
                    .unwrap_or(&no_touch);
                is_expired(HOUR_KEEP_SEQ, *hour_end, now_ms, &days, keeps)
            })
            .map(|(dir, hour_end)| (dir, *hour_end))
            .collect();
        let would_delete = expired.len();
        if would_delete.saturating_mul(100) > total.saturating_mul(90) {
            log_event(
                &camera,
                "scrub-refused",
                format!("would_delete={would_delete} total={total}"),
            );
            report.refused_cameras += 1;
            continue;
        }
        for (dir, hour_end) in expired {
            match fs::remove_dir_all(dir) {
                Ok(()) => {
                    log_event(&camera, "scrub-expired", format!("hour={}", dir.display()));
                    store.forget_hour(&camera, hour_end);
                    report.removed_hours += 1;
                }
                Err(source) => log_event(
                    &camera,
                    "scrub-expiry-failed",
                    format!("{}: {source}", dir.display()),
                ),
            }
        }
    }
    report
}

/// Counts one count mismatch and logs at most one line per camera per [`MISMATCH_INTERVAL_MS`], carrying the count suppressed since the last line.
fn note_mismatch(
    settings: &ScrubSettings,
    camera: &str,
    start_ms: i64,
    planned: usize,
    actual: usize,
) {
    let now_ms = (settings.clock)();
    let mut lines = settings
        .store
        .mismatch_lines
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let entry = lines.entry(camera.to_owned()).or_insert((i64::MIN, 0));
    entry.1 += 1;
    if entry.0 == i64::MIN || now_ms >= entry.0.saturating_add(MISMATCH_INTERVAL_MS) {
        let detail = format!(
            "camera={camera} start={start_ms} planned={planned} actual={actual} pieces={}",
            entry.1
        );
        log_event(camera, "scrub-count-mismatch", detail);
        entry.0 = now_ms;
        entry.1 = 0;
    }
    drop(lines);
}

fn run_job(job: &ScrubJob, settings: &ScrubSettings) -> Result<(), String> {
    let camera = settings
        .cameras
        .get(&job.camera)
        .ok_or_else(|| format!("camera {} names no picture settings", job.camera))?;
    let (input, bytes) = open_input(job)?;
    let samples = piece_walk::sample_times(&bytes)
        .map_err(|error| format!("{}: {error}", input.display()))?;
    let plan = plan_pictures(&samples, camera.pictures_per_second)?;
    let stream = run_child(settings, &input, camera, plan.rate)?;
    let ranges = scrub::split(&stream);
    if ranges.is_empty() {
        return Err(format!(
            "{}: ffmpeg made no pictures where the piece times imply {}",
            input.display(),
            plan.count
        ));
    }
    if ranges.len() != plan.count {
        note_mismatch(
            settings,
            &job.camera,
            job.start_ms,
            plan.count,
            ranges.len(),
        );
    }
    let pictures: Vec<scrub::Picture<'_>> = plan
        .offsets_ms
        .iter()
        .zip(&ranges)
        .map(|(offset_ms, (start, end))| scrub::Picture {
            offset_ms: *offset_ms,
            jpeg: &stream[*start..*end],
        })
        .collect();
    let bytes = write_pictures(settings, job, &pictures)?;
    settings
        .store
        .record_write(&job.camera, hour_end_ms(job.start_ms), bytes);
    Ok(())
}

/// The copy the run reads: the staged file when it opens, the block file otherwise; opening rather than listing means no window separates the check from the read.
fn open_input(job: &ScrubJob) -> Result<(PathBuf, Vec<u8>), String> {
    if let Some(staged) = &job.staged
        && let Ok(bytes) = fs::read(staged)
    {
        return Ok((staged.clone(), bytes));
    }
    fs::read(&job.block)
        .map(|bytes| (job.block.clone(), bytes))
        .map_err(|error| {
            job.staged.as_ref().map_or_else(
                || format!("{} could not be read: {error}", job.block.display()),
                |staged| {
                    format!(
                        "neither {} nor {} could be read: {error}",
                        staged.display(),
                        job.block.display()
                    )
                },
            )
        })
}

struct PicturePlan {
    rate: u32,
    count: usize,
    offsets_ms: Vec<u64>,
}

/// The rate a run decodes at and the picture times it owes: the rate is the camera's key capped at the piece's own sample rate, so every emitted picture is a distinct source frame; the count is that rate over the piece's span, and the times are the sample table spread evenly across it.
fn plan_pictures(samples: &PieceSamples, pictures_per_second: u32) -> Result<PicturePlan, String> {
    let sample_count = samples.times_ticks.len();
    if sample_count == 0 {
        return Err("the piece lists no samples".to_owned());
    }
    if samples.span_ticks == 0 {
        return Err("the piece spans no media time".to_owned());
    }
    let sample_ticks = u64::try_from(sample_count).unwrap_or(u64::MAX);
    let measured = sample_ticks
        .checked_mul(samples.timescale)
        .and_then(|scaled| scaled.checked_div(samples.span_ticks))
        .unwrap_or(u64::MAX);
    let measured = u32::try_from(measured).unwrap_or(u32::MAX).max(1);
    let rate = pictures_per_second.min(measured);
    let ticks = u64::from(rate)
        .checked_mul(samples.span_ticks)
        .ok_or_else(|| "the piece is too long to count its pictures".to_owned())?;
    let count = usize::try_from(round_div(ticks, samples.timescale))
        .map_err(|_| "the picture count does not fit".to_owned())?;
    if count == 0 {
        return Err(format!(
            "the piece spans under one {rate} per second picture period"
        ));
    }
    if count > sample_count + 1 {
        return Err(format!(
            "the piece owes {count} pictures with only {sample_count} samples"
        ));
    }
    let count_ticks = u64::try_from(count).unwrap_or(u64::MAX);
    let mut offsets_ms = Vec::with_capacity(count);
    let mut previous: Option<u64> = None;
    for index in 0..count {
        let sample = round_div(
            u64::try_from(index)
                .unwrap_or(u64::MAX)
                .saturating_mul(sample_ticks),
            count_ticks,
        );
        let time = usize::try_from(sample)
            .ok()
            .and_then(|position| samples.times_ticks.get(position))
            .ok_or_else(|| format!("the piece has no sample {sample}"))?;
        let scaled = time
            .checked_mul(MILLIS_PER_SECOND)
            .ok_or_else(|| "the piece's sample times do not fit".to_owned())?;
        let offset = round_div(scaled, samples.timescale);
        // A frame gap under a millisecond would repeat an offset, and the file needs strictly rising times.
        let offset = previous.map_or(offset, |last| offset.max(last + 1));
        offsets_ms.push(offset);
        previous = Some(offset);
    }
    Ok(PicturePlan {
        rate,
        count,
        offsets_ms,
    })
}

/// `numerator / denominator` rounded to the nearest whole, halves upward as `ffmpeg`'s own rounding does.
const fn round_div(numerator: u64, denominator: u64) -> u64 {
    let whole = numerator / denominator;
    let remainder = numerator % denominator;
    if remainder >= denominator.div_ceil(2) {
        whole + 1
    } else {
        whole
    }
}

fn picture_command(
    settings: &ScrubSettings,
    input: &Path,
    camera: &CameraPictures,
    rate: u32,
) -> Command {
    let mut command = Command::new(&settings.nice_program);
    command
        .arg("-n")
        .arg(NICE_ADJUSTMENT)
        .arg(&settings.ffmpeg_program)
        .args(["-nostdin", "-loglevel", "error"]);
    if camera.decode == Decode::Vaapi {
        command.args([
            "-hwaccel",
            "vaapi",
            "-hwaccel_device",
            &camera.render_node,
            "-hwaccel_output_format",
            "vaapi",
            "-hwaccel_flags",
            "allow_profile_mismatch",
        ]);
    }
    command.arg("-i").arg(input);
    // round=up keeps the filter covering the trailing partial period, which the plan's rounding counts.
    let filter = match camera.decode {
        Decode::Cpu => format!("fps={rate}:round=up,scale={PICTURE_WIDTH}:-2"),
        Decode::Vaapi => {
            format!("fps={rate}:round=up,scale_vaapi={PICTURE_WIDTH}:-2,hwdownload,format=nv12")
        }
    };
    command.arg("-vf").arg(filter);
    command.args([
        "-f",
        "image2pipe",
        "-c:v",
        "mjpeg",
        "-q:v",
        JPEG_QUALITY,
        "pipe:1",
    ]);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command
}

enum ChildExit {
    Finished(ExitStatus),
    TimedOut,
}

/// Runs the one picture child this process runs and returns its picture stream.
fn run_child(
    settings: &ScrubSettings,
    input: &Path,
    camera: &CameraPictures,
    rate: u32,
) -> Result<Vec<u8>, String> {
    let mut command = picture_command(settings, input, camera, rate);
    let mut child = command
        .spawn()
        .map_err(|error| format!("{} did not start: {error}", settings.nice_program.display()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "a fresh child hands out its stdout once".to_owned())?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| "a fresh child hands out its stderr once".to_owned())?;
    std::thread::scope(|scope| {
        let pictures = scope.spawn(|| read_capped(&mut stdout, MAX_PICTURE_BYTES));
        let detail = scope.spawn(|| read_capped(&mut stderr, MAX_CHILD_DETAIL_BYTES));
        let exit = wait_capped(&mut child, settings.child_timeout);
        let pictures = pictures
            .join()
            .map_err(|_| "the picture reader died".to_owned())?;
        let detail = detail
            .join()
            .unwrap_or_else(|_| Ok(Vec::new()))
            .unwrap_or_default();
        let body = pictures
            .map_err(|error| format!("reading {}: {error}", settings.ffmpeg_program.display()))?;
        match exit {
            Err(error) => Err(format!("waiting for ffmpeg: {error}")),
            Ok(ChildExit::TimedOut) => Err(format!(
                "ffmpeg ran past its {} s bound",
                settings.child_timeout.as_secs()
            )),
            Ok(ChildExit::Finished(status)) if !status.success() => Err(format!(
                "ffmpeg exit {status}: {}",
                String::from_utf8_lossy(&detail).trim()
            )),
            Ok(ChildExit::Finished(_)) => Ok(body),
        }
    })
}

fn wait_capped(child: &mut Child, timeout: Duration) -> std::io::Result<ChildExit> {
    let deadline = Instant::now() + timeout;
    loop {
        let polled = child.try_wait().inspect_err(|_| {
            // Reap here too, so the scoped readers never join against a live child's open pipes.
            let _ = child.kill();
            let _ = child.wait();
        })?;
        if let Some(status) = polled {
            return Ok(ChildExit::Finished(status));
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(ChildExit::TimedOut);
        }
        std::thread::sleep(CHILD_POLL);
    }
}

/// Everything `reader` sends, refusing more than `limit` bytes.
fn read_capped(reader: &mut impl Read, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut chunk = vec![0_u8; READ_CHUNK_BYTES];
    loop {
        let read = match reader.read(&mut chunk) {
            Ok(0) => return Ok(body),
            Ok(read) => read,
            Err(source) if source.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(source),
        };
        if body.len() + read > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ffmpeg passed the picture byte cap",
            ));
        }
        body.extend_from_slice(&chunk[..read]);
    }
}

/// The file is synced before the rename, so a reader that sees the name sees every byte; the directory itself is not synced.
fn write_pictures(
    settings: &ScrubSettings,
    job: &ScrubJob,
    pictures: &[scrub::Picture<'_>],
) -> Result<u64, String> {
    let body = scrub::encode(pictures)
        .map_err(|error| format!("encode {} pictures: {error}", pictures.len()))?;
    let tree = settings.root.join(TREE_DIR);
    let part_path = tree
        .join(PART_DIR)
        .join(format!("{}-{}.scrub.part", job.camera, job.start_ms));
    let final_path = hour_picture_dir(&settings.root, &job.camera, job.start_ms)
        .join(format!("{}-{}.scrub", job.start_ms, job.end_ms));
    publish(&part_path, &final_path, &body)?;
    Ok(u64::try_from(body.len()).unwrap_or(u64::MAX))
}

fn hour_picture_dir(root: &Path, camera: &str, start_ms: i64) -> PathBuf {
    let parts = utc_parts(start_ms);
    root.join(TREE_DIR)
        .join(camera)
        .join(format!(
            "{:04}-{:02}-{:02}",
            parts.year, parts.month, parts.day
        ))
        .join(format!("{:02}", parts.hour))
}

fn publish(part_path: &Path, final_path: &Path, body: &[u8]) -> Result<(), String> {
    let part_dir = part_path
        .parent()
        .expect("a temp picture name always sits in a directory");
    fs::create_dir_all(part_dir)
        .map_err(|source| format!("mkdir {}: {source}", part_dir.display()))?;
    let mut file = File::create(part_path)
        .map_err(|source| format!("create {}: {source}", part_path.display()))?;
    file.write_all(body)
        .map_err(|source| format!("write {}: {source}", part_path.display()))?;
    file.sync_all()
        .map_err(|source| format!("sync {}: {source}", part_path.display()))?;
    drop(file);
    let final_dir = final_path
        .parent()
        .expect("a picture name always sits in a directory");
    fs::create_dir_all(final_dir)
        .map_err(|source| format!("mkdir {}: {source}", final_dir.display()))?;
    fs::rename(part_path, final_path).map_err(|source| {
        format!(
            "rename {} to {}: {source}",
            part_path.display(),
            final_path.display()
        )
    })
}

/// Removes every leftover temporary name under `scrub/.part/` and nothing else; an unremovable name is logged and skipped.
#[must_use]
pub fn sweep_parts(root: &Path) -> usize {
    sweep_parts_with_interval(root, startup::PROGRESS_INTERVAL)
}

/// [`sweep_parts`] with the progress line interval set; the production entry passes the constant.
fn sweep_parts_with_interval(root: &Path, progress_interval: Duration) -> usize {
    let step = startup::Step::begin("scrub", "scrub-scan");
    let mut progress = PassProgress::new("scrub", "scrub-scan-progress", progress_interval);
    let part_dir = root.join(TREE_DIR).join(PART_DIR);
    let entries = match fs::read_dir(&part_dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            step.end("removed=0");
            return 0;
        }
        Err(source) => {
            log_event(
                "scrub",
                "scrub-sweep",
                format!("{}: {source}", part_dir.display()),
            );
            step.end("removed=0");
            return 0;
        }
    };
    let mut removed = 0usize;
    for entry in entries {
        progress.tick(None);
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(source) => {
                log_event(
                    "scrub",
                    "scrub-sweep",
                    format!("{}: {source}", part_dir.display()),
                );
                continue;
            }
        };
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(source) => log_event(
                "scrub",
                "scrub-sweep",
                format!("{}: {source}", path.display()),
            ),
        }
    }
    step.end(format_args!("removed={removed}"));
    removed
}

#[derive(Default)]
struct Backfill {
    index: Option<Index>,
    jobs: VecDeque<ScrubJob>,
    last_build: Option<Instant>,
    missing_logged: HashSet<(String, i64)>,
}

impl Backfill {
    /// The idle moment's job: a live job that landed is handed over whole, otherwise the next backfill job, newest first;
    /// a build costs an index pass plus hour listings, so the backlog rebuilds when drained and once per [`BACKFILL_REFILL_PERIOD`].
    fn next_job(
        &mut self,
        queue: &Receiver<ScrubJob>,
        settings: &ScrubSettings,
        now_ms: i64,
    ) -> Option<ScrubJob> {
        if self.jobs.is_empty()
            && self
                .last_build
                .is_none_or(|last| last.elapsed() >= BACKFILL_REFILL_PERIOD)
        {
            self.rebuild(settings, now_ms);
        }
        take_backfill(&mut self.jobs, queue)
    }

    fn rebuild(&mut self, settings: &ScrubSettings, now_ms: i64) {
        self.last_build = Some(Instant::now());
        // This second WAL writer writes nothing once the schema is current, so it never stalls the recorder.
        if self.index.is_none() {
            self.index = Index::open(&settings.root.join(INDEX_NAME), &[])
                .map_err(|source| log_event("scrub", "scrub-backfill", format!("index: {source}")))
                .ok();
        }
        if let Some(index) = &self.index {
            self.jobs = backfill_candidates(index, settings, now_ms, &mut self.missing_logged);
        }
    }
}

/// A live job that landed is handed over whole so it runs first; otherwise the next backfill job moves, or nothing once senders are gone.
fn take_backfill(jobs: &mut VecDeque<ScrubJob>, queue: &Receiver<ScrubJob>) -> Option<ScrubJob> {
    match queue.try_recv() {
        Ok(job) => Some(job),
        Err(TryRecvError::Disconnected) => None,
        Err(TryRecvError::Empty) => jobs.pop_front(),
    }
}

/// Pieces with a row, a camera that has picture settings, a piece no class has released at `now` under [`crate::expiry::is_expired`] — one the expiry pass would take, guard or budget aside, is never re-pictured — and no picture file of the same start, newest first; a gate-dropped piece has no row.
fn backfill_candidates(
    index: &Index,
    settings: &ScrubSettings,
    now_ms: i64,
    missing_logged: &mut HashSet<(String, i64)>,
) -> VecDeque<ScrubJob> {
    let Ok(rows) = index.all_pieces() else {
        log_event(
            "scrub",
            "scrub-backfill",
            "the recording index could not be read",
        );
        return VecDeque::new();
    };
    let class_days: HashMap<String, ClassDays> = settings
        .cameras
        .iter()
        .map(|(name, camera)| (name.clone(), camera.class_days))
        .collect();
    let Ok(class_seq) = class_membership(index, now_ms, &class_days) else {
        log_event(
            "scrub",
            "scrub-backfill",
            "the recording index could not be read",
        );
        return VecDeque::new();
    };
    let mut listed: HashMap<PathBuf, HashSet<i64>> = HashMap::new();
    let mut jobs: Vec<ScrubJob> = Vec::new();
    let no_keeps = ClassSeqs::default();
    for row in rows {
        let Some(camera) = settings.cameras.get(&row.camera) else {
            continue;
        };
        let keeps = class_seq.get(&row.camera).unwrap_or(&no_keeps);
        if is_expired(row.seq, row.end_ms, now_ms, &camera.class_days, keeps) {
            continue;
        }
        let Some(block) = visible_piece_path(&settings.root, &row.path) else {
            if missing_logged.insert((row.camera.clone(), row.start_ms)) {
                let detail = format!("start={}", row.start_ms);
                log_event(&row.camera, "scrub-backfill-skip", detail);
            }
            continue;
        };
        let hour_dir = hour_picture_dir(&settings.root, &row.camera, row.start_ms);
        let starts = listed
            .entry(hour_dir.clone())
            .or_insert_with(|| listed_starts(&hour_dir));
        if starts.contains(&row.start_ms) {
            continue;
        }
        jobs.push(ScrubJob {
            camera: row.camera.clone(),
            seq: row.seq,
            start_ms: row.start_ms,
            end_ms: row.end_ms,
            staged: None,
            block,
        });
    }
    jobs.sort_by_key(|job| std::cmp::Reverse(job.start_ms));
    jobs.into()
}

/// The piece starts already under one picture hour directory; unparseable names are no match, an unreadable directory has none.
fn listed_starts(hour_dir: &Path) -> HashSet<i64> {
    let Ok(entries) = fs::read_dir(hour_dir) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let body = name.to_str()?.strip_suffix(".scrub")?;
            body.split('-').next()?.parse().ok()
        })
        .collect()
}

/// The hour directories of one camera as `(path, hour end)`; names that do not parse as the layout never expire.
fn picture_hours<S: BuildHasher>(
    camera_dir: &Path,
    camera: &str,
    tree_shapes: &mut HashSet<String, S>,
) -> Vec<(PathBuf, i64)> {
    let Ok(dates) = fs::read_dir(camera_dir) else {
        return Vec::new();
    };
    let mut hours = Vec::new();
    for date in dates.flatten() {
        let Ok(date_type) = date.file_type() else {
            continue;
        };
        let date_path = date.path();
        if !date_type.is_dir() {
            note_tree_shape(camera, &date_path, date_type, tree_shapes);
            continue;
        }
        tree_shapes.remove(&date_path.display().to_string());
        let Some(date_name) = date.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some((year, month, day)) = parse_date(&date_name) else {
            continue;
        };
        let hour_entries = match fs::read_dir(&date_path) {
            Ok(entries) => entries,
            Err(source) => {
                log_event(
                    camera,
                    "scrub-expiry-failed",
                    format!("{}: {source}", date_path.display()),
                );
                continue;
            }
        };
        for hour in hour_entries.flatten() {
            let Ok(hour_type) = hour.file_type() else {
                continue;
            };
            let hour_path = hour.path();
            if !hour_type.is_dir() {
                note_tree_shape(camera, &hour_path, hour_type, tree_shapes);
                continue;
            }
            tree_shapes.remove(&hour_path.display().to_string());
            let Some(hour_name) = hour.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(hour) = parse_hour(&hour_name) else {
                continue;
            };
            if let Some(end) =
                hour_start_ms(year, month, day, hour).and_then(|start| start.checked_add(HOUR_MS))
            {
                hours.push((hour_path, end));
            }
        }
    }
    hours
}

/// One line per shape the tree layout cannot walk, the set keeping a persistent skip to one line per path across the hourly passes.
fn note_tree_shape<S: BuildHasher>(
    camera: &str,
    path: &Path,
    file_type: fs::FileType,
    tree_shapes: &mut HashSet<String, S>,
) {
    let kind = if file_type.is_symlink() {
        "symlink"
    } else {
        "not-a-directory"
    };
    let shown = path.display().to_string();
    if tree_shapes.insert(shown.clone()) {
        let detail = format!("path={shown} kind={kind}");
        log_event(camera, "scrub-tree-shape", detail);
    }
}

/// The picture bytes of every tallied hour as `(camera, hour end, bytes)`; only cameras with picture settings are walked, so a directory for any other camera is tallied never, a camera directory that is not a real directory is tallied never, and a missing tree tallies nothing.
pub fn tally_picture_bytes<S: BuildHasher>(
    root: &Path,
    cameras: &HashMap<String, CameraPictures, S>,
) -> Vec<(String, i64, u64)> {
    let tree = root.join(TREE_DIR);
    let mut names: Vec<&String> = cameras.keys().collect();
    names.sort();
    let mut walked = Vec::new();
    for camera in names {
        let camera_dir = tree.join(camera);
        let Ok(meta) = fs::symlink_metadata(&camera_dir) else {
            continue;
        };
        let mut shapes = HashSet::new();
        if !meta.file_type().is_dir() {
            note_tree_shape(camera, &camera_dir, meta.file_type(), &mut shapes);
            continue;
        }
        for (dir, hour_end) in picture_hours(&camera_dir, camera, &mut shapes) {
            walked.push((camera.clone(), hour_end, hour_dir_bytes(&dir, camera)));
        }
    }
    walked
}

fn hour_dir_bytes(dir: &Path, camera: &str) -> u64 {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) => {
            log_event(
                camera,
                "scrub-tally-failed",
                format!("{}: {source}", dir.display()),
            );
            return 0;
        }
    };
    entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()?
                .is_file()
                .then(|| entry.metadata().ok())?
                .map(|meta| meta.len())
        })
        .fold(0, u64::saturating_add)
}

fn remove_planned_hours(root: &Path, store: &ScrubStore) {
    for (camera, hour_end) in store.take_planned() {
        let camera_dir = root.join(TREE_DIR).join(&camera);
        if !fs::symlink_metadata(&camera_dir).is_ok_and(|meta| meta.file_type().is_dir()) {
            log_event(
                &camera,
                "scrub-pressure-failed",
                format!("{}: not a real directory", camera_dir.display()),
            );
            continue;
        }
        let dir = hour_picture_dir(root, &camera, hour_end.saturating_sub(HOUR_MS));
        match fs::remove_dir_all(&dir) {
            Ok(()) => {
                let bytes = store.hour_bytes(&camera, hour_end).unwrap_or(0);
                log_event(
                    &camera,
                    "scrub-pressure",
                    format!("hour={} bytes={bytes}", dir.display()),
                );
                store.forget_hour(&camera, hour_end);
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                store.forget_hour(&camera, hour_end);
            }
            Err(source) => log_event(
                &camera,
                "scrub-pressure-failed",
                format!("{}: {source}", dir.display()),
            ),
        }
    }
}

const fn hour_end_ms(instant_ms: i64) -> i64 {
    instant_ms
        .div_euclid(HOUR_MS)
        .saturating_mul(HOUR_MS)
        .saturating_add(HOUR_MS)
}

fn parse_date(name: &str) -> Option<(i32, u32, u32)> {
    let mut parts = name.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse().ok()?;
    let day = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((year, month, day))
}

fn parse_hour(name: &str) -> Option<u32> {
    if name.is_empty() || name.len() > 2 || !name.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    name.parse().ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_backfill_job_waits_while_the_live_queue_holds_a_job() {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<super::ScrubJob>(4);
        sender
            .try_send(super::ScrubJob {
                camera: "front".to_owned(),
                seq: 1,
                start_ms: 0,
                end_ms: 2_000,
                staged: None,
                block: std::path::PathBuf::from("queued.mp4"),
            })
            .expect("a live job fits an open queue");
        let mut backlog = std::collections::VecDeque::from([super::ScrubJob {
            camera: "front".to_owned(),
            seq: 2,
            start_ms: 0,
            end_ms: 2_000,
            staged: None,
            block: std::path::PathBuf::from("backfill.mp4"),
        }]);
        let first = super::take_backfill(&mut backlog, &receiver)
            .expect("the queued live job is handed over");
        assert_eq!(first.seq, 1, "the live job goes first");
        assert_eq!(backlog.len(), 1, "the backfill job waits its turn");
        let second = super::take_backfill(&mut backlog, &receiver)
            .expect("the backlog moves once the live queue is empty");
        assert_eq!(second.seq, 2);
        drop(sender);
        assert!(
            super::take_backfill(&mut backlog, &receiver).is_none(),
            "a queue whose senders are gone offers nothing"
        );
    }

    #[test]
    fn a_blocked_rename_leaves_the_body_under_the_temp_name_only() {
        let body: &[u8] = b"a whole scrub file";
        let root = std::env::temp_dir().join(format!("corvette-publish-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp root created");
        let part = root.join("scrub").join(".part").join("front-0.scrub.part");
        let blocked = root.join("occupied");
        std::fs::create_dir_all(&blocked).expect("the blocked dir was created");
        std::fs::write(blocked.join("keep"), b"sentinel").expect("sentinel written");
        assert!(
            super::publish(&part, &blocked, body).is_err(),
            "renaming onto a dir fails"
        );
        assert_eq!(
            std::fs::read(&part).expect("the temp name holds the body"),
            body,
            "no file landed at the end name"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_piece_ending_mid_period_plans_the_period_it_reaches_into() {
        let times_ticks: Vec<u64> = (0..62).map(|index| index * 7_200).collect();
        let samples = super::PieceSamples {
            times_ticks,
            timescale: 90_000,
            span_ticks: 62 * 7_200,
        };
        let plan = super::plan_pictures(&samples, 5).expect("the piece plans");
        assert_eq!(plan.rate, 5);
        assert_eq!(
            plan.count, 25,
            "4.96 s at five a second reaches into the 25th period"
        );
        assert_eq!(plan.offsets_ms.len(), 25);
    }

    #[test]
    fn round_div_steps_up_at_the_half_and_never_down() {
        assert_eq!(super::round_div(4, 10), 0);
        assert_eq!(super::round_div(5, 10), 1, "the half steps up");
        assert_eq!(super::round_div(1, 2), 1, "the half steps up at two");
        assert_eq!(super::round_div(14, 10), 1);
        assert_eq!(super::round_div(15, 10), 2);
        assert_eq!(super::round_div(0, 7), 0);
    }

    #[test]
    fn the_scrub_sweep_logs_one_end_line_and_one_progress_line_per_interval() {
        use std::fs;
        use std::time::Duration;
        let root =
            std::env::temp_dir().join(format!("corvette-startup-scrub-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let parts = root.join(super::TREE_DIR).join(super::PART_DIR);
        fs::create_dir_all(&parts).expect("part dir created");
        for i in 0..4 {
            fs::write(parts.join(format!("leftover{i}")), b"x").expect("part file written");
        }
        let (removed, lines) = crate::supervise::captured_during(|| {
            super::sweep_parts_with_interval(&root, Duration::ZERO)
        });
        assert_eq!(removed, 4);
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let ends: Vec<&String> = lines
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Info
                    && *component == corvette_log::Component::Scrub
                    && sentence.starts_with("scrub-scan-end elapsed_ms=")
            })
            .map(|(_, _, sentence)| sentence)
            .collect();
        assert_eq!(ends.len(), 1, "one collapsed end line for the sweep");
        assert!(ends[0].contains("removed=4"), "{}", ends[0]);
        assert!(
            lines
                .iter()
                .all(|(_, _, sentence)| !sentence.starts_with("scrub-scan-begin")),
            "the begin half folds into the end line"
        );
        let progress = lines
            .iter()
            .filter(|(_, _, sentence)| sentence.starts_with("scrub-scan-progress "))
            .count();
        assert_eq!(progress, 4, "one line per file at the zero interval");
        for i in 0..2 {
            fs::write(parts.join(format!("late{i}")), b"x").expect("part file written");
        }
        let (swept, later) = crate::supervise::captured_during(|| {
            super::sweep_parts_with_interval(&root, Duration::from_secs(100_000))
        });
        assert_eq!(swept, 2);
        assert!(
            later
                .iter()
                .all(|(_, _, sentence)| !sentence.starts_with("scrub-scan-progress ")),
            "a huge interval logs no progress line"
        );
        fs::remove_dir_all(&root).expect("temp root removed");
    }
}
