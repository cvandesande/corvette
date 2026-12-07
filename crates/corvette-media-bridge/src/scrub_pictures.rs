//! One `ffmpeg` child at a time turns a closed piece into its scrub picture file, and owns the queue and ledger of pending runs.

use crate::piece_walk::{self, PieceSamples};
use crate::record_config::Decode;
use crate::supervise::log_event;
use crate::utc::utc_parts;
use corvette_api::scrub;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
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
        }
    }
}

/// The picture thread: one job at a time until every queue sender is gone, one child at
/// a time killed at `settings.child_timeout`, and the only code that removes ledger entries.
pub fn run(queue: &Receiver<ScrubJob>, settings: &ScrubSettings, ledger: &ScrubLedger) {
    let mut streaks: HashSet<String> = HashSet::new();
    loop {
        let job = match queue.recv_timeout(QUEUE_POLL) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => continue,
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
    if ranges.len() != plan.count {
        return Err(format!(
            "{}: ffmpeg made {} pictures where the piece times imply {}",
            input.display(),
            ranges.len(),
            plan.count
        ));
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
    write_pictures(settings, job, &pictures)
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
    let filter = match camera.decode {
        Decode::Cpu => format!("fps={rate},scale={PICTURE_WIDTH}:-2"),
        Decode::Vaapi => {
            format!("fps={rate},scale_vaapi={PICTURE_WIDTH}:-2,hwdownload,format=nv12")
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
) -> Result<(), String> {
    let body = scrub::encode(pictures)
        .map_err(|error| format!("encode {} pictures: {error}", pictures.len()))?;
    let tree = settings.root.join(TREE_DIR);
    let part_path = tree
        .join(PART_DIR)
        .join(format!("{}-{}.scrub.part", job.camera, job.start_ms));
    let parts = utc_parts(job.start_ms);
    let final_path = tree
        .join(&job.camera)
        .join(format!(
            "{:04}-{:02}-{:02}",
            parts.year, parts.month, parts.day
        ))
        .join(format!("{:02}", parts.hour))
        .join(format!("{}-{}.scrub", job.start_ms, job.end_ms));
    publish(&part_path, &final_path, &body)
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
    let part_dir = root.join(TREE_DIR).join(PART_DIR);
    let entries = match fs::read_dir(&part_dir) {
        Ok(entries) => entries,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(source) => {
            log_event(
                "scrub",
                "scrub-sweep",
                format!("{}: {source}", part_dir.display()),
            );
            return 0;
        }
    };
    let mut removed = 0usize;
    for entry in entries {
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
    removed
}

#[cfg(test)]
mod tests {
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
}
