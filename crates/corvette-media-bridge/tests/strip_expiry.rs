//! The retention design's hour cases against strip hour directories: the shared class rule over an hour's span, the pass with its 90-percent refusal, and pressure taking strip hours in both stages and the floor.

use corvette_media_bridge::index::{ClassDays, Index, PieceRow};
use corvette_media_bridge::pressure::{self, PressureBudget};
use corvette_media_bridge::strip_expiry::{self, PictureHour};
use corvette_media_bridge::utc::utc_parts;
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

const AN_HOUR: i64 = 3_600_000;
const A_DAY: i64 = 24 * AN_HOUR;
const CLOCK_BASE: i64 = 1_795_478_400_000;
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
/// The capture buffer is process-wide, so the tests that assert on it take turns.
static CAPTURE_GUARD: Mutex<()> = Mutex::new(());

fn temp_root(tag: &str) -> PathBuf {
    let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "corvette-strip-expiry-{}-{tag}-{n}",
        std::process::id()
    ));
    fs::create_dir_all(&root).expect("temp root");
    root
}

fn plant_hour(root: &Path, camera: &str, hour_start_ms: i64, sizes: &[usize]) -> PathBuf {
    let dir = strip_expiry::hour_dir(root, camera, hour_start_ms);
    fs::create_dir_all(&dir).expect("the hour dir is created");
    for (index, size) in sizes.iter().enumerate() {
        fs::write(dir.join(format!("{index:02}.strip")), vec![b'x'; *size])
            .expect("a minute file is planted");
    }
    dir
}

fn window_map(cameras: &[(&str, u32, u32, u32)]) -> HashMap<String, ClassDays> {
    cameras
        .iter()
        .map(|(name, motion, detection, alert)| {
            (
                (*name).to_owned(),
                ClassDays {
                    motion_days: *motion,
                    detection_days: *detection,
                    alert_days: *alert,
                },
            )
        })
        .collect()
}

fn uniform_map(cameras: &[(&str, u32)]) -> HashMap<String, ClassDays> {
    window_map(
        &cameras
            .iter()
            .map(|(name, days)| (*name, *days, *days, *days))
            .collect::<Vec<_>>(),
    )
}

fn stored_row(camera: &str, seq: u64, start_ms: i64) -> PieceRow {
    let end_ms = start_ms.saturating_add(2_000);
    let parts = utc_parts(start_ms);
    PieceRow {
        camera: camera.to_owned(),
        seq,
        start_ms,
        end_ms,
        duration_s: 2.0,
        path: format!(
            "recordings/{camera}/{:04}-{:02}-{:02}/{:02}/{start_ms}-{end_ms}.mp4",
            parts.year, parts.month, parts.day, parts.hour
        ),
        size_bytes: 1,
        codec: "h264".to_owned(),
    }
}

fn picture_hour(camera: &str, hour_end_ms: i64, bytes: u64) -> PictureHour {
    PictureHour {
        camera: camera.to_owned(),
        hour_start_ms: hour_end_ms.saturating_sub(AN_HOUR),
        hour_end_ms,
        bytes,
    }
}

fn sized_row(camera: &str, seq: u64, start_ms: i64, size_bytes: u64) -> PieceRow {
    let mut row = stored_row(camera, seq, start_ms);
    row.size_bytes = size_bytes;
    row
}

fn open_index(root: &Path) -> Index {
    Index::open(&root.join("index.sqlite"), &[]).expect("the index opens")
}

fn insert_rows(root: &Path, rows: &[PieceRow]) {
    let mut index = open_index(root);
    for row in rows {
        index.insert(row).expect("the row is stored");
    }
}

fn seed_review(
    root: &Path,
    camera: &str,
    severity: &str,
    start_ms: i64,
    end_ms: Option<i64>,
    last_activity_ms: i64,
) {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    conn.execute(
        "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![camera, severity, start_ms, end_ms, last_activity_ms],
    )
    .expect("review row inserted");
}

fn seed_motion(root: &Path, camera: &str, second: i64) {
    let conn = Connection::open(root.join("index.sqlite")).expect("raw connection opens");
    conn.execute(
        "INSERT INTO motion (camera, second) VALUES (?1, ?2)",
        params![camera, second],
    )
    .expect("motion row inserted");
}

fn run_pass(
    root: &Path,
    enforce: bool,
    now_ms: i64,
    windows: &HashMap<String, ClassDays>,
) -> strip_expiry::ExpiryReport {
    let index = open_index(root);
    strip_expiry::run_pass(root, &index, enforce, now_ms, windows, &mut HashSet::new())
}

#[test]
fn an_hour_ended_past_the_window_goes_whole_and_the_hour_ending_at_the_cutoff_stays() {
    let root = temp_root("cutoff");
    let cutoff = CLOCK_BASE - 7 * A_DAY;
    let old = plant_hour(&root, "front", cutoff - 2 * AN_HOUR, &[10]);
    let boundary = plant_hour(&root, "front", cutoff - AN_HOUR, &[10]);
    let fresh = plant_hour(&root, "front", CLOCK_BASE - AN_HOUR, &[10]);
    let ghost = plant_hour(&root, "ghost", cutoff - 10 * AN_HOUR, &[10]);
    let report = run_pass(&root, true, CLOCK_BASE, &uniform_map(&[("front", 7)]));
    assert_eq!((report.removed_hours, report.refused_cameras), (1, 0));
    assert!(!old.exists(), "the hour that ended before the cutoff went");
    assert!(
        boundary.exists(),
        "the hour ending exactly at the cutoff stays"
    );
    assert!(fresh.exists(), "a young hour stays");
    assert!(
        ghost.exists(),
        "a camera without class windows keeps its hours"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn zero_windows_keep_strip_hours_forever() {
    let root = temp_root("forever");
    let old = plant_hour(&root, "front", CLOCK_BASE - 400 * A_DAY, &[10]);
    let report = run_pass(&root, true, CLOCK_BASE, &uniform_map(&[("front", 0)]));
    assert_eq!((report.removed_hours, report.refused_cameras), (0, 0));
    assert!(old.exists(), "zero windows never expire an hour");
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn enforcement_off_removes_no_strip_hour() {
    let root = temp_root("enforce-off");
    let old = plant_hour(&root, "front", CLOCK_BASE - 30 * A_DAY, &[10]);
    let report = run_pass(&root, false, CLOCK_BASE, &uniform_map(&[("front", 7)]));
    assert_eq!(report, strip_expiry::ExpiryReport::default());
    assert!(
        old.exists(),
        "with enforcement off the pass touches nothing"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_pass_that_would_empty_a_camera_is_refused_and_exactly_nine_of_ten_runs() {
    let _capture_turn = CAPTURE_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = temp_root("guard");
    let base = CLOCK_BASE - 40 * A_DAY;
    for index in 0..10 {
        plant_hour(&root, "front", base + i64::from(index) * AN_HOUR, &[10]);
    }
    corvette_log::install_capture();
    let refused = run_pass(&root, true, CLOCK_BASE, &uniform_map(&[("front", 7)]));
    let captured = corvette_log::captured();
    assert!(
        !captured.is_empty(),
        "capture caught nothing; the assertions below would be vacuous"
    );
    assert!(
        captured.iter().any(|(_, _, sentence)| sentence
            == "front: strip expiry refused: would delete 10 of 10 hours"),
        "the refusal names the camera and its counts: {captured:?}"
    );
    assert_eq!(
        (refused.removed_hours, refused.refused_cameras),
        (0, 1),
        "ten of ten would empty the camera, so nothing goes"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
    let root = temp_root("guard-allows");
    for index in 0..9 {
        plant_hour(&root, "front", base + i64::from(index) * AN_HOUR, &[10]);
    }
    plant_hour(&root, "front", CLOCK_BASE - AN_HOUR, &[10]);
    let allowed = run_pass(&root, true, CLOCK_BASE, &uniform_map(&[("front", 7)]));
    assert_eq!(
        (allowed.removed_hours, allowed.refused_cameras),
        (9, 0),
        "exactly ninety percent is not more than ninety percent"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn an_hour_under_an_open_review_never_ages_and_a_review_free_hour_ends_at_the_fallback() {
    let root = temp_root("open-review");
    let old_start = CLOCK_BASE - 70 * A_DAY;
    let reviewed = plant_hour(&root, "front", old_start, &[10]);
    let plain = plant_hour(&root, "front", CLOCK_BASE - 10 * A_DAY, &[10]);
    insert_rows(&root, &[stored_row("front", 1, old_start)]);
    seed_review(&root, "front", "alert", old_start, None, CLOCK_BASE - 1_000);
    let report = run_pass(
        &root,
        true,
        CLOCK_BASE,
        &window_map(&[("front", 7, 30, 30)]),
    );
    assert_eq!((report.removed_hours, report.refused_cameras), (1, 0));
    assert!(reviewed.exists(), "an open review never ages its hour");
    assert!(
        !plain.exists(),
        "an hour touching no class ages at its end plus the smallest non-zero window"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_closed_review_hour_ages_from_the_review_end() {
    let root = temp_root("closed-alert");
    let kept_start = CLOCK_BASE - 70 * A_DAY;
    let lapsed_start = CLOCK_BASE - 75 * A_DAY;
    let kept = plant_hour(&root, "front", kept_start, &[10]);
    let lapsed = plant_hour(&root, "front", lapsed_start, &[10]);
    let plain = plant_hour(&root, "front", CLOCK_BASE - 10 * A_DAY, &[10]);
    insert_rows(
        &root,
        &[
            stored_row("front", 1, kept_start),
            stored_row("front", 2, lapsed_start),
        ],
    );
    seed_review(
        &root,
        "front",
        "alert",
        kept_start,
        Some(CLOCK_BASE - 10 * A_DAY),
        CLOCK_BASE - 10 * A_DAY,
    );
    seed_review(
        &root,
        "front",
        "alert",
        lapsed_start,
        Some(CLOCK_BASE - 40 * A_DAY),
        CLOCK_BASE - 40 * A_DAY,
    );
    let report = run_pass(
        &root,
        true,
        CLOCK_BASE,
        &window_map(&[("front", 7, 30, 30)]),
    );
    assert_eq!((report.removed_hours, report.refused_cameras), (2, 0));
    assert!(
        kept.exists(),
        "a closed alert keeps its hour until its own end plus the window"
    );
    assert!(
        !lapsed.exists(),
        "an alert past its window keeps nothing its hour overlaps"
    );
    assert!(!plain.exists(), "the plain hour ends at the fallback");
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_motion_hour_ages_at_the_motion_window_and_a_zero_window_camera_never_expires() {
    let root = temp_root("motion");
    let motion_start = CLOCK_BASE - 3 * A_DAY;
    let touched = plant_hour(&root, "front", motion_start, &[10]);
    let young = plant_hour(&root, "front", CLOCK_BASE - AN_HOUR, &[10]);
    insert_rows(&root, &[stored_row("front", 1, motion_start)]);
    seed_motion(&root, "front", motion_start / 1_000);
    let report = run_pass(&root, true, CLOCK_BASE, &window_map(&[("front", 1, 0, 0)]));
    assert_eq!((report.removed_hours, report.refused_cameras), (1, 0));
    assert!(
        !touched.exists(),
        "a motion hour ages at the piece end plus the motion window"
    );
    assert!(young.exists(), "a young hour stays");
    fs::remove_dir_all(&root).expect("temp root removed");
    let root = temp_root("motion-zero");
    let old = plant_hour(&root, "front", CLOCK_BASE - 30 * A_DAY, &[10]);
    let report = run_pass(&root, true, CLOCK_BASE, &window_map(&[("front", 0, 0, 0)]));
    assert_eq!((report.removed_hours, report.refused_cameras), (0, 0));
    assert!(
        old.exists(),
        "an hour no class touches never expires while every window is zero"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn the_walk_tallies_hour_bytes_and_the_floor_grows_by_the_last_hour() {
    let rows = vec![
        sized_row("front", 1, CLOCK_BASE - 3 * A_DAY, 10),
        sized_row("front", 2, CLOCK_BASE - 1_800_000, 1000),
    ];
    let root = temp_root("walk");
    plant_hour(&root, "front", CLOCK_BASE - 2 * A_DAY, &[400]);
    plant_hour(&root, "front", CLOCK_BASE - AN_HOUR, &[500]);
    plant_hour(&root, "ghost", CLOCK_BASE - 3 * AN_HOUR, &[777]);
    let walked = strip_expiry::strip_hours(&root, &uniform_map(&[("front", 7)]));
    assert_eq!(
        walked.iter().map(|hour| hour.bytes).sum::<u64>(),
        900,
        "only the configured camera's hours are tallied: {walked:?}"
    );
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &walked,
        CLOCK_BASE,
        &uniform_map(&[("front", 7)]),
        &HashMap::new(),
        1,
        0,
    );
    assert_eq!(
        plan.floor_bytes, 1500,
        "the reserve is the pieces' hour plus the picture hour"
    );
    assert_eq!(plan.hard_floor_bytes, 375);
    assert_eq!(
        pressure::plan_pressure(
            &rows,
            CLOCK_BASE,
            &uniform_map(&[("front", 7)]),
            &HashMap::new(),
            1,
            0,
        )
        .floor_bytes,
        1000,
        "pieces-only planning keeps the old floor"
    );
    assert!(
        plan.picture_hours
            .iter()
            .all(|hour| hour.hour_end_ms != CLOCK_BASE),
        "the newest hour is never planned"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn picture_hours_and_pieces_go_oldest_first_together_in_each_stage() {
    let rows = vec![
        sized_row("front", 1, CLOCK_BASE - 9 * A_DAY, 500),
        sized_row("front", 2, CLOCK_BASE - 1_800_000, 1000),
    ];
    let pictures = vec![
        picture_hour("front", CLOCK_BASE - 10 * A_DAY, 500),
        picture_hour("front", CLOCK_BASE - 8 * A_DAY, 500),
        picture_hour("front", CLOCK_BASE, 900),
    ];
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &pictures,
        CLOCK_BASE,
        &uniform_map(&[("front", 7)]),
        &HashMap::new(),
        1,
        1200,
    );
    assert_eq!(plan.floor_bytes, 1900);
    assert_eq!(
        plan.deletions
            .iter()
            .map(|deletion| deletion.row.seq)
            .collect::<Vec<_>>(),
        vec![1],
        "the expired piece joins at its place in the order"
    );
    assert_eq!(
        plan.picture_hours,
        vec![picture_hour("front", CLOCK_BASE - 10 * A_DAY, 500)],
        "the older hour goes first and the budget cuts the newer one"
    );
    let rows = vec![
        sized_row("front", 1, CLOCK_BASE - 9 * A_DAY, 50),
        sized_row("front", 2, CLOCK_BASE - 1_800_000, 600),
        sized_row("front", 3, CLOCK_BASE - 5 * A_DAY, 100),
    ];
    let pictures = vec![
        picture_hour("front", CLOCK_BASE - 4 * A_DAY, 100),
        picture_hour("front", CLOCK_BASE - 2 * A_DAY, 5000),
    ];
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &pictures,
        CLOCK_BASE,
        &uniform_map(&[("front", 7)]),
        &HashMap::new(),
        1,
        0,
    );
    assert_eq!(plan.floor_bytes, 600);
    assert_eq!(plan.hard_floor_bytes, 150);
    assert_eq!(
        plan.deletions
            .iter()
            .map(|deletion| deletion.row.seq)
            .collect::<Vec<_>>(),
        vec![1, 3],
        "the expired piece first, then the older within-retention piece stops at the hard floor"
    );
    assert!(
        plan.picture_hours.is_empty(),
        "the hard floor is reached before the within-retention hour is taken"
    );
}

#[test]
fn pressure_never_plans_the_newest_picture_hour() {
    let rows = vec![
        sized_row("front", 1, CLOCK_BASE - 9 * A_DAY, 50),
        sized_row("front", 2, CLOCK_BASE - 1_800_000, 600),
    ];
    let pictures = vec![picture_hour("front", CLOCK_BASE - 2 * A_DAY, 5000)];
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &pictures,
        CLOCK_BASE,
        &uniform_map(&[("front", 7)]),
        &HashMap::new(),
        1,
        0,
    );
    assert!(
        plan.deletions.iter().any(|deletion| deletion.row.seq == 1),
        "the expired piece still goes"
    );
    assert!(
        plan.picture_hours.is_empty(),
        "the only hour is the camera's newest and it would buy the whole hard floor"
    );
}

#[test]
fn a_dry_pressure_pass_touches_no_strip_hour() {
    let root = temp_root("pressure-dry");
    let old = plant_hour(&root, "front", CLOCK_BASE - 8 * A_DAY - AN_HOUR, &[400]);
    let recent = plant_hour(&root, "front", CLOCK_BASE - AN_HOUR, &[300]);
    let mut index = open_index(&root);
    let report = pressure::run_pressure_pass(
        &root,
        &mut index,
        CLOCK_BASE,
        &uniform_map(&[("front", 7)]),
        PressureBudget {
            recording_cameras: 0,
            free_bytes: 0,
        },
        false,
    )
    .expect("the dry pass runs");
    assert_eq!(report.would_delete, 0, "no piece row exists to log");
    assert!(old.exists(), "a dry pass removes nothing");
    assert!(recent.exists());
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_pressure_pass_takes_an_expired_strip_hour_and_never_one_under_an_open_review() {
    let root = temp_root("pressure-expired-hour");
    let open_start = CLOCK_BASE - 10 * A_DAY;
    let open_hour = plant_hour(&root, "front", open_start, &[400]);
    let expired_hour = plant_hour(&root, "front", CLOCK_BASE - 40 * A_DAY, &[300]);
    insert_rows(
        &root,
        &[
            stored_row("front", 1, open_start),
            sized_row("front", 2, CLOCK_BASE - 1_800_000, 1_000),
        ],
    );
    seed_review(
        &root,
        "front",
        "alert",
        open_start,
        None,
        CLOCK_BASE - 1_000,
    );
    let mut index = open_index(&root);
    let outcome = pressure::run_pressure_pass(
        &root,
        &mut index,
        CLOCK_BASE,
        &uniform_map(&[("front", 7)]),
        PressureBudget {
            recording_cameras: 1,
            free_bytes: 0,
        },
        true,
    );
    assert!(outcome.is_ok(), "{outcome:?}");
    assert!(
        !expired_hour.exists(),
        "the expired stage takes an expired strip hour"
    );
    assert!(
        open_hour.exists(),
        "an hour under an open review is never a pressure candidate"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_missing_strip_tree_tallies_no_hours() {
    let root = temp_root("no-tree");
    let hours = strip_expiry::strip_hours(&root, &window_map(&[("front", 7, 30, 60)]));
    assert!(hours.is_empty(), "no tree is an empty tally: {hours:?}");
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn symlinked_camera_date_and_hour_directories_are_neither_followed_nor_counted() {
    let root = temp_root("symlinks");
    let hour = plant_hour(&root, "front", CLOCK_BASE - AN_HOUR, &[10]);
    let outside = root.join("outside");
    fs::create_dir_all(outside.join("hour")).expect("outside hour made");
    fs::write(outside.join("hour/07.strip"), vec![7u8; 500]).expect("outside file written");
    let tree = root.join("strip");
    std::os::unix::fs::symlink(tree.join("front"), tree.join("linked")).expect("camera symlink");
    std::os::unix::fs::symlink(&outside, tree.join("front").join("2031-02-03"))
        .expect("date symlink");
    std::os::unix::fs::symlink(
        outside.join("hour"),
        hour.parent().expect("date dir").join("05"),
    )
    .expect("hour symlink");
    let hours = strip_expiry::strip_hours(
        &root,
        &window_map(&[("front", 7, 30, 60), ("linked", 7, 30, 60)]),
    );
    assert_eq!(hours.len(), 1, "only the real hour is tallied: {hours:?}");
    assert_eq!((hours[0].camera.as_str(), hours[0].bytes), ("front", 10));
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn an_unreadable_hour_directory_tallies_nothing_and_warns_once() {
    let _capture_turn = CAPTURE_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = temp_root("unreadable");
    let hour = plant_hour(&root, "front", CLOCK_BASE - 40 * A_DAY, &[10]);
    fs::set_permissions(&hour, Permissions::from_mode(0o0)).expect("hour dir sealed");
    let windows = uniform_map(&[("front", 7)]);
    corvette_log::install_capture();
    let first = strip_expiry::strip_hours(&root, &windows);
    drop(strip_expiry::strip_hours(&root, &windows));
    fs::set_permissions(&hour, Permissions::from_mode(0o755)).expect("hour dir reopened");
    let captured = corvette_log::captured();
    assert!(
        !captured.is_empty(),
        "capture caught nothing; the counts below would be vacuous"
    );
    assert_eq!(first.len(), 1, "the sealed hour is still a hour: {first:?}");
    assert_eq!(first[0].bytes, 0, "an unreadable hour tallies zero bytes");
    let tally_lines = captured
        .iter()
        .filter(|(_, component, line)| {
            *component == corvette_log::Component::Scrub && line.contains("strip hour tally failed")
        })
        .count();
    assert_eq!(
        tally_lines, 1,
        "one warn line per unreadable path across both walks\n{captured:?}"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}

#[test]
fn a_tree_shape_is_logged_once_and_stays_logged_across_passes() {
    let _capture_turn = CAPTURE_GUARD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = temp_root("shape-persist");
    plant_hour(&root, "front", CLOCK_BASE - AN_HOUR, &[10]);
    let shape = root.join("strip").join("front").join("2033-04-05");
    fs::write(&shape, b"x").expect("a plain file sits where a date directory belongs");
    let index = open_index(&root);
    let windows = uniform_map(&[("front", 7)]);
    let mut shapes = HashSet::new();
    corvette_log::install_capture();
    let _ = strip_expiry::run_pass(&root, &index, true, CLOCK_BASE, &windows, &mut shapes);
    let _ = strip_expiry::run_pass(&root, &index, true, CLOCK_BASE, &windows, &mut shapes);
    let captured = corvette_log::captured();
    assert!(
        !captured.is_empty(),
        "capture caught nothing; the count below would be vacuous"
    );
    let sentence = format!(
        "front: strip tree entry is not a directory: {}",
        shape.display()
    );
    let shape_lines = captured
        .iter()
        .filter(|(_, _, logged)| *logged == sentence)
        .count();
    assert_eq!(
        shape_lines, 1,
        "one line for the shape and none once the pass set knows it\n{captured:?}"
    );
    fs::remove_dir_all(&root).expect("temp root removed");
}
