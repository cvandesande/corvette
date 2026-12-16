use corvette_media_bridge::expiry::{self, PassReport};
use corvette_media_bridge::index::{ClassDays, Index, PieceRow};
use corvette_media_bridge::recovery::{self, ScanReport};
use corvette_media_bridge::review_picture;
use corvette_media_bridge::utc::utc_parts;
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

const DAY: i64 = 86_400_000;
const NOW: i64 = 1_790_000_000_000;

fn fresh_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("corvette-expiry-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("test root created");
    dir
}

fn open_index(root: &Path) -> Index {
    Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4)]).expect("index opens")
}

fn classes(entries: &[(&str, u32)]) -> HashMap<String, ClassDays> {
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

fn piece_dir_name(start_ms: i64) -> (String, String) {
    let parts = utc_parts(start_ms);
    (
        format!("{:04}-{:02}-{:02}", parts.year, parts.month, parts.day),
        format!("{:02}", parts.hour),
    )
}

fn piece_relative_path(start_ms: i64, seq: u64) -> String {
    let (date, hour) = piece_dir_name(start_ms);
    format!("recordings/front/{date}/{hour}/{start_ms}-{seq}.mp4")
}

/// Writes the piece file at the recorder's tree location and inserts its row.
fn seed_piece(root: &Path, index: &mut Index, seq: u64, start_ms: i64, end_ms: i64) {
    let relative = piece_relative_path(start_ms, seq);
    let contents = format!("piece-front-{seq}").into_bytes();
    let full = root.join(&relative);
    std::fs::create_dir_all(full.parent().expect("the path names a directory"))
        .expect("piece directory created");
    std::fs::write(&full, &contents).expect("piece file written");
    index
        .insert(&PieceRow {
            camera: "front".to_owned(),
            seq,
            start_ms,
            end_ms,
            duration_s: std::time::Duration::from_millis(
                u64::try_from(end_ms.saturating_sub(start_ms))
                    .expect("test piece durations are positive"),
            )
            .as_secs_f64(),
            path: relative,
            size_bytes: contents.len() as u64,
            codec: "h264".to_owned(),
        })
        .expect("row inserted");
}

fn row_set(index: &Index) -> Vec<(String, u64)> {
    index
        .all_pieces()
        .expect("rows read")
        .iter()
        .map(|row| (row.camera.clone(), row.seq))
        .collect()
}

fn file_present(root: &Path, start_ms: i64, seq: u64) -> bool {
    root.join(piece_relative_path(start_ms, seq)).exists()
}

fn deletion_lines(root: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(root.join("deletions.log.jsonl")).expect("log readable");
    text.lines().map(str::to_owned).collect()
}

fn trash_files(root: &Path) -> Vec<String> {
    match std::fs::read_dir(root.join(".trash")) {
        Ok(entries) => entries
            .map(|entry| {
                entry
                    .expect("trash entry readable")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("trash unreadable: {error}"),
    }
}

const CHILD_ENV: &str = "CORVETTE_EXPIRY_CHILD_RUN";
const GUARD_TOKEN: &str = "guard-child";
const DRY_RUN_TOKEN: &str = "dry-run-child";
const GUARD_TEST: &str = "a_four_hundred_day_clock_jump_refuses_the_pass_and_deletes_nothing";
const DRY_RUN_TEST: &str =
    "a_dry_run_changes_no_file_and_no_row_and_logs_one_would_delete_summary_per_camera";

fn spawn_child(token: &str, test_name: &str) -> std::process::Output {
    std::process::Command::new(std::env::current_exe().expect("test binary path"))
        .arg("--exact")
        .arg(test_name)
        .arg("--nocapture")
        .env_remove(CHILD_ENV)
        .env(CHILD_ENV, token)
        .output()
        .expect("the child test runs")
}

/// Grammar lines carry fixed columns: level at bytes 9..14, component padded at 15..24.
fn grammar_triples(stderr: &str) -> Vec<(&str, &str, &str)> {
    stderr
        .lines()
        .filter_map(|line| {
            let level = line.get(9..14)?;
            if !matches!(level, "ERROR" | "WARN " | "INFO " | "DEBUG" | "TRACE") {
                return None;
            }
            if line.as_bytes().get(2) != Some(&b':')
                || line.as_bytes().get(5) != Some(&b':')
                || line.as_bytes().get(14) != Some(&b' ')
                || line.as_bytes().get(24) != Some(&b' ')
            {
                return None;
            }
            Some((level, line.get(15..24)?.trim_end(), line.get(25..)?))
        })
        .collect()
}

#[test]
fn enforce_deletes_exactly_the_expired_pieces_and_writes_one_log_line_each() {
    let root = fresh_root("enforce-normal");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(
        &root,
        &mut index,
        2,
        NOW - 7 * DAY - 2000,
        NOW - 7 * DAY - 1000,
    );
    seed_piece(&root, &mut index, 3, NOW - 7 * DAY - 2000, NOW - 7 * DAY);
    seed_piece(&root, &mut index, 4, NOW - 3_600_000, NOW - 1000);

    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(
        report,
        PassReport {
            enforce: true,
            would_delete: 2,
            deleted: 2,
            refused_cameras: 0,
            step_failures: [0; 4],
            budget_hit: false,
            remaining: 0,
        }
    );
    assert!(
        !file_present(&root, NOW - 8 * DAY, 1) && !file_present(&root, NOW - 7 * DAY - 2000, 2),
        "expired files gone"
    );
    assert!(
        file_present(&root, NOW - 7 * DAY - 2000, 3),
        "a piece ending exactly on the cutoff survives"
    );
    assert!(file_present(&root, NOW - 3_600_000, 4), "fresh piece kept");
    assert_eq!(
        row_set(&index),
        vec![("front".to_owned(), 3), ("front".to_owned(), 4)]
    );
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 2, "one log line per deleted piece");
    assert!(lines[0].contains("\"seq\":1"));
    assert!(lines[1].contains("\"seq\":2"));
    assert!(
        trash_files(&root).is_empty(),
        "the trash file is unlinked in the unlink step"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn zero_retention_deletes_nothing_in_enforce_mode() {
    let root = fresh_root("zero-retention");
    let mut index = open_index(&root);
    seed_piece(
        &root,
        &mut index,
        1,
        NOW - 400 * DAY,
        NOW - 400 * DAY + 1000,
    );
    seed_piece(
        &root,
        &mut index,
        2,
        NOW - 500 * DAY,
        NOW - 500 * DAY + 1000,
    );

    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 0)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 0);
    assert_eq!(report.would_delete, 0);
    assert!(file_present(&root, NOW - 400 * DAY, 1));
    assert!(file_present(&root, NOW - 500 * DAY, 2));
    assert_eq!(row_set(&index).len(), 2);
    assert!(!root.join("deletions.log.jsonl").exists());
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_four_hundred_day_clock_jump_refuses_the_pass_and_deletes_nothing() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == GUARD_TOKEN {
        let root = fresh_root("guard-child");
        let mut index = open_index(&root);
        for seq in 1..=10 {
            let age_ms = i64::try_from(seq).expect("test sequence fits i64") * 1000;
            seed_piece(&root, &mut index, seq, NOW - age_ms, NOW);
        }
        let report = expiry::run_pass(
            &root,
            &mut index,
            NOW + 400 * DAY,
            &classes(&[("front", 7)]),
            true,
            &mut || 0,
        )
        .expect("pass runs");
        assert_eq!(report.deleted, 0, "a tripped guard deletes nothing");
        assert_eq!(report.refused_cameras, 1);
        assert_eq!(report.would_delete, 0);
        assert_eq!(row_set(&index).len(), 10, "every row survives");
        assert!(!root.join("deletions.log.jsonl").exists());
        std::fs::remove_dir_all(&root).expect("temp root removed");
        return;
    }
    let output = spawn_child(GUARD_TOKEN, GUARD_TEST);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the child run failed:\n{stderr}");
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        triples
            .iter()
            .filter(|(level, component, sentence)| *level == "WARN "
                && *component == "storage"
                && sentence.starts_with("front: expiry-refused"))
            .count(),
        1,
        "one refusal line\n{stderr}"
    );
    assert_eq!(
        triples
            .iter()
            .filter(|(level, component, sentence)| *level == "WARN "
                && *component == "storage"
                && sentence.starts_with("front: expiry-alert"))
            .count(),
        1,
        "one alert line\n{stderr}"
    );
    assert_eq!(
        triples
            .iter()
            .filter(|(_, _, sentence)| sentence.contains("expiry-step-failed"))
            .count(),
        0
    );
}

#[test]
fn a_few_hour_clock_jump_expires_inside_the_window_without_a_refusal() {
    let root = fresh_root("hours-jump");
    let mut index = open_index(&root);
    seed_piece(
        &root,
        &mut index,
        1,
        NOW - 7 * DAY - 4 * 3_600_000,
        NOW - 7 * DAY - 3 * 3_600_000,
    );
    seed_piece(
        &root,
        &mut index,
        2,
        NOW - 7 * DAY,
        NOW - 7 * DAY + 5 * 3_600_000,
    );
    for seq in 3..=10 {
        seed_piece(&root, &mut index, seq, NOW - 2 * DAY, NOW - DAY);
    }

    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW + 4 * 3_600_000,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.refused_cameras, 0, "a partial set never trips");
    assert_eq!(report.deleted, 1);
    assert!(!file_present(&root, NOW - 7 * DAY - 4 * 3_600_000, 1));
    assert!(file_present(&root, NOW - 7 * DAY, 2));
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

fn tree_snapshot(dir: &Path, root: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).expect("directory readable") {
        let path = entry.expect("entry readable").path();
        if path.is_dir() {
            tree_snapshot(&path, root, out);
        } else {
            let relative = path
                .strip_prefix(root)
                .expect("snapshot stays under the root")
                .display()
                .to_string();
            // The WAL shared-memory mirror is rewritten by SQLite on any read
            // transaction, so it cannot be byte-equal across a reading pass;
            // index.sqlite and its -wal are still compared in full.
            if relative != "index.sqlite-shm" {
                out.push((relative, std::fs::read(&path).expect("file readable")));
            }
        }
    }
}

#[test]
fn a_dry_run_changes_no_file_and_no_row_and_logs_one_would_delete_summary_per_camera() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == DRY_RUN_TOKEN {
        corvette_log::set_level(corvette_log::Component::Storage, corvette_log::Level::Debug);
        let root = fresh_root("dry-run-child");
        let mut index = open_index(&root);
        for seq in 1..=3 {
            seed_piece(&root, &mut index, seq, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
        }
        seed_piece(&root, &mut index, 4, NOW - DAY, NOW);

        let mut files_before = Vec::new();
        tree_snapshot(&root, &root, &mut files_before);
        files_before.sort();
        let rows_before = row_set(&index);

        let report = expiry::run_pass(
            &root,
            &mut index,
            NOW,
            &classes(&[("front", 7)]),
            false,
            &mut || 0,
        )
        .expect("dry pass runs");
        assert_eq!(report.would_delete, 3);
        assert_eq!(report.deleted, 0);

        let mut files_after = Vec::new();
        tree_snapshot(&root, &root, &mut files_after);
        files_after.sort();
        assert_eq!(
            files_before, files_after,
            "every file and byte is identical"
        );
        assert_eq!(row_set(&index), rows_before, "every row survives");
        assert!(
            !root.join("deletions.log.jsonl").exists(),
            "dry run writes no deletion log"
        );
        std::fs::remove_dir_all(&root).expect("temp root removed");
        return;
    }
    let output = spawn_child(DRY_RUN_TOKEN, DRY_RUN_TEST);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the child run failed:\n{stderr}");
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        triples
            .iter()
            .filter(|(_, component, sentence)| *component == "storage"
                && sentence.starts_with("front: expiry-would-delete"))
            .count(),
        1,
        "one summary line for the camera\n{stderr}"
    );
    assert!(
        stderr.contains("count=3 oldest_age_days=7"),
        "the summary carries the count and the oldest age\n{stderr}"
    );
}

#[test]
fn a_crash_after_the_stage_rename_is_repaired_by_startup_scan() {
    let root = fresh_root("crash-rename");
    let start = NOW - 40 * DAY;
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 7, start, start + 1000);
    seed_piece(&root, &mut index, 20, NOW - DAY, NOW);

    expiry::run_pass_crash_after(&root, &mut index, NOW, &classes(&[("front", 7)]), true, 1)
        .expect("the staged steps run up to the simulated stop");
    assert!(
        !file_present(&root, start, 7),
        "the file moved to the trash"
    );
    assert!(
        root.join(".trash")
            .join(format!("front-7-{start}.mp4"))
            .exists(),
        "the staged file waits in the trash"
    );
    assert_eq!(
        row_set(&index),
        vec![("front".to_owned(), 7), ("front".to_owned(), 20)]
    );

    let report = recovery::scan(&root, &mut index).expect("startup scan runs");
    assert_eq!(
        report,
        ScanReport {
            trash_removed: 1,
            rows_dropped: 1,
            ..ScanReport::default()
        }
    );
    assert_eq!(
        row_set(&index),
        vec![("front".to_owned(), 20)],
        "no row points at the moved file"
    );
    assert!(
        trash_files(&root).is_empty(),
        "the swept trash holds nothing"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_crash_after_the_row_delete_is_repaired_by_startup_scan() {
    let root = fresh_root("crash-rowdelete");
    let start = NOW - 40 * DAY;
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 7, start, start + 1000);
    seed_piece(&root, &mut index, 20, NOW - DAY, NOW);

    expiry::run_pass_crash_after(&root, &mut index, NOW, &classes(&[("front", 7)]), true, 2)
        .expect("the staged steps run up to the simulated stop");
    assert_eq!(
        row_set(&index),
        vec![("front".to_owned(), 20)],
        "the row delete committed"
    );
    assert!(
        root.join(".trash")
            .join(format!("front-7-{start}.mp4"))
            .exists(),
        "the footage is intact in the trash until its commit"
    );

    let report = recovery::scan(&root, &mut index).expect("startup scan runs");
    assert_eq!(
        report,
        ScanReport {
            trash_removed: 1,
            ..ScanReport::default()
        }
    );
    assert_eq!(row_set(&index), vec![("front".to_owned(), 20)]);
    assert!(trash_files(&root).is_empty());
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn nine_of_ten_expire_and_delete_while_ten_of_ten_refuses() {
    let root = fresh_root("nine-of-ten");
    let mut index = open_index(&root);
    for seq in 1..=9 {
        let age_days = 8 + i64::try_from(seq).expect("test sequence fits i64");
        let start = NOW - age_days * DAY;
        seed_piece(&root, &mut index, seq, start, start + 1000);
    }
    seed_piece(&root, &mut index, 10, NOW - DAY, NOW);

    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.refused_cameras, 0, "exactly 90 percent is allowed");
    assert_eq!(report.deleted, 9);
    assert_eq!(row_set(&index), vec![("front".to_owned(), 10)]);
    assert!(trash_files(&root).is_empty());
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_piece_with_an_already_missing_file_still_leaves_the_index() {
    let root = fresh_root("missing-file");
    let start = NOW - 40 * DAY;
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, start, start + 1000);
    seed_piece(&root, &mut index, 2, NOW - DAY, NOW);
    std::fs::remove_file(root.join(piece_relative_path(start, 1)))
        .expect("the seeded file is gone before the pass");

    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1);
    assert_eq!(report.step_failures, [0; 4]);
    assert_eq!(
        row_set(&index),
        vec![("front".to_owned(), 2)],
        "the row leaves even without a file"
    );
    assert!(!root.join(".trash").exists(), "no trash was needed");
    assert_eq!(deletion_lines(&root).len(), 1);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn the_enforce_deletion_log_line_parses_with_the_documented_fields() {
    let root = fresh_root("log-json");
    let start = NOW - 8 * DAY;
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, start, start + 1000);
    seed_piece(&root, &mut index, 2, NOW - DAY, NOW);

    expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 1);
    let value: serde_json::Value = serde_json::from_str(&lines[0]).expect("the line parses");
    assert_eq!(value["camera"], "front");
    assert_eq!(value["seq"], 1);
    assert_eq!(value["path"], piece_relative_path(start, 1));
    assert_eq!(value["start_ms"], start);
    assert_eq!(value["end_ms"], start + 1000);
    assert_eq!(value["age_days"], 7);
    assert_eq!(value["reason"], "expired");
    assert_eq!(value["size_bytes"], 13);
    assert_eq!(value["mode"], "enforce");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn the_maintenance_thread_runs_the_expiry_pass_when_the_clock_passes_the_hour() {
    let root = fresh_root("writer-hourly");
    let clock_start = 10 * DAY;
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, DAY, 2 * DAY);
    seed_piece(&root, &mut index, 2, 2 * DAY, 3 * DAY - 1);
    seed_piece(&root, &mut index, 3, 9 * DAY, 9 * DAY + 1000);
    let clock = Arc::new(AtomicI64::new(clock_start));
    let clock_for_wiring = Arc::clone(&clock);
    let wiring = corvette_media_bridge::index::ExpiryWiring {
        root: root.clone(),
        class_days: classes(&[("front", 7)]),
        enforce: true,
        clock: Box::new(move || clock_for_wiring.load(Ordering::SeqCst)),
        recording_cameras: 1,
        free_space: Box::new(|_root| Ok(u64::MAX)),
    };
    // capacity 0: the first send returns only once the writer thread has
    // started, and the pass schedule baselines inside the spawn call, so the
    // clock advance below follows both threads' first clock read.
    let (sender, threads) = corvette_media_bridge::index::spawn_writer_with_expiry(
        index,
        Index::open_secondary(&root.join("index.sqlite")).expect("the companion connection opens"),
        0,
        wiring,
        corvette_media_bridge::coverage::Coverage::new(),
    )
    .expect("the index threads start");

    sender
        .send(corvette_media_bridge::index::IndexWrite::Piece(PieceRow {
            camera: "front".to_owned(),
            seq: 4,
            start_ms: clock_start,
            end_ms: clock_start + 1000,
            duration_s: 1.0,
            path: "recordings/front/not-a-file-yet.mp4".to_owned(),
            size_bytes: 0,
            codec: "h264".to_owned(),
        }))
        .expect("the first wake row is accepted");
    clock.store(
        clock_start + 3 * corvette_media_bridge::index::EXPIRY_PASS_INTERVAL_MS,
        Ordering::SeqCst,
    );
    sender
        .send(corvette_media_bridge::index::IndexWrite::Piece(PieceRow {
            camera: "front".to_owned(),
            seq: 5,
            start_ms: clock_start + DAY,
            end_ms: clock_start + DAY + 1000,
            duration_s: 1.0,
            path: "recordings/front/not-a-file-either.mp4".to_owned(),
            size_bytes: 0,
            codec: "h264".to_owned(),
        }))
        .expect("the second wake row is accepted");

    for _ in 0..400 {
        if !file_present(&root, DAY, 1) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    drop(sender);
    let index = threads.writer.join().expect("the writer thread joins");
    threads
        .maintenance
        .join()
        .expect("the maintenance thread joins");
    assert!(
        !file_present(&root, DAY, 1) && !file_present(&root, 2 * DAY, 2),
        "the hourly pass removed the expired pieces on the maintenance thread"
    );
    assert!(
        file_present(&root, 9 * DAY, 3),
        "a piece inside the window survives"
    );
    assert_eq!(
        row_set(&index),
        vec![
            ("front".to_owned(), 3),
            ("front".to_owned(), 4),
            ("front".to_owned(), 5),
        ],
        "the pass dropped the expired rows and the woken inserts survived"
    );
    assert_eq!(deletion_lines(&root).len(), 2);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

/// Inserts an aged front-camera row whose stored path is the given string; no file is created.
fn seed_row_at(index: &mut Index, seq: u64, path: &str) {
    let end_ms = NOW - 400 * DAY;
    index
        .insert(&PieceRow {
            camera: "front".to_owned(),
            seq,
            start_ms: end_ms - 1000,
            end_ms,
            duration_s: 1.0,
            path: path.to_owned(),
            size_bytes: 0,
            codec: "h264".to_owned(),
        })
        .expect("row inserted");
}

#[test]
fn a_row_path_naming_the_database_is_refused_and_the_database_survives() {
    let root = fresh_root("refused-database");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    seed_row_at(&mut index, 1, "index.sqlite");
    let db = root.join("index.sqlite");
    let before = std::fs::read(&db).expect("database readable");
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1, "the expired piece is deleted");
    assert_eq!(report.refused_cameras, 0);
    assert_eq!(report.step_failures, [1, 0, 0, 0], "step one refuses");
    assert!(!file_present(&root, NOW - 8 * DAY, 2));
    assert_eq!(std::fs::read(&db).expect("db readable again"), before);
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 1, "one log line");
    assert!(lines[0].contains("\"seq\":2"), "never logged");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_row_path_naming_the_deletion_log_is_refused_and_the_log_keeps_its_earlier_line() {
    let root = fresh_root("refused-log");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    seed_row_at(&mut index, 1, "deletions.log.jsonl");
    std::fs::write(root.join("deletions.log.jsonl"), "{\"earlier\":\"line\"}\n")
        .expect("log seeded");
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1, "the expired piece is deleted");
    assert_eq!(report.refused_cameras, 0);
    assert_eq!(report.step_failures, [1, 0, 0, 0], "step one refuses");
    assert!(!file_present(&root, NOW - 8 * DAY, 2));
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 2, "the earlier line plus the deleted piece");
    assert_eq!(lines[0], "{\"earlier\":\"line\"}", "earlier bytes intact");
    assert!(lines[1].contains("\"seq\":2"), "never logged");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_row_path_escaping_through_parent_directories_is_refused_and_the_database_survives() {
    let root = fresh_root("refused-escape");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    seed_row_at(&mut index, 1, "recordings/cam/../../index.sqlite");
    let db = root.join("index.sqlite");
    let before = std::fs::read(&db).expect("database readable");
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1, "the expired piece is deleted");
    assert_eq!(report.refused_cameras, 0);
    assert_eq!(report.step_failures, [1, 0, 0, 0], "step one refuses");
    assert!(!file_present(&root, NOW - 8 * DAY, 2));
    assert_eq!(std::fs::read(&db).expect("db readable again"), before);
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 1, "one log line");
    assert!(lines[0].contains("\"seq\":2"), "never logged");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_row_path_that_is_absolute_is_refused_and_its_target_file_survives() {
    let root = fresh_root("refused-absolute");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    let target = root.join("sibling.mp4");
    std::fs::write(&target, "sibling bytes").expect("target written");
    seed_row_at(&mut index, 1, &target.to_string_lossy());
    let before = std::fs::read(&target).expect("target readable");
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1, "the expired piece is deleted");
    assert_eq!(report.refused_cameras, 0);
    assert_eq!(report.step_failures, [1, 0, 0, 0], "step one refuses");
    assert!(!file_present(&root, NOW - 8 * DAY, 2));
    assert_eq!(std::fs::read(&target).expect("target again"), before);
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 1, "one log line");
    assert!(lines[0].contains("\"seq\":2"), "never logged");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_row_path_that_is_just_a_dot_is_refused_and_the_recordings_tree_survives() {
    let root = fresh_root("refused-dot");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    // The guard refuses a lone dot (and the empty path) as a non-layout path, so no rename runs.
    seed_row_at(&mut index, 1, ".");
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1, "the expired piece is deleted");
    assert_eq!(report.refused_cameras, 0);
    assert_eq!(report.step_failures, [1, 0, 0, 0], "step one refuses");
    assert!(!file_present(&root, NOW - 8 * DAY, 2));
    assert!(
        file_present(&root, NOW - DAY, 3),
        "the fresh piece survives"
    );
    assert!(root.join("recordings").is_dir(), "the tree was not staged");
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 1, "one log line");
    assert!(lines[0].contains("\"seq\":2"), "never logged");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_row_with_an_empty_stored_path_is_refused_and_the_pass_deletes_the_real_piece() {
    let root = fresh_root("refused-empty");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    seed_row_at(&mut index, 1, "");
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1, "the expired piece is deleted");
    assert_eq!(report.refused_cameras, 0);
    assert_eq!(report.step_failures, [1, 0, 0, 0], "step one refuses");
    assert!(!file_present(&root, NOW - 8 * DAY, 2));
    let lines = deletion_lines(&root);
    assert_eq!(lines.len(), 1, "one log line");
    assert!(lines[0].contains("\"seq\":2"), "never logged");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_row_path_naming_an_existing_directory_is_refused_and_every_file_below_it_survives() {
    for stored in [
        "recordings",
        "recordings/",
        "recordings/victim",
        "recordings/victim/2026-01-01",
        "recordings/victim/2026-01-01/00",
        "recordings/victim/2026-01-01/00/staydir",
        "recordings/victim/2026-01-01/00/staydir/deep.mp4",
    ] {
        let root = fresh_root(&format!("refused-dir-{}", stored.replace('/', "-")));
        let mut index = open_index(&root);
        seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
        seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
        for victim in [
            "recordings/victim/2026-01-01/00/stay.mp4",
            "recordings/victim/2026-01-01/00/keep.mp4",
        ] {
            let path = root.join(victim);
            std::fs::create_dir_all(path.parent().expect("victim path names a directory"))
                .expect("victim directory created");
            std::fs::write(&path, format!("victim bytes in {victim}"))
                .expect("victim file written");
        }
        let hostile = root.join(stored);
        std::fs::create_dir_all(&hostile).expect("hostile directory created");
        std::fs::write(hostile.join("below.bin"), format!("file below {stored}"))
            .expect("file below hostile path written");
        seed_row_at(&mut index, 1, stored);
        assert!(
            root.join(stored).is_dir(),
            "the stored directory exists ({stored})"
        );
        let mut before = Vec::new();
        tree_snapshot(&root.join("recordings"), &root, &mut before);
        before.sort();
        let report = expiry::run_pass(
            &root,
            &mut index,
            NOW,
            &classes(&[("front", 7)]),
            true,
            &mut || 0,
        )
        .expect("pass runs");
        assert_eq!(report.deleted, 1, "the expired piece is deleted ({stored})");
        assert_eq!(report.refused_cameras, 0);
        assert_eq!(
            report.step_failures,
            [1, 0, 0, 0],
            "step one refuses ({stored})"
        );
        assert!(
            !file_present(&root, NOW - 8 * DAY, 2),
            "the expired piece is gone ({stored})"
        );
        assert!(
            file_present(&root, NOW - DAY, 3),
            "the fresh piece survives ({stored})"
        );
        let gone = piece_relative_path(NOW - 8 * DAY, 2);
        before.retain(|(relative, _)| *relative != gone);
        let mut after = Vec::new();
        tree_snapshot(&root.join("recordings"), &root, &mut after);
        after.sort();
        assert_eq!(
            before, after,
            "every surviving file is byte-identical ({stored})"
        );
        let lines = deletion_lines(&root);
        assert_eq!(lines.len(), 1, "one log line ({stored})");
        assert!(lines[0].contains("\"seq\":2"), "never logged ({stored})");
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }
}

#[test]
fn each_deletion_log_line_ends_with_exactly_one_newline() {
    let root = fresh_root("log-newline");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(
        &root,
        &mut index,
        2,
        NOW - 8 * DAY + 2000,
        NOW - 8 * DAY + 3000,
    );
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 7)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    let text = std::fs::read_to_string(root.join("deletions.log.jsonl")).expect("log readable");
    assert!(text.ends_with('\n'), "the file ends in a newline");
    assert!(!text.ends_with("\n\n"), "one newline ends the file");
    assert!(!text.contains("\n\n"), "no blank line between entries");
    assert_eq!(text.lines().count(), 2, "one line per deleted piece");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

fn seed_review(root: &Path, camera: &str, start_ms: i64, end_ms: Option<i64>) -> i64 {
    seed_review_severity(
        root,
        camera,
        "alert",
        start_ms,
        end_ms,
        end_ms.unwrap_or(start_ms),
    )
}

fn seed_review_severity(
    root: &Path,
    camera: &str,
    severity: &str,
    start_ms: i64,
    end_ms: Option<i64>,
    last_activity_ms: i64,
) -> i64 {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    conn.execute(
        "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![camera, severity, start_ms, end_ms, last_activity_ms],
    )
    .expect("review row inserted");
    conn.query_row("SELECT last_insert_rowid()", [], |row| row.get(0))
        .expect("review id read")
}

fn set_review_severity(root: &Path, id: i64, severity: &str) {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    conn.execute(
        "UPDATE reviews SET severity = ?2 WHERE id = ?1",
        params![id, severity],
    )
    .expect("review severity changed");
}

fn seed_motion(root: &Path, camera: &str, second_ms: i64) {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    conn.execute(
        "INSERT INTO motion (camera, second) VALUES (?1, ?2)",
        params![camera, second_ms / 1000],
    )
    .expect("motion row inserted");
}

fn motion_row_count(root: &Path, camera: &str) -> i64 {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    conn.query_row(
        "SELECT COUNT(*) FROM motion WHERE camera = ?1",
        params![camera],
        |row| row.get(0),
    )
    .expect("motion count read")
}

fn class_triple(
    motion_days: u32,
    detection_days: u32,
    alert_days: u32,
) -> HashMap<String, ClassDays> {
    let mut days = HashMap::new();
    days.insert(
        "front".to_owned(),
        ClassDays {
            motion_days,
            detection_days,
            alert_days,
        },
    );
    days
}

fn review_ids(root: &Path, camera: &str) -> Vec<i64> {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    let mut statement = conn
        .prepare("SELECT id FROM reviews WHERE camera = ?1 ORDER BY id")
        .expect("select prepares");
    statement
        .query_map(params![camera], |row| row.get(0))
        .expect("query runs")
        .collect::<Result<Vec<i64>, _>>()
        .expect("ids read")
}

fn review_pass(
    root: &Path,
    index: &mut Index,
    class_days: &HashMap<String, ClassDays>,
    enforce: bool,
) {
    expiry::run_pass(root, index, NOW, class_days, enforce, &mut || 0).expect("pass runs");
}

fn root_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    tree_snapshot(root, root, &mut files);
    files.retain(|(relative, _)| !relative.starts_with("index.sqlite"));
    files.sort();
    files
}

#[test]
fn a_closed_review_past_the_floor_loses_its_row_and_its_picture() {
    let root = fresh_root("picture-past");
    let mut index = open_index(&root);
    let start = NOW - 8 * DAY;
    let id = seed_review(&root, "front", start, Some(start + 60_000));
    seed_review(&root, "front", start, Some(start + 90_000));
    review_picture::write(&root, "front", start, id, b"jpeg").expect("picture written");
    let doomed = review_picture::picture_path(&root, "front", start, id);
    review_pass(&root, &mut index, &classes(&[("front", 7)]), true);
    let left = review_ids(&root, "front");
    assert!(left.is_empty(), "both rows left, the fileless one too");
    assert!(!doomed.exists(), "the picture left with the row");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_young_or_open_review_keeps_its_row_and_picture() {
    let root = fresh_root("picture-keep");
    let mut index = open_index(&root);
    let young_start = NOW - 6 * DAY;
    let young_id = seed_review(&root, "front", young_start, Some(young_start + 60_000));
    let open_start = NOW - 8 * DAY;
    let open_id = seed_review(&root, "front", open_start, None);
    review_picture::write(&root, "front", young_start, young_id, b"jpeg").expect("young written");
    review_picture::write(&root, "front", open_start, open_id, b"jpeg").expect("open written");
    review_pass(&root, &mut index, &classes(&[("front", 7)]), true);
    let kept = review_ids(&root, "front");
    assert_eq!(kept, vec![young_id, open_id], "both rows stay");
    let young_path = review_picture::picture_path(&root, "front", young_start, young_id);
    let open_path = review_picture::picture_path(&root, "front", open_start, open_id);
    assert!(young_path.is_file(), "a young review keeps its picture");
    assert!(open_path.is_file(), "open never expires");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn zero_event_retention_days_prunes_no_rows_and_removes_no_picture() {
    let root = fresh_root("picture-zero-days");
    let mut index = open_index(&root);
    let start = NOW - 400 * DAY;
    let id = seed_review(&root, "front", start, Some(start + 60_000));
    review_picture::write(&root, "front", start, id, b"jpeg").expect("picture written");
    let path = review_picture::picture_path(&root, "front", start, id);
    review_pass(&root, &mut index, &classes(&[("front", 0)]), true);
    assert_eq!(review_ids(&root, "front"), vec![id], "zero means never");
    assert!(path.is_file());
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_dry_run_prunes_no_rows_and_removes_no_picture() {
    let root = fresh_root("picture-dry-run");
    let mut index = open_index(&root);
    let start = NOW - 400 * DAY;
    let id = seed_review(&root, "front", start, Some(start + 60_000));
    review_picture::write(&root, "front", start, id, b"jpeg").expect("picture written");
    let before = root_snapshot(&root);
    review_pass(&root, &mut index, &classes(&[("front", 7)]), false);
    assert_eq!(review_ids(&root, "front"), vec![id], "the row stays");
    assert_eq!(root_snapshot(&root), before, "dry run touches no file");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn pruning_a_front_review_leaves_the_back_cameras_picture_untouched() {
    let root = fresh_root("picture-two-cameras");
    let mut index = open_index(&root);
    let aged_start = NOW - 8 * DAY;
    let aged_id = seed_review(&root, "front", aged_start, Some(aged_start + 60_000));
    let fresh_start = NOW - DAY;
    let fresh_id = seed_review(&root, "back", fresh_start, Some(fresh_start + 60_000));
    assert_ne!(aged_id, fresh_id, "review ids are global");
    review_picture::write(&root, "front", aged_start, aged_id, b"aged").expect("aged written");
    review_picture::write(&root, "back", fresh_start, fresh_id, b"fresh").expect("fresh written");
    let days = classes(&[("front", 7), ("back", 7)]);
    review_pass(&root, &mut index, &days, true);
    let aged_path = review_picture::picture_path(&root, "front", aged_start, aged_id);
    let fresh_path = review_picture::picture_path(&root, "back", fresh_start, fresh_id);
    assert!(!aged_path.exists(), "the pruned review's picture is gone");
    assert!(fresh_path.is_file(), "the other camera's picture is alone");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn pruning_a_picture_touches_nothing_else_in_the_tree() {
    let root = fresh_root("picture-blast");
    let mut index = open_index(&root);
    let start = NOW - 8 * DAY;
    let id = seed_review(&root, "front", start, Some(start + 60_000));
    review_picture::write(&root, "front", start, id, b"aged").expect("picture written");
    let doomed = review_picture::picture_path(&root, "front", start, id);
    let hour_dir = doomed.parent().expect("the hour directory");
    std::fs::write(hour_dir.join("unrelated.txt"), b"stay").expect("unrelated planted");
    seed_piece(&root, &mut index, 1, NOW - DAY, NOW);
    std::fs::create_dir_all(root.join("scrub")).expect("scrub directory made");
    std::fs::write(root.join("scrub").join("front.jpg"), b"scrub").expect("scrub planted");
    let doomed_relative = doomed.strip_prefix(&root).unwrap().to_owned();
    let mut before = root_snapshot(&root);
    before.retain(|(relative, _)| *relative != doomed_relative);
    before.sort();
    review_pass(&root, &mut index, &classes(&[("front", 7)]), true);
    let after = root_snapshot(&root);
    assert_eq!(after, before, "only the pruned picture changed");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

const PICTURE_FAIL_TOKEN: &str = "picture-unlink-fail";
const PICTURE_FAIL_TEST: &str = "a_failed_picture_unlink_is_logged_and_the_prune_completes";

#[test]
fn a_failed_picture_unlink_is_logged_and_the_prune_completes() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == PICTURE_FAIL_TOKEN {
        corvette_log::set_level(corvette_log::Component::Storage, corvette_log::Level::Debug);
        let root = fresh_root("picture-fail");
        let mut index = open_index(&root);
        let start = NOW - 8 * DAY;
        let id = seed_review(&root, "front", start, Some(start + 60_000));
        review_picture::write(&root, "front", start, id, b"jpeg").expect("picture written");
        let doomed = review_picture::picture_path(&root, "front", start, id);
        let hour_dir = doomed.parent().expect("the hour directory").to_path_buf();
        std::fs::set_permissions(&hour_dir, std::fs::Permissions::from_mode(0o555))
            .expect("hour directory made read-only");
        review_pass(&root, &mut index, &classes(&[("front", 7)]), true);
        std::fs::set_permissions(&hour_dir, std::fs::Permissions::from_mode(0o755))
            .expect("hour directory restored");
        let left = review_ids(&root, "front");
        assert!(left.is_empty(), "the row prune completed");
        assert!(doomed.is_file(), "the picture survived the refused unlink");
        std::fs::remove_dir_all(&root).expect("temp root removed");
        return;
    }
    let output = spawn_child(PICTURE_FAIL_TOKEN, PICTURE_FAIL_TEST);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the child run failed:\n{stderr}");
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    let failures = triples
        .iter()
        .filter(|(_, component, sentence)| {
            *component == "storage" && sentence.starts_with("front: expiry-picture-failed")
        })
        .count();
    assert_eq!(failures, 1, "one failure line\n{stderr}");
    assert!(stderr.contains("id=1"), "the line names the id\n{stderr}");
    let counted = stderr.contains("reviews=1 motion=0 pictures=0");
    assert!(counted, "pictures=0 was counted\n{stderr}");
    assert!(!stderr.contains(".jpg"), "the line names no path\n{stderr}");
}

#[test]
fn an_open_review_older_than_its_window_still_keeps_the_footage_under_it() {
    let root = fresh_root("class-open");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 40 * DAY, NOW - 40 * DAY + 1000);
    seed_piece(&root, &mut index, 2, NOW - DAY, NOW);
    seed_review_severity(&root, "front", "alert", NOW - 40 * DAY, None, NOW - 5 * DAY);
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_triple(7, 7, 30),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 0, "an open row never ages");
    assert!(
        file_present(&root, NOW - 40 * DAY, 1),
        "the open review keeps its first piece"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_closed_alert_older_than_its_window_keeps_nothing_it_overlaps() {
    let root = fresh_root("class-closed-old");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 40 * DAY, NOW - 40 * DAY + 1000);
    seed_piece(&root, &mut index, 2, NOW - DAY, NOW);
    seed_review(
        &root,
        "front",
        NOW - 40 * DAY,
        Some(NOW - 40 * DAY + 60_000),
    );
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 30)]),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(
        report.deleted, 1,
        "the review released it and the fallback ages too"
    );
    assert!(
        !file_present(&root, NOW - 40 * DAY, 1),
        "the overlapped piece is gone"
    );
    assert!(
        review_ids(&root, "front").is_empty(),
        "the row ages in the same pass"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_detection_review_raised_to_alert_moves_its_pieces_to_the_alert_window() {
    let root = fresh_root("class-raised");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 20 * DAY, NOW - 20 * DAY + 1000);
    seed_piece(
        &root,
        &mut index,
        2,
        NOW - 20 * DAY + 3_600_000,
        NOW - 20 * DAY + 3_601_000,
    );
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    let raised = seed_review_severity(
        &root,
        "front",
        "detection",
        NOW - 20 * DAY,
        Some(NOW - 20 * DAY + 60_000),
        NOW - 20 * DAY + 60_000,
    );
    seed_review_severity(
        &root,
        "front",
        "detection",
        NOW - 20 * DAY + 3_600_000,
        Some(NOW - 20 * DAY + 3_660_000),
        NOW - 20 * DAY + 3_660_000,
    );
    set_review_severity(&root, raised, "alert");
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_triple(7, 10, 30),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(
        report.deleted, 1,
        "only the still-detection piece has aged out"
    );
    assert!(
        file_present(&root, NOW - 20 * DAY, 1),
        "the raised review keeps its footage"
    );
    assert!(
        !file_present(&root, NOW - 20 * DAY + 3_600_000, 2),
        "the unraised piece aged at the detection window"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn continuous_footage_with_no_row_ages_at_the_smallest_non_zero_window() {
    let root = fresh_root("class-fallback");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 3 * DAY, NOW - 3 * DAY + 1000);
    seed_piece(&root, &mut index, 2, NOW - DAY, NOW);
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_triple(30, 2, 30),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 1, "the detection window is the smallest");
    assert!(
        !file_present(&root, NOW - 3 * DAY, 1),
        "the older continuous piece is gone"
    );
    assert!(
        file_present(&root, NOW - DAY, 2),
        "the younger continuous piece stays"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn interim_video_days_is_the_smallest_non_zero_window_and_zero_when_all_three_are_zero() {
    let windows = [
        (
            ClassDays {
                motion_days: 2,
                detection_days: 30,
                alert_days: 30,
            },
            2,
        ),
        (
            ClassDays {
                motion_days: 30,
                detection_days: 2,
                alert_days: 30,
            },
            2,
        ),
        (
            ClassDays {
                motion_days: 0,
                detection_days: 7,
                alert_days: 5,
            },
            5,
        ),
        (
            ClassDays {
                motion_days: 3650,
                detection_days: 0,
                alert_days: 0,
            },
            3650,
        ),
        (
            ClassDays {
                motion_days: 0,
                detection_days: 0,
                alert_days: 0,
            },
            0,
        ),
    ];
    for (days, smallest) in windows {
        assert_eq!(days.interim_video_days(), smallest, "{days:?}");
    }
}

#[test]
fn a_camera_with_three_zero_windows_never_ages_its_footage() {
    let root = fresh_root("class-all-zero");
    let mut index = open_index(&root);
    seed_piece(
        &root,
        &mut index,
        1,
        NOW - 400 * DAY,
        NOW - 400 * DAY + 1000,
    );
    seed_piece(
        &root,
        &mut index,
        2,
        NOW - 500 * DAY,
        NOW - 500 * DAY + 1000,
    );
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_triple(0, 0, 0),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(report.deleted, 0, "three zeros never expire");
    assert_eq!(row_set(&index).len(), 3, "every row stays");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_zero_detection_window_keeps_a_centuries_old_closed_reviews_footage() {
    let root = fresh_root("class-zero-window");
    let mut index = open_index(&root);
    seed_piece(
        &root,
        &mut index,
        1,
        NOW - 400 * DAY,
        NOW - 400 * DAY + 1000,
    );
    seed_piece(&root, &mut index, 2, NOW - DAY, NOW);
    seed_review_severity(
        &root,
        "front",
        "detection",
        NOW - 400 * DAY,
        Some(NOW - 400 * DAY + 60_000),
        NOW - 400 * DAY + 60_000,
    );
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_triple(7, 0, 7),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(
        report.deleted, 0,
        "a zero window is unbounded for what it flags"
    );
    assert!(
        file_present(&root, NOW - 400 * DAY, 1),
        "the old review's footage stays"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn motion_pieces_age_at_the_motion_window_and_the_row_leaves_with_its_piece() {
    let root = fresh_root("class-motion");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 15 * DAY, NOW - 15 * DAY + 1000);
    seed_motion(&root, "front", NOW - 15 * DAY);
    seed_piece(&root, &mut index, 2, NOW - 25 * DAY, NOW - 25 * DAY + 1000);
    seed_motion(&root, "front", NOW - 25 * DAY);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_triple(20, 10, 10),
        true,
        &mut || 0,
    )
    .expect("pass runs");
    assert_eq!(
        report.deleted, 1,
        "the fifteen-day piece is inside the motion window"
    );
    assert!(
        file_present(&root, NOW - 15 * DAY, 1),
        "motion keeps past the smaller detection window"
    );
    assert!(
        !file_present(&root, NOW - 25 * DAY, 2),
        "the twenty-five-day motion piece has aged"
    );
    assert_eq!(
        motion_row_count(&root, "front"),
        1,
        "the old motion row aged with its footage"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_piece_touched_by_two_classes_lives_until_the_later_keep_until() {
    let root = fresh_root("class-two");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 10 * DAY, NOW - 10 * DAY + 1000);
    seed_motion(&root, "front", NOW - 10 * DAY);
    seed_review_severity(
        &root,
        "front",
        "detection",
        NOW - 10 * DAY - 60_000,
        Some(NOW - 10 * DAY + 30_000),
        NOW - 10 * DAY + 30_000,
    );
    seed_piece(&root, &mut index, 2, NOW - DAY, NOW);
    let first = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_triple(7, 30, 30),
        true,
        &mut || 0,
    )
    .expect("first pass runs");
    assert_eq!(
        first.deleted, 0,
        "the detection window outlasts the motion window"
    );
    assert!(
        file_present(&root, NOW - 10 * DAY, 1),
        "motion has released it, detection holds"
    );
    seed_piece(&root, &mut index, 3, NOW + 24 * DAY, NOW + 24 * DAY + 1000);
    let second = expiry::run_pass(
        &root,
        &mut index,
        NOW + 25 * DAY,
        &class_triple(7, 30, 30),
        true,
        &mut || 0,
    )
    .expect("second pass runs");
    assert_eq!(second.deleted, 2, "both keep-untils have passed");
    assert!(
        !file_present(&root, NOW - 10 * DAY, 1),
        "the piece leaves when the last class releases it"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_long_closed_review_keeps_its_first_piece_until_the_row_itself_expires() {
    let root = fresh_root("class-long-review");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 1, NOW - 40 * DAY, NOW - 40 * DAY + 1000);
    seed_piece(&root, &mut index, 2, NOW - 11 * DAY, NOW - 11 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    seed_review(&root, "front", NOW - 40 * DAY, Some(NOW - 10 * DAY));
    let first = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &classes(&[("front", 30)]),
        true,
        &mut || 0,
    )
    .expect("first pass runs");
    assert_eq!(first.deleted, 0, "the review end plus its window is ahead");
    assert!(
        file_present(&root, NOW - 40 * DAY, 1),
        "the opening piece lives while the row lives"
    );
    seed_piece(&root, &mut index, 4, NOW + 29 * DAY, NOW + 29 * DAY + 1000);
    let second = expiry::run_pass(
        &root,
        &mut index,
        NOW + 30 * DAY + 1,
        &classes(&[("front", 30)]),
        true,
        &mut || 0,
    )
    .expect("second pass runs");
    assert_eq!(
        second.deleted, 3,
        "the row's end plus the window has passed"
    );
    assert!(
        !file_present(&root, NOW - 40 * DAY, 1),
        "the opening piece leaves with the row"
    );
    assert!(
        review_ids(&root, "front").is_empty(),
        "the row prunes in the same pass"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_deletion_log_failure_counts_the_fourth_step() {
    let root = fresh_root("log-fourth-step");
    let mut index = open_index(&root);
    seed_piece(&root, &mut index, 2, NOW - 8 * DAY, NOW - 8 * DAY + 1000);
    seed_piece(&root, &mut index, 3, NOW - DAY, NOW);
    std::fs::create_dir(root.join("deletions.log.jsonl")).expect("a directory holds the log path");
    let class_days = classes(&[("front", 7)]);
    let report =
        expiry::run_pass(&root, &mut index, NOW, &class_days, true, &mut || 0).expect("pass runs");
    assert_eq!(report.step_failures, [0, 0, 0, 1], "log append is fourth");
}
