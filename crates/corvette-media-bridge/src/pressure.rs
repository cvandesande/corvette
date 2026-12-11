//! Plans and enforces pressure deletion, oldest footage first: the pure [`plan_pressure`], the executing [`run_pressure_pass`], and their log vocabulary.

use crate::expiry::{
    self, ClassSeqs, ExpiryError, PassReport, StageWords, StepOutcome, delete_piece_staged,
};
use crate::index::{ClassDays, Index, PieceRow};
use crate::scrub_pictures::{self, HOUR_KEEP_SEQ, PictureHour, ScrubStore};
use crate::supervise::log_event;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasher;
use std::path::Path;

const HOUR_S: u64 = 3600;
const HOUR_MS: i64 = 3_600_000;
const FALLBACK_BITS_PER_SECOND: u64 = 8_000_000;
pub(crate) const FALLBACK_BYTES_PER_HOUR: u64 = (FALLBACK_BITS_PER_SECOND / 8) * HOUR_S;
const PRESSURE_WORDS: StageWords = StageWords {
    reason: "pressure",
    step_event: "pressure-step-failed",
};
const WOULD_DELETE_EVENT: &str = "pressure-would-delete";
const ALERT_EVENT: &str = "pressure-alert";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureReason {
    Expired,
    WithinRetention,
}

#[derive(Debug, Clone)]
pub struct PressureDeletion {
    pub row: PieceRow,
    pub reason: PressureReason,
}

#[derive(Debug, Clone)]
pub struct CameraAlert {
    pub camera: String,
    pub days_held: i64,
    pub configured_days: u32,
    pub deleted: usize,
}

#[derive(Debug, Clone)]
pub struct PressurePlan {
    pub floor_bytes: u64,
    pub hard_floor_bytes: u64,
    pub deletions: Vec<PressureDeletion>,
    pub picture_hours: Vec<PictureHour>,
    pub alerts: Vec<CameraAlert>,
}

enum PlannedItem<'a> {
    Piece(&'a PieceRow),
    Picture(&'a PictureHour),
}

/// The order inside a stage: oldest end first across pieces and picture hours; on equal ends the piece's committed key decides and a piece precedes a picture.
fn oldest_plan_first(a: &PlannedItem<'_>, b: &PlannedItem<'_>) -> std::cmp::Ordering {
    const fn key<'a>(item: &'a PlannedItem<'a>) -> (i64, i64, &'a str, u8, u64) {
        match item {
            PlannedItem::Piece(row) => (row.end_ms, row.start_ms, row.camera.as_str(), 0, row.seq),
            PlannedItem::Picture(hour) => (
                hour.hour_end_ms,
                hour.hour_start_ms,
                hour.camera.as_str(),
                1,
                0,
            ),
        }
    }
    key(a).cmp(&key(b))
}

fn fallback_floor(recording_cameras: usize) -> u64 {
    let cameras = u64::try_from(recording_cameras).unwrap_or(u64::MAX);
    FALLBACK_BYTES_PER_HOUR.saturating_mul(cameras)
}

pub(crate) fn floor_bytes(rows: &[PieceRow], now_ms: i64, recording_cameras: usize) -> u64 {
    let hour_start = now_ms.saturating_sub(HOUR_MS);
    let oldest_start = rows.iter().map(|row| row.start_ms).min();
    match oldest_start {
        Some(oldest) if oldest <= hour_start => rows
            .iter()
            .filter(|row| row.end_ms > hour_start)
            .fold(0u64, |sum, row| sum.saturating_add(row.size_bytes)),
        _ => fallback_floor(recording_cameras),
    }
}

fn build_alerts<S: BuildHasher>(
    rows: &[PieceRow],
    deletions: &[PressureDeletion],
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, S>,
) -> Vec<CameraAlert> {
    let mut taken: BTreeMap<&str, usize> = BTreeMap::new();
    for deletion in deletions {
        if deletion.reason == PressureReason::WithinRetention {
            *taken.entry(deletion.row.camera.as_str()).or_default() += 1;
        }
    }
    let planned: BTreeSet<(&str, u64)> = deletions
        .iter()
        .map(|deletion| (deletion.row.camera.as_str(), deletion.row.seq))
        .collect();
    let mut alerts = Vec::new();
    for (camera, deleted) in taken {
        let oldest_remaining = rows
            .iter()
            .filter(|row| row.camera == camera && !planned.contains(&(camera, row.seq)))
            .map(|row| row.start_ms)
            .min();
        let Some(oldest) = oldest_remaining else {
            continue;
        };
        alerts.push(CameraAlert {
            camera: camera.to_owned(),
            days_held: expiry::age_days(now_ms, oldest),
            configured_days: class_days
                .get(camera)
                .map_or(0, ClassDays::interim_video_days),
            deleted,
        });
    }
    alerts
}

/// Plans the pieces one pressure pass takes from `rows` at `now_ms`.
///
/// `class_days` is per camera (absent means the camera never expires) and `class_seq` that camera's read class membership; [`crate::expiry::is_expired`] alone decides what is expired, so footage an open review still keeps is never an expired-stage candidate. The floor is one hour of the measured last-hour recording rate, falling back to the fallback rate times `recording_cameras` until an hour of history exists, and the hard floor is a quarter of it; below the floor expired pieces go oldest-first until the estimate reaches it or none remain, and still below the hard floor after that everything else goes oldest-first across cameras, never one inside a camera's newest hour. Saturating throughout, so no input panics. Each alert carries `days_held`, whole days from its camera's oldest remaining piece to `now`, and `configured_days`, that camera's smallest non-zero class window with zero meaning never expires.
#[must_use]
pub fn plan_pressure<S: BuildHasher, T: BuildHasher>(
    rows: &[PieceRow],
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, S>,
    class_seq: &HashMap<String, ClassSeqs, T>,
    recording_cameras: usize,
    free_bytes: u64,
) -> PressurePlan {
    let floor_bytes = floor_bytes(rows, now_ms, recording_cameras);
    plan_impl(&PlanParts {
        rows,
        pictures: &[],
        picture_class_days: &HashMap::new(),
        now_ms,
        class_days,
        class_seq,
        free_bytes,
        floor_bytes,
    })
}

/// Plans the pieces and the hours tallied in `store`, one pressure pass taken at `now_ms`.
///
/// Picture hours join the pieces' two stages under the same keep-until rule over the hour's span: an hour released by every class touching it joins the expired stage, any other hour joins the within-retention stage but never one inside its camera's newest picture hour, and inside each stage pieces and hours go oldest first by end time, each freeing its own bytes toward the same estimate. The floor is the pieces' last-hour floor plus the picture bytes of hours ending within the last hour.
#[must_use]
pub fn plan_pressure_with_pictures<S: BuildHasher, T: BuildHasher>(
    rows: &[PieceRow],
    store: &ScrubStore,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, S>,
    class_seq: &HashMap<String, ClassSeqs, T>,
    recording_cameras: usize,
    free_bytes: u64,
) -> PressurePlan {
    let pictures = store.hours_snapshot();
    let floor_bytes =
        floor_bytes(rows, now_ms, recording_cameras).saturating_add(store.last_hour_bytes(now_ms));
    plan_impl(&PlanParts {
        rows,
        pictures: &pictures,
        picture_class_days: store.class_days(),
        now_ms,
        class_days,
        class_seq,
        free_bytes,
        floor_bytes,
    })
}

struct PlanParts<'a, S: BuildHasher, T: BuildHasher> {
    rows: &'a [PieceRow],
    pictures: &'a [PictureHour],
    picture_class_days: &'a HashMap<String, ClassDays>,
    now_ms: i64,
    class_days: &'a HashMap<String, ClassDays, S>,
    class_seq: &'a HashMap<String, ClassSeqs, T>,
    free_bytes: u64,
    floor_bytes: u64,
}

fn newest_ends<'a, I>(
    items: I,
    mut key: impl FnMut(&I::Item) -> (&'a str, i64),
) -> BTreeMap<&'a str, i64>
where
    I: Iterator,
    I::Item: 'a,
{
    let mut map = BTreeMap::new();
    for item in items {
        let (camera, end) = key(&item);
        let newest = map.entry(camera).or_insert(i64::MIN);
        *newest = (*newest).max(end);
    }
    map
}

/// The one shared keep-until decision for a piece row; a camera absent from `class_days` is never expired.
fn piece_is_expired<S: BuildHasher, T: BuildHasher>(
    parts: &PlanParts<'_, S, T>,
    row: &PieceRow,
) -> bool {
    let Some(days) = parts.class_days.get(&row.camera) else {
        return false;
    };
    let no_keeps = ClassSeqs::default();
    expiry::is_expired(
        row.seq,
        row.end_ms,
        parts.now_ms,
        days,
        parts.class_seq.get(&row.camera).unwrap_or(&no_keeps),
    )
}

/// The same keep-until decision over an hour's span, its touching classes read from `keeps`.
fn picture_is_expired(
    picture_class_days: &HashMap<String, ClassDays>,
    keeps: &HashMap<String, BTreeMap<i64, ClassSeqs>>,
    hour: &PictureHour,
    now_ms: i64,
) -> bool {
    let Some(days) = picture_class_days.get(&hour.camera) else {
        return false;
    };
    let no_keeps = ClassSeqs::default();
    expiry::is_expired(
        HOUR_KEEP_SEQ,
        hour.hour_end_ms,
        now_ms,
        days,
        keeps
            .get(&hour.camera)
            .and_then(|hours| hours.get(&hour.hour_end_ms))
            .unwrap_or(&no_keeps),
    )
}

fn expired_queue<'a, S: BuildHasher, T: BuildHasher>(
    parts: &PlanParts<'a, S, T>,
    picture_keeps: &HashMap<String, BTreeMap<i64, ClassSeqs>>,
) -> Vec<PlannedItem<'a>> {
    parts
        .rows
        .iter()
        .filter(|row| piece_is_expired(parts, row))
        .map(PlannedItem::Piece)
        .chain(
            parts
                .pictures
                .iter()
                .filter(|hour| {
                    picture_is_expired(parts.picture_class_days, picture_keeps, hour, parts.now_ms)
                })
                .map(PlannedItem::Picture),
        )
        .collect()
}

fn within_retention_queue<'a, S: BuildHasher, T: BuildHasher>(
    parts: &PlanParts<'a, S, T>,
    picture_keeps: &HashMap<String, BTreeMap<i64, ClassSeqs>>,
) -> Vec<PlannedItem<'a>> {
    let newest_end = newest_ends(parts.rows.iter(), |row| (row.camera.as_str(), row.end_ms));
    let newest_picture_end = newest_ends(parts.pictures.iter(), |hour| {
        (hour.camera.as_str(), hour.hour_end_ms)
    });
    parts
        .rows
        .iter()
        .filter(|row| !piece_is_expired(parts, row))
        .filter(|row| {
            newest_end
                .get(row.camera.as_str())
                .is_some_and(|newest| row.end_ms <= newest.saturating_sub(HOUR_MS))
        })
        .map(PlannedItem::Piece)
        .chain(
            parts
                .pictures
                .iter()
                .filter(|hour| {
                    !picture_is_expired(parts.picture_class_days, picture_keeps, hour, parts.now_ms)
                })
                .filter(|hour| {
                    newest_picture_end
                        .get(hour.camera.as_str())
                        .is_some_and(|newest| hour.hour_end_ms <= newest.saturating_sub(HOUR_MS))
                })
                .map(PlannedItem::Picture),
        )
        .collect()
}

fn take_until(
    queue: Vec<PlannedItem<'_>>,
    estimate: &mut u64,
    goal: u64,
    deletions: &mut Vec<PressureDeletion>,
    picture_hours: &mut Vec<PictureHour>,
    reason: PressureReason,
) {
    let mut queue = queue;
    queue.sort_by(oldest_plan_first);
    for item in queue {
        if *estimate >= goal {
            break;
        }
        match item {
            PlannedItem::Piece(row) => {
                *estimate = estimate.saturating_add(row.size_bytes);
                deletions.push(PressureDeletion {
                    row: (*row).clone(),
                    reason,
                });
            }
            PlannedItem::Picture(hour) => {
                *estimate = estimate.saturating_add(hour.bytes);
                picture_hours.push((*hour).clone());
            }
        }
    }
}

fn plan_impl<S: BuildHasher, T: BuildHasher>(parts: &PlanParts<'_, S, T>) -> PressurePlan {
    let hard_floor_bytes = parts.floor_bytes / 4;
    let mut estimate = parts.free_bytes;
    let picture_keeps = if parts.free_bytes < parts.floor_bytes && !parts.pictures.is_empty() {
        scrub_pictures::hour_keeps_by_class(parts.picture_class_days, parts.class_seq, parts.rows)
    } else {
        HashMap::new()
    };
    let mut deletions: Vec<PressureDeletion> = Vec::new();
    let mut picture_hours: Vec<PictureHour> = Vec::new();
    if estimate < parts.floor_bytes {
        take_until(
            expired_queue(parts, &picture_keeps),
            &mut estimate,
            parts.floor_bytes,
            &mut deletions,
            &mut picture_hours,
            PressureReason::Expired,
        );
    }
    if estimate < hard_floor_bytes {
        take_until(
            within_retention_queue(parts, &picture_keeps),
            &mut estimate,
            hard_floor_bytes,
            &mut deletions,
            &mut picture_hours,
            PressureReason::WithinRetention,
        );
    }
    let alerts = build_alerts(parts.rows, &deletions, parts.now_ms, parts.class_days);
    PressurePlan {
        floor_bytes: parts.floor_bytes,
        hard_floor_bytes,
        deletions,
        picture_hours,
        alerts,
    }
}

/// The free-space estimate and enabled-camera count that size one pressure pass's floor.
#[derive(Debug, Clone, Copy)]
pub struct PressureBudget {
    pub recording_cameras: usize,
    pub free_bytes: u64,
}

/// Runs one pressure pass at `now_ms` over `index`'s rows rooted at `root`, deciding with [`plan_pressure`].
///
/// Class membership is read from the index only once the free-space estimate sits below the floor; a pass above it reads nothing and takes nothing. Dry run logs `pressure-would-delete` for pieces and picture hours and touches nothing; enforce deletes pieces through `crate::expiry::delete_piece_staged` with deletion-log reason `pressure`, hands planned picture hours to the [`crate::scrub_pictures::ScrubStore`] attached to `index` for the picture thread to remove, and logs one `pressure-alert` per camera that actually lost within-retention pieces. The delete-everything guard does not apply here; the newest-hour rules bound the pass.
///
/// # Errors
/// [`ExpiryError::ReadRows`] when the rows or the class membership cannot be read; per-piece failures are counted in the report.
pub fn run_pressure_pass<S: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, S>,
    budget: PressureBudget,
    enforce: bool,
) -> Result<PassReport, ExpiryError> {
    run_pass_with_floor(
        root,
        index,
        now_ms,
        class_days,
        budget,
        PassControls {
            enforce,
            floor: None,
        },
    )
}

#[derive(Clone, Copy)]
pub(crate) struct PassControls {
    pub enforce: bool,
    pub floor: Option<u64>,
}

fn log_would_delete(plan: &PressurePlan) {
    for deletion in &plan.deletions {
        log_event(
            &deletion.row.camera,
            WOULD_DELETE_EVENT,
            format!(
                "seq={} size_bytes={}",
                deletion.row.seq, deletion.row.size_bytes
            ),
        );
    }
    for hour in &plan.picture_hours {
        log_event(
            &hour.camera,
            WOULD_DELETE_EVENT,
            format!(
                "hour_start_ms={} size_bytes={}",
                hour.hour_start_ms, hour.bytes
            ),
        );
    }
}

pub(crate) fn run_pass_with_floor<S: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, S>,
    budget: PressureBudget,
    controls: PassControls,
) -> Result<PassReport, ExpiryError> {
    let rows = index
        .all_pieces()
        .map_err(|source| ExpiryError::ReadRows { source })?;
    let enforce = controls.enforce;
    let plain_floor = floor_bytes(&rows, now_ms, budget.recording_cameras);
    let (pictures, picture_class_days, floor_bytes) = match (controls.floor, index.scrub_store()) {
        (None, None) => (Vec::new(), HashMap::new(), plain_floor),
        (None, Some(store)) => (
            store.hours_snapshot(),
            store.class_days().clone(),
            plain_floor.saturating_add(store.last_hour_bytes(now_ms)),
        ),
        (Some(floor_bytes), store) => {
            let pictures = store.map_or_else(Vec::new, ScrubStore::hours_snapshot);
            let picture_class_days =
                store.map_or_else(HashMap::new, |store| store.class_days().clone());
            (pictures, picture_class_days, floor_bytes)
        }
    };
    let class_seq = if budget.free_bytes < floor_bytes {
        expiry::class_membership(index, now_ms, class_days)?
    } else {
        HashMap::new()
    };
    let plan = plan_impl(&PlanParts {
        rows: &rows,
        pictures: &pictures,
        picture_class_days: &picture_class_days,
        now_ms,
        class_days,
        class_seq: &class_seq,
        free_bytes: budget.free_bytes,
        floor_bytes,
    });
    let mut report = PassReport {
        enforce,
        would_delete: plan.deletions.len(),
        ..PassReport::default()
    };
    if !enforce {
        log_would_delete(&plan);
        return Ok(report);
    }
    let mut within_deleted: HashMap<&str, usize> = HashMap::new();
    for deletion in &plan.deletions {
        let outcome = delete_piece_staged(
            root,
            index,
            &deletion.row,
            now_ms,
            PRESSURE_WORDS,
            &mut report,
            0,
        );
        if deletion.reason == PressureReason::WithinRetention
            && matches!(outcome, StepOutcome::Done)
        {
            *within_deleted
                .entry(deletion.row.camera.as_str())
                .or_default() += 1;
        }
    }
    if let Some(store) = index.scrub_store() {
        store.hand_off(plan.picture_hours.iter().cloned());
    }
    for alert in &plan.alerts {
        let Some(deleted) = within_deleted.get(alert.camera.as_str()) else {
            continue;
        };
        log_event(
            &alert.camera,
            ALERT_EVENT,
            format!(
                "days_held={} configured_days={} deleted={}",
                alert.days_held, alert.configured_days, deleted
            ),
        );
    }
    Ok(report)
}
