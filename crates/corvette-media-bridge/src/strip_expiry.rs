//! Strip hour directories: which classes touch each hour, when an hour ages out under the shared class rule, the hourly pass that removes whole hour directories no class keeps, and the removal of the hours a pressure pass planned.

use crate::expiry::{ClassSeqs, class_membership, is_expired};
use crate::index::{ClassDays, Index, PieceRow};
use crate::utc::{hour_start_ms, utc_parts};
use corvette_log::{Component, debug, warn};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};

const TREE_DIR: &str = "strip";
const HOUR_MS: i64 = 3_600_000;
/// The marker an hour carries in each class that touches it, so [`crate::expiry::is_expired`] decides it by the piece rule.
pub(crate) const HOUR_KEEP_SEQ: u64 = u64::MAX;

/// One strip hour with its bytes, shaped so a pressure plan can weigh it against pieces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureHour {
    pub camera: String,
    pub hour_start_ms: i64,
    pub hour_end_ms: i64,
    pub bytes: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExpiryReport {
    pub removed_hours: usize,
    pub refused_cameras: usize,
}

/// The hour directory `instant_ms` falls in: `strip/<camera>/<YYYY-MM-DD>/<HH>`.
#[must_use]
pub fn hour_dir(root: &Path, camera: &str, instant_ms: i64) -> PathBuf {
    let parts = utc_parts(instant_ms);
    let mut dir = root.join(TREE_DIR).join(camera);
    dir.push(format!(
        "{:04}-{:02}-{:02}",
        parts.year, parts.month, parts.day
    ));
    dir.push(format!("{:02}", parts.hour));
    dir
}

const fn hour_end_of(instant_ms: i64) -> i64 {
    instant_ms
        .div_euclid(HOUR_MS)
        .saturating_mul(HOUR_MS)
        .saturating_add(HOUR_MS)
}

/// Picture bytes of hours ending within the last hour, the amount the pressure floor grows by.
#[must_use]
pub(crate) fn last_hour_bytes(hours: &[PictureHour], now_ms: i64) -> u64 {
    let since = now_ms.saturating_sub(HOUR_MS);
    hours
        .iter()
        .filter(|hour| hour.hour_end_ms > since)
        .map(|hour| hour.bytes)
        .fold(0, u64::saturating_add)
}

/// Every tallied strip hour: each camera of `class_days` whose directory is a real directory contributes its parseable hour directories with the bytes of the files they hold; anything else is tallied nothing.
#[must_use]
pub fn strip_hours<S: BuildHasher>(
    root: &Path,
    class_days: &HashMap<String, ClassDays, S>,
) -> Vec<PictureHour> {
    let tree = root.join(TREE_DIR);
    let mut names: Vec<&String> = class_days.keys().collect();
    names.sort();
    let mut hours = Vec::new();
    for camera in names {
        let camera_dir = tree.join(camera);
        if !fs::symlink_metadata(&camera_dir).is_ok_and(|meta| meta.file_type().is_dir()) {
            continue;
        }
        for (dir, hour_end) in hour_dirs(&camera_dir, camera, &mut HashSet::new()) {
            hours.push(PictureHour {
                camera: camera.clone(),
                hour_start_ms: hour_end.saturating_sub(HOUR_MS),
                hour_end_ms: hour_end,
                bytes: hour_dir_bytes(&dir, camera),
            });
        }
    }
    hours.sort_by(|a, b| {
        (a.hour_end_ms, a.camera.as_str()).cmp(&(b.hour_end_ms, b.camera.as_str()))
    });
    hours
}

/// The hour directories of one camera as `(path, hour end)`; names that do not parse as the layout never expire.
fn hour_dirs<S: BuildHasher>(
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
                warn(
                    Component::Scrub,
                    format_args!("strip expiry failed: {}: {source}", date_path.display()),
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
            if let Some(start) = hour_start_ms(year, month, day, hour) {
                hours.push((hour_path, hour_end_of(start)));
            }
        }
    }
    hours
}

/// One line per shape the layout cannot walk, the set keeping a persistent skip to one line per path across the hourly passes.
fn note_tree_shape<S: BuildHasher>(
    camera: &str,
    path: &Path,
    file_type: fs::FileType,
    tree_shapes: &mut HashSet<String, S>,
) {
    let kind = if file_type.is_symlink() {
        "symlink"
    } else {
        "not a directory"
    };
    let shown = path.display().to_string();
    if tree_shapes.insert(shown.clone()) {
        warn(
            Component::Scrub,
            format_args!("{camera}: strip tree entry is {kind}: {shown}"),
        );
    }
}

/// One line per process lifetime for an hour directory the tally cannot read, so the pressure floor's under-count is visible without repeating every pass.
fn note_tally_failure(camera: &str, dir: &Path, source: &std::io::Error) {
    static FAILED: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
        std::sync::LazyLock::new(std::sync::Mutex::<HashSet<String>>::default);
    let shown = dir.display().to_string();
    if FAILED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(shown.clone())
    {
        warn(
            Component::Scrub,
            format_args!("{camera}: strip hour tally failed: {shown}: {source}"),
        );
    }
}

fn hour_dir_bytes(dir: &Path, camera: &str) -> u64 {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) => {
            note_tally_failure(camera, dir, &source);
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

/// The classes touching each strip hour: a class touches every hour a piece it flags overlaps, so [`crate::expiry::is_expired`] decides the hour by the same rule as a piece; rows of cameras missing from `class_days` are skipped.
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
        let last_hour_end = hour_end_of(row.end_ms.saturating_sub(1));
        let mut hour_end = hour_end_of(row.start_ms);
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

/// Removes whole strip hour directories that no class still keeps over the hour's span — the shared keep-until rule through [`crate::expiry::is_expired`], with the hour touched by a class when one of its pieces is flagged by that class — keeping forever when every window is `0` and touching nothing while `enforce` is off; a pass removing more than 90 percent of a camera's hours is refused and logged so a clock jump cannot wipe the tree; cameras without class windows and names that do not parse as the layout are left alone. An unreadable index ends the pass touching nothing: membership cannot be decided without it.
pub fn run_pass<S: BuildHasher>(
    root: &Path,
    index: &Index,
    enforce: bool,
    now_ms: i64,
    class_days: &HashMap<String, ClassDays, S>,
    tree_shapes: &mut HashSet<String, S>,
) -> ExpiryReport {
    let mut report = ExpiryReport::default();
    if !enforce {
        return report;
    }
    let tree = root.join(TREE_DIR);
    let Ok(camera_dirs) = fs::read_dir(&tree) else {
        return report;
    };
    let mut names: Vec<String> = Vec::new();
    for entry in camera_dirs {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    let unreadable = || {
        warn(
            Component::Scrub,
            "strip expiry failed: the recording index could not be read",
        );
    };
    let Ok(class_seq) = class_membership(index, now_ms, class_days) else {
        unreadable();
        return report;
    };
    let Ok(rows) = index.all_pieces() else {
        unreadable();
        return report;
    };
    let hour_keeps = hour_keeps_by_class(class_days, &class_seq, &rows);
    let no_touch = ClassSeqs::default();
    for camera in names {
        let Some(days) = class_days.get(&camera) else {
            continue;
        };
        let hours = hour_dirs(&tree.join(&camera), &camera, tree_shapes);
        let total = hours.len();
        let expired: Vec<(&PathBuf, i64)> = hours
            .iter()
            .filter(|(_, hour_end)| {
                let keeps = hour_keeps
                    .get(camera.as_str())
                    .and_then(|hours| hours.get(hour_end))
                    .unwrap_or(&no_touch);
                is_expired(HOUR_KEEP_SEQ, *hour_end, now_ms, days, keeps)
            })
            .map(|(dir, hour_end)| (dir, *hour_end))
            .collect();
        let would_delete = expired.len();
        if would_delete.saturating_mul(100) > total.saturating_mul(90) {
            warn(
                Component::Scrub,
                format_args!(
                    "{camera}: strip expiry refused: would delete {would_delete} of {total} hours"
                ),
            );
            report.refused_cameras = report.refused_cameras.saturating_add(1);
            continue;
        }
        for (dir, _) in expired {
            let bytes = hour_dir_bytes(dir, camera.as_str());
            match fs::remove_dir_all(dir) {
                Ok(()) => {
                    debug(
                        Component::Scrub,
                        format_args!(
                            "{camera}: strip hour {} aged out: {bytes} bytes",
                            dir.display()
                        ),
                    );
                    report.removed_hours = report.removed_hours.saturating_add(1);
                }
                Err(source) => warn(
                    Component::Scrub,
                    format_args!("{camera}: strip expiry failed: {}: {source}", dir.display()),
                ),
            }
        }
    }
    report
}

/// Removes the strip hour directories a pressure pass planned, oldest first as planned; a camera directory that is not a real directory is skipped, never followed.
pub fn remove_hours(root: &Path, hours: &[PictureHour]) {
    for hour in hours {
        let camera_dir = root.join(TREE_DIR).join(&hour.camera);
        if !fs::symlink_metadata(&camera_dir).is_ok_and(|meta| meta.file_type().is_dir()) {
            warn(
                Component::Scrub,
                format_args!(
                    "{}: strip pressure removal skipped: {} is not a directory",
                    hour.camera,
                    camera_dir.display()
                ),
            );
            continue;
        }
        let dir = hour_dir(root, &hour.camera, hour.hour_start_ms);
        match fs::remove_dir_all(&dir) {
            Ok(()) => debug(
                Component::Scrub,
                format_args!(
                    "{}: strip hour {} removed under pressure: {} bytes",
                    hour.camera,
                    dir.display(),
                    hour.bytes
                ),
            ),
            Err(source) => warn(
                Component::Scrub,
                format_args!(
                    "{}: strip pressure removal failed: {}: {source}",
                    hour.camera,
                    dir.display()
                ),
            ),
        }
    }
}

fn parse_date(name: &str) -> Option<(i64, i64, i64)> {
    let mut parts = name.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse().ok()?;
    let day = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((year, month, day))
}

fn parse_hour(name: &str) -> Option<i64> {
    if name.is_empty() || name.len() > 2 || !name.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    name.parse().ok()
}
