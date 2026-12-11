//! Removes stored footage past each camera's retention, and nothing else.

use crate::index::{ClassDays, Index, IndexError, PieceRow};
use crate::review_picture;
use crate::supervise::log_event;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::hash::BuildHasher;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

const DAY_MS: i64 = 86_400_000;

/// Five seconds per pass: three cameras closing four-second pieces at `PIECE_CHANNEL_CAPACITY` = 64 queued rows absorb about 85 s of inserts.
pub const EXPIRY_PASS_BUDGET_MS: i64 = 5_000;

#[derive(Debug, Clone)]
pub struct CameraPlan {
    pub camera: String,
    pub to_delete: Vec<PieceRow>,
    pub total_pieces: usize,
    pub would_delete: usize,
    pub guard_tripped: bool,
}

#[derive(Debug, Clone)]
pub struct ExpiryPlan {
    pub cameras: Vec<CameraPlan>,
}

/// What one camera's classes still keep, read once per pass: each review set flags the pieces its class touches at its class floor (open rows always, closed rows at or after the floor), the motion set the pieces covering a motion second.
#[derive(Debug, Default)]
pub struct ClassSeqs {
    pub detection: HashSet<u64>,
    pub alert: HashSet<u64>,
    pub motion: HashSet<u64>,
}

/// The shared keep-until decision: a review class keeps a flagged piece until its newest touching end plus the class window (open: never) and motion until the piece end plus the motion window; a piece no class flags ages at its end plus the smallest non-zero window, never when all three are `0`. A piece is expired only once every touching class has released it.
pub(crate) fn is_expired(
    seq: u64,
    end_ms: i64,
    now_ms: i64,
    days: &ClassDays,
    seqs: &ClassSeqs,
) -> bool {
    if seqs.detection.contains(&seq) || seqs.alert.contains(&seq) {
        return false;
    }
    let window_days = if seqs.motion.contains(&seq) {
        days.motion_days
    } else {
        days.interim_video_days()
    };
    cutoff_ms(now_ms, Some(window_days)).is_some_and(|cutoff| end_ms < cutoff)
}

/// Reads each camera's class sets for one pass, each review set sought at its class floor; a `0` window reads with no floor, so every closed row of that class flags its pieces.
pub(crate) fn class_membership<T: BuildHasher>(
    index: &Index,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, T>,
) -> Result<HashMap<String, ClassSeqs>, ExpiryError> {
    let mut seqs = HashMap::new();
    for (camera, days) in class_days {
        let review_set = |severity: &str, window_days: u32| {
            index
                .review_class_seqs(camera, severity, cutoff_ms(now_ms, Some(window_days)))
                .map(|set| set.into_iter().collect())
                .map_err(|source| ExpiryError::ReadRows { source })
        };
        let detection = review_set("detection", days.detection_days)?;
        let alert = review_set("alert", days.alert_days)?;
        let motion = index
            .motion_class_seqs(camera)
            .map(|set| set.into_iter().collect())
            .map_err(|source| ExpiryError::ReadRows { source })?;
        seqs.insert(
            camera.clone(),
            ClassSeqs {
                detection,
                alert,
                motion,
            },
        );
    }
    Ok(seqs)
}

/// Decides per camera which pieces expire at `now_ms` — those every touching class has released (see [`is_expired`]); a camera absent from `class_days` never expires; more than 90 percent or all expired trips the guard, refusing with an empty `to_delete`.
#[must_use]
pub fn plan<S: BuildHasher, T: BuildHasher>(
    rows: &[PieceRow],
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, S>,
    class_seq: &HashMap<String, ClassSeqs, T>,
) -> ExpiryPlan {
    let mut by_camera: BTreeMap<&str, Vec<&PieceRow>> = BTreeMap::new();
    for row in rows {
        by_camera.entry(&row.camera).or_default().push(row);
    }
    let mut cameras = Vec::new();
    for (camera, cam_rows) in by_camera {
        let total = cam_rows.len();
        let no_keeps = ClassSeqs::default();
        let expired: Vec<PieceRow> = class_days.get(camera).map_or_else(Vec::new, |days| {
            let seqs = class_seq.get(camera).unwrap_or(&no_keeps);
            cam_rows
                .iter()
                .filter(|row| is_expired(row.seq, row.end_ms, now_ms, days, seqs))
                .map(|row| (*row).clone())
                .collect()
        });
        let would_delete = expired.len();
        let guard_tripped = would_delete.saturating_mul(100) > total.saturating_mul(90);
        cameras.push(CameraPlan {
            camera: camera.to_owned(),
            to_delete: if guard_tripped { Vec::new() } else { expired },
            total_pieces: total,
            would_delete,
            guard_tripped,
        });
    }
    ExpiryPlan { cameras }
}

/// None means this camera never expires: absent from the map or an explicit zero.
pub(crate) fn cutoff_ms(now_ms: i64, days: Option<u32>) -> Option<i64> {
    let days = days.filter(|days| *days != 0)?;
    let window_ms = i64::from(days).checked_mul(DAY_MS)?;
    Some(now_ms.saturating_sub(window_ms))
}

/// Newest review age base that still holds footage at `now_ms`; zero means an age never passes, so nothing is ever released or pruned.
pub(crate) fn age_floor_ms(now_ms: i64, event_retention_days: u32) -> i64 {
    if event_retention_days == 0 {
        return i64::MIN;
    }
    now_ms.saturating_sub(i64::from(event_retention_days).saturating_mul(DAY_MS))
}

/// Per-camera age floors for cameras that own expiring footage; a camera that never expires needs no hold.
pub(crate) fn camera_floors<S: BuildHasher, T: BuildHasher>(
    now_ms: i64,
    retention_days: &HashMap<String, u32, S>,
    event_retention_days: &HashMap<String, u32, T>,
) -> HashMap<String, i64> {
    event_retention_days
        .iter()
        .filter(|(camera, _)| {
            cutoff_ms(now_ms, retention_days.get(camera.as_str()).copied()).is_some()
        })
        .map(|(camera, days)| (camera.clone(), age_floor_ms(now_ms, *days)))
        .collect()
}

/// The `(camera, seq)` pairs of pieces an in-window review holds, read with the one hold query for every camera in `floors`.
pub(crate) fn held_from_floors(
    index: &Index,
    floors: &HashMap<String, i64>,
) -> Result<HashSet<(String, u64)>, IndexError> {
    let mut held = HashSet::new();
    for (camera, floor_ms) in floors {
        for seq in index.held_seqs(camera, *floor_ms)? {
            held.insert((camera.clone(), seq));
        }
    }
    Ok(held)
}

/// One pass's counts; `step_failures[k]` tallies staged step k+1 failures.
///
/// Each failure leaves the piece in a state `crate::recovery::scan` repairs: trash copy, dangling row, orphan, or missing log line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub enforce: bool,
    pub would_delete: usize,
    pub held: usize,
    pub deleted: usize,
    pub refused_cameras: usize,
    pub step_failures: [usize; 4],
    pub budget_hit: bool,
    pub remaining: usize,
}

impl PassReport {
    /// The startup log's one-line pass summary; the budget marker appears only when the pass stopped on [`EXPIRY_PASS_BUDGET_MS`].
    #[must_use]
    pub fn startup_counts(&self) -> String {
        let marker = if self.budget_hit {
            format!(" budget-hit remaining={}", self.remaining)
        } else {
            String::new()
        };
        format!(
            "deleted={} would-delete={}{}",
            self.deleted, self.would_delete, marker
        )
    }
}

#[derive(Debug)]
pub enum ExpiryError {
    ReadRows { source: IndexError },
}

impl std::fmt::Display for ExpiryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadRows { .. } => write!(f, "expiry could not read the recording index"),
        }
    }
}

impl std::error::Error for ExpiryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ReadRows { source } => Some(source),
        }
    }
}

/// Runs one expiry pass at `now_ms` over `index`'s rows rooted at `root`, reading the clock it stops on from `clock`.
///
/// The pass stops at [`EXPIRY_PASS_BUDGET_MS`] after `now_ms`, between pieces, with every piece it started already committed; it then sets [`PassReport::budget_hit`] and [`PassReport::remaining`] and leaves the event-row prune to the next pass.
///
/// Dry run logs one `expiry-would-delete` line per camera carrying `count` and `oldest_age_days`, and touches nothing; enforce stages rename-row-unlink-log; a refused camera logs `expiry-refused` plus `expiry-alert` and deletes nothing.
///
/// # Errors
/// [`ExpiryError::ReadRows`] when the rows cannot be read; per-piece failures are counted in the report.
pub fn run_pass<T: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, T>,
    enforce: bool,
    clock: &mut dyn FnMut() -> i64,
) -> Result<PassReport, ExpiryError> {
    run_pass_at(
        root,
        index,
        now_ms,
        class_days,
        &mut PassControls {
            enforce,
            crash_after: 0,
            deadline_ms: Some(now_ms.saturating_add(EXPIRY_PASS_BUDGET_MS)),
            clock,
        },
    )
}

/// [`run_pass`] unbudgeted, and a piece's enforce sequence stops after its first `steps` staged steps, leaving that crash-window state for recovery tests; 0 runs whole pieces.
///
/// # Errors
/// See [`run_pass`].
pub fn run_pass_crash_after<T: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, T>,
    enforce: bool,
    steps: u8,
) -> Result<PassReport, ExpiryError> {
    let mut never = || 0;
    run_pass_at(
        root,
        index,
        now_ms,
        class_days,
        &mut PassControls {
            enforce,
            crash_after: steps,
            deadline_ms: None,
            clock: &mut never,
        },
    )
}

pub(crate) struct PassControls<'c> {
    enforce: bool,
    crash_after: u8,
    deadline_ms: Option<i64>,
    clock: &'c mut dyn FnMut() -> i64,
}

impl PassControls<'_> {
    fn out_of_time(&mut self) -> bool {
        self.deadline_ms
            .is_some_and(|deadline| (self.clock)() >= deadline)
    }
}

fn run_pass_at<T: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, T>,
    controls: &mut PassControls<'_>,
) -> Result<PassReport, ExpiryError> {
    let rows = index
        .all_pieces()
        .map_err(|source| ExpiryError::ReadRows { source })?;
    let class_seq = class_membership(index, now_ms, class_days)?;
    let decided = plan(&rows, now_ms, class_days, &class_seq);
    let mut report = PassReport {
        enforce: controls.enforce,
        would_delete: decided
            .cameras
            .iter()
            .filter(|camera| !camera.guard_tripped)
            .map(|camera| camera.to_delete.len())
            .sum(),
        ..PassReport::default()
    };
    let mut stopped_early = false;
    'planned: for camera in &decided.cameras {
        if camera.guard_tripped {
            let numbers = format!(
                "would_delete={} total={}",
                camera.would_delete, camera.total_pieces
            );
            log_event(&camera.camera, "expiry-refused", &numbers);
            log_event(&camera.camera, "expiry-alert", &numbers);
            report.refused_cameras += 1;
            continue;
        }
        if !controls.enforce {
            if controls.out_of_time() {
                stopped_early = true;
                break 'planned;
            }
            let oldest = camera
                .to_delete
                .iter()
                .map(|row| age_days(now_ms, row.end_ms))
                .max();
            if let Some(oldest_age_days) = oldest {
                let detail = format!(
                    "count={} oldest_age_days={oldest_age_days}",
                    camera.to_delete.len()
                );
                log_event(&camera.camera, "expiry-would-delete", detail);
            }
            continue;
        }
        for row in &camera.to_delete {
            if controls.out_of_time() {
                stopped_early = true;
                break 'planned;
            }
            match delete_piece_staged(
                root,
                index,
                row,
                now_ms,
                EXPIRY_WORDS,
                &mut report,
                controls.crash_after,
            ) {
                StepOutcome::Crashed => return Ok(report),
                StepOutcome::Done | StepOutcome::Failed => {}
            }
        }
    }
    if stopped_early {
        report.budget_hit = true;
        report.remaining = report.would_delete.saturating_sub(report.deleted);
    }
    if report.budget_hit {
        return Ok(report);
    }
    if controls.enforce {
        prune_event_rows(root, index, now_ms, class_days)?;
    }
    Ok(report)
}

fn prune_event_rows<T: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, T>,
) -> Result<(), ExpiryError> {
    for (camera, days) in class_days {
        let counts = index
            .prune_rows(camera, now_ms, *days, |_tx, doomed| {
                unlink_review_pictures(root, camera, doomed)
            })
            .map_err(|source| ExpiryError::ReadRows { source })?;
        if counts != [0, 0, 0, 0] {
            log_event(
                camera,
                "expiry-pruned",
                format!(
                    "events={} reviews={} motion={} pictures={}",
                    counts[0], counts[1], counts[2], counts[3]
                ),
            );
        }
    }
    Ok(())
}

fn unlink_review_pictures(root: &Path, camera: &str, doomed: &[(i64, i64)]) -> usize {
    let mut removed = 0;
    for (id, start_ms) in doomed {
        match review_picture::remove(root, camera, *start_ms, *id) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            Err(_) => log_event(camera, "expiry-picture-failed", format!("id={id}")),
        }
    }
    removed
}

pub(crate) enum StepOutcome {
    Done,
    Failed,
    Crashed,
}

#[derive(Clone, Copy)]
pub(crate) struct StageWords {
    pub(crate) reason: &'static str,
    pub(crate) step_event: &'static str,
}

const EXPIRY_WORDS: StageWords = StageWords {
    reason: "expired",
    step_event: "expiry-step-failed",
};

pub(crate) fn delete_piece_staged(
    root: &Path,
    index: &mut Index,
    row: &PieceRow,
    now_ms: i64,
    words: StageWords,
    report: &mut PassReport,
    crash_after: u8,
) -> StepOutcome {
    let staged = match stage_piece(root, row) {
        Stage::Moved(path) => Some(path),
        Stage::AlreadyGone => None,
        Stage::Failed => return note_step_failure(report, row, 1, words.step_event),
    };
    if crash_after == 1 {
        return StepOutcome::Crashed;
    }
    if index.remove(&row.camera, row.seq).is_err() {
        return note_step_failure(report, row, 2, words.step_event);
    }
    if crash_after == 2 {
        return StepOutcome::Crashed;
    }
    if let Some(trashed) = &staged
        && fs::remove_file(trashed).is_err()
    {
        return note_step_failure(report, row, 3, words.step_event);
    }
    if append_deletion_log(root, row, now_ms, words.reason).is_err() {
        return note_step_failure(report, row, 4, words.step_event);
    }
    report.deleted += 1;
    StepOutcome::Done
}

fn note_step_failure(
    report: &mut PassReport,
    row: &PieceRow,
    step: usize,
    step_event: &str,
) -> StepOutcome {
    report.step_failures[step - 1] += 1;
    log_event(&row.camera, step_event, format!("step={step}"));
    StepOutcome::Failed
}

enum Stage {
    Moved(PathBuf),
    AlreadyGone,
    Failed,
}

fn stage_piece(root: &Path, row: &PieceRow) -> Stage {
    let Some(source) = visible_piece_path(root, &row.path) else {
        return Stage::Failed;
    };
    match source.try_exists() {
        Ok(true) => {}
        Ok(false) => return Stage::AlreadyGone,
        Err(_) => return Stage::Failed,
    }
    let trash_dir = root.join(".trash");
    if fs::create_dir_all(&trash_dir).is_err() {
        return Stage::Failed;
    }
    let staged = trash_dir.join(format!("{}-{}-{}.mp4", row.camera, row.seq, row.start_ms));
    if fs::rename(&source, &staged).is_err() {
        return Stage::Failed;
    }
    Stage::Moved(staged)
}

/// Only the recorder's five-component layout `recordings/<camera>/<date>/<hour>/<name>.mp4` is accepted; every other stored path is rejected here.
pub(crate) fn visible_piece_path(root: &Path, stored: &str) -> Option<PathBuf> {
    let parts = Path::new(stored).components().collect::<Vec<_>>();
    let [
        Component::Normal(recordings),
        Component::Normal(_),
        Component::Normal(_),
        Component::Normal(_),
        Component::Normal(name),
    ] = parts.as_slice()
    else {
        return None;
    };
    if *recordings != "recordings" || !name.to_string_lossy().ends_with(".mp4") {
        return None;
    }
    Some(root.join(stored))
}

fn append_deletion_log(
    root: &Path,
    row: &PieceRow,
    now_ms: i64,
    reason: &str,
) -> std::io::Result<()> {
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("deletions.log.jsonl"))?;
    let line = format!(
        "{{\"camera\":\"{camera}\",\"seq\":{seq},\"path\":\"{path}\",\"start_ms\":{start},\
         \"end_ms\":{end},\"age_days\":{age},\"reason\":\"{reason}\",\"size_bytes\":{size},\
         \"mode\":\"enforce\"}}\n",
        camera = json_escape(&row.camera),
        seq = row.seq,
        path = json_escape(&row.path),
        start = row.start_ms,
        end = row.end_ms,
        age = age_days(now_ms, row.end_ms),
        size = row.size_bytes,
    );
    log.write_all(line.as_bytes())?;
    log.sync_all()
}

/// JSON string escaping by hand. Row writers build camera names and paths from `[A-Za-z0-9_./+-]` only (`recorder.rs`'s `close_piece`, mirrored by `recovery.rs`'s name parsing), so no value needs escaping today; this is the boundary that keeps the log well-formed if that changes.
fn json_escape(value: &str) -> String {
    const HEX: [char; 16] = [
        '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
    ];
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            control if (control as u32) < 0x20 => {
                escaped.push_str("\\u");
                for shift in (0..4).rev() {
                    let nibble = ((control as u32) >> (4 * shift)) & 0xF;
                    escaped.push(HEX[nibble as usize]);
                }
            }
            plain => escaped.push(plain),
        }
    }
    escaped
}

pub(crate) const fn age_days(now_ms: i64, end_ms: i64) -> i64 {
    now_ms.saturating_sub(end_ms).div_euclid(DAY_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_790_000_000_000;

    fn piece(camera: &str, seq: u64, end_ms: i64) -> PieceRow {
        PieceRow {
            camera: camera.to_owned(),
            seq,
            start_ms: end_ms - 1_000,
            end_ms,
            duration_s: 1.0,
            path: format!(
                "recordings/{camera}/2026-11-21/00/{}-{seq}.mp4",
                end_ms - 1_000
            ),
            size_bytes: 10,
            codec: "h264".to_owned(),
        }
    }

    fn class_uniform(entries: &[(&str, u32)]) -> HashMap<String, ClassDays> {
        entries
            .iter()
            .map(|(camera, days)| {
                (
                    (*camera).to_owned(),
                    ClassDays {
                        motion_days: *days,
                        detection_days: *days,
                        alert_days: *days,
                    },
                )
            })
            .collect()
    }

    fn aged(rows: &[(u64, i64)]) -> Vec<PieceRow> {
        rows.iter()
            .map(|(seq, days_ago)| piece("front", *seq, NOW - days_ago * DAY_MS))
            .collect()
    }

    #[test]
    fn a_piece_ending_exactly_at_the_cutoff_survives_and_one_millisecond_older_expires() {
        let days = class_uniform(&[("front", 7)]);
        let cutoff = NOW - 7 * DAY_MS;
        let rows = vec![piece("front", 1, cutoff), piece("front", 2, cutoff - 1)];
        let plan = plan(&rows, NOW, &days, &HashMap::new());
        assert_eq!(plan.cameras.len(), 1);
        let camera = &plan.cameras[0];
        assert_eq!(
            camera
                .to_delete
                .iter()
                .map(|row| row.seq)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(camera.total_pieces, 2);
        assert!(!camera.guard_tripped);
    }

    #[test]
    fn zero_and_absent_retention_never_expire_and_a_camera_without_pieces_stays_out_of_the_plan() {
        let rows = aged(&[(1, 400), (2, 500)]);
        let zeroed = plan(&rows, NOW, &class_uniform(&[("front", 0)]), &HashMap::new());
        assert_eq!(zeroed.cameras[0].to_delete.len(), 0);
        assert_eq!(zeroed.cameras[0].total_pieces, 2);
        assert!(!zeroed.cameras[0].guard_tripped);

        let absent = plan(&rows, NOW, &class_uniform(&[("back", 7)]), &HashMap::new());
        assert_eq!(absent.cameras[0].to_delete.len(), 0);
        assert!(!absent.cameras[0].guard_tripped);

        let no_pieces = plan(&[], NOW, &class_uniform(&[("front", 7)]), &HashMap::new());
        assert!(no_pieces.cameras.is_empty());
    }

    #[test]
    fn a_clock_jump_past_retention_with_a_full_expired_camera_trips_the_guard() {
        let rows = aged(&[(1, 1), (2, 2), (3, 3)]);
        let plan = plan(
            &rows,
            NOW + 400 * DAY_MS,
            &class_uniform(&[("front", 7)]),
            &HashMap::new(),
        );
        let camera = &plan.cameras[0];
        assert!(camera.guard_tripped);
        assert!(camera.to_delete.is_empty());
        assert_eq!(camera.would_delete, 3);
        assert_eq!(camera.total_pieces, 3);
    }

    #[test]
    fn the_guard_allows_exactly_nine_of_ten_and_trips_at_ten_of_ten_and_nine_of_a_hundred_and_one()
    {
        let days = class_uniform(&[("front", 7)]);
        let expired_rows = |count: usize| -> Vec<(u64, i64)> {
            (1..=u64::try_from(count).expect("test count fits"))
                .map(|seq| (seq, 400))
                .collect()
        };
        let mut rows = aged(&expired_rows(9));
        rows.push(piece("front", 10, NOW - DAY_MS));
        let nine_of_ten = plan(&rows, NOW, &days, &HashMap::new());
        assert!(
            !nine_of_ten.cameras[0].guard_tripped,
            "exactly 90 percent is allowed"
        );
        assert_eq!(nine_of_ten.cameras[0].to_delete.len(), 9);

        let ten_of_ten = plan(&aged(&expired_rows(10)), NOW, &days, &HashMap::new());
        assert!(ten_of_ten.cameras[0].guard_tripped, "every piece trips");

        let mut rows: Vec<PieceRow> = aged(&expired_rows(91));
        for seq in 92..=100 {
            rows.push(piece("front", seq, NOW - DAY_MS));
        }
        let ninety_one_of_hundred = plan(&rows, NOW, &days, &HashMap::new());
        assert!(
            ninety_one_of_hundred.cameras[0].guard_tripped,
            "91 of 100 trips"
        );
    }

    #[test]
    fn a_tripped_camera_never_trips_the_other_cameras() {
        let days = class_uniform(&[("front", 7), ("back", 7)]);
        let mut rows = aged(&[(1, 400), (2, 400)]);
        rows.push(piece("back", 1, 0));
        rows.push(piece("back", 2, NOW - DAY_MS));
        let plan = plan(&rows, NOW, &days, &HashMap::new());
        let front = plan
            .cameras
            .iter()
            .find(|c| c.camera == "front")
            .expect("front planned");
        let back = plan
            .cameras
            .iter()
            .find(|c| c.camera == "back")
            .expect("back planned");
        assert!(front.guard_tripped);
        assert!(!back.guard_tripped);
        assert_eq!(back.to_delete.len(), 1);
    }

    #[test]
    fn huge_retention_windows_saturate_instead_of_wrapping() {
        let rows = aged(&[(1, 1)]);
        let plan = plan(
            &rows,
            i64::MIN,
            &class_uniform(&[("front", 3650)]),
            &HashMap::new(),
        );
        assert_eq!(plan.cameras[0].to_delete.len(), 0);
    }

    #[test]
    fn a_max_clock_expires_without_wrapping_under_a_one_day_window() {
        let rows = aged(&[(1, 1)]);
        let camera = &plan(
            &rows,
            i64::MAX,
            &class_uniform(&[("front", 1)]),
            &HashMap::new(),
        )
        .cameras[0];
        assert_eq!(camera.would_delete, 1);
        assert!(
            camera.guard_tripped,
            "the only expired piece is the whole camera"
        );
    }

    #[test]
    fn the_guard_boundary_is_ninety_percent_plus_one_piece_across_several_totals() {
        let days = class_uniform(&[("front", 7)]);
        for (total, expired, trips) in [
            (10usize, 9usize, false),
            (10, 10, true),
            (100, 91, true),
            (100, 90, false),
            (2, 1, false),
            (2, 2, true),
            (1, 1, true),
            (3, 0, false),
        ] {
            let mut rows: Vec<PieceRow> = Vec::new();
            let expired64 = u64::try_from(expired).expect("test count fits");
            let total64 = u64::try_from(total).expect("test count fits");
            for seq in 1..=expired64 {
                rows.push(piece("front", seq, NOW - 400 * DAY_MS));
            }
            for seq in (expired64 + 1)..=total64 {
                rows.push(piece("front", seq, NOW - DAY_MS));
            }
            let camera = &plan(&rows, NOW, &days, &HashMap::new()).cameras[0];
            assert_eq!(camera.would_delete, expired, "expired {expired} of {total}");
            assert_eq!(
                camera.guard_tripped, trips,
                "expired {expired} of {total} must trip={trips}"
            );
        }
    }

    #[test]
    fn per_piece_storage_lines_are_quiet_at_the_default_level_and_shown_at_debug() {
        let root = std::env::temp_dir().join(format!(
            "corvette-expiry-quiet-level-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root created");
        let mut index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 10)])
            .expect("index opens");
        for (seq, days_ago) in [(1u64, 8), (2, 9), (3, 1)] {
            index
                .insert(&piece("front", seq, NOW - i64::from(days_ago) * DAY_MS))
                .expect("piece row inserted");
        }
        let raw =
            rusqlite::Connection::open(root.join("index.sqlite")).expect("raw connection opens");
        raw.execute(
            "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
             VALUES ('front', 'alert', ?1, ?2, ?2)",
            rusqlite::params![NOW - 8 * DAY_MS - 5000, NOW - 8 * DAY_MS + 500],
        )
        .expect("review row inserted");
        drop(raw);
        let mut class_days = HashMap::new();
        class_days.insert(
            "front".to_owned(),
            ClassDays {
                motion_days: 7,
                detection_days: 7,
                alert_days: 30,
            },
        );
        let ((), quiet) = crate::supervise::captured_during(|| {
            run_pass(&root, &mut index, NOW, &class_days, false, &mut || 0).expect("dry pass runs");
        });
        assert!(
            quiet
                .iter()
                .all(|(_, _, sentence)| !sentence.starts_with("front: expiry-")),
            "the per-piece lines are debug lines: {quiet:?}"
        );
        corvette_log::set_level(corvette_log::Component::Storage, corvette_log::Level::Debug);
        let ((), loud) = crate::supervise::captured_during(|| {
            run_pass(&root, &mut index, NOW, &class_days, false, &mut || 0).expect("dry pass runs");
        });
        corvette_log::set_level(corvette_log::Component::Storage, corvette_log::Level::Info);
        assert!(
            !loud.is_empty(),
            "capture caught nothing at debug; the count below would be vacuous"
        );
        assert_eq!(
            loud.iter()
                .filter(
                    |(level, component, sentence)| *level == corvette_log::Level::Debug
                        && *component == corvette_log::Component::Storage
                        && sentence.starts_with("front: expiry-would-delete")
                )
                .count(),
            1,
            "one per-camera would-delete line in the debug window"
        );
        assert_eq!(
            loud.iter()
                .filter(|(_, _, sentence)| sentence.contains("expiry-held"))
                .count(),
            0,
            "expiry logs no held line"
        );
        fs::remove_dir_all(&root).expect("temp root removed");
    }
}
