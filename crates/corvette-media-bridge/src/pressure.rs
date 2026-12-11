//! Plans and enforces pressure deletion, oldest footage first: the pure [`plan_pressure`], the executing [`run_pressure_pass`], and their log vocabulary.

use crate::expiry::{self, ExpiryError, PassReport, StageWords, StepOutcome, delete_piece_staged};
use crate::index::{Index, PieceRow};
use crate::scrub_pictures::{PictureHour, ScrubStore};
use crate::supervise::log_event;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
    retention_days: &HashMap<String, u32, S>,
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
            configured_days: retention_days.get(camera).copied().unwrap_or(0),
            deleted,
        });
    }
    alerts
}

/// Plans the pieces one pressure pass takes from `rows` at `now_ms`.
///
/// `retention_days` is per camera (absent or zero means the camera never expires), `recording_cameras` feeds the fallback floor, and `free_bytes` is the estimated free space, which grows by each planned piece's `size_bytes`. Pieces keyed in `held` are review-held: the expired stage never takes them, and the within-retention stage takes them at the hard floor like any other within-retention piece, because freeing space wins there. The floor is one hour of the measured last-hour recording rate, falling back to the fallback rate times `recording_cameras` until an hour of history exists, and the hard floor is a quarter of it; below the floor expired pieces go oldest-first until the estimate reaches it or none remain, and still below the hard floor after that within-retention pieces go oldest-first across cameras, never one inside a camera's newest hour. Saturating throughout, so no input panics. Each alert carries `days_held`, whole days from its camera's oldest remaining piece to `now`, and `configured_days`, that camera's retention with zero meaning never expires.
#[must_use]
pub fn plan_pressure<S: BuildHasher, T: BuildHasher>(
    rows: &[PieceRow],
    now_ms: i64,
    retention_days: &HashMap<String, u32, S>,
    held: &HashSet<(String, u64), T>,
    recording_cameras: usize,
    free_bytes: u64,
) -> PressurePlan {
    let floor_bytes = floor_bytes(rows, now_ms, recording_cameras);
    plan_impl(&PlanParts {
        rows,
        pictures: &[],
        scrub_retention_days: &HashMap::new(),
        now_ms,
        retention_days,
        held,
        free_bytes,
        floor_bytes,
    })
}

/// Plans the pieces and the hours tallied in `store`, one pressure pass taken at `now_ms`.
///
/// Picture hours join the pieces' two stages: an hour that ended before its camera's `scrub.retention_days` cutoff joins the expired stage, any other hour joins the within-retention stage but never one inside its camera's newest picture hour, and inside each stage pieces and hours go oldest first by end time, each freeing its own bytes toward the same estimate. The floor is the pieces' last-hour floor plus the picture bytes of hours ending within the last hour.
#[must_use]
pub fn plan_pressure_with_pictures<S: BuildHasher, T: BuildHasher>(
    rows: &[PieceRow],
    store: &ScrubStore,
    now_ms: i64,
    retention_days: &HashMap<String, u32, S>,
    held: &HashSet<(String, u64), T>,
    recording_cameras: usize,
    free_bytes: u64,
) -> PressurePlan {
    let pictures = store.hours_snapshot();
    let scrub_clock = store.scrub_clock_days();
    let floor_bytes =
        floor_bytes(rows, now_ms, recording_cameras).saturating_add(store.last_hour_bytes(now_ms));
    plan_impl(&PlanParts {
        rows,
        pictures: &pictures,
        scrub_retention_days: &scrub_clock,
        now_ms,
        retention_days,
        held,
        free_bytes,
        floor_bytes,
    })
}

struct PlanParts<'a, S: BuildHasher, T: BuildHasher, R: BuildHasher> {
    rows: &'a [PieceRow],
    pictures: &'a [PictureHour],
    scrub_retention_days: &'a HashMap<String, u32, R>,
    now_ms: i64,
    retention_days: &'a HashMap<String, u32, S>,
    held: &'a HashSet<(String, u64), T>,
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

fn expired_queue<'a, S: BuildHasher, T: BuildHasher, R: BuildHasher>(
    parts: &PlanParts<'a, S, T, R>,
) -> Vec<PlannedItem<'a>> {
    let expired = |row: &PieceRow| {
        expiry::cutoff_ms(parts.now_ms, parts.retention_days.get(&row.camera).copied())
            .is_some_and(|cutoff| row.end_ms < cutoff)
    };
    let picture_expired = |hour: &PictureHour| {
        expiry::cutoff_ms(
            parts.now_ms,
            parts.scrub_retention_days.get(&hour.camera).copied(),
        )
        .is_some_and(|cutoff| hour.hour_end_ms < cutoff)
    };
    parts
        .rows
        .iter()
        .filter(|row| expired(row) && !parts.held.contains(&(row.camera.clone(), row.seq)))
        .map(PlannedItem::Piece)
        .chain(
            parts
                .pictures
                .iter()
                .filter(|hour| picture_expired(hour))
                .map(PlannedItem::Picture),
        )
        .collect()
}

fn within_retention_queue<'a, S: BuildHasher, T: BuildHasher, R: BuildHasher>(
    parts: &PlanParts<'a, S, T, R>,
) -> Vec<PlannedItem<'a>> {
    let expired = |row: &PieceRow| {
        expiry::cutoff_ms(parts.now_ms, parts.retention_days.get(&row.camera).copied())
            .is_some_and(|cutoff| row.end_ms < cutoff)
    };
    let picture_expired = |hour: &PictureHour| {
        expiry::cutoff_ms(
            parts.now_ms,
            parts.scrub_retention_days.get(&hour.camera).copied(),
        )
        .is_some_and(|cutoff| hour.hour_end_ms < cutoff)
    };
    let newest_end = newest_ends(parts.rows.iter(), |row| (row.camera.as_str(), row.end_ms));
    let newest_picture_end = newest_ends(parts.pictures.iter(), |hour| {
        (hour.camera.as_str(), hour.hour_end_ms)
    });
    parts
        .rows
        .iter()
        .filter(|row| !expired(row) || parts.held.contains(&(row.camera.clone(), row.seq)))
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
                .filter(|hour| !picture_expired(hour))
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

fn plan_impl<S: BuildHasher, T: BuildHasher, R: BuildHasher>(
    parts: &PlanParts<'_, S, T, R>,
) -> PressurePlan {
    let hard_floor_bytes = parts.floor_bytes / 4;
    let mut estimate = parts.free_bytes;
    let mut deletions: Vec<PressureDeletion> = Vec::new();
    let mut picture_hours: Vec<PictureHour> = Vec::new();
    if estimate < parts.floor_bytes {
        take_until(
            expired_queue(parts),
            &mut estimate,
            parts.floor_bytes,
            &mut deletions,
            &mut picture_hours,
            PressureReason::Expired,
        );
    }
    if estimate < hard_floor_bytes {
        take_until(
            within_retention_queue(parts),
            &mut estimate,
            hard_floor_bytes,
            &mut deletions,
            &mut picture_hours,
            PressureReason::WithinRetention,
        );
    }
    let alerts = build_alerts(parts.rows, &deletions, parts.now_ms, parts.retention_days);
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
/// Dry run logs `pressure-would-delete` for pieces and picture hours and touches nothing; enforce deletes pieces through `crate::expiry::delete_piece_staged` with deletion-log reason `pressure`, hands planned picture hours to the [`crate::scrub_pictures::ScrubStore`] attached to `index` for the picture thread to remove, and logs one `pressure-alert` per camera that actually lost within-retention pieces. The delete-everything guard does not apply here; the newest-hour rules bound the pass.
///
/// # Errors
/// [`ExpiryError::ReadRows`] when the rows cannot be read; per-piece failures are counted in the report.
pub fn run_pressure_pass<S: BuildHasher, T: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    retention_days: &HashMap<String, u32, S>,
    event_retention_days: &HashMap<String, u32, T>,
    budget: PressureBudget,
    enforce: bool,
) -> Result<PassReport, ExpiryError> {
    run_pass_with_floor(
        root,
        index,
        now_ms,
        retention_days,
        event_retention_days,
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

pub(crate) fn run_pass_with_floor<S: BuildHasher, T: BuildHasher>(
    root: &Path,
    index: &mut Index,
    now_ms: i64,
    retention_days: &HashMap<String, u32, S>,
    event_retention_days: &HashMap<String, u32, T>,
    budget: PressureBudget,
    controls: PassControls,
) -> Result<PassReport, ExpiryError> {
    let rows = index
        .all_pieces()
        .map_err(|source| ExpiryError::ReadRows { source })?;
    let floors = expiry::camera_floors(now_ms, retention_days, event_retention_days);
    let held = expiry::held_from_floors(index, &floors)
        .map_err(|source| ExpiryError::ReadRows { source })?;
    let enforce = controls.enforce;
    let plan = match (controls.floor, index.scrub_store()) {
        (None, None) => plan_pressure(
            &rows,
            now_ms,
            retention_days,
            &held,
            budget.recording_cameras,
            budget.free_bytes,
        ),
        (None, Some(store)) => plan_pressure_with_pictures(
            &rows,
            store,
            now_ms,
            retention_days,
            &held,
            budget.recording_cameras,
            budget.free_bytes,
        ),
        (Some(floor_bytes), store) => {
            let pictures = store.map_or_else(Vec::new, ScrubStore::hours_snapshot);
            let scrub_clock = store.map_or_else(HashMap::new, ScrubStore::scrub_clock_days);
            plan_impl(&PlanParts {
                rows: &rows,
                pictures: &pictures,
                scrub_retention_days: &scrub_clock,
                now_ms,
                retention_days,
                held: &held,
                free_bytes: budget.free_bytes,
                floor_bytes,
            })
        }
    };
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
