//! The bounded picture wait on the gate path: a decided staged piece waits while its picture run is pending and no longer past the grace deadline, the writer tick never waits on a run, cap moves never wait, and every piece that leaves staging on either mode carries its picture file made from the staged copy.

use bytes::Bytes;
use corvette_media_bridge::coverage::Coverage;
use corvette_media_bridge::fmp4::{Fragmenter, InitSegmentTracker};
use corvette_media_bridge::gate_pass::{CapturedBytes, GatePass};
use corvette_media_bridge::index::{ClassDays, Index, PieceRow, ReviewActivity};
use corvette_media_bridge::record_config::{
    Decode, Gating, RecordKeep, RecordMode, WhenDetectionDown,
};
use corvette_media_bridge::reviews::ReviewCutoffs;
use corvette_media_bridge::scrub_pictures::{
    self, CameraPictures, RunState, ScrubJob, ScrubSettings,
};
use corvette_media_bridge::utc::utc_parts;
use corvette_rtsp_client::depacketize::{Codec, Frame};
use std::collections::HashMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const S: i64 = 1_000;
const CAM: &str = "front";
const START: i64 = 1_000_000;
const END: i64 = START + 60 * S;
const LEAD: i64 = 5 * S;
const SETTLED: i64 = END + 95 * S;
const GRACE_END: i64 = SETTLED + 60 * S;
const P2START: i64 = START - 62 * S;
const P2END: i64 = START - 60 * S;
const PAIR_NOW: i64 = START + 60 * S;
const CLOCK_BASE: i64 = 1_795_478_400_000;
const SPAN_MS: i64 = 2_000;
const PICTURE_PRINTER: &str =
    "i=0; while [ $i -lt 10 ]; do printf '\\377\\330\\377\\331'; i=$((i+1)); done";

const CHILD_ENV: &str = "CORVETTE_GATE_WAIT_CHILD_RUN";
const TIMEOUT_TEST: &str = "the_deadline_flip_logs_scrub_picture_timeout_once";
const WAITING_TEST: &str = "a_waiting_piece_logs_no_timeout_line";
const STAGING_TEST: &str = "an_unreadable_staging_listing_is_logged_once_and_recovers";
const CLEAN_TEST: &str = "a_readable_staging_tree_logs_no_staging_lines";

const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01];
const PPS: &[u8] = &[0x68, 0xce, 0x0f, 0x2c, 0x80];
const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];
const NON_IDR: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];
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

struct Field {
    root: PathBuf,
    staging: PathBuf,
    block: PathBuf,
    index: Index,
    coverage: Coverage,
}

fn field(name: &str) -> Field {
    let root = std::env::temp_dir().join(format!("corvette-gpic-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let staging = root.join("staging");
    let block = root.join("block");
    fs::create_dir_all(&staging).expect("staging directory created");
    fs::create_dir_all(&block).expect("block directory created");
    let index =
        Index::open(&root.join("index.sqlite"), &[(CAM.to_owned(), 4u32)]).expect("index opens");
    Field {
        root,
        staging,
        block,
        index,
        coverage: Coverage::new(),
    }
}

impl Field {
    fn gate(&self, camera_gating: Gating, cap_bytes: u64) -> GatePass {
        let camera_gatings = HashMap::from([(CAM.to_owned(), camera_gating)]);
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
        self.stage(seq, start_ms, end_ms, &fixture_piece())
    }

    fn open_review(&mut self, activity_ts: i64) {
        let activity = ReviewActivity {
            camera: CAM.to_owned(),
            activity_ts,
            is_alert: false,
            cutoffs: ReviewCutoffs::DEFAULT,
        };
        self.index
            .apply_review_activity(&activity)
            .expect("the review row applies");
    }

    fn rows(&self) -> Vec<(String, u64, String, u64)> {
        let all = self.index.all_pieces().expect("rows read");
        let mut rows: Vec<(String, u64, String, u64)> = all
            .into_iter()
            .map(|row: PieceRow| (row.camera, row.seq, row.path, row.size_bytes))
            .collect();
        rows.sort();
        rows
    }

    fn cleanup(&self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn frame(nal: &[u8], timestamp: u32) -> Frame {
    let mut payload = Vec::with_capacity(nal.len() + 4);
    payload.extend_from_slice(&[0, 0, 0, 1]);
    payload.extend_from_slice(nal);
    Frame {
        codec: Codec::H264,
        timestamp,
        payload: Bytes::from(payload),
    }
}

/// A recorder-shaped piece of fake slices long enough for the picture plan: 50 samples of 3600 ticks, owing ten pictures at five a second.
fn fixture_piece() -> Vec<u8> {
    let mut tracker = InitSegmentTracker::default();
    let mut fragmenter = Fragmenter::default();
    let mut init: Option<Vec<u8>> = None;
    let mut fragments = Vec::new();
    let mut frames = vec![(SPS, 0u32), (PPS, 0)];
    frames.extend((0..50).map(|index| {
        let nal: &[u8] = if index % 5 == 0 { IDR } else { NON_IDR };
        (
            nal,
            u32::try_from(index).expect("a test piece fits u32") * 3_600,
        )
    }));
    for (nal, timestamp) in &frames {
        let seen = tracker.observe(&frame(nal, *timestamp));
        if init.is_none() {
            init = seen.map(|bytes| bytes.to_vec());
        }
        if let Some(fragment) = fragmenter.next(&frame(nal, *timestamp)) {
            fragments.extend_from_slice(&fragment.bytes);
        }
    }
    let mut piece = init.expect("the frames carried a complete init segment");
    piece.extend_from_slice(&fragments);
    piece
}

fn cover(coverage: &Coverage, from_ms: i64, to_ms: i64) {
    coverage.advance(CAM, from_ms);
    let mut through = from_ms;
    while through < to_ms {
        through = (through + 2_500).min(to_ms);
        coverage.advance(CAM, through);
    }
}

/// Stages two pieces whose decision windows share a tick: the later one the review keeps, the earlier one settled, covered and unmatched, ending clear of the review's start.
fn prepare_pair(f: &mut Field) {
    f.staged(1, START, END);
    f.staged(2, P2START, P2END);
    f.open_review(START);
    cover(&f.coverage, P2START - LEAD, P2END + 95 * S);
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<(String, Vec<u8>)> = walk_files(dir)
        .into_iter()
        .map(|path| {
            let name = path.strip_prefix(dir).expect("root").display().to_string();
            (name, fs::read(&path).expect("a listed file is readable"))
        })
        .collect();
    files.sort();
    files
}

fn count_scrub_files(dir: &Path) -> usize {
    walk_files(dir)
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "scrub"))
        .count()
}

fn block_path(block: &Path, camera: &str, start_ms: i64, seq: u64) -> PathBuf {
    let parts = utc_parts(start_ms);
    let date = format!("{:04}-{:02}-{:02}", parts.year, parts.month, parts.day);
    let stem = format!("{start_ms}-{seq}.mp4");
    let dir = block.join("recordings").join(camera).join(date);
    dir.join(format!("{:02}", parts.hour)).join(stem)
}

fn picture_job(
    block: &Path,
    seq: u64,
    start_ms: i64,
    end_ms: i64,
    staged: Option<PathBuf>,
) -> ScrubJob {
    ScrubJob {
        camera: CAM.to_owned(),
        seq,
        start_ms,
        end_ms,
        staged,
        block: block_path(block, CAM, start_ms, seq),
    }
}

fn stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let staged = dir.join(format!("{name}.staged"));
    fs::write(&staged, format!("#!/bin/sh\n{body}\n")).expect("stub written");
    fs::set_permissions(&staged, Permissions::from_mode(0o755)).expect("stub made executable");
    fs::rename(&staged, &path).expect("stub put in place");
    path
}

fn picture_settings(root: &Path, ffmpeg_program: PathBuf) -> ScrubSettings {
    let map = HashMap::from([(
        CAM.to_owned(),
        CameraPictures {
            pictures_per_second: 5,
            class_days: ClassDays {
                motion_days: 7,
                detection_days: 7,
                alert_days: 7,
            },
            decode: Decode::Cpu,
            render_node: "/dev/dri/renderD128".to_owned(),
        },
    )]);
    let mut settings = ScrubSettings::new(root.to_path_buf(), map);
    settings.nice_program = PathBuf::from("nice");
    settings.ffmpeg_program = ffmpeg_program;
    settings
}

fn wait_until(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready(), "the condition was reached inside its window");
}

#[test]
fn the_gate_answers_like_the_scrub_off_baseline_while_picture_runs_are_pending() {
    let mut base = field("baseline-pair");
    prepare_pair(&mut base);
    let baseline = base
        .gate(gating(), u64::MAX)
        .run(&mut base.index, &base.coverage, PAIR_NOW);
    assert_eq!(baseline.moved, 1, "the review-kept piece moves");
    assert_eq!(baseline.dropped, 1, "the proven unmatched piece drops");
    let (base_rows, base_tree) = (base.rows(), tree(&base.block));
    assert_eq!(base_tree.len(), 1, "one piece reached the block");
    base.cleanup();
    let mut held = field("pending-pair");
    prepare_pair(&mut held);
    let (sender, _receiver) = scrub_pictures::queue();
    for seq in [1, 2] {
        let (start_ms, end_ms) = if seq == 1 {
            (START, END)
        } else {
            (P2START, P2END)
        };
        let job = picture_job(&held.block, seq, start_ms, end_ms, None);
        assert!(sender.submit(job), "the queue accepts both pieces");
    }
    let gate = held
        .gate(gating(), u64::MAX)
        .with_scrub_ledger(sender.ledger().clone());
    let waiting = gate.run(&mut held.index, &held.coverage, PAIR_NOW);
    assert_eq!(waiting.waiting, 2, "both decided pieces wait on their runs");
    assert_eq!(waiting.moved + waiting.dropped, 0);
    assert!(tree(&held.block).is_empty(), "nothing moved while pending");
    assert_eq!(held.rows().len(), 0);
    let still_staged = fs::read_dir(held.staging.join(CAM))
        .expect("staging directory")
        .count();
    assert_eq!(
        still_staged, 2,
        "waiting pieces stay staged and count toward the cap"
    );
    sender.ledger().remove(CAM, 1);
    sender.ledger().remove(CAM, 2);
    let after = gate.run(&mut held.index, &held.coverage, PAIR_NOW);
    assert_eq!(after.moved, baseline.moved);
    assert_eq!(after.dropped, baseline.dropped);
    assert_eq!(after.waiting, 0);
    assert_eq!(held.rows(), base_rows, "the same piece rows land");
    assert_eq!(tree(&held.block), base_tree, "the same piece bytes land");
    held.cleanup();
}

#[test]
fn a_pending_picture_run_past_the_grace_is_marked_failed_and_the_piece_drops() {
    let mut f = field("deadline");
    let path = f.staged(1, START, END);
    cover(&f.coverage, START - LEAD, SETTLED);
    let (sender, _receiver) = scrub_pictures::queue();
    let job = picture_job(&f.block, 1, START, END, None);
    assert!(sender.submit(job));
    let ledger = sender.ledger().clone();
    let gate = f.gate(gating(), u64::MAX).with_scrub_ledger(ledger.clone());
    let waiting = gate.run(&mut f.index, &f.coverage, GRACE_END - S);
    assert_eq!(waiting.waiting, 1, "the pending run holds the piece");
    assert_eq!(ledger.state(CAM, 1), Some(RunState::Pending));
    assert!(path.is_file());
    let dropped = gate.run(&mut f.index, &f.coverage, GRACE_END + S);
    assert_eq!(dropped.dropped, 1, "a late run never holds the piece");
    assert!(!path.exists(), "the piece leaves staging at the deadline");
    assert_eq!(ledger.state(CAM, 1), Some(RunState::Failed));
    assert!(
        tree(&f.block).is_empty(),
        "a drop never writes to the block"
    );
    f.cleanup();
}

#[test]
fn the_gate_tick_returns_inside_its_tick_while_a_picture_run_is_pending() {
    let mut f = field("tick-time");
    let path = f.stage(1, CLOCK_BASE, CLOCK_BASE + SPAN_MS, &fixture_piece());
    cover(
        &f.coverage,
        CLOCK_BASE - LEAD,
        CLOCK_BASE + SPAN_MS + 95 * S,
    );
    let log = f.root.join("run.log");
    let hang = stub(
        &f.root,
        "hang.sh",
        &format!("printf 'run\\n' >> {}\nsleep 2", log.display()),
    );
    let settings = picture_settings(&f.block, hang);
    let (sender, receiver) = scrub_pictures::queue();
    let job = picture_job(
        &f.block,
        1,
        CLOCK_BASE,
        CLOCK_BASE + SPAN_MS,
        Some(path.clone()),
    );
    assert!(sender.submit(job));
    let ledger = sender.ledger().clone();
    let running = ledger.clone();
    let handle = std::thread::spawn(move || scrub_pictures::run(&receiver, &settings, &running));
    wait_until(|| fs::read_to_string(&log).is_ok_and(|text| text.contains("run")));
    let gate = f.gate(gating(), u64::MAX).with_scrub_ledger(ledger.clone());
    let started = Instant::now();
    let waiting = gate.run(&mut f.index, &f.coverage, CLOCK_BASE + SPAN_MS + 95 * S + S);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "the tick read one entry while a run was mid-flight: {elapsed:?}"
    );
    assert_eq!(waiting.waiting, 1);
    assert!(path.is_file(), "the piece waits while its run is pending");
    wait_until(|| ledger.state(CAM, 1).is_none());
    let dropped = gate.run(&mut f.index, &f.coverage, CLOCK_BASE + SPAN_MS + 95 * S + S);
    assert_eq!(dropped.dropped, 1, "the piece goes once the run has ended");
    assert!(!path.exists());
    drop(sender);
    handle.join().expect("the picture thread exits");
    f.cleanup();
}

#[test]
fn a_cap_move_during_a_pending_picture_run_moves_the_piece_with_its_row() {
    let mut f = field("cap-pending");
    let oldest = f.staged(1, START, END);
    let newer = f.staged(2, END + 60 * S, END + 120 * S);
    let (sender, _receiver) = scrub_pictures::queue();
    let job = picture_job(&f.block, 1, START, END, Some(oldest.clone()));
    assert!(sender.submit(job));
    let ledger = sender.ledger().clone();
    let one_piece = fs::metadata(&oldest).expect("staged metadata").len();
    let gate = f
        .gate(gating(), one_piece)
        .with_scrub_ledger(ledger.clone());
    let report = gate.run(&mut f.index, &f.coverage, START + S);
    assert_eq!(report.moved, 1, "the cap move never waits on a run");
    assert_eq!(report.dropped, 0);
    assert_eq!(ledger.state(CAM, 1), Some(RunState::Pending));
    assert!(!oldest.exists(), "the capped piece left staging");
    assert!(newer.is_file(), "the newer piece stays staged");
    assert_eq!(f.rows().len(), 1);
    let landed = f.rows()[0].2.clone();
    assert_eq!(
        fs::read(f.block.join(&landed)).expect("the moved piece is on disk"),
        fixture_piece(),
        "the capped piece moved with its own bytes"
    );
    f.cleanup();
}

#[test]
fn the_enforce_off_window_moves_every_piece_with_its_picture_from_the_staged_copy() {
    let mut f = field("enforce-off");
    let later = CLOCK_BASE + 24 * 3_600 * S;
    let tick_now = later + 30 * S;
    let first_start = later - 72 * S;
    let first = f.stage(1, first_start, later - 70 * S, &fixture_piece());
    let second = f.stage(2, later, later + SPAN_MS, &fixture_piece());
    f.open_review(later);
    cover(&f.coverage, first_start - LEAD, later + 25 * S);
    let inputs = f.root.join("inputs.log");
    let child = stub(
        &f.root,
        "picture.sh",
        &format!(
            "in=\"\"; prev=\"\"; for a in \"$@\"; do if [ \"$prev\" = \"-i\" ]; then in=\"$a\"; fi; prev=\"$a\"; done\nprintf '%s\\n' \"$in\" >> {}\n{PICTURE_PRINTER}",
            inputs.display()
        ),
    );
    let settings = picture_settings(&f.block, child);
    let (sender, receiver) = scrub_pictures::queue();
    for (seq, start_ms, end_ms, path) in [
        (1u64, first_start, later - 70 * S, &first),
        (2, later, later + SPAN_MS, &second),
    ] {
        let job = picture_job(&f.block, seq, start_ms, end_ms, Some(path.clone()));
        assert!(sender.submit(job));
    }
    let ledger = sender.ledger().clone();
    let loose = Gating {
        gate_enforce: false,
        ..gating()
    };
    let gate = f.gate(loose, u64::MAX).with_scrub_ledger(ledger.clone());
    let waiting = gate.run(&mut f.index, &f.coverage, tick_now);
    assert_eq!(waiting.waiting, 2, "both pieces wait on their queued runs");
    assert_eq!(waiting.moved, 0);
    let running = ledger.clone();
    let handle = std::thread::spawn(move || scrub_pictures::run(&receiver, &settings, &running));
    wait_until(|| ledger.is_empty() && count_scrub_files(&f.block) == 2);
    let moved = gate.run(&mut f.index, &f.coverage, tick_now);
    assert_eq!(moved.moved, 2, "enforcement off drops nothing");
    assert_eq!(moved.dropped, 0);
    assert_eq!(moved.would_drop, 1);
    assert_eq!(f.rows().len(), 2);
    let fixture = fixture_piece();
    for (_, _, path, _) in f.rows() {
        assert_eq!(
            fs::read(f.block.join(&path)).expect("the moved piece is on disk"),
            fixture,
            "the moved piece carries its bytes"
        );
    }
    let read_inputs = fs::read_to_string(&inputs).expect("inputs logged");
    for staged in [&first, &second] {
        assert!(
            read_inputs.contains(&staged.display().to_string()),
            "the picture ran from the staged copy {staged:?}"
        );
    }
    assert!(
        !read_inputs.contains("recordings"),
        "no picture read the block copy"
    );
    drop(sender);
    handle.join().expect("the picture thread exits");
    f.cleanup();
}

#[test]
fn a_dropped_piece_leaves_exactly_one_picture_file() {
    let mut f = field("dropped-picture");
    let settled = CLOCK_BASE + SPAN_MS + 95 * S;
    let staged = f.stage(1, CLOCK_BASE, CLOCK_BASE + SPAN_MS, &fixture_piece());
    cover(&f.coverage, CLOCK_BASE - LEAD, settled);
    let child = stub(&f.root, "printer.sh", PICTURE_PRINTER);
    let settings = picture_settings(&f.block, child);
    let (sender, receiver) = scrub_pictures::queue();
    let job = picture_job(
        &f.block,
        1,
        CLOCK_BASE,
        CLOCK_BASE + SPAN_MS,
        Some(staged.clone()),
    );
    assert!(sender.submit(job));
    let ledger = sender.ledger().clone();
    let running = ledger.clone();
    let handle = std::thread::spawn(move || scrub_pictures::run(&receiver, &settings, &running));
    wait_until(|| ledger.is_empty());
    let gate = f.gate(gating(), u64::MAX).with_scrub_ledger(ledger);
    let report = gate.run(&mut f.index, &f.coverage, settled + S);
    assert_eq!(report.dropped, 1);
    assert!(!staged.exists());
    assert_eq!(count_scrub_files(&f.block), 1, "one picture file per drop");
    assert_eq!(f.rows().len(), 0, "a drop never writes a row");
    assert!(
        tree(&f.block.join("recordings")).is_empty(),
        "a drop leaves no block file outside the pictures"
    );
    drop(sender);
    handle.join().expect("the picture thread exits");
    f.cleanup();
}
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

fn deadline_field(name: &str) -> (Field, scrub_pictures::ScrubSender) {
    let f = field(name);
    f.staged(1, START, END);
    cover(&f.coverage, START - LEAD, SETTLED);
    let (sender, _receiver) = scrub_pictures::queue();
    assert!(sender.submit(picture_job(&f.block, 1, START, END, None)));
    (f, sender)
}

#[test]
fn the_deadline_flip_logs_scrub_picture_timeout_once() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == TIMEOUT_TEST {
        let (mut f, sender) = deadline_field(TIMEOUT_TEST);
        let ledger = sender.ledger().clone();
        let gate = f.gate(gating(), u64::MAX).with_scrub_ledger(ledger);
        assert_eq!(gate.run(&mut f.index, &f.coverage, GRACE_END).dropped, 1);
        let later = gate.run(&mut f.index, &f.coverage, GRACE_END + S);
        assert_eq!(later.dropped, 0, "the piece does not drop twice");
        f.cleanup();
        return;
    }
    let stderr = child_stderr(TIMEOUT_TEST);
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the count below would be vacuous"
    );
    assert_eq!(
        triples
            .iter()
            .filter(|(level, component, sentence)| *level == "WARN "
                && *component == "scrub"
                && sentence.starts_with("front: scrub-picture-timeout"))
            .count(),
        1,
        "one timeout line for the expired piece\n{stderr}"
    );
}

#[test]
fn a_waiting_piece_logs_no_timeout_line() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == WAITING_TEST {
        let (mut f, sender) = deadline_field(WAITING_TEST);
        let ledger = sender.ledger().clone();
        let gate = f.gate(gating(), u64::MAX).with_scrub_ledger(ledger);
        let tick = gate.run(&mut f.index, &f.coverage, GRACE_END - S);
        assert_eq!(tick.waiting, 1);
        f.cleanup();
        return;
    }
    let stderr = child_stderr(WAITING_TEST);
    assert_eq!(
        grammar_triples(&stderr)
            .iter()
            .filter(|(level, component, sentence)| *level == "WARN "
                && *component == "scrub"
                && sentence.starts_with("front: scrub-picture-timeout"))
            .count(),
        0,
        "a waiting piece logs no timeout line\n{stderr}"
    );
}

#[test]
fn the_deadline_instant_itself_flips_the_entry_and_releases_the_piece() {
    let mut f = field("deadline-exact");
    f.staged(1, START, END);
    cover(&f.coverage, START - LEAD, SETTLED);
    let (sender, _receiver) = scrub_pictures::queue();
    assert!(sender.submit(picture_job(&f.block, 1, START, END, None)));
    let ledger = sender.ledger().clone();
    let gate = f.gate(gating(), u64::MAX).with_scrub_ledger(ledger.clone());
    let just_before = gate.run(&mut f.index, &f.coverage, GRACE_END - 1);
    assert_eq!(just_before.waiting, 1, "one ms short still waits");
    let at_instant = gate.run(&mut f.index, &f.coverage, GRACE_END);
    assert_eq!(at_instant.dropped, 1, "released at the instant");
    assert_eq!(ledger.state(CAM, 1), Some(RunState::Failed), "flips");
    f.cleanup();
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
        assert_eq!(gate.run(&mut f.index, &f.coverage, PAIR_NOW).dropped, 1);
        assert!(!path.exists());
        f.cleanup();
        return;
    }
    let stderr = child_stderr(CLEAN_TEST);
    assert_eq!(stderr.matches("gate-staging-").count(), 0);
}
