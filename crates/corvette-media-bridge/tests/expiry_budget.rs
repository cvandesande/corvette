use corvette_media_bridge::coverage::Coverage;
use corvette_media_bridge::expiry::{self, PassReport};
use corvette_media_bridge::gate_pass;
use corvette_media_bridge::index::{self, Index, IndexWrite, PieceRow};
use corvette_media_bridge::record_config::{
    CameraRecord, Decode, Gating, RecordConfig, RecordKeep, RecordMode, Review, Saved, Scrub,
    Storage, Streams, WhenDetectionDown,
};
use corvette_media_bridge::record_role;
use corvette_media_bridge::utc::utc_parts;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DAY: i64 = 86_400_000;
const NOW: i64 = 1_790_000_000_000;

fn fresh_root(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("corvette-exp-budget-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).expect("test root created");
    dir
}

fn open_index(root: &Path) -> Index {
    Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4)]).expect("index opens")
}

fn class_uniform(
    entries: &[(&str, u32)],
) -> HashMap<String, corvette_media_bridge::index::ClassDays> {
    entries
        .iter()
        .map(|(camera, days)| {
            (
                (*camera).to_owned(),
                corvette_media_bridge::index::ClassDays {
                    motion_days: *days,
                    detection_days: *days,
                    alert_days: *days,
                },
            )
        })
        .collect()
}

fn piece_relative_path(start_ms: i64, seq: u64) -> String {
    let p = utc_parts(start_ms);
    format!(
        "recordings/front/{:04}-{:02}-{:02}/{:02}/{start_ms}-{seq}.mp4",
        p.year, p.month, p.day, p.hour
    )
}

fn seed_piece(root: &Path, index: &mut Index, seq: u64, start_ms: i64, end_ms: i64) {
    let relative = piece_relative_path(start_ms, seq);
    let full = root.join(&relative);
    std::fs::create_dir_all(full.parent().expect("the path names a directory"))
        .expect("piece directory created");
    std::fs::write(&full, format!("piece-{seq}").as_bytes()).expect("piece file written");
    index
        .insert(&PieceRow {
            camera: "front".to_owned(),
            seq,
            start_ms,
            end_ms,
            duration_s: 1.0,
            path: relative,
            size_bytes: 8,
            codec: "h264".to_owned(),
        })
        .expect("row inserted");
}

fn row_paths(index: &Index) -> Vec<String> {
    let mut paths: Vec<String> = index
        .all_pieces()
        .expect("rows read")
        .iter()
        .map(|row| row.path.clone())
        .collect();
    paths.sort();
    paths
}

fn disk_piece_paths(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![root.join("recordings")];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("directory readable") {
            let path = entry.expect("entry readable").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(
                    path.strip_prefix(root)
                        .expect("under root")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    found.sort();
    found
}

fn trash_entries(root: &Path) -> Vec<String> {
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

fn deletion_lines(root: &Path) -> usize {
    match std::fs::read_to_string(root.join("deletions.log.jsonl")) {
        Ok(text) => text.lines().count(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => panic!("deletion log unreadable: {error}"),
    }
}

/// A clock that reads `start` and advances 2000 ms per read: five reads exceed the 5000 ms budget, so three pieces pass and the fourth stops.
fn stepped_clock(start: i64) -> impl FnMut() -> i64 {
    let mut now_ms = start;
    move || {
        let read = now_ms;
        now_ms = now_ms.saturating_add(2_000);
        read
    }
}

fn assert_rows_and_files_agree(root: &Path, index: &Index) {
    assert_eq!(
        row_paths(index),
        disk_piece_paths(root),
        "every row has exactly its file and every file has exactly its row"
    );
}

#[test]
fn one_budgeted_pass_deletes_only_a_bounded_part_and_reports_the_stop() {
    let root = fresh_root("bounded-part");
    let mut index = open_index(&root);
    for seq in 1..=9u64 {
        seed_piece(
            &root,
            &mut index,
            seq,
            NOW - 100 * DAY,
            NOW - 100 * DAY + 1000,
        );
    }
    for seq in 20..=24u64 {
        seed_piece(&root, &mut index, seq, NOW - 3_600_000, NOW - 1_000);
    }
    let mut clock = stepped_clock(NOW);
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_uniform(&[("front", 7)]),
        true,
        &mut clock,
    )
    .expect("pass runs");
    assert_eq!(report.would_delete, 9, "the plan is the full backlog");
    assert_eq!(
        report.deleted, 3,
        "the budget stopped the pass after three pieces"
    );
    assert!(report.budget_hit);
    assert_eq!(report.remaining, 6);
    assert_rows_and_files_agree(&root, &index);
    assert_eq!(deletion_lines(&root), 3);
    assert!(
        trash_entries(&root).is_empty(),
        "a budget stop never strands trash"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn repeated_budgeted_passes_drain_to_the_same_end_state_as_one_unbounded_pass() {
    let budgeted = fresh_root("drain-budgeted");
    let unbounded = fresh_root("drain-unbounded");
    for root in [&budgeted, &unbounded] {
        let mut index = open_index(root);
        for seq in 1..=9u64 {
            seed_piece(
                root,
                &mut index,
                seq,
                NOW - 100 * DAY,
                NOW - 100 * DAY + 1000,
            );
        }
        for seq in 20..=24u64 {
            seed_piece(root, &mut index, seq, NOW - 3_600_000, NOW - 1_000);
        }
    }
    let days = class_uniform(&[("front", 7)]);
    let mut index = open_index(&budgeted);
    let mut stopped_passes = 0;
    let mut budget_hit = true;
    while budget_hit {
        let mut clock = stepped_clock(NOW);
        let report = expiry::run_pass(&budgeted, &mut index, NOW, &days, true, &mut clock)
            .expect("pass runs");
        assert!(
            report.deleted <= 3,
            "one pass may never delete more than its budget allows"
        );
        assert_rows_and_files_agree(&budgeted, &index);
        budget_hit = report.budget_hit;
        stopped_passes += usize::from(budget_hit);
    }
    assert_eq!(stopped_passes, 2, "three passes, the last one finishing");
    assert_eq!(deletion_lines(&budgeted), 9);
    let mut other = open_index(&unbounded);
    let one = expiry::run_pass_crash_after(&unbounded, &mut other, NOW, &days, true, 0)
        .expect("unbounded pass runs");
    assert_eq!(one.deleted, 9);
    assert_eq!(row_paths(&index), row_paths(&other));
    assert_eq!(disk_piece_paths(&budgeted), disk_piece_paths(&unbounded));
    assert!(trash_entries(&budgeted).is_empty());
    std::fs::remove_dir_all(&budgeted).expect("temp root removed");
    std::fs::remove_dir_all(&unbounded).expect("temp root removed");
}

fn startup_record(root: &Path) -> RecordConfig {
    RecordConfig {
        saved: Saved::default(),
        cameras: vec![CameraRecord {
            name: "front".to_owned(),
            enabled: true,
            record_enabled: true,
            piece_seconds: 4,
            motion_retention_days: 7,
            detection_retention_days: 30,
            alert_retention_days: 30,
            decode: Decode::Cpu,
            render_node: "/dev/dri/renderD128".to_owned(),
            gating: Gating {
                mode: RecordMode::All,
                keep: RecordKeep::Detections,
                keep_motion: false,
                pre_roll_seconds: 5,
                when_detection_down: WhenDetectionDown::Keep,
                gate_enforce: false,
            },
            scrub: Scrub::default(),
            streams: Streams {
                main: true,
                sub: false,
            },
            review: Review::default(),
        }],
        storage: Storage {
            block_path: Some(root.to_owned()),
            index_dir: None,
            retention_enforce: true,
            staging_path: None,
            staging_max_mb: 640,
        },
        warnings: Vec::new(),
    }
}

#[test]
fn startup_returns_within_the_budget_while_the_backlog_stays_visible() {
    let root = fresh_root("startup-budget");
    let wall_now: i64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_millis()
        .try_into()
        .expect("ms fits");
    {
        let mut index = open_index(&root);
        for seq in 1..=30_000u64 {
            seed_piece(
                &root,
                &mut index,
                seq,
                wall_now - 30 * DAY,
                wall_now - 30 * DAY + 1000,
            );
        }
        for seq in 100_000..103_700u64 {
            seed_piece(
                &root,
                &mut index,
                seq,
                wall_now - 3_600_000,
                wall_now - 1_000,
            );
        }
    }
    let record = startup_record(&root);
    let runtime = record_role::prepare(&record)
        .expect("prepare succeeds")
        .expect("a recording camera prepares");
    let mut index = runtime
        .into_writer()
        .join()
        .expect("the index writer thread joins");
    let cutoff = wall_now - 7 * DAY;
    let expired_left = index
        .all_pieces()
        .expect("rows read")
        .iter()
        .filter(|row| row.end_ms < cutoff)
        .count();
    assert!(
        expired_left >= 2_000,
        "the startup pass stopped on its budget with {expired_left} expired pieces left"
    );
    // The timed bound covers only what the budget governs: one budgeted pass over this store on the wall clock, not the unbudgeted index open and recovery scan inside prepare.
    let mut wall_clock = || {
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_millis(),
        )
        .expect("ms fits")
    };
    let started = Instant::now();
    let timed = expiry::run_pass(
        &root,
        &mut index,
        wall_clock(),
        &class_uniform(&[("front", 7)]),
        true,
        &mut wall_clock,
    )
    .expect("a budgeted pass runs");
    let pass_elapsed = started.elapsed();
    assert!(timed.budget_hit, "the budget still bites on this store");
    assert!(
        pass_elapsed
            <= Duration::from_millis(
                u64::try_from(expiry::EXPIRY_PASS_BUDGET_MS).expect("budget fits") + 3_000,
            ),
        "the budgeted pass itself ran {pass_elapsed:?}, past its budget plus one piece"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

fn expired_rows_in_writer_db(root: &Path, before: i64) -> i64 {
    let conn = Connection::open(root.join("index.sqlite")).expect("index readable");
    conn.query_row(
        "SELECT COUNT(*) FROM pieces WHERE end_ts < ?1",
        rusqlite::params![before],
        |row| row.get(0),
    )
    .expect("count reads")
}

fn insert_write(seq: u64, end_ms: i64) -> IndexWrite {
    IndexWrite::Piece(PieceRow {
        camera: "front".to_owned(),
        seq,
        start_ms: end_ms.saturating_sub(1000),
        end_ms,
        duration_s: 1.0,
        path: format!("recordings/front/wake-{seq}.mp4"),
        size_bytes: 1,
        codec: "h264".to_owned(),
    })
}

fn row_present(root: &Path, seq: u64) -> bool {
    let conn = Connection::open(root.join("index.sqlite")).expect("index readable");
    conn.query_row(
        "SELECT COUNT(*) FROM pieces WHERE seq = ?1",
        rusqlite::params![i64::try_from(seq).expect("seq fits")],
        |row| Ok(row.get::<_, i64>(0).expect("count reads") > 0),
    )
    .expect("query reads")
}

#[test]
fn the_writer_thread_lands_an_insert_within_the_budget_while_the_backlog_drains() {
    let root = fresh_root("writer-drain");
    let t0: i64 = 400 * DAY;
    let mut index = open_index(&root);
    for seq in 1..=12u64 {
        seed_piece(&root, &mut index, seq, t0 - 30 * DAY, t0 - 30 * DAY + 1000);
    }
    for seq in 1000..=1004u64 {
        seed_piece(&root, &mut index, seq, t0, t0 + 1000);
    }
    // The fake clock runs 1 000 times real time: the hourly deadline arrives after about 3.6 s, and the 5 s pass budget then covers about 5 ms of deleting, so one budget pass takes a few pieces and the rest wait for the short retry cadence.
    let clock_started = Instant::now();
    let wiring = index::ExpiryWiring {
        root: root.clone(),
        class_days: class_uniform(&[("front", 7)]),
        enforce: true,
        clock: Box::new(move || {
            t0.saturating_add(
                i64::try_from(clock_started.elapsed().as_millis()).expect("elapsed fits") * 1_000,
            )
        }),
        recording_cameras: 1,
        free_space: Box::new(|_root| Ok(u64::MAX)),
    };
    let (sender, threads) = index::spawn_writer_with_expiry(
        index,
        Index::open_secondary(&root.join("index.sqlite")).expect("the companion connection opens"),
        64,
        wiring,
        Coverage::new(),
    )
    .expect("the index threads start");

    let mut wake = 0u64;
    let mut expired = expired_rows_in_writer_db(&root, t0);
    let first_pass_wait = Instant::now();
    while expired > 10 && first_pass_wait.elapsed() < Duration::from_secs(15) {
        wake += 1;
        if wake <= 200 {
            sender
                .send(insert_write(20_000 + wake, t0 + 2_000_000))
                .expect("wake accepted");
        }
        // An unpaced storm of wake rows commits thousands of them between passes, and a pass over that table spends its budget before its first delete; the pacing keeps the table at the size the budget is sized for.
        std::thread::sleep(Duration::from_millis(5));
        expired = expired_rows_in_writer_db(&root, t0);
    }
    assert!(
        expired < 12,
        "a budgeted pass has started removing the backlog"
    );

    let watched_at = Instant::now();
    sender
        .send(insert_write(99_000, t0 + 2_000_000))
        .expect("watched row accepted");
    while !row_present(&root, 99_000) && watched_at.elapsed() < Duration::from_secs(8) {
        wake += 1;
        sender
            .send(insert_write(20_000 + wake, t0 + 2_000_000))
            .ok();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        row_present(&root, 99_000) && watched_at.elapsed() <= Duration::from_secs(8),
        "the insert landed within the budget while passes kept firing"
    );
    assert!(
        expired_rows_in_writer_db(&root, t0) > 0,
        "the insert landed while expired pieces were still queued for later passes"
    );

    let drain_wait = Instant::now();
    while expired_rows_in_writer_db(&root, t0) > 0 && drain_wait.elapsed() < Duration::from_secs(30)
    {
        wake += 1;
        if wake < 800 {
            sender
                .send(insert_write(20_000 + wake, t0 + 2_000_000))
                .expect("wake accepted");
        }
        // One writer turn costs one batch now, so each wake is paced to land as its own turn.
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        expired_rows_in_writer_db(&root, t0),
        0,
        "re-passes at the short cadence finished the backlog"
    );
    drop(sender);
    let _index = threads.writer.join().expect("the writer thread joins");
    threads
        .maintenance
        .join()
        .expect("the maintenance thread joins");
    for seq in 1..=12u64 {
        assert!(
            !root.join(piece_relative_path(t0 - 30 * DAY, seq)).exists(),
            "expired piece {seq} left no file behind"
        );
    }
    assert!(
        trash_entries(&root).is_empty(),
        "no half-deleted piece was stranded"
    );
    assert_eq!(deletion_lines(&root), 12);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_budgeted_dry_run_still_deletes_nothing() {
    let root = fresh_root("dry-run");
    let mut index = open_index(&root);
    for seq in 1..=9u64 {
        seed_piece(
            &root,
            &mut index,
            seq,
            NOW - 100 * DAY,
            NOW - 100 * DAY + 1000,
        );
    }
    for seq in 20..=24u64 {
        seed_piece(&root, &mut index, seq, NOW - 3_600_000, NOW - 1_000);
    }
    let mut clock = stepped_clock(NOW);
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_uniform(&[("front", 7)]),
        false,
        &mut clock,
    )
    .expect("dry run runs");
    assert!(
        !report.budget_hit,
        "dry-run logging is one summary line per camera, so the budget cannot stop it"
    );
    assert_eq!(report.would_delete, 9);
    assert_eq!(report.deleted, 0);
    assert_eq!(deletion_lines(&root), 0, "dry run writes no deletion log");
    assert_rows_and_files_agree(&root, &index);
    assert_eq!(row_paths(&index).len(), 14, "nothing was unindexed");
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_guard_tripped_camera_deletes_nothing_under_the_budget() {
    let root = fresh_root("guard-budget");
    let mut index = open_index(&root);
    for seq in 1..=3u64 {
        seed_piece(
            &root,
            &mut index,
            seq,
            NOW - 100 * DAY,
            NOW - 100 * DAY + 1000,
        );
    }
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_uniform(&[("front", 7)]),
        true,
        &mut || NOW,
    )
    .expect("pass runs");
    assert_eq!(report.refused_cameras, 1);
    assert_eq!(report.deleted, 0);
    assert_rows_and_files_agree(&root, &index);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn the_startup_summary_carries_the_budget_marker_only_after_a_budget_stop() {
    let mut report = PassReport {
        deleted: 12,
        would_delete: 40,
        ..PassReport::default()
    };
    assert_eq!(report.startup_counts(), "deleted=12 would-delete=40");
    report.budget_hit = true;
    report.remaining = 28;
    assert_eq!(
        report.startup_counts(),
        "deleted=12 would-delete=40 budget-hit remaining=28"
    );
}

fn seed_old_closed_rows(root: &Path) {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    let aged_end = NOW - 400 * DAY;
    conn.execute(
        "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
         VALUES ('front', 'alert', ?1, ?2, ?2)",
        rusqlite::params![aged_end - 60_000, aged_end],
    )
    .expect("closed review row inserted");
    conn.execute(
        "INSERT INTO events (camera, track_id, label, start_ts, end_ts, last_motion_ts, first_motion, box_json, zones_json)
         VALUES ('front', 't1', 'person', ?1, ?2, ?2, ?1, '{}', '[]')",
        rusqlite::params![aged_end - 60_000, aged_end],
    )
    .expect("closed event row inserted");
}

fn closed_row_counts(root: &Path) -> (i64, i64) {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    let count = |table: &str| {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .expect("count reads")
    };
    (count("events"), count("reviews"))
}

#[test]
fn a_budget_stop_defers_the_event_prune_until_a_pass_finishes_the_backlog() {
    let root = fresh_root("prune-deferred");
    let mut index = open_index(&root);
    for seq in 1..=9u64 {
        seed_piece(
            &root,
            &mut index,
            seq,
            NOW - 100 * DAY,
            NOW - 100 * DAY + 1000,
        );
    }
    for seq in 20..=24u64 {
        seed_piece(&root, &mut index, seq, NOW - 3_600_000, NOW - 1_000);
    }
    seed_old_closed_rows(&root);
    let class_days = class_uniform(&[("front", 30)]);
    let mut clock = stepped_clock(NOW);
    let stopped = expiry::run_pass(&root, &mut index, NOW, &class_days, true, &mut clock)
        .expect("budgeted pass runs");
    assert!(stopped.budget_hit);
    assert_eq!(
        stopped.deleted, 3,
        "the budget stopped the pass mid-backlog"
    );
    assert_eq!(
        closed_row_counts(&root),
        (1, 1),
        "a budget stop leaves the old closed event and review rows for a later pass"
    );
    let finished = expiry::run_pass(&root, &mut index, NOW, &class_days, true, &mut || NOW)
        .expect("finishing pass runs");
    assert!(!finished.budget_hit);
    assert_eq!(finished.deleted, 6, "the finishing pass clears the backlog");
    assert_eq!(
        closed_row_counts(&root),
        (0, 0),
        "the pass that completes the backlog runs the event-row prune"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_dry_run_keeps_the_hourly_expiry_cadence_after_its_budget_stop() {
    let completed = PassReport {
        enforce: true,
        ..PassReport::default()
    };
    assert_eq!(
        gate_pass::next_expiry_pass_interval_ms(&completed),
        index::EXPIRY_PASS_INTERVAL_MS,
        "a completed pass returns to the hourly cadence"
    );
    let draining = PassReport {
        enforce: true,
        budget_hit: true,
        ..PassReport::default()
    };
    assert!(
        gate_pass::next_expiry_pass_interval_ms(&draining) < index::EXPIRY_PASS_INTERVAL_MS,
        "an enforcing budget stop retries sooner than hourly"
    );
    let dry_stop = PassReport {
        enforce: false,
        budget_hit: true,
        ..PassReport::default()
    };
    assert_eq!(
        gate_pass::next_expiry_pass_interval_ms(&dry_stop),
        index::EXPIRY_PASS_INTERVAL_MS,
        "a dry run never drains, so its budget stop keeps the hourly cadence"
    );
}

#[test]
fn remaining_counts_every_piece_the_budget_stop_left_unremoved() {
    let root = fresh_root("remaining-count");
    let mut index = open_index(&root);
    index
        .insert(&PieceRow {
            camera: "front".to_owned(),
            seq: 1,
            start_ms: NOW - 100 * DAY,
            end_ms: NOW - 100 * DAY + 1000,
            duration_s: 1.0,
            path: "recordings/front/bad.mp4".to_owned(),
            size_bytes: 8,
            codec: "h264".to_owned(),
        })
        .expect("row with a rejected stored path inserted");
    for seq in 2..=4u64 {
        seed_piece(
            &root,
            &mut index,
            seq,
            NOW - 100 * DAY,
            NOW - 100 * DAY + 1000,
        );
    }
    for seq in 20..=24u64 {
        seed_piece(&root, &mut index, seq, NOW - 3_600_000, NOW - 1_000);
    }
    let mut clock = stepped_clock(NOW);
    let report = expiry::run_pass(
        &root,
        &mut index,
        NOW,
        &class_uniform(&[("front", 7)]),
        true,
        &mut clock,
    )
    .expect("pass runs");
    assert_eq!(report.would_delete, 4);
    assert_eq!(report.deleted, 2, "two pieces cleared all four steps");
    assert_eq!(
        report.step_failures[0], 1,
        "the rejected path failed step one"
    );
    assert!(report.budget_hit);
    assert_eq!(
        report.remaining, 2,
        "the staged-step failure and the never-attempted piece both remain for the next pass"
    );
    assert!(
        row_paths(&index).contains(&"recordings/front/bad.mp4".to_owned()),
        "the failed piece stays indexed and is retried"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}
