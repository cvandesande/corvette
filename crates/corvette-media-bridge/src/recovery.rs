//! Reconciles the visible recording tree with the index after a crash, before
//! any piece producer runs: each of the three states the design names has one.

use crate::index::{Index, IndexError, PieceRow};
use crate::piece_walk;
use crate::startup::{self, PROGRESS_INTERVAL, PassProgress};
use corvette_log::Component;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub inserted: u32,
    pub rows_dropped: u32,
    pub part_removed: u32,
    pub trash_removed: u32,
    pub quarantined: u32,
    pub skipped_dirs: u32,
    pub rows_refused: u32,
}

#[derive(Debug)]
pub enum RecoveryError {
    Io {
        operation: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    Index {
        source: IndexError,
    },
}

impl std::fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io {
                operation,
                path,
                source,
            } => write!(
                f,
                "recording recovery {operation} on {} failed: {source}",
                path.display()
            ),
            Self::Index { source } => {
                write!(f, "recording recovery index write failed: {source}")
            }
        }
    }
}

impl std::error::Error for RecoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Index { source } => Some(source),
        }
    }
}

const fn io_error(operation: &'static str, path: PathBuf, source: std::io::Error) -> RecoveryError {
    RecoveryError::Io {
        operation,
        path,
        source,
    }
}

const fn index_error(source: IndexError) -> RecoveryError {
    RecoveryError::Index { source }
}

fn missing_directory(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

const MAX_PIECE_BYTES: u64 = 256 * 1024 * 1024;

fn valid_camera_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn stored_path_is_safe(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// Where one piece file sits inside the fixed layout, with the root for
/// building the index row's root-relative path.
#[derive(Clone, Copy)]
struct PiecePlace<'a> {
    root: &'a Path,
    camera: &'a str,
    date: &'a str,
    hour: &'a str,
    name: &'a str,
    path: &'a Path,
}

/// Reconciles the recording tree with the index in one startup pass.
///
/// # Errors
/// Returns a [`RecoveryError`] when a directory, a quarantine rename, or an
/// index write fails; a file that cannot be read or parsed is quarantined
/// rather than an error.
pub fn scan(root: &Path, index: &mut Index) -> Result<ScanReport, RecoveryError> {
    scan_with_interval(root, index, PROGRESS_INTERVAL)
}

/// [`scan`] with the progress line interval set; the production entry passes [`PROGRESS_INTERVAL`].
///
/// # Errors
/// As [`scan`].
pub(crate) fn scan_with_interval(
    root: &Path,
    index: &mut Index,
    progress_interval: Duration,
) -> Result<ScanReport, RecoveryError> {
    let step = startup::Step::begin("recorder", "recovery");
    let mut progress = PassProgress::new("recorder", "recovery-progress", progress_interval);
    let mut report = ScanReport::default();
    sweep(
        root.join("recordings/.part"),
        "part-removed",
        &mut report.part_removed,
        &mut progress,
    )?;
    sweep(
        root.join(".trash"),
        "trash-removed",
        &mut report.trash_removed,
        &mut progress,
    )?;
    let rows = index.all_pieces().map_err(index_error)?;
    let indexed: HashSet<(String, u64)> = rows
        .iter()
        .map(|row| (row.camera.clone(), row.seq))
        .collect();
    let mut walked: HashSet<(String, u64)> = HashSet::new();
    scan_camera_tree(
        root,
        &indexed,
        index,
        &mut report,
        &mut progress,
        &mut walked,
    )?;
    drop_dangling_rows(root, index, &mut report, &mut progress, &walked)?;
    step.end(format_args!(
        "inserted={} rows-dropped={} parts-removed={} trash-removed={} quarantined={} skipped-dirs={} rows-refused={}",
        report.inserted,
        report.rows_dropped,
        report.part_removed,
        report.trash_removed,
        report.quarantined,
        report.skipped_dirs,
        report.rows_refused
    ));
    Ok(report)
}

fn sweep(
    dir: PathBuf,
    outcome: &str,
    count: &mut u32,
    progress: &mut PassProgress,
) -> Result<(), RecoveryError> {
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(source) if missing_directory(&source) => return Ok(()),
        Err(source) => return Err(io_error("list", dir, source)),
    };
    for entry in entries {
        progress.tick(None);
        let entry = entry.map_err(|source| io_error("list", dir.clone(), source))?;
        if !entry
            .file_type()
            .map_err(|source| io_error("inspect", entry.path(), source))?
            .is_file()
        {
            continue;
        }
        std::fs::remove_file(entry.path())
            .map_err(|source| io_error("remove swept file", entry.path(), source))?;
        corvette_log::debug(Component::Recorder, format_args!("recovery {outcome}"));
        *count = count.saturating_add(1);
    }
    Ok(())
}

fn sub_entries(
    dir: &Path,
    want_dir: bool,
    operation: &'static str,
) -> Result<Vec<(String, PathBuf)>, RecoveryError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(source) if missing_directory(&source) => return Ok(Vec::new()),
        Err(source) => return Err(io_error(operation, dir.to_path_buf(), source)),
    };
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| io_error(operation, dir.to_path_buf(), source))?;
        let is_dir = entry
            .file_type()
            .map_err(|source| io_error(operation, entry.path(), source))?
            .is_dir();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_dir == want_dir {
            found.push((name, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

fn scan_camera_tree(
    root: &Path,
    indexed: &HashSet<(String, u64)>,
    index: &mut Index,
    report: &mut ScanReport,
    progress: &mut PassProgress,
    walked: &mut HashSet<(String, u64)>,
) -> Result<(), RecoveryError> {
    for (camera, camera_dir) in sub_entries(&root.join("recordings"), true, "list cameras")? {
        if camera == ".part" {
            continue;
        }
        if !valid_camera_name(&camera) {
            corvette_log::debug(Component::Recorder, "recovery skipped-directory");
            report.skipped_dirs = report.skipped_dirs.saturating_add(1);
            continue;
        }
        let place_root = PiecePlaceRoot {
            root,
            camera: &camera,
            camera_dir: &camera_dir,
        };
        scan_camera(place_root, indexed, index, report, progress, walked)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct PiecePlaceRoot<'a> {
    root: &'a Path,
    camera: &'a str,
    camera_dir: &'a Path,
}

fn scan_camera(
    scope: PiecePlaceRoot<'_>,
    indexed: &HashSet<(String, u64)>,
    index: &mut Index,
    report: &mut ScanReport,
    progress: &mut PassProgress,
    walked: &mut HashSet<(String, u64)>,
) -> Result<(), RecoveryError> {
    for (date, date_dir) in sub_entries(scope.camera_dir, true, "list dates")? {
        for (hour, hour_dir) in sub_entries(&date_dir, true, "list hours")? {
            for (name, path) in sub_entries(&hour_dir, false, "list pieces")? {
                progress.tick(None);
                let place = PiecePlace {
                    root: scope.root,
                    camera: scope.camera,
                    date: &date,
                    hour: &hour,
                    name: &name,
                    path: &path,
                };
                scan_piece_file(place, indexed, index, report, walked)?;
            }
        }
    }
    Ok(())
}

fn scan_piece_file(
    place: PiecePlace<'_>,
    indexed: &HashSet<(String, u64)>,
    index: &mut Index,
    report: &mut ScanReport,
    walked: &mut HashSet<(String, u64)>,
) -> Result<(), RecoveryError> {
    let Some(stem) = place.name.strip_suffix(".mp4") else {
        return quarantine(&place, Quarantined::NameUnparseable, report);
    };
    let Some((start_text, seq_text)) = stem.split_once('-') else {
        return quarantine(&place, Quarantined::NameUnparseable, report);
    };
    let Ok(start_ms) = start_text.parse::<i64>() else {
        return quarantine(&place, Quarantined::NameUnparseable, report);
    };
    let Ok(seq) = seq_text.parse::<u64>() else {
        return quarantine(&place, Quarantined::NameUnparseable, report);
    };
    let place_key = (place.camera.to_owned(), seq);
    if indexed.contains(&place_key) {
        walked.insert(place_key);
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(place.path)
        .map_err(|source| io_error("inspect", place.path.to_path_buf(), source))?;
    if !meta.is_file() || meta.len() > MAX_PIECE_BYTES {
        return quarantine(&place, Quarantined::Seq(seq), report);
    }
    let Ok(bytes) = std::fs::read(place.path) else {
        return quarantine(&place, Quarantined::Seq(seq), report);
    };
    let Ok(facts) = piece_walk::walk(&bytes) else {
        return quarantine(&place, Quarantined::Seq(seq), report);
    };
    let Some(end_ms) = start_ms.checked_add(facts.duration_ms) else {
        return quarantine(&place, Quarantined::Seq(seq), report);
    };
    // piece_walk derives duration_ms from a u64 box sum, so it is never negative.
    let duration_s = std::time::Duration::from_millis(facts.duration_ms.abs_diff(0)).as_secs_f64();
    let row = PieceRow {
        camera: place.camera.to_owned(),
        seq,
        start_ms,
        end_ms,
        duration_s,
        path: format!(
            "recordings/{}/{}/{}/{}",
            place.camera, place.date, place.hour, place.name
        ),
        size_bytes: bytes.len() as u64,
        codec: facts.codec.to_owned(),
    };
    index.insert(&row).map_err(index_error)?;
    walked.insert(place_key);
    report.inserted = report.inserted.saturating_add(1);
    corvette_log::debug(
        Component::Recorder,
        format_args!("recovery inserted camera={} seq={seq}", place.camera),
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum Quarantined {
    NameUnparseable,
    Seq(u64),
}

fn quarantine(
    place: &PiecePlace<'_>,
    why: Quarantined,
    report: &mut ScanReport,
) -> Result<(), RecoveryError> {
    let lost_dir = place.root.join("lost+found");
    std::fs::create_dir_all(&lost_dir)
        .map_err(|error| io_error("create lost+found", lost_dir.clone(), error))?;
    let mut dest = lost_dir.join(format!("{}-{}", place.camera, place.name));
    let mut dup = 1u32;
    while dest.exists() {
        dest = lost_dir.join(format!("{}-{}.dup{dup}", place.camera, place.name));
        dup = dup.saturating_add(1);
    }
    std::fs::rename(place.path, &dest)
        .map_err(|error| io_error("quarantine move", place.path.to_path_buf(), error))?;
    match why {
        Quarantined::NameUnparseable => {
            corvette_log::warn(Component::Recorder, "recovery quarantined name-unparseable");
        }
        Quarantined::Seq(seq) => {
            corvette_log::warn(
                Component::Recorder,
                format_args!("recovery quarantined camera={} seq={seq}", place.camera),
            );
        }
    }
    report.quarantined = report.quarantined.saturating_add(1);
    Ok(())
}

/// Whether the disk walk lists the row's own file: the row's camera names a
/// walked directory and the stored name ends with the row's sequence.
fn path_is_walked(row: &PieceRow) -> bool {
    valid_camera_name(&row.camera)
        && row.path.starts_with(&format!("recordings/{}/", row.camera))
        && row.path.ends_with(&format!("-{}.mp4", row.seq))
}

fn drop_dangling_rows(
    root: &Path,
    index: &mut Index,
    report: &mut ScanReport,
    progress: &mut PassProgress,
    walked: &HashSet<(String, u64)>,
) -> Result<(), RecoveryError> {
    let rows = index.all_pieces().map_err(index_error)?;
    let total = rows.len() as u64;
    progress.start_phase();
    for row in rows {
        progress.tick(Some(total));
        if !stored_path_is_safe(&row.path) {
            report.rows_refused = report.rows_refused.saturating_add(1);
            corvette_log::warn(
                Component::Recorder,
                format_args!(
                    "recovery row-path-refused camera={} seq={}",
                    row.camera, row.seq
                ),
            );
            continue;
        }
        let file_present = if path_is_walked(&row) {
            walked.contains(&(row.camera.clone(), row.seq))
        } else {
            let path = root.join(&row.path);
            path.try_exists()
                .map_err(|source| io_error("stat", path, source))?
        };
        if file_present {
            continue;
        }
        index.remove(&row.camera, row.seq).map_err(index_error)?;
        report.rows_dropped = report.rows_dropped.saturating_add(1);
        corvette_log::debug(
            Component::Recorder,
            format_args!("recovery row-dropped camera={} seq={}", row.camera, row.seq),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use corvette_log::{Component, Level};
    use std::sync::Mutex;

    static STARTUP_LOG_LOCK: Mutex<()> = Mutex::new(());

    fn temp_store(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("corvette-startup-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("temp store created");
        dir
    }

    fn open_index(dir: &Path) -> Index {
        Index::open(&dir.join("index.sqlite"), &[("cam".to_string(), 10)]).expect("index opened")
    }

    fn junk_files(dir: &Path, first: u32, count: u32) {
        std::fs::create_dir_all(dir).expect("hour dir created");
        for i in first..first.saturating_add(count) {
            std::fs::write(dir.join(format!("junk{i}.mp4")), b"x").expect("junk file written");
        }
    }

    fn indexed_pieces(root: &Path, index: &mut Index, count: u64) {
        let hour_dir = root.join("recordings/cam/2026-12-07/12");
        std::fs::create_dir_all(&hour_dir).expect("hour dir created");
        for seq in 0..count {
            let start_ms =
                1_700_000_000_000_i64.saturating_add(seq.cast_signed().saturating_mul(60_000));
            let name = format!("{start_ms}-{seq}.mp4");
            std::fs::write(hour_dir.join(&name), b"x").expect("piece written");
            index
                .insert(&PieceRow {
                    camera: "cam".to_owned(),
                    seq,
                    start_ms,
                    end_ms: start_ms.saturating_add(60_000),
                    duration_s: 60.0,
                    path: format!("recordings/cam/2026-12-07/12/{name}"),
                    size_bytes: 1,
                    codec: "h264".to_owned(),
                })
                .expect("row inserted");
        }
    }

    fn line_count(line: &str, key: &str) -> u64 {
        let value = line
            .split_whitespace()
            .find_map(|word| word.rsplit(key).next().filter(|rest| *rest != word))
            .unwrap_or_else(|| panic!("no {key} in: {line}"));
        value
            .parse()
            .unwrap_or_else(|_| panic!("bad {key} in: {line}"))
    }

    #[test]
    fn every_progress_line_with_a_total_counts_within_its_own_total() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_store("recovery-own-total");
        let mut index = open_index(&root);
        indexed_pieces(&root, &mut index, 6);
        let (report, captured) = crate::supervise::captured_during(|| {
            scan_with_interval(&root, &mut index, Duration::ZERO)
                .expect("a store where every row has its file reconciles")
        });
        assert_eq!(
            (report.inserted, report.rows_dropped, report.quarantined),
            (0, 0, 0),
            "a matched store changes nothing"
        );
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let with_total: Vec<&String> = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == Level::Info
                    && *component == Component::Recorder
                    && sentence.starts_with("recovery-progress")
                    && sentence.contains(" total=")
            })
            .map(|(_, _, sentence)| sentence)
            .collect();
        assert!(
            !with_total.is_empty(),
            "the index-row pass must log progress against its own total"
        );
        for line in with_total {
            let done = line_count(line, "done=");
            let total = line_count(line, "total=");
            assert!(done <= total, "{done} exceeds {total} in: {line}");
        }
        std::fs::remove_dir_all(&root).expect("temp store removed");
    }

    #[test]
    fn a_row_whose_file_is_missing_is_still_dropped() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_store("recovery-missing");
        let mut index = open_index(&root);
        indexed_pieces(&root, &mut index, 2);
        std::fs::remove_file(root.join("recordings/cam/2026-12-07/12/1700000060000-1.mp4"))
            .expect("file removed");
        let report = scan(&root, &mut index).expect("scan over a missing piece");
        assert_eq!(report.rows_dropped, 1, "the row without its file goes");
        assert_eq!(report.inserted, 0);
        let rows: Vec<(String, u64)> = index
            .all_pieces()
            .expect("rows read")
            .into_iter()
            .map(|row| (row.camera, row.seq))
            .collect();
        assert_eq!(rows, vec![("cam".to_owned(), 0)]);
        std::fs::remove_dir_all(&root).expect("temp store removed");
    }

    #[test]
    fn a_file_without_a_row_is_still_quarantined() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_store("recovery-orphans");
        let hour = root.join("recordings/cam/2026-12-07/12");
        std::fs::create_dir_all(&hour).expect("hour dir created");
        std::fs::write(hour.join("1700000000000-9.mp4"), b"not an mp4").expect("file written");
        let mut index = open_index(&root);
        let report = scan(&root, &mut index).expect("scan over an orphan file");
        assert_eq!(report.quarantined, 1, "the unreadable file moves out");
        assert_eq!(report.inserted, 0);
        assert_eq!(report.rows_dropped, 0);
        assert!(!hour.join("1700000000000-9.mp4").exists());
        assert!(root.join("lost+found/cam-1700000000000-9.mp4").exists());
        std::fs::remove_dir_all(&root).expect("temp store removed");
    }

    #[test]
    fn a_moved_aside_file_logs_its_own_warn_line() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_store("recovery-quarantine-line");
        junk_files(&root.join("recordings/cam/2026-12-07/12"), 0, 1);
        let mut index = open_index(&root);
        let ((), captured) = crate::supervise::captured_during(|| {
            scan(&root, &mut index).expect("a name the walk cannot place quarantines");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the count below would be vacuous"
        );
        let fault = (
            Level::Warn,
            Component::Recorder,
            "recovery quarantined name-unparseable".to_string(),
        );
        assert_eq!(
            captured.iter().filter(|triple| *triple == &fault).count(),
            1,
            "one warn line names the file the pass could not place: {captured:?}"
        );
        std::fs::remove_dir_all(&root).expect("temp store removed");
    }

    #[test]
    fn a_row_whose_stored_name_carries_another_sequence_keeps_the_stat_decision() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = temp_store("recovery-seq-suffix");
        let hour = root.join("recordings/cam/2026-12-07/12");
        std::fs::create_dir_all(&hour).expect("hour dir created");
        std::fs::write(hour.join("1700000000000-7.mp4"), b"x").expect("piece written");
        let mut index = open_index(&root);
        for seq in 0..2 {
            index
                .insert(&PieceRow {
                    camera: "cam".to_owned(),
                    seq: seq * 2 + 5,
                    start_ms: 1_700_000_000_000,
                    end_ms: 1_700_000_060_000,
                    duration_s: 60.0,
                    path: "recordings/cam/2026-12-07/12/1700000000000-7.mp4".to_owned(),
                    size_bytes: 1,
                    codec: "h264".to_owned(),
                })
                .expect("row inserted");
        }
        let report = scan(&root, &mut index).expect("scan over a name with another sequence");
        assert_eq!(
            report.rows_dropped, 0,
            "the row keeps the stat answer while the named file is there"
        );
        assert_eq!(report.inserted, 0);
        assert_eq!(report.quarantined, 0);
        assert_eq!(index.all_pieces().expect("rows read").len(), 2);
        std::fs::remove_dir_all(&root).expect("temp store removed");
    }

    #[test]
    fn the_recovery_pass_logs_one_end_line_with_counts_and_elapsed() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = temp_store("recovery-order");
        let mut index = open_index(&dir);
        let ((), lines) = crate::supervise::captured_during(|| {
            scan(&dir, &mut index).expect("empty store scans clean");
        });
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let ends: Vec<&String> = lines
            .iter()
            .filter(|(level, component, sentence)| {
                *level == Level::Info
                    && *component == Component::Recorder
                    && sentence.starts_with("recovery-end elapsed_ms=")
            })
            .map(|(_, _, sentence)| sentence)
            .collect();
        assert_eq!(ends.len(), 1, "one collapsed end line names the step");
        assert!(
            ends[0].contains("elapsed_ms=") && ends[0].contains("inserted=0"),
            "{}",
            ends[0]
        );
        assert!(
            lines
                .iter()
                .all(|(_, _, sentence)| !sentence.starts_with("recovery-begin")),
            "the begin half folds into the end line"
        );
        std::fs::remove_dir_all(&dir).expect("temp store removed");
    }

    #[test]
    fn an_empty_store_logs_its_end_line_only() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = temp_store("recovery-empty");
        let mut index = open_index(&dir);
        let ((), lines) = crate::supervise::captured_during(|| {
            scan(&dir, &mut index).expect("empty store scans clean");
        });
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the count below would be vacuous"
        );
        assert_eq!(
            lines
                .iter()
                .filter(|(_, _, sentence)| sentence.starts_with("recovery-"))
                .count(),
            1,
            "an empty store logs the collapsed end line only"
        );
        std::fs::remove_dir_all(&dir).expect("temp store removed");
    }

    #[test]
    fn a_pass_over_a_temp_store_logs_one_progress_line_per_injected_interval() {
        let _guard = STARTUP_LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hour = temp_store("recovery-progress").join("recordings/cam/2026-12-07/12");
        let root = &hour
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        junk_files(&hour, 0, 12);
        let mut index = open_index(root);
        let ((), captured) = crate::supervise::captured_during(|| {
            scan_with_interval(root, &mut index, Duration::ZERO).expect("junk files quarantine");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let progress: Vec<&String> = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == Level::Info
                    && *component == Component::Recorder
                    && sentence.starts_with("recovery-progress")
            })
            .map(|(_, _, sentence)| sentence)
            .collect();
        assert_eq!(progress.len(), 12, "one line per file at the zero interval");
        assert!(progress.last().is_some_and(|l| l.contains("done=12")));
        assert!(progress.iter().all(|l| !l.contains("total=")));
        junk_files(&hour, 100, 5);
        let ((), captured) = crate::supervise::captured_during(|| {
            scan_with_interval(root, &mut index, Duration::from_secs(100_000)).expect("scan");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the count below would be vacuous"
        );
        assert!(
            captured
                .iter()
                .all(|(_, _, sentence)| !sentence.starts_with("recovery-progress")),
            "a huge interval logs no progress line: {captured:?}"
        );
        std::fs::remove_dir_all(root).expect("temp store removed");
    }
}
