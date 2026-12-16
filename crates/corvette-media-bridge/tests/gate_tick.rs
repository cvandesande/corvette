//! The gated maintenance tick: decisions move or drop staged pieces on the maintenance thread, start-up leftovers land before new sequences, and the pressure reserve sizes from captured bytes.

use bytes::Bytes;
use corvette_media_bridge::coverage::Coverage;
use corvette_media_bridge::fmp4::{Fragmenter, InitSegmentTracker};
use corvette_media_bridge::gate_pass::{self, CapturedBytes, GatePass};
use corvette_media_bridge::index::{self, Index, IndexWrite, PieceRow, ReviewActivity};
use corvette_media_bridge::pressure::PressureBudget;
use corvette_media_bridge::record_config::{Gating, RecordKeep, RecordMode, WhenDetectionDown};
use corvette_media_bridge::reviews::ReviewCutoffs;
use corvette_rtsp_client::depacketize::{Codec, Frame};
use std::collections::HashMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

const S: i64 = 1_000;
const CAM: &str = "front";
const START: i64 = 1_000_000;
const END: i64 = START + 60 * S;
const LEAD: i64 = 5 * S;
const SETTLED: i64 = END + 95 * S;
const GRACE_END: i64 = SETTLED + 60 * S;
const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

const fn gating() -> Gating {
    Gating {
        mode: RecordMode::Events,
        keep: RecordKeep::Detections,
        keep_motion: false,
        pre_roll_seconds: 5,
        when_detection_down: WhenDetectionDown::Keep,
        gate_enforce: true,
    }
}

fn gating_with(change: impl FnOnce(&mut Gating)) -> Gating {
    let mut gate = gating();
    change(&mut gate);
    gate
}

struct Field {
    root: PathBuf,
    staging: PathBuf,
    block: PathBuf,
    index: Index,
    coverage: Coverage,
}

fn field(name: &str) -> Field {
    let root =
        std::env::temp_dir().join(format!("corvette-gate-tick-{name}-{}", std::process::id()));
    fs::remove_dir_all(&root).ok();
    let staging = root.join("staging");
    let block = root.join("block");
    fs::create_dir_all(&staging).expect("staging directory created");
    fs::create_dir_all(&block).expect("block directory created");
    let index =
        Index::open(&root.join("index.sqlite"), &[(CAM.to_owned(), 4u32)]).expect("index opens");
    Field {
        coverage: Coverage::new(),
        root,
        staging,
        block,
        index,
    }
}

impl Field {
    fn gate(&self, camera_gating: Gating, cap_bytes: u64) -> GatePass {
        let mut camera_gatings = HashMap::new();
        camera_gatings.insert(CAM.to_owned(), camera_gating);
        GatePass::new(
            self.staging.clone(),
            self.block.clone(),
            camera_gatings,
            cap_bytes,
            CapturedBytes::default(),
        )
    }

    fn stage(&self, seq: u64, start_ms: i64, end_ms: i64, bytes: &[u8]) -> PathBuf {
        let dir = self.staging.join(CAM);
        fs::create_dir_all(&dir).expect("staging camera directory created");
        let path = dir.join(format!("{start_ms}-{seq}-{end_ms}.mp4"));
        fs::write(&path, bytes).expect("staged piece written");
        path
    }

    fn staged(&self, seq: u64, start_ms: i64, end_ms: i64) -> PathBuf {
        self.stage(seq, start_ms, end_ms, &piece_bytes())
    }

    fn row_count(&self) -> usize {
        self.index.all_pieces().expect("rows read").len()
    }

    fn open_review(&mut self, activity_ts: i64, is_alert: bool) {
        self.index
            .apply_review_activity(&ReviewActivity {
                camera: CAM.to_owned(),
                activity_ts,
                is_alert,
                cutoffs: ReviewCutoffs::DEFAULT,
            })
            .expect("the review row applies");
    }

    fn cleanup(&self) {
        fs::remove_dir_all(&self.root).ok();
    }
}

fn annex_b(nal: &[u8]) -> Bytes {
    let mut payload = Vec::with_capacity(nal.len().saturating_add(4));
    payload.extend_from_slice(&[0, 0, 0, 1]);
    payload.extend_from_slice(nal);
    Bytes::from(payload)
}

fn frame(timestamp: u32, nal: &[u8]) -> Frame {
    Frame {
        codec: Codec::H264,
        timestamp,
        payload: annex_b(nal),
    }
}

fn piece_bytes() -> Vec<u8> {
    let mut tracker = InitSegmentTracker::default();
    tracker.observe(&frame(0, &[0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01]));
    let mut piece = tracker
        .observe(&frame(0, &[0x68, 0xce, 0x3c, 0x80]))
        .expect("SPS and PPS complete the init segment")
        .to_vec();
    let mut fragmenter = Fragmenter::default();
    for (index, timestamp) in [0u32, 3000].iter().enumerate() {
        let nal: &[u8] = if index == 0 {
            &[0x65, 0x88, 0x84, 0x21]
        } else {
            &[0x41, 0x9a, 0x24, 0x6c]
        };
        piece.extend_from_slice(
            &fragmenter
                .next(&frame(*timestamp, nal))
                .expect("each VCL slice yields one fragment")
                .bytes,
        );
    }
    piece
}

fn cover(coverage: &Coverage, from_ms: i64, to_ms: i64) {
    coverage.advance(CAM, from_ms);
    let mut through = from_ms;
    while through < to_ms {
        through = through.saturating_add(2_500).min(to_ms);
        coverage.advance(CAM, through);
    }
}

fn block_is_empty(block: &Path) -> bool {
    fs::read_dir(block).map_or(true, |mut entries| entries.next().is_none())
}

#[test]
fn a_review_matched_piece_moves_to_the_block_with_its_row() {
    let mut f = field("matched");
    let path = f.staged(1, START, END);
    f.open_review(START + 10 * S, false);
    let report = f
        .gate(gating(), u64::MAX)
        .run(&mut f.index, &f.coverage, SETTLED + S);
    assert_eq!(report.moved, 1);
    assert_eq!(report.dropped, 0);
    assert!(!path.exists());
    assert_eq!(f.row_count(), 1);
    assert!(!block_is_empty(&f.block));
    f.cleanup();
}

#[test]
fn a_settled_covered_unmatched_piece_is_dropped_without_touching_the_block_root() {
    let mut f = field("dropped");
    let path = f.staged(1, START, END);
    cover(&f.coverage, START - LEAD, SETTLED - 2_500);
    let gate = f.gate(gating(), u64::MAX);
    let before = gate.run(&mut f.index, &f.coverage, SETTLED - S);
    assert_eq!(before.waiting, 1, "nothing is proven before the settle");
    assert!(path.exists());
    f.coverage.advance(CAM, SETTLED);
    let report = gate.run(&mut f.index, &f.coverage, SETTLED);
    assert_eq!(report.dropped, 1);
    assert_eq!(report.moved, 0);
    assert!(!path.exists(), "the dropped piece leaves staging");
    assert!(
        block_is_empty(&f.block),
        "a drop never writes to the block root"
    );
    assert_eq!(f.row_count(), 0);
    f.cleanup();
}

#[test]
fn a_dry_run_moves_instead_of_dropping_and_counts_would_drop() {
    let mut f = field("dry");
    let path = f.staged(1, START, END);
    cover(&f.coverage, START - LEAD, SETTLED);
    let report = f
        .gate(gating_with(|g| g.gate_enforce = false), u64::MAX)
        .run(&mut f.index, &f.coverage, GRACE_END + S);
    assert_eq!(report.would_drop, 1);
    assert_eq!(report.dropped, 0);
    assert!(!path.exists(), "the dry run keeps the footage on disk");
    assert!(fs::read_dir(&f.block).is_ok_and(|entries| entries.count() > 0));
    assert_eq!(f.row_count(), 1);
    f.cleanup();
}

#[test]
fn a_detection_outage_waits_and_then_keeps_the_piece() {
    let mut f = field("outage-keep");
    let path = f.staged(1, START, END);
    let gate = f.gate(gating(), u64::MAX);
    let waiting = gate.run(&mut f.index, &f.coverage, SETTLED + S);
    assert_eq!(waiting.waiting, 1);
    assert!(path.exists());
    let kept = gate.run(&mut f.index, &f.coverage, GRACE_END + S);
    assert_eq!(kept.moved, 1, "unproven footage is kept by default");
    assert_eq!(f.row_count(), 1);
    f.cleanup();
}

#[test]
fn a_detection_outage_drops_after_the_grace_only_when_configured() {
    let mut f = field("outage-drop");
    let path = f.staged(1, START, END);
    let gate = f.gate(
        gating_with(|g| g.when_detection_down = WhenDetectionDown::Drop),
        u64::MAX,
    );
    let waiting = gate.run(&mut f.index, &f.coverage, GRACE_END - S);
    assert_eq!(waiting.waiting, 1, "the grace still holds before it ends");
    assert!(path.exists());
    let dropped = gate.run(&mut f.index, &f.coverage, GRACE_END + S);
    assert_eq!(dropped.dropped, 1);
    assert!(!path.exists());
    assert!(block_is_empty(&f.block));
    f.cleanup();
}

#[test]
fn a_processed_span_without_coverage_proof_waits_even_past_the_grace() {
    let mut f = field("uncovered");
    let path = f.staged(1, START, END);
    f.coverage.advance(CAM, SETTLED);
    let report = f
        .gate(gating(), u64::MAX)
        .run(&mut f.index, &f.coverage, SETTLED + 30 * S);
    assert_eq!(
        report.waiting, 1,
        "unbroken coverage is part of the drop proof"
    );
    assert!(path.exists());
    assert!(block_is_empty(&f.block));
    f.cleanup();
}

#[test]
fn alerts_only_keeps_alert_reviews_and_drops_detection_reviews() {
    let mut f = field("alerts");
    let alert_piece = f.staged(1, START, END);
    let detection_piece = f.staged(2, START + 200 * S, END + 200 * S);
    cover(&f.coverage, START - LEAD, END + 200 * S + 95 * S);
    f.open_review(START + 10 * S, true);
    f.open_review(START + 210 * S, false);
    let report = f
        .gate(gating_with(|g| g.keep = RecordKeep::Alerts), u64::MAX)
        .run(&mut f.index, &f.coverage, END + 200 * S + 95 * S + S);
    assert_eq!(report.moved, 1);
    assert_eq!(report.dropped, 1);
    assert!(!alert_piece.exists(), "the alert piece moved");
    assert!(
        !detection_piece.exists(),
        "the detection-only piece dropped"
    );
    assert_eq!(f.row_count(), 1);
    f.cleanup();
}

#[test]
fn the_staging_cap_moves_the_oldest_piece_first() {
    let mut f = field("cap");
    let oldest = f.staged(1, START, END);
    let newest = f.staged(2, SETTLED + 10 * S, SETTLED + 70 * S);
    let piece_len = fs::metadata(&oldest).expect("staged metadata").len();
    let report = f
        .gate(gating(), piece_len)
        .run(&mut f.index, &f.coverage, START + S);
    assert_eq!(report.moved, 1, "one move brings staging under the cap");
    assert!(!oldest.exists(), "the oldest staged piece moved to disk");
    assert!(newest.exists(), "the newest stays staged");
    assert_eq!(f.row_count(), 1);
    f.cleanup();
}

#[test]
fn the_staging_cap_moves_a_finished_piece_when_an_open_capture_tips_it_over() {
    let mut f = field("cap-open");
    let bytes = piece_bytes();
    let oldest = f.stage(1, START, END, &bytes);
    let newest = f.staged(2, SETTLED + 10 * S, SETTLED + 70 * S);
    let piece_len = u64::try_from(bytes.len()).expect("a staged piece length fits u64");
    let part = f.staging.join(CAM).join(format!("{CAM}-3.mp4.part"));
    fs::write(&part, vec![b'x'; bytes.len()]).expect("open capture written");
    let report = f
        .gate(gating(), 2 * piece_len)
        .run(&mut f.index, &f.coverage, START + S);
    assert_eq!(
        report.moved, 1,
        "the open capture alone pushes staging past a cap the pieces fit under"
    );
    assert!(!oldest.exists(), "the oldest finished piece moved to disk");
    assert!(newest.exists(), "the newest finished piece stays staged");
    assert!(part.exists(), "an open capture is counted, never moved");
    assert_eq!(f.row_count(), 1);
    f.cleanup();
}

#[test]
fn leftovers_move_at_start_up_and_the_allocator_passes_them() {
    let mut f = field("leftovers");
    let good = f.staged(5, START, END);
    let corrupt = f.stage(9, START + 200 * S, END + 200 * S, b"this is no mp4");
    let dir = f.staging.join(CAM);
    let part = dir.join(format!("{CAM}-12.mp4.part"));
    fs::write(&part, b"open capture").expect("part written");
    let junk = dir.join("junk.txt");
    fs::write(&junk, b"junk").expect("junk written");
    let gate = f.gate(gating(), u64::MAX);
    let seqs = f.index.allocator();
    gate.startup_sweep(&mut f.index, &seqs);
    assert!(!good.exists(), "the leftover moved");
    assert!(corrupt.exists(), "the corrupt leftover stays staged");
    assert!(!part.exists(), "the open capture from the old run is gone");
    assert!(junk.exists(), "an unreadable name is never deleted");
    assert_eq!(f.row_count(), 1);
    assert_eq!(
        seqs.next(CAM).expect("a sequence allocates"),
        10,
        "new pieces start past every leftover sequence"
    );
    f.cleanup();
}

#[test]
fn a_leftover_whose_row_is_already_written_counts_done_at_start_up() {
    let mut f = field("leftover-present");
    let staged = f.staged(7, START, END);
    let bytes = piece_bytes();
    let stored = f
        .block
        .join(format!("recordings/front/1970-01-01/00/{START}-7.mp4"));
    fs::create_dir_all(stored.parent().expect("stored path has a parent"))
        .expect("stored directory created");
    fs::write(&stored, &bytes).expect("stored file written");
    f.index
        .insert(&PieceRow {
            camera: CAM.to_owned(),
            seq: 7,
            start_ms: START,
            end_ms: END,
            duration_s: 60.0,
            path: format!("recordings/front/1970-01-01/00/{START}-7.mp4"),
            size_bytes: bytes.len() as u64,
            codec: "h264".to_owned(),
        })
        .expect("the row applies");
    let gate = f.gate(gating(), u64::MAX);
    let seqs = f.index.allocator();
    gate.startup_sweep(&mut f.index, &seqs);
    assert!(
        !staged.exists(),
        "the staged copy of an already-indexed piece leaves staging"
    );
    assert_eq!(f.row_count(), 1, "the leftover adds no second row");
    assert!(stored.exists(), "the stored file stays where it is");
    f.cleanup();
}

#[test]
fn a_staged_file_gone_before_a_tick_is_tolerated() {
    let mut f = field("vanish");
    f.staged(1, START, END);
    let second = f.staged(2, START + 200 * S, END + 200 * S);
    fs::remove_file(f.staging.join(CAM).join(format!("{START}-1-{END}.mp4")))
        .expect("one staged file vanishes between ticks");
    cover(&f.coverage, START - LEAD, END + 200 * S + 95 * S);
    let gate = f.gate(gating(), u64::MAX);
    let report = gate.run(&mut f.index, &f.coverage, END + 200 * S + 95 * S + S);
    assert_eq!(report.failed, 0, "a vanished entry is not a failure");
    assert_eq!(report.dropped, 1, "the surviving piece is still decided");
    assert!(!second.exists());
    let again = gate.run(&mut f.index, &f.coverage, END + 200 * S + 95 * S + S);
    assert_eq!(again.dropped, 0, "the gone piece cannot be dropped twice");
    f.cleanup();
}

#[test]
fn a_failed_move_stays_staged_and_succeeds_next_tick() {
    let mut f = field("retry");
    let path = f.stage(1, START, END, b"this is no mp4");
    f.open_review(START + 10 * S, false);
    let gate = f.gate(gating(), u64::MAX);
    let first = gate.run(&mut f.index, &f.coverage, START + S);
    assert_eq!(first.failed, 1);
    assert!(path.exists(), "a failed move leaves the piece staged");
    fs::write(&path, piece_bytes()).expect("the piece bytes are repaired");
    let second = gate.run(&mut f.index, &f.coverage, START + S);
    assert_eq!(second.moved, 1, "the next tick repeats the move");
    assert_eq!(f.row_count(), 1);
    f.cleanup();
}

fn expired_row_field(name: &str, now_ms: i64) -> (Field, PathBuf) {
    let mut f = field(name);
    let row = PieceRow {
        camera: CAM.to_owned(),
        seq: 1,
        start_ms: now_ms.saturating_sub(2 * DAY),
        end_ms: now_ms.saturating_sub(2 * DAY).saturating_add(60 * S),
        duration_s: 60.0,
        path: "recordings/front/2026-01-01/00/old-1.mp4".to_owned(),
        size_bytes: 10,
        codec: "h264".to_owned(),
    };
    let file = f.block.join(&row.path);
    fs::create_dir_all(file.parent().expect("row path has a parent"))
        .expect("row directory created");
    fs::write(&file, b"tiny").expect("row file written");
    f.index.insert(&row).expect("the row applies");
    (f, file)
}

fn one_day_classes() -> HashMap<String, index::ClassDays> {
    let mut class_days = HashMap::new();
    class_days.insert(
        CAM.to_owned(),
        index::ClassDays {
            motion_days: 1,
            detection_days: 1,
            alert_days: 1,
        },
    );
    class_days
}

fn gated_wiring(
    root: PathBuf,
    class_days: HashMap<String, index::ClassDays>,
    now_ms: i64,
) -> index::ExpiryWiring {
    index::ExpiryWiring {
        root,
        class_days,
        enforce: true,
        clock: Box::new(move || now_ms),
        recording_cameras: 1,
        free_space: Box::new(|_| Ok(u64::MAX)),
    }
}

#[test]
fn the_pressure_reserve_sizes_from_captured_bytes() {
    let now_ms = 5_000_000_000i64;
    let (mut f, file) = expired_row_field("pressure-gated", now_ms);
    let class_days = one_day_classes();
    let budget_free = 4_000_000u64;
    let plain = corvette_media_bridge::pressure::run_pressure_pass(
        &f.block,
        &mut f.index,
        now_ms,
        &class_days,
        PressureBudget {
            recording_cameras: 1,
            free_bytes: budget_free,
        },
        true,
    )
    .expect("the ungated pass runs");
    assert_eq!(
        plain.deleted, 0,
        "the row-measured floor wants nothing here"
    );
    assert!(file.exists());
    let captured = CapturedBytes::default();
    captured.record(CAM, now_ms - HOUR, 1);
    captured.record(CAM, now_ms, 20_000_000);
    let mut camera_gatings = HashMap::new();
    camera_gatings.insert(CAM.to_owned(), gating());
    let gate = GatePass::new(
        f.staging.clone(),
        f.block.clone(),
        camera_gatings,
        u64::MAX,
        captured,
    );
    let gated = gate_pass::run_pressure_pass_gated(
        &mut f.index,
        now_ms,
        &gated_wiring(f.block.clone(), class_days, now_ms),
        &gate,
        budget_free,
    )
    .expect("the gated pass runs");
    assert_eq!(gated.deleted, 1, "the captured rate sizes the reserve");
    assert!(!file.exists());
    f.cleanup();
}

#[test]
fn captured_bytes_below_an_hour_fall_back_to_the_fallback_rate() {
    let now_ms = 5_000_000_000i64;
    let (mut f, file) = expired_row_field("pressure-fallback", now_ms);
    let class_days = one_day_classes();
    let captured = CapturedBytes::default();
    captured.record(CAM, now_ms, 20_000_000);
    assert!(captured.hour_bytes(CAM, now_ms).is_none());
    let mut camera_gatings = HashMap::new();
    camera_gatings.insert(CAM.to_owned(), gating());
    let gate = GatePass::new(
        f.staging.clone(),
        f.block.clone(),
        camera_gatings,
        u64::MAX,
        captured,
    );
    let gated = gate_pass::run_pressure_pass_gated(
        &mut f.index,
        now_ms,
        &gated_wiring(f.block.clone(), class_days, now_ms),
        &gate,
        1_000_000_000,
    )
    .expect("the gated pass runs");
    assert_eq!(
        gated.deleted, 1,
        "the fallback rate, not the young sample, sizes the reserve"
    );
    assert!(!file.exists());
    f.cleanup();
}

fn swaps(active: bool) -> String {
    if active {
        "Filename\tType\tSize\tUsed\tPriority\n/dev/sda3 partition 8G 0 1\n".to_owned()
    } else {
        "Filename\tType\tSize\tUsed\tPriority\n".to_owned()
    }
}

#[test]
fn swap_enabled_without_noswap_on_the_staging_mount_warns() {
    let staging = Path::new("/staging");
    let info = "36 35 0:30 / /staging rw shared:2 - tmpfs tmpfs rw,mode=755\n37 1 8:1 / / rw shared:1 - ext4 /dev/sda1 rw,relatime\n";
    let warning = gate_pass::swap_warning(staging, info, &swaps(true)).expect("warns");
    assert!(warning.contains("noswap"), "the fix is named: {warning}");
    let noswap = "36 35 0:30 / /staging rw shared:2 - tmpfs tmpfs rw,noswap,mode=755\n";
    assert!(gate_pass::swap_warning(staging, noswap, &swaps(true)).is_none());
    assert!(gate_pass::swap_warning(staging, info, &swaps(false)).is_none());
    let other = "37 1 8:1 / / rw shared:1 - ext4 /dev/sda1 rw,relatime\n";
    assert!(gate_pass::swap_warning(Path::new("/staging"), other, &swaps(true)).is_none());
    let nested = "36 35 0:30 / / rw shared:2 - tmpfs tmpfs rw\n";
    assert!(
        gate_pass::swap_warning(Path::new("/staging/front"), nested, &swaps(true)).is_some(),
        "the root mount is a mount too"
    );
    let specific = "36 35 0:30 / / rw shared:2 - tmpfs tmpfs rw\n38 36 0:31 / /staging rw shared:3 - tmpfs tmpfs rw,noswap\n";
    assert!(
        gate_pass::swap_warning(Path::new("/staging/front"), specific, &swaps(true)).is_none(),
        "the deepest matching mount answers"
    );
}

#[test]
fn the_maintenance_thread_runs_the_gating_tick() {
    let f = field("loop");
    let path = f.staged(1, START, END);
    let mut f = f;
    f.open_review(START + 10 * S, false);
    let Field {
        root,
        staging,
        block,
        index,
        coverage,
    } = f;
    let clock = Arc::new(AtomicI64::new(GRACE_END + S));
    let clock_reader = Arc::clone(&clock);
    let mut camera_gatings = HashMap::new();
    camera_gatings.insert(CAM.to_owned(), gating());
    let gate = GatePass::new(
        staging,
        block.clone(),
        camera_gatings,
        u64::MAX,
        CapturedBytes::default(),
    );
    let (rows, threads) = gate_pass::spawn_writer_with_gating(
        index,
        Index::open_secondary(&root.join("index.sqlite")).expect("the companion connection opens"),
        16,
        index::ExpiryWiring {
            root: block,
            class_days: HashMap::new(),
            enforce: true,
            clock: Box::new(move || clock_reader.load(Ordering::SeqCst)),
            recording_cameras: 1,
            free_space: Box::new(|_| Ok(u64::MAX)),
        },
        coverage,
        Some(gate),
        gate_pass::WriterDeath::new(|| {}),
    )
    .expect("the index threads start");
    rows.send(IndexWrite::CoverageAdvance {
        camera: CAM.to_owned(),
        through_ms: 0,
    })
    .expect("the writer thread takes the wake");
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !path.exists(),
        "the maintenance-thread tick moved the piece"
    );
    drop(rows);
    let finished = threads
        .writer
        .join()
        .expect("the writer thread ends cleanly");
    threads
        .maintenance
        .join()
        .expect("the maintenance thread ends cleanly");
    assert_eq!(finished.all_pieces().expect("rows read").len(), 1);
    fs::remove_dir_all(&root).ok();
}

const CHILD_ENV: &str = "CORVETTE_GATE_TICK_CHILD_RUN";
const STAGING_TEST: &str = "an_unreadable_staging_listing_is_logged_once_and_recovers";
const CLEAN_TEST: &str = "a_readable_staging_tree_logs_no_staging_lines";

fn child_stderr(test: &str) -> String {
    let output = std::process::Command::new(std::env::current_exe().expect("the test binary path"))
        .args(["--exact", test, "--nocapture"])
        .env_remove(CHILD_ENV)
        .env(CHILD_ENV, test)
        .output()
        .expect("the child test runs");
    String::from_utf8_lossy(&output.stderr).into_owned()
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
fn an_unreadable_staging_listing_is_logged_once_and_recovers() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == STAGING_TEST {
        let mut f = field("staging-flap-child");
        let path = f.staged(1, START, END);
        cover(&f.coverage, START - LEAD, SETTLED);
        let dir = f.staging.join(CAM);
        fs::set_permissions(&dir, Permissions::from_mode(0o0)).expect("staging dir sealed");
        let gate = f.gate(gating(), u64::MAX);
        let _ = gate.run(&mut f.index, &f.coverage, GRACE_END + S);
        let _ = gate.run(&mut f.index, &f.coverage, GRACE_END + S);
        let seqs = f.index.allocator();
        gate.startup_sweep(&mut f.index, &seqs);
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).expect("staging dir opened");
        let back = gate.run(&mut f.index, &f.coverage, GRACE_END + S);
        assert_eq!(back.dropped, 1, "the recovered listing moves the piece");
        assert!(!path.exists());
        f.cleanup();
        return;
    }
    let stderr = child_stderr(STAGING_TEST);
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        triples
            .iter()
            .filter(|(level, component, sentence)| *level == "WARN "
                && *component == "gate"
                && sentence.starts_with("front: gate-staging-unreadable"))
            .count(),
        2,
        "one unreadable line per streak and one for the startup\n{stderr}"
    );
    assert_eq!(
        triples
            .iter()
            .filter(|(level, component, sentence)| *level == "INFO "
                && *component == "gate"
                && sentence.starts_with("front: gate-staging-readable"))
            .count(),
        1,
        "the recovery is logged once\n{stderr}"
    );
    assert!(
        stderr.contains("when=startup"),
        "the startup line names its moment"
    );
}

#[test]
fn a_readable_staging_tree_logs_no_staging_lines() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == CLEAN_TEST {
        let mut f = field("clean-staging-child");
        let gate = f.gate(gating(), u64::MAX);
        let seqs = f.index.allocator();
        gate.startup_sweep(&mut f.index, &seqs);
        let path = f.staged(1, START, END);
        cover(&f.coverage, START - LEAD, SETTLED);
        assert_eq!(gate.run(&mut f.index, &f.coverage, END).dropped, 1);
        assert!(!path.exists());
        f.cleanup();
        return;
    }
    let stderr = child_stderr(CLEAN_TEST);
    assert_eq!(stderr.matches("gate-staging-").count(), 0);
}
