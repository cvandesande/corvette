//! What the picture thread owes: one `ffmpeg` child at a time bounded by its own
//! timeout, the oldest job first, a ledger saying what each run is doing, and a
//! picture file that appears whole at its hour path or not at all. Also owed here: the
//! age expiry of picture hours and the backfill of missing pictures.

use bytes::Bytes;
use corvette_api::scrub;
use corvette_media_bridge::expiry;
use corvette_media_bridge::fmp4::{Fragmenter, InitSegmentTracker};
use corvette_media_bridge::index::{ClassDays, Index, IndexWrite, PieceRow};
use corvette_media_bridge::piece_walk::{self, PieceSamples};
use corvette_media_bridge::pressure::{self, PressureBudget};
use corvette_media_bridge::record_config::Decode;
use corvette_media_bridge::recorder::{PieceRecorder, RecorderSettings};
use corvette_media_bridge::recovery;
use corvette_media_bridge::scrub_pictures::{
    self, CameraPictures, PictureHour, QUEUE_CAPACITY, RunState, ScrubJob, ScrubLedger,
    ScrubSettings, ScrubStore,
};
use corvette_media_bridge::utc::utc_parts;
use corvette_rtsp_client::depacketize::{Codec, Frame};
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

const SPS: &[u8] = &[
    0x67, 0x42, 0xc0, 0x1f, 0xdc, 0x42, 0x6c, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00,
    0x40, 0x00, 0x00, 0x0f, 0x03, 0xc6, 0x0c, 0xe0,
];
const PPS: &[u8] = &[0x68, 0xce, 0x0f, 0x2c, 0x80];
const IDR: &[u8] = &[
    0x65, 0x88, 0x84, 0x04, 0xbc, 0x46, 0x28, 0x00, 0x0c, 0xc4, 0xc7, 0x00, 0x01, 0x7d, 0x68, 0xe0,
    0x00, 0x22, 0x43, 0x27, 0x27, 0x27, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x80,
];
const NON_IDR: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];

const CLOCK_BASE: i64 = 1_795_478_400_000;
const SAMPLE_STEP: u32 = 3_600;
const SAMPLE_COUNT: usize = 50;
/// The fixture spans 50 samples of 3600 ticks at 90 kHz, two seconds; at five pictures a
/// second the piece owes ten.
const EXPECTED_PICTURES: usize = 10;
const CHILD_ENV: &str = "CORVETTE_SCRUB_CHILD_RUN";
const STREAK_TOKEN: &str = "streak-child";
const STREAK_TEST: &str = "a_failure_streak_logs_once_and_a_new_streak_logs_again";
const TREE_TEST: &str = "a_symlinked_camera_and_hour_are_logged_once_across_the_passes";
const TREE_CLEAN_TEST: &str = "a_clean_picture_tree_logs_no_tree_shape_line";
const SKIP_TEST: &str = "a_backfill_row_without_its_piece_is_logged_once";
const SKIP_CLEAN_TEST: &str = "backfill_rows_with_their_pieces_log_no_skip_line";

fn logged_stderr(test: &str) -> String {
    let output = Command::new(std::env::current_exe().expect("the test binary path"))
        .arg("--exact")
        .arg(test)
        .arg("--nocapture")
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

fn count_prefix(
    triples: &[(&str, &str, &str)],
    level: &str,
    component: &str,
    prefix: &str,
) -> usize {
    triples
        .iter()
        .filter(|(line_level, line_component, sentence)| {
            (level.is_empty() || *line_level == level)
                && *line_component == component
                && sentence.starts_with(prefix)
        })
        .count()
}

fn count_word(triples: &[(&str, &str, &str)], component: &str, word: &str) -> usize {
    triples
        .iter()
        .filter(|(_, line_component, sentence)| {
            *line_component == component && sentence.contains(word)
        })
        .count()
}
const WAIT: Duration = Duration::from_secs(15);
const PICTURE_PRINTER: &str =
    "i=0; while [ $i -lt 10 ]; do printf '\\377\\330\\377\\331'; i=$((i+1)); done";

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

/// Assembles init segment plus one fragment per sample from per-NAL frames, which is the
/// shape `PieceRecorder` writes: the `trun` carries every sample's own duration.
fn assemble(frames: &[(&[u8], u32)]) -> Vec<u8> {
    let mut tracker = InitSegmentTracker::default();
    let mut fragmenter = Fragmenter::default();
    let mut init: Option<Vec<u8>> = None;
    let mut fragments = Vec::new();
    for (nal, timestamp) in frames {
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

/// A recorder-shaped piece of fake slices: enough for the sample table, not for decoding.
fn fixture_piece() -> Vec<u8> {
    let mut frames: Vec<(&[u8], u32)> = vec![(SPS, 0), (PPS, 0)];
    for index in 0..SAMPLE_COUNT {
        let nal: &[u8] = if index % 5 == 0 { IDR } else { NON_IDR };
        let timestamp = u32::try_from(index).expect("a test piece fits u32") * SAMPLE_STEP;
        frames.push((nal, timestamp));
    }
    assemble(&frames)
}

/// The same shape from a real encoded stream, so `ffmpeg` can actually decode it.
fn real_video_piece() -> Vec<u8> {
    real_video_piece_with(SAMPLE_COUNT, SAMPLE_STEP)
}

/// A piece of real encoded slices put on a grid of `step` ticks each.
fn real_video_piece_with(wanted_slices: usize, step: u32) -> Vec<u8> {
    let dir = temp_dir(&format!("real-video-{wanted_slices}-{step}"));
    fs::create_dir_all(&dir).expect("temp dir created");
    let stream = dir.join("video.h264");
    let made = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25",
            "-frames:v",
        ])
        .arg(wanted_slices.to_string())
        .args([
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "5",
            "-f",
            "h264",
        ])
        .arg(&stream)
        .status()
        .expect("ffmpeg runs");
    assert!(made.success(), "the real video fixture encoded");
    let bytes = fs::read(&stream).expect("the encoded stream is readable");
    let _ = fs::remove_dir_all(&dir);
    let mut frames: Vec<(&[u8], u32)> = Vec::new();
    let mut timestamp = 0u32;
    let mut slices = 0usize;
    for nal in nals(&bytes) {
        let kind = nal.first().copied().unwrap_or_default() & 0x1f;
        frames.push((nal, timestamp));
        if kind == 5 || kind == 1 {
            slices += 1;
            timestamp = timestamp.saturating_add(step);
        }
    }
    assert_eq!(
        slices, wanted_slices,
        "the encoded stream held {wanted_slices} slices"
    );
    assemble(&frames)
}

/// Every NAL body in an Annex-B stream, in order, with its start code and any
/// trailing zero padding removed. Emulation prevention keeps the pattern out of
/// a NAL's own bytes, so a `00 00 01` match always names a boundary.
fn nals(bytes: &[u8]) -> Vec<&[u8]> {
    let mut codes: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while at + 3 <= bytes.len() {
        if bytes[at] == 0 && bytes[at + 1] == 0 && bytes[at + 2] == 1 {
            let mut code_start = at;
            while code_start > 0 && bytes[code_start - 1] == 0 {
                code_start -= 1;
            }
            codes.push((code_start, at + 3));
            at += 3;
        } else {
            at += 1;
        }
    }
    let mut bodies = Vec::with_capacity(codes.len());
    for (index, (_, body_start)) in codes.iter().enumerate() {
        let end = codes.get(index + 1).map_or(bytes.len(), |(next, _)| *next);
        let mut body = bytes.get(*body_start..end).unwrap_or(&[]);
        while body.last() == Some(&0) {
            body = &body[..body.len() - 1];
        }
        bodies.push(body);
    }
    bodies
}

/// One ISO box with a fixed-size body, for pieces assembled by hand.
fn box_of(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = u32::try_from(body.len() + 8)
        .expect("a hand-built test box fits u32")
        .to_be_bytes()
        .to_vec();
    out.extend_from_slice(&kind);
    out.extend_from_slice(body);
    out
}

/// A piece whose `mdhd` declares timescale 1 and whose second fragment starts at 2^61 ticks,
/// so the times imply a picture count of about 2^61 — four samples cannot owe that many.
fn absurd_timescale_piece() -> Vec<u8> {
    let mdhd = box_of(
        *b"mdhd",
        &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0],
    );
    let fragment = |base: u64| {
        let head = [0x01, 0, 0, 0];
        let mut traf = box_of(*b"tfdt", &[&head[..], &base.to_be_bytes()[..]].concat());
        // trun: per-sample-duration flag, then two samples of one tick each.
        traf.extend_from_slice(&box_of(
            *b"trun",
            &[0, 0, 1, 0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 1],
        ));
        box_of(*b"moof", &box_of(*b"traf", &traf))
    };
    [
        box_of(*b"ftyp", &[0, 0, 0, 0]),
        box_of(*b"moov", &box_of(*b"trak", &box_of(*b"mdia", &mdhd))),
        fragment(0),
        box_of(*b"mdat", &[0]),
        fragment(1 << 61),
        box_of(*b"mdat", &[0]),
    ]
    .concat()
}

/// Millis for a piece-length slot after the clock base.
fn slot_ms(slot: u64) -> i64 {
    i64::try_from(slot).expect("a test slot fits i64")
}

fn temp_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("corvette-scrub-{tag}-{}", std::process::id()))
}

struct Rig {
    root: PathBuf,
    settings: ScrubSettings,
    ledger: ScrubLedger,
    sender: Option<scrub_pictures::ScrubSender>,
    receiver: Option<Receiver<ScrubJob>>,
    log: PathBuf,
    argv: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Rig {
    fn new(test: &str) -> Self {
        Self::built(test, &[("front", 5, Decode::Cpu)])
    }

    fn built(test: &str, cameras: &[(&str, u32, Decode)]) -> Self {
        let root = temp_dir(test);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root created");
        let map: std::collections::HashMap<String, CameraPictures> = cameras
            .iter()
            .map(|(name, rate, decode)| {
                (
                    (*name).to_owned(),
                    CameraPictures {
                        pictures_per_second: *rate,
                        class_days: uniform_days(7),
                        decode: *decode,
                        render_node: "/dev/dri/renderD128".to_owned(),
                    },
                )
            })
            .collect();
        let mut settings = ScrubSettings::new(root.clone(), map);
        settings.nice_program = PathBuf::from("nice");
        let (sender, receiver) = scrub_pictures::queue();
        let ledger = sender.ledger().clone();
        Self {
            log: root.join("child.log"),
            argv: root.join("child.argv"),
            root,
            settings,
            ledger,
            sender: Some(sender),
            receiver: Some(receiver),
        }
    }

    fn submit(&self, job: ScrubJob) -> bool {
        self.sender.as_ref().expect("the queue is open").submit(job)
    }

    fn close_queue(&mut self) {
        let _ = self.sender.take();
    }

    fn drain(&mut self) {
        let receiver = self.receiver.take().expect("the receiver runs once");
        scrub_pictures::run(&receiver, &self.settings, &self.ledger);
    }

    fn spawn_thread(&mut self) -> std::thread::JoinHandle<()> {
        let receiver = self.receiver.take().expect("the receiver runs once");
        let settings = self.settings.clone();
        let ledger = self.ledger.clone();
        std::thread::spawn(move || scrub_pictures::run(&receiver, &settings, &ledger))
    }

    /// Writes the stub under a scratch name and renames it into place: a file that was
    /// just truncated can still answer `exec` with ETXTBSY.
    fn stub(&self, name: &str, body: &str) -> PathBuf {
        let path = self.root.join(name);
        let staged = self.root.join(format!("{name}.staged"));
        fs::write(&staged, format!("#!/bin/sh\n{body}\n")).expect("stub written");
        fs::set_permissions(&staged, Permissions::from_mode(0o755)).expect("stub made executable");
        fs::rename(&staged, &path).expect("stub put in place");
        path
    }

    /// A stub answering the fixture's picture count, logging its argv and its start.
    fn picture_stub(&self, name: &str) -> PathBuf {
        self.stub(
            name,
            &format!(
                "printf '%s\\n' \"$*\" >> {argv}\nprintf 'run\\n' >> {log}\n{print}",
                argv = self.argv.display(),
                log = self.log.display(),
                print = PICTURE_PRINTER,
            ),
        )
    }

    /// A stub that fails for any input path holding `bad` and answers the fixture count otherwise.
    fn conditional_stub(&self, name: &str, on_bad: &str) -> PathBuf {
        self.stub(
            name,
            &format!(
                "printf '%s\\n' \"$*\" >> {argv}\ncase \"$*\" in *bad*) {bad} ;; esac\n{print}",
                argv = self.argv.display(),
                bad = on_bad,
                print = PICTURE_PRINTER,
            ),
        )
    }

    /// The `slot`-th piece-length slot after the clock base, as a job for `seq`.
    fn slot_job(&self, camera: &str, seq: u64, slot: u64) -> ScrubJob {
        let slot_ms = i64::try_from(slot).expect("a test slot fits i64");
        self.job_at(camera, seq, CLOCK_BASE + slot_ms * 2_000)
    }

    fn block_path(&self, camera: &str, start_ms: i64, end_ms: i64) -> PathBuf {
        let parts = utc_parts(start_ms);
        self.root
            .join("recordings")
            .join(camera)
            .join(format!(
                "{:04}-{:02}-{:02}",
                parts.year, parts.month, parts.day
            ))
            .join(format!("{:02}", parts.hour))
            .join(format!("{start_ms}-{end_ms}.mp4"))
    }

    fn final_path(&self, camera: &str, start_ms: i64, end_ms: i64) -> PathBuf {
        let parts = utc_parts(start_ms);
        self.root
            .join("scrub")
            .join(camera)
            .join(format!(
                "{:04}-{:02}-{:02}",
                parts.year, parts.month, parts.day
            ))
            .join(format!("{:02}", parts.hour))
            .join(format!("{start_ms}-{end_ms}.scrub"))
    }

    /// A job on the fixture piece at `start_ms`, written where the block copy belongs.
    fn job_at(&self, camera: &str, seq: u64, start_ms: i64) -> ScrubJob {
        self.job_with(camera, seq, start_ms, &fixture_piece())
    }

    fn job_with(&self, camera: &str, seq: u64, start_ms: i64, piece: &[u8]) -> ScrubJob {
        let end_ms = start_ms + 2_000;
        let block = self.write_block(camera, start_ms, end_ms, piece);
        ScrubJob {
            camera: camera.to_owned(),
            seq,
            start_ms,
            end_ms,
            staged: None,
            block,
        }
    }

    /// Writes the piece bytes where the block copy of `{start_ms}-{end_ms}` belongs.
    fn write_block(&self, camera: &str, start_ms: i64, end_ms: i64, piece: &[u8]) -> PathBuf {
        let block = self.block_path(camera, start_ms, end_ms);
        fs::create_dir_all(block.parent().expect("a piece path names a directory"))
            .expect("the hour dir was created");
        fs::write(&block, piece).expect("the piece was written");
        block
    }

    /// A job whose block copy sits under a path holding `bad`, for a stub that only fails there.
    fn bad_job(&self, camera: &str, seq: u64, start_ms: i64) -> ScrubJob {
        let end_ms = start_ms + 2_000;
        let block = self.root.join("bad").join(format!("{seq}.mp4"));
        fs::create_dir_all(block.parent().expect("a bad path names a directory"))
            .expect("the bad dir was created");
        fs::write(&block, fixture_piece()).expect("the piece was written");
        ScrubJob {
            camera: camera.to_owned(),
            seq,
            start_ms,
            end_ms,
            staged: None,
            block,
        }
    }

    fn log_lines(&self) -> Vec<String> {
        read_lines(&self.log)
    }

    fn argv_lines(&self) -> Vec<String> {
        read_lines(&self.argv)
    }
}

fn read_lines(path: &Path) -> Vec<String> {
    match fs::read_to_string(path) {
        Ok(text) => text.lines().map(str::to_owned).collect(),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(source) => panic!("{} is unreadable: {source}", path.display()),
    }
}

fn wait_until(label: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn parsed_count(path: &Path) -> usize {
    let body = fs::read(path).expect("the picture file is readable");
    scrub::parse(&body)
        .expect("the picture file parses")
        .pictures()
        .len()
}

fn part_dir(root: &Path) -> PathBuf {
    root.join("scrub").join(".part")
}

fn dir_is_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(entries) => entries.count() == 0,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => true,
        Err(source) => panic!("{} is unreadable: {source}", path.display()),
    }
}

fn ffmpeg_present() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

#[test]
fn the_shipped_settings_name_the_default_programs_and_child_bound() {
    let settings = ScrubSettings::new(
        PathBuf::from("/srv/blocks"),
        std::collections::HashMap::new(),
    );
    assert_eq!(settings.ffmpeg_program, PathBuf::from("ffmpeg"));
    assert_eq!(settings.nice_program, PathBuf::from("/usr/bin/nice"));
    assert_eq!(settings.child_timeout, Duration::from_secs(20));
    assert_eq!(QUEUE_CAPACITY, 256);
}

#[test]
fn one_picture_child_runs_at_a_time_across_a_burst() {
    let mut rig = Rig::new("one-child");
    rig.settings.ffmpeg_program = rig.stub(
        "overlap-stub",
        &format!(
            "printf 'start\\n' >> {log}\nsleep 0.01\nprintf 'end\\n' >> {log}\n",
            log = rig.log.display()
        ),
    );
    for seq in 1..=50 {
        assert!(rig.submit(rig.slot_job("front", seq, seq)));
    }
    let thread = rig.spawn_thread();
    wait_until("every queued run finished", || rig.ledger.is_empty());
    rig.close_queue();
    thread.join().expect("the picture thread ended cleanly");
    let mut live = 0i32;
    let mut starts = 0i32;
    for line in rig.log_lines() {
        match line.as_str() {
            "start" => {
                live += 1;
                starts += 1;
                assert!(live <= 1, "two picture children ran at once");
            }
            "end" => live -= 1,
            other => panic!("unexpected child log line {other}"),
        }
    }
    assert_eq!(starts, 50, "every queued piece ran exactly once");
    assert_eq!(live, 0, "every child logged its own end");
}

#[test]
fn the_queue_runs_the_oldest_job_first() {
    let mut rig = Rig::new("oldest-first");
    rig.settings.ffmpeg_program = rig.picture_stub("order-stub");
    let jobs: Vec<ScrubJob> = (1..=3).map(|seq| rig.slot_job("front", seq, seq)).collect();
    let wanted: Vec<String> = jobs
        .iter()
        .map(|job| job.block.display().to_string())
        .collect();
    for job in jobs {
        assert!(rig.submit(job));
    }
    rig.close_queue();
    rig.drain();
    let seen: Vec<String> = rig
        .argv_lines()
        .iter()
        .map(|line| {
            line.split_whitespace()
                .skip_while(|word| *word != "-i")
                .nth(1)
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        seen, wanted,
        "the pieces ran in the order they were offered"
    );
}

#[test]
fn a_queue_at_its_bound_refuses_the_newest_offer() {
    let mut rig = Rig::new("queue-bound");
    rig.settings.ffmpeg_program = rig.stub(
        "count-stub",
        &format!("printf 'run\\n' >> {log}\n", log = rig.log.display()),
    );
    let shared = rig.block_path("front", CLOCK_BASE, CLOCK_BASE + 2_000);
    fs::create_dir_all(shared.parent().expect("a piece path names a directory")).expect("hour dir");
    fs::write(&shared, fixture_piece()).expect("the piece was written");
    let mut accepted = 0usize;
    for seq in 1..=u64::try_from(QUEUE_CAPACITY).expect("capacity fits u64") + 1 {
        let job = ScrubJob {
            camera: "front".to_owned(),
            seq,
            start_ms: CLOCK_BASE,
            end_ms: CLOCK_BASE + 2_000,
            staged: None,
            block: shared.clone(),
        };
        if rig.submit(job) {
            accepted += 1;
        }
    }
    assert_eq!(
        accepted, QUEUE_CAPACITY,
        "one offer past the bound was refused"
    );
    assert_eq!(
        rig.ledger.len(),
        QUEUE_CAPACITY,
        "only kept offers are pending"
    );
    rig.close_queue();
    rig.drain();
    assert_eq!(rig.log_lines().len(), QUEUE_CAPACITY, "every kept job ran");
    assert!(
        rig.ledger.is_empty(),
        "the ledger emptied as the runs ended"
    );
}

#[test]
fn a_failure_streak_logs_once_and_a_new_streak_logs_again() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == STREAK_TOKEN {
        let mut rig = Rig::new("streak-child");
        rig.settings.ffmpeg_program =
            rig.conditional_stub("streak-stub", "printf 'broken\\n' >&2; exit 3");
        for seq in 1..=3 {
            assert!(rig.submit(rig.bad_job("front", seq, CLOCK_BASE + slot_ms(seq) * 4_000)));
        }
        let good = rig.job_at("front", 4, CLOCK_BASE + 16_000);
        let good_path = rig.final_path("front", good.start_ms, good.end_ms);
        assert!(rig.submit(good));
        for seq in 5..=6 {
            assert!(rig.submit(rig.bad_job("front", seq, CLOCK_BASE + slot_ms(seq) * 4_000)));
        }
        rig.close_queue();
        rig.drain();
        assert!(
            good_path.exists(),
            "the run between the streaks published its file"
        );
        assert!(rig.ledger.is_empty(), "every run left the ledger");
        return;
    }
    let output = Command::new(std::env::current_exe().expect("the test binary path"))
        .arg("--exact")
        .arg(STREAK_TEST)
        .arg("--nocapture")
        .env_remove(CHILD_ENV)
        .env(CHILD_ENV, STREAK_TOKEN)
        .output()
        .expect("the child test runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "the child run failed:\n{stderr}");
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        count_prefix(&triples, "WARN ", "scrub", "front: scrub-failed"),
        2,
        "one line per failure streak, not per failure\n{stderr}"
    );
}

#[test]
fn the_ledger_holds_a_pending_entry_until_the_run_ends() {
    let mut rig = Rig::new("ledger-lifecycle");
    let gate = rig.root.join("release");
    let started = rig.root.join("started");
    rig.settings.ffmpeg_program = rig.stub(
        "blocking-stub",
        &format!(
            "printf x > {started}\nwhile [ ! -f {gate} ]; do sleep 0.05; done\n",
            started = started.display(),
            gate = gate.display()
        ),
    );
    let job = rig.job_at("front", 1, CLOCK_BASE);
    let final_path = rig.final_path("front", job.start_ms, job.end_ms);
    assert!(rig.submit(job));
    assert_eq!(
        rig.ledger.state("front", 1),
        Some(RunState::Pending),
        "the offer entered the ledger as pending"
    );
    let thread = rig.spawn_thread();
    wait_until("the child started", || started.exists());
    assert_eq!(
        rig.ledger.state("front", 1),
        Some(RunState::Pending),
        "the entry stays pending while the child runs"
    );
    fs::write(&gate, "").expect("the release was written");
    wait_until("the run ended", || rig.ledger.is_empty());
    assert_eq!(
        rig.ledger.state("front", 1),
        None,
        "the run removed its own entry"
    );
    assert!(
        !final_path.exists(),
        "a child with no pictures made no file"
    );
    rig.close_queue();
    thread.join().expect("the picture thread ended cleanly");
}

#[test]
fn a_marked_failed_job_is_skipped_and_its_entry_removed() {
    let mut rig = Rig::new("marked-failed");
    rig.settings.ffmpeg_program = rig.picture_stub("skip-stub");
    let first = rig.job_at("front", 1, CLOCK_BASE);
    let second = rig.job_at("front", 2, CLOCK_BASE + 2_000);
    let second_path = rig.final_path("front", second.start_ms, second.end_ms);
    assert!(rig.submit(first));
    assert!(rig.submit(second));
    assert!(
        rig.ledger.mark_failed("front", 2),
        "a pending run can be marked failed"
    );
    assert!(
        !rig.ledger.mark_failed("front", 2),
        "a marked run is marked once"
    );
    rig.close_queue();
    rig.drain();
    assert_eq!(rig.log_lines().len(), 1, "only the unmarked job ran");
    assert!(!second_path.exists(), "the marked job made no picture file");
    assert!(
        rig.ledger.is_empty(),
        "the skipped job's entry was removed too"
    );
}

#[test]
fn the_staged_copy_is_read_when_it_opens() {
    let mut rig = Rig::new("staged-wins");
    rig.settings.ffmpeg_program = rig.picture_stub("input-stub");
    let mut job = rig.job_at("front", 1, CLOCK_BASE);
    let staged = rig.root.join("staged-front.mp4");
    fs::write(&staged, fixture_piece()).expect("the staged piece was written");
    job.staged = Some(staged.clone());
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    let argv = rig.argv_lines().join(" ");
    assert!(
        argv.contains(&staged.display().to_string()),
        "the staged copy was the one opened: {argv}"
    );
    assert_eq!(
        parsed_count(&rig.final_path("front", CLOCK_BASE, CLOCK_BASE + 2_000)),
        EXPECTED_PICTURES
    );
}

#[test]
fn the_block_copy_is_read_when_the_staged_copy_is_gone() {
    let mut rig = Rig::new("block-fallback");
    rig.settings.ffmpeg_program = rig.picture_stub("input-stub");
    let mut job = rig.job_at("front", 1, CLOCK_BASE);
    let block = job.block.display().to_string();
    job.staged = Some(rig.root.join("never-written.mp4"));
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    assert!(
        rig.argv_lines().join(" ").contains(&block),
        "the block copy was the one opened"
    );
}

#[test]
fn a_piece_that_cannot_be_read_fails_the_run_without_a_panic() {
    let mut rig = Rig::new("both-gone");
    rig.settings.ffmpeg_program = rig.picture_stub("unused-stub");
    let mut job = rig.job_at("front", 1, CLOCK_BASE);
    fs::remove_file(&job.block).expect("the block copy was removed");
    job.staged = Some(rig.root.join("never-written.mp4"));
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    assert!(
        rig.argv_lines().is_empty(),
        "no child ran for an unreadable piece"
    );
    assert!(rig.ledger.is_empty(), "the failed run left the ledger");
}

#[test]
fn the_command_carries_the_cameras_own_vaapi_arm() {
    let mut rig = Rig::built("vaapi-arm", &[("front", 5, Decode::Vaapi)]);
    rig.settings.ffmpeg_program = rig.picture_stub("vaapi-stub");
    assert!(rig.submit(rig.job_at("front", 1, CLOCK_BASE)));
    rig.close_queue();
    rig.drain();
    let argv = rig.argv_lines().join(" ");
    assert!(
        argv.contains(
            "-hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi -hwaccel_flags allow_profile_mismatch -i"
        ),
        "the vaapi arm named this camera's own render node: {argv}"
    );
    assert!(
        argv.contains("fps=5:round=up,scale_vaapi=320:-2,hwdownload,format=nv12"),
        "the gpu arm scaled on the gpu: {argv}"
    );
    assert!(
        argv.contains("-nostdin -loglevel error"),
        "the child ran non-interactively and quietly: {argv}"
    );
    assert!(
        argv.contains("-f image2pipe -c:v mjpeg -q:v 10 pipe:1"),
        "the jpeg arm encoded on the cpu: {argv}"
    );
}

#[test]
fn the_command_names_the_render_node_of_the_camera_that_declares_one() {
    let mut rig = Rig::built("own-node", &[("front", 5, Decode::Vaapi)]);
    rig.settings
        .cameras
        .get_mut("front")
        .expect("the camera is configured")
        .render_node = "/dev/dri/renderD143".to_owned();
    rig.settings.ffmpeg_program = rig.picture_stub("node-stub");
    assert!(rig.submit(rig.job_at("front", 1, CLOCK_BASE)));
    rig.close_queue();
    rig.drain();
    let argv = rig.argv_lines().join(" ");
    assert!(
        argv.contains("-hwaccel_device /dev/dri/renderD143"),
        "the camera's own node reached the child: {argv}"
    );
    assert!(
        !argv.contains("renderD128"),
        "no other node was named: {argv}"
    );
}

#[test]
fn the_command_carries_the_plain_arm_when_the_decode_key_is_absent() {
    let mut rig = Rig::new("plain-arm");
    rig.settings.ffmpeg_program = rig.picture_stub("plain-stub");
    assert!(rig.submit(rig.job_at("front", 1, CLOCK_BASE)));
    rig.close_queue();
    rig.drain();
    let argv = rig.argv_lines().join(" ");
    assert!(
        !argv.contains("-hwaccel"),
        "the plain arm named no hardware accelerator: {argv}"
    );
    assert!(
        !argv.contains("renderD"),
        "the plain arm named no render node: {argv}"
    );
    assert!(
        argv.contains("fps=5:round=up,scale=320:-2"),
        "the cpu arm scaled on the cpu: {argv}"
    );
    assert!(
        argv.starts_with("-nostdin -loglevel error -i"),
        "the argv head is the shipped command shape: {argv}"
    );
}

#[test]
fn a_camera_pictures_at_its_own_rate() {
    let mut rig = Rig::built("own-rate", &[("front", 2, Decode::Cpu)]);
    rig.settings.ffmpeg_program = rig.stub(
        "rate-stub",
        &format!(
            "printf '%s\\n' \"$*\" >> {argv}\n{print}",
            argv = rig.argv.display(),
            print = PICTURE_PRINTER
        ),
    );
    assert!(rig.submit(rig.job_at("front", 1, CLOCK_BASE)));
    rig.close_queue();
    rig.drain();
    let argv = rig.argv_lines().join(" ");
    assert!(
        argv.contains("fps=2:round=up,scale=320:-2"),
        "the rate key set the filter rate: {argv}"
    );
}

#[test]
fn the_picture_module_carries_no_decode_choice_and_syncs_before_it_is_renamed() {
    let source = include_str!("../src/scrub_pictures.rs");
    assert!(
        !source.contains("/dev/dri"),
        "no render node is written into the module"
    );
    assert!(
        !source.contains("scrub.decode"),
        "no scrub-specific decode key"
    );
    assert!(!source.contains("skip_frame"), "no keyframe-only shortcut");
    let sync_at = source.find("sync_all").expect("the sync step is there");
    let rename_at = source.find("fs::rename").expect("the rename step is there");
    assert!(
        sync_at < rename_at,
        "the file is synced before it is renamed"
    );
}

const SURPLUS_TEST: &str = "extra_pictures_pair_with_the_planned_times_and_log_once";
const SHORT_TEST: &str = "a_shorter_picture_stream_publishes_a_shorter_strip_and_logs_once";
const ZERO_TEST: &str = "a_picture_stream_with_no_pictures_fails_the_run_without_a_mismatch_line";
const EQUAL_TEST: &str = "an_equal_picture_count_publishes_every_picture_and_logs_nothing";

/// A stub body printing exactly `count` empty pictures.
fn printer(count: usize) -> String {
    format!("i=0; while [ $i -lt {count} ]; do printf '\\377\\330\\377\\331'; i=$((i+1)); done")
}

/// The fixture piece's planned offsets: one every 200 ms from the piece start.
fn fixture_offsets(pictures: usize) -> Vec<u64> {
    (0..pictures)
        .map(|index| u64::try_from(index).expect("a fixture count fits u64") * 200)
        .collect()
}

fn parsed_offsets(path: &Path) -> Vec<u64> {
    let body = fs::read(path).expect("the picture file is readable");
    scrub::parse(&body)
        .expect("the picture file parses")
        .pictures()
        .iter()
        .map(|picture| picture.offset_ms)
        .collect()
}

/// Runs one fixture job against a stub printing exactly `pictures` pictures.
fn run_count_case(tag: &str, pictures: usize) -> (Rig, PathBuf) {
    let mut rig = Rig::new(tag);
    rig.settings.ffmpeg_program = rig.stub("count-stub", &printer(pictures));
    let job = rig.job_at("front", 1, CLOCK_BASE);
    let final_path = rig.final_path("front", job.start_ms, job.end_ms);
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    (rig, final_path)
}

#[test]
fn extra_pictures_pair_with_the_planned_times_and_log_once() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == SURPLUS_TEST {
        let (rig, final_path) = run_count_case("count-surplus", EXPECTED_PICTURES + 2);
        assert_eq!(
            parsed_offsets(&final_path),
            fixture_offsets(EXPECTED_PICTURES),
            "the pictures pair with the planned times in order"
        );
        assert!(
            dir_is_empty(&part_dir(&rig.root)),
            "no temp name was left behind"
        );
        return;
    }
    let stderr = logged_stderr(SURPLUS_TEST);
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        count_prefix(
            &triples,
            "WARN ",
            "scrub",
            "front: scrub-count-mismatch camera=front"
        ),
        1,
        "one line for the differing counts\n{stderr}"
    );
    assert!(
        stderr.contains("planned=10 actual=12"),
        "the line names both counts\n{stderr}"
    );
    assert_eq!(
        count_word(&triples, "scrub", "scrub-failed"),
        0,
        "a surplus is accepted, not a failure\n{stderr}"
    );
}

#[test]
fn a_shorter_picture_stream_publishes_a_shorter_strip_and_logs_once() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == SHORT_TEST {
        let (_rig, final_path) = run_count_case("count-short", EXPECTED_PICTURES - 1);
        assert_eq!(
            parsed_offsets(&final_path),
            fixture_offsets(EXPECTED_PICTURES - 1),
            "the strip ends with its last real picture"
        );
        return;
    }
    let stderr = logged_stderr(SHORT_TEST);
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        count_prefix(
            &triples,
            "WARN ",
            "scrub",
            "front: scrub-count-mismatch camera=front"
        ),
        1,
        "one line for the differing counts\n{stderr}"
    );
    assert!(
        stderr.contains("planned=10 actual=9"),
        "the line names both counts\n{stderr}"
    );
    assert_eq!(
        count_word(&triples, "scrub", "scrub-failed"),
        0,
        "a deficit shortens the strip, it is not a failure\n{stderr}"
    );
}

#[test]
fn a_picture_stream_with_no_pictures_fails_the_run_without_a_mismatch_line() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == ZERO_TEST {
        let (rig, final_path) = run_count_case("count-zero", 0);
        assert!(
            !final_path.exists(),
            "a stream with no pictures published no file"
        );
        assert!(
            dir_is_empty(&part_dir(&rig.root)),
            "no temp name was left behind"
        );
        assert_eq!(
            rig.ledger.state("front", 1),
            None,
            "the failed run left the ledger"
        );
        return;
    }
    let stderr = logged_stderr(ZERO_TEST);
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        count_prefix(&triples, "WARN ", "scrub", "front: scrub-failed"),
        1,
        "zero pictures stays a failure\n{stderr}"
    );
    assert_eq!(
        count_word(&triples, "scrub", "scrub-count-mismatch"),
        0,
        "the failing piece logs the failure alone\n{stderr}"
    );
}

#[test]
fn an_equal_picture_count_publishes_every_picture_and_logs_nothing() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == EQUAL_TEST {
        let (_rig, final_path) = run_count_case("count-equal", EXPECTED_PICTURES);
        assert_eq!(
            parsed_offsets(&final_path),
            fixture_offsets(EXPECTED_PICTURES),
            "the whole planned strip published"
        );
        return;
    }
    let stderr = logged_stderr(EQUAL_TEST);
    assert_eq!(
        count_word(&grammar_triples(&stderr), "scrub", "scrub-count-mismatch"),
        0,
        "matching counts are not an event\n{stderr}"
    );
}

#[test]
fn a_piece_whose_times_imply_an_absurd_picture_count_fails_the_run_without_a_panic() {
    let mut rig = Rig::new("absurd-count");
    rig.settings.ffmpeg_program = rig.picture_stub("absurd-stub");
    let piece = absurd_timescale_piece();
    let job = rig.job_with("front", 1, CLOCK_BASE, &piece);
    let final_path = rig.final_path("front", job.start_ms, job.end_ms);
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    assert!(!final_path.exists(), "an absurd count published no file");
    assert!(rig.argv_lines().is_empty(), "no child ran for it either");
    assert!(rig.ledger.is_empty(), "the run left the ledger");
}

#[test]
fn a_finished_run_lands_at_its_hour_path_with_no_temp_name_left() {
    let mut rig = Rig::new("published");
    rig.settings.ffmpeg_program = rig.picture_stub("publish-stub");
    let job = rig.job_at("front", 7, CLOCK_BASE);
    let (start_ms, end_ms) = (job.start_ms, job.end_ms);
    let final_path = rig.final_path("front", start_ms, end_ms);
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    assert_eq!(parsed_count(&final_path), EXPECTED_PICTURES);
    assert!(
        dir_is_empty(&part_dir(&rig.root)),
        "the temp name was renamed away"
    );
    let body = fs::read(&final_path).expect("the file reads back");
    let file = scrub::parse(&body).expect("the file parses");
    let offsets: Vec<u64> = file
        .pictures()
        .iter()
        .map(|picture| picture.offset_ms)
        .collect();
    assert_eq!(offsets.len(), EXPECTED_PICTURES);
    assert_eq!(
        offsets.first(),
        Some(&0),
        "the first picture sits at the piece start"
    );
    for pair in offsets.windows(2) {
        assert!(pair[1] > pair[0], "picture times rise: {offsets:?}");
    }
    assert_eq!(
        offsets.last().copied().unwrap_or_default(),
        1_800,
        "the last picture sits one period before the piece end"
    );
}

#[test]
fn a_hung_child_is_killed_at_its_bound_and_the_thread_goes_on() {
    let mut rig = Rig::new("hung-child");
    rig.settings.child_timeout = Duration::from_millis(200);
    rig.settings.ffmpeg_program = rig.conditional_stub("hung-stub", "exec sleep 10");
    let hung = rig.bad_job("front", 1, CLOCK_BASE);
    let good = rig.job_at("front", 2, CLOCK_BASE + 2_000);
    let good_path = rig.final_path("front", good.start_ms, good.end_ms);
    assert!(rig.submit(hung));
    assert!(rig.submit(good));
    rig.close_queue();
    let began = Instant::now();
    rig.drain();
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "the hung child was killed at its bound, not waited out",
    );
    assert!(
        good_path.exists(),
        "the run after a killed child still published its file"
    );
    assert!(rig.ledger.is_empty(), "both runs left the ledger");
    let running = Command::new("ps")
        .args(["-eo", "args"])
        .output()
        .expect("ps runs");
    let text = String::from_utf8_lossy(&running.stdout);
    assert!(
        !text
            .lines()
            .any(|line| line.trim_end().ends_with("sleep 10")),
        "the killed child left nothing running"
    );
}

#[test]
fn a_missing_picture_program_never_stops_the_recorder() {
    let root = temp_dir("recorder-carries-on");
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp root created");
    let cameras = [("front", 5u32), ("back", 5u32)]
        .into_iter()
        .map(|(name, rate)| {
            (
                name.to_owned(),
                CameraPictures {
                    pictures_per_second: rate,
                    class_days: uniform_days(7),
                    decode: Decode::Cpu,
                    render_node: "/dev/dri/renderD128".to_owned(),
                },
            )
        })
        .collect();
    let mut settings = ScrubSettings::new(root.clone(), cameras);
    settings.ffmpeg_program = root.join("no-such-ffmpeg");
    let (sender, receiver) = scrub_pictures::queue();
    let ledger = sender.ledger().clone();
    let watched = ledger.clone();
    let thread = std::thread::spawn(move || scrub_pictures::run(&receiver, &settings, &ledger));
    let index = Index::open(
        &root.join("index.sqlite"),
        &[("front".to_owned(), 4u32), ("back".to_owned(), 4u32)],
    )
    .expect("the index opens");
    let seqs = index.allocator();
    drop(index);
    let (rows, inbox): (SyncSender<IndexWrite>, Receiver<IndexWrite>) = mpsc::sync_channel(64);
    let mut recorder =
        recorder_for("front", &root, CLOCK_BASE, &seqs, &rows).with_scrub(sender.clone());
    let mut second = recorder_for("back", &root, CLOCK_BASE, &seqs, &rows);
    feed(&mut recorder);
    feed(&mut second);
    recorder.finish();
    second.finish();
    drop(recorder);
    drop(second);
    drop(sender);
    let rows = drain_rows(&inbox);
    assert!(rows.len() >= 2, "both cameras still offered their rows");
    for row in &rows {
        let path = root.join(&row.path);
        assert!(
            path.exists(),
            "the piece named by its row is on disk: {}",
            row.path
        );
    }
    wait_until("the picture thread finished every refused run", || {
        watched.is_empty()
    });
    assert!(
        !root.join("scrub").exists(),
        "a missing program published no picture tree"
    );
    drop(inbox);
    thread.join().expect("the picture thread ended cleanly");
    let _ = fs::remove_dir_all(&root);
}

/// A recorder whose clock steps five seconds per frame, so each piece closes quickly.
fn recorder_for(
    camera: &str,
    root: &Path,
    base: i64,
    seqs: &corvette_media_bridge::index::SeqAllocator,
    rows: &SyncSender<IndexWrite>,
) -> PieceRecorder {
    let clock = AtomicI64::new(base);
    PieceRecorder::new(
        RecorderSettings {
            camera: camera.to_owned(),
            root: root.to_path_buf(),
            piece_seconds: 4,
            staging: None,
        },
        seqs.clone(),
        rows.clone(),
        Box::new(move || clock.fetch_add(5_000, Ordering::SeqCst)),
    )
}

fn feed(recorder: &mut PieceRecorder) {
    recorder.push(&frame(SPS, 0));
    recorder.push(&frame(PPS, 0));
    for index in 0..60u32 {
        let nal: &[u8] = if index % 5 == 0 { IDR } else { NON_IDR };
        recorder.push(&frame(nal, index * SAMPLE_STEP));
    }
}

fn drain_rows(rows: &Receiver<IndexWrite>) -> Vec<PieceRow> {
    let mut seen = Vec::new();
    while let Ok(write) = rows.try_recv() {
        if let IndexWrite::Piece(row) = write {
            seen.push(row);
        }
    }
    seen
}

#[test]
fn piece_bytes_and_rows_are_identical_with_pictures_on() {
    let (plain_rows, plain_bytes) = record_pair(false);
    let (scrub_rows, scrub_bytes) = record_pair(true);
    let plain: Vec<String> = plain_rows.iter().map(|row| format!("{row:?}")).collect();
    let scrubbed: Vec<String> = scrub_rows.iter().map(|row| format!("{row:?}")).collect();
    assert_eq!(plain, scrubbed, "the same rows were offered either way");
    assert_eq!(
        plain_bytes, scrub_bytes,
        "the same piece bytes were written either way"
    );
}

/// Records the same frames twice into one root and hands back the rows and piece bytes.
fn record_pair(with_pictures: bool) -> (Vec<PieceRow>, Vec<Vec<u8>>) {
    let root = temp_dir(&format!(
        "parity-{}",
        if with_pictures { "on" } else { "off" }
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp root created");
    let index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
        .expect("index opens");
    let seqs = index.allocator();
    drop(index);
    let (rows, received) = mpsc::sync_channel::<IndexWrite>(64);
    let clock = AtomicI64::new(CLOCK_BASE);
    let mut recorder = PieceRecorder::new(
        RecorderSettings {
            camera: "front".to_owned(),
            root: root.clone(),
            piece_seconds: 4,
            staging: None,
        },
        seqs,
        rows,
        Box::new(move || clock.fetch_add(5_000, Ordering::SeqCst)),
    );
    let queue = with_pictures.then(scrub_pictures::queue);
    if let Some((sender, _receiver)) = &queue {
        recorder = recorder.with_scrub(sender.clone());
    }
    feed(&mut recorder);
    recorder.finish();
    drop(recorder);
    let received_rows = drain_rows(&received);
    let mut bytes = Vec::new();
    for row in &received_rows {
        bytes.push(fs::read(root.join(&row.path)).expect("the piece is readable"));
    }
    let _ = fs::remove_dir_all(&root);
    (received_rows, bytes)
}

#[test]
fn the_start_up_sweep_removes_only_temp_names() {
    let rig = Rig::new("sweep");
    let parts = part_dir(&rig.root);
    fs::create_dir_all(&parts).expect("the part dir was created");
    fs::write(parts.join("front-1.scrub.part"), b"leftover").expect("the first part was written");
    fs::write(parts.join("front-2.scrub.part"), b"leftover").expect("the second part was written");
    let kept = rig.final_path("front", CLOCK_BASE, CLOCK_BASE + 2_000);
    fs::create_dir_all(kept.parent().expect("a picture path names a directory")).expect("hour dir");
    fs::write(&kept, b"pictures").expect("the picture file was written");
    assert_eq!(
        scrub_pictures::sweep_parts(&rig.root),
        2,
        "both temp names went"
    );
    assert!(
        dir_is_empty(&parts),
        "nothing but the temp names was there to go"
    );
    assert!(kept.exists(), "a finished picture file stays");
    assert_eq!(
        scrub_pictures::sweep_parts(&rig.root),
        0,
        "an empty sweep finds nothing"
    );
}

#[test]
fn piece_recovery_leaves_the_picture_tree_alone() {
    let rig = Rig::new("recovery");
    let kept = rig.final_path("front", CLOCK_BASE, CLOCK_BASE + 2_000);
    fs::create_dir_all(kept.parent().expect("a picture path names a directory")).expect("hour dir");
    fs::write(&kept, b"pictures").expect("the picture file was written");
    let mut index = Index::open(
        &rig.root.join("index.sqlite"),
        &[("front".to_owned(), 4u32)],
    )
    .expect("the index opens");
    let report = recovery::scan(&rig.root, &mut index).expect("recovery ran");
    assert_eq!(report.inserted, 0, "the picture tree offered no piece rows");
    assert!(kept.exists(), "recovery removed no picture file");
}

#[test]
fn a_piece_owing_no_picture_fails_the_run_without_a_child() {
    let mut rig = Rig::new("tiny-piece");
    rig.settings.ffmpeg_program = rig.picture_stub("tiny-stub");
    let frames: Vec<(&[u8], u32)> = vec![(SPS, 0), (PPS, 0), (IDR, 0), (NON_IDR, 1_000)];
    let piece = assemble(&frames);
    let samples: PieceSamples =
        piece_walk::sample_times(&piece).expect("the short piece lists its samples");
    assert_eq!(
        samples.times_ticks.len(),
        2,
        "the short piece holds two samples"
    );
    let job = rig.job_with("front", 1, CLOCK_BASE, &piece);
    let final_path = rig.final_path("front", job.start_ms, job.end_ms);
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    assert!(
        !final_path.exists(),
        "a piece owing no picture published no file"
    );
    assert!(rig.argv_lines().is_empty(), "no child ran for it either");
    assert!(rig.ledger.is_empty(), "the run left the ledger");
}

#[test]
fn a_real_ffmpeg_run_makes_one_picture_per_period_on_the_plain_arm() {
    if !ffmpeg_present() {
        eprintln!("skipping: ffmpeg is not on PATH");
        return;
    }
    let piece = real_video_piece();
    let samples = piece_walk::sample_times(&piece).expect("the real piece lists its samples");
    assert_eq!(
        samples.times_ticks.len(),
        SAMPLE_COUNT,
        "one sample per encoded slice"
    );
    assert_eq!(
        samples.timescale, 90_000,
        "the recorder writes a 90 kHz track"
    );
    let mut rig = Rig::new("real-ffmpeg");
    let job = rig.job_with("front", 1, CLOCK_BASE, &piece);
    let final_path = rig.final_path("front", job.start_ms, job.end_ms);
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    assert_eq!(
        parsed_count(&final_path),
        EXPECTED_PICTURES,
        "five pictures a second over two seconds"
    );
    let body = fs::read(&final_path).expect("the file reads back");
    let file = scrub::parse(&body).expect("the file parses");
    for picture in file.pictures() {
        assert!(
            picture.jpeg.starts_with(&[0xFF, 0xD8]),
            "a picture starts with a JPEG head"
        );
        assert!(
            picture.jpeg.ends_with(&[0xFF, 0xD9]),
            "a picture ends with a JPEG tail"
        );
        assert!(picture.jpeg.len() > 1_000, "a real jpeg frame is in there");
    }
    assert!(
        dir_is_empty(&part_dir(&rig.root)),
        "the temp name was renamed away"
    );
}

/// A piece ending mid-period: 62 slices of 7200 ticks span 4.96 s, inside the 25th period
/// of five pictures a second, the shape the live camera pieces have.
const MID_PERIOD_FRAMES: usize = 62;
const MID_PERIOD_STEP: u32 = 7_200;
const MID_PERIOD_PICTURES: usize = 25;

#[test]
fn a_real_ffmpeg_run_covers_the_trailing_period_the_plan_counts() {
    if !ffmpeg_present() {
        eprintln!("skipping: ffmpeg is not on PATH");
        return;
    }
    let piece = real_video_piece_with(MID_PERIOD_FRAMES, MID_PERIOD_STEP);
    let samples = piece_walk::sample_times(&piece).expect("the real piece lists its samples");
    assert_eq!(samples.times_ticks.len(), MID_PERIOD_FRAMES);
    assert_eq!(
        samples.span_ticks,
        u64::from(MID_PERIOD_STEP)
            * u64::try_from(MID_PERIOD_FRAMES).expect("a test count fits u64"),
        "the piece spans 4.96 s"
    );
    let mut rig = Rig::new("mid-period");
    let job = rig.job_with("front", 1, CLOCK_BASE, &piece);
    let final_path = rig.final_path("front", job.start_ms, job.end_ms);
    assert!(rig.submit(job));
    rig.close_queue();
    rig.drain();
    assert_eq!(
        parsed_count(&final_path),
        MID_PERIOD_PICTURES,
        "the trailing period the times reach into is emitted, not dropped"
    );
    assert!(
        dir_is_empty(&part_dir(&rig.root)),
        "the temp name was renamed away"
    );
}

const AN_HOUR: i64 = 3_600_000;
const A_DAY: i64 = 86_400_000;

/// The fixed wall clock a test installs as `settings.clock`.
const fn thread_now() -> i64 {
    CLOCK_BASE
}

fn insert_rows(root: &Path, rows: &[PieceRow]) {
    let mut index = Index::open(&root.join("index.sqlite"), &[]).expect("the index opens");
    for row in rows {
        index.insert(row).expect("the row is stored");
    }
}

/// A stored row for a fixture-length piece starting at `start_ms`.
fn stored_row(camera: &str, seq: u64, start_ms: i64) -> PieceRow {
    let end_ms = start_ms + 2_000;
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

const fn uniform_days(days: u32) -> ClassDays {
    ClassDays {
        motion_days: days,
        detection_days: days,
        alert_days: days,
    }
}

fn class_map(
    cameras: &[(&str, u32, u32, u32)],
) -> std::collections::HashMap<String, CameraPictures> {
    cameras
        .iter()
        .map(|(name, motion, detection, alert)| {
            (
                (*name).to_owned(),
                CameraPictures {
                    pictures_per_second: 5,
                    class_days: ClassDays {
                        motion_days: *motion,
                        detection_days: *detection,
                        alert_days: *alert,
                    },
                    decode: Decode::Cpu,
                    render_node: "/dev/dri/renderD128".to_owned(),
                },
            )
        })
        .collect()
}

fn class_days_map(
    cameras: &[(&str, u32, u32, u32)],
) -> std::collections::HashMap<String, ClassDays> {
    class_map(cameras)
        .into_iter()
        .map(|(name, camera)| (name, camera.class_days))
        .collect()
}

fn retention_map(cameras: &[(&str, u32)]) -> std::collections::HashMap<String, CameraPictures> {
    cameras
        .iter()
        .map(|(name, days)| {
            (
                (*name).to_owned(),
                CameraPictures {
                    pictures_per_second: 5,
                    class_days: uniform_days(*days),
                    decode: Decode::Cpu,
                    render_node: "/dev/dri/renderD128".to_owned(),
                },
            )
        })
        .collect()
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

/// Creates the picture hour directory that `{hour_start_ms}-...` falls in.
fn write_picture_hour(rig: &Rig, camera: &str, hour_start_ms: i64) -> PathBuf {
    let dir = rig
        .final_path(camera, hour_start_ms, hour_start_ms + 2_000)
        .parent()
        .expect("a picture path names its hour directory")
        .to_path_buf();
    fs::create_dir_all(&dir).expect("the hour dir was created");
    dir
}

#[test]
fn an_hour_ended_past_retention_goes_whole_and_the_hour_ending_at_the_cutoff_stays() {
    let rig = Rig::new("expiry-cutoff");
    let cutoff = CLOCK_BASE - 7 * A_DAY;
    let old = write_picture_hour(&rig, "front", cutoff - 2 * AN_HOUR);
    let boundary = write_picture_hour(&rig, "front", cutoff - AN_HOUR);
    let fresh = write_picture_hour(&rig, "front", CLOCK_BASE - AN_HOUR);
    let ghost = write_picture_hour(&rig, "ghost", cutoff - 10 * AN_HOUR);
    let report = scrub_pictures::run_expiry_pass(
        &rig.root,
        &retention_map(&[("front", 7)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!((report.removed_hours, report.refused_cameras), (1, 0));
    assert!(!old.exists(), "the hour that ended before the cutoff went");
    assert!(
        boundary.exists(),
        "the hour ending exactly at the cutoff stays"
    );
    assert!(fresh.exists(), "a young hour stays");
    assert!(
        ghost.exists(),
        "a camera without picture settings keeps its hours"
    );
}

#[test]
fn zero_retention_keeps_picture_hours_forever() {
    let rig = Rig::new("expiry-forever");
    let old = write_picture_hour(&rig, "front", CLOCK_BASE - 400 * A_DAY);
    let report = scrub_pictures::run_expiry_pass(
        &rig.root,
        &retention_map(&[("front", 0)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!((report.removed_hours, report.refused_cameras), (0, 0));
    assert!(old.exists(), "zero retention never expires an hour");
}

#[test]
fn enforcement_off_removes_no_picture_hour() {
    let rig = Rig::new("expiry-enforce-off");
    let old = write_picture_hour(&rig, "front", CLOCK_BASE - 30 * A_DAY);
    let report = scrub_pictures::run_expiry_pass(
        &rig.root,
        &retention_map(&[("front", 7)]),
        &ScrubStore::default(),
        false,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!(report, scrub_pictures::ExpiryReport::default());
    assert!(
        old.exists(),
        "with enforcement off the pass touches nothing"
    );
}

#[test]
fn a_pass_that_would_empty_a_camera_is_refused_and_exactly_nine_of_ten_runs() {
    let full = Rig::new("expiry-guard-trips");
    let base = CLOCK_BASE - 40 * A_DAY;
    for index in 0..10 {
        write_picture_hour(&full, "front", base + i64::from(index) * AN_HOUR);
    }
    let refused = scrub_pictures::run_expiry_pass(
        &full.root,
        &retention_map(&[("front", 7)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!(
        (refused.removed_hours, refused.refused_cameras),
        (0, 1),
        "ten of ten would empty the camera, so nothing goes"
    );
    let partial = Rig::new("expiry-guard-allows");
    for index in 0..9 {
        write_picture_hour(&partial, "front", base + i64::from(index) * AN_HOUR);
    }
    write_picture_hour(&partial, "front", CLOCK_BASE - AN_HOUR);
    let allowed = scrub_pictures::run_expiry_pass(
        &partial.root,
        &retention_map(&[("front", 7)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!(
        (allowed.removed_hours, allowed.refused_cameras),
        (9, 0),
        "exactly ninety percent is not more than ninety percent"
    );
}

#[test]
fn the_picture_thread_expires_old_hours_when_it_starts() {
    let mut rig = Rig::new("thread-expiry");
    rig.settings.enforce = true;
    rig.settings.clock = thread_now;
    let old = write_picture_hour(&rig, "front", CLOCK_BASE - 30 * A_DAY);
    let fresh = write_picture_hour(&rig, "front", CLOCK_BASE - AN_HOUR);
    let thread = rig.spawn_thread();
    wait_until("the expired hour gone", || !old.exists());
    assert!(fresh.exists(), "the young hour stays");
    rig.close_queue();
    thread.join().expect("the thread ended");
}

#[test]
fn an_hour_under_an_open_review_never_ages_and_a_plain_hour_ends_at_the_fallback() {
    let rig = Rig::new("expiry-open-review");
    let old_start = CLOCK_BASE - 70 * A_DAY;
    let reviewed = write_picture_hour(&rig, "front", old_start);
    let plain = write_picture_hour(&rig, "front", CLOCK_BASE - 10 * A_DAY);
    insert_rows(&rig.root, &[stored_row("front", 1, old_start)]);
    seed_review(
        &rig.root,
        "front",
        "alert",
        old_start,
        None,
        CLOCK_BASE - 1_000,
    );
    let report = scrub_pictures::run_expiry_pass(
        &rig.root,
        &class_map(&[("front", 7, 30, 30)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!((report.removed_hours, report.refused_cameras), (1, 0));
    assert!(reviewed.exists(), "an open review never ages its hour");
    assert!(
        !plain.exists(),
        "an hour touching no class ages at its end plus the smallest non-zero window"
    );
}

#[test]
fn an_hour_whose_alert_closed_inside_its_window_ages_from_the_review_end() {
    let rig = Rig::new("expiry-closed-alert");
    let kept_start = CLOCK_BASE - 70 * A_DAY;
    let lapsed_start = CLOCK_BASE - 75 * A_DAY;
    let kept = write_picture_hour(&rig, "front", kept_start);
    let lapsed = write_picture_hour(&rig, "front", lapsed_start);
    let plain = write_picture_hour(&rig, "front", CLOCK_BASE - 10 * A_DAY);
    insert_rows(
        &rig.root,
        &[
            stored_row("front", 1, kept_start),
            stored_row("front", 2, lapsed_start),
        ],
    );
    seed_review(
        &rig.root,
        "front",
        "alert",
        kept_start,
        Some(CLOCK_BASE - 10 * A_DAY),
        CLOCK_BASE - 10 * A_DAY,
    );
    seed_review(
        &rig.root,
        "front",
        "alert",
        lapsed_start,
        Some(CLOCK_BASE - 40 * A_DAY),
        CLOCK_BASE - 40 * A_DAY,
    );
    let report = scrub_pictures::run_expiry_pass(
        &rig.root,
        &class_map(&[("front", 7, 30, 30)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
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
}

#[test]
fn backfill_publishes_stale_pieces_newest_first() {
    let mut rig = Rig::new("backfill-order");
    rig.settings.ffmpeg_program = rig.picture_stub("backfill-stub");
    rig.settings.clock = thread_now;
    let piece = fixture_piece();
    let recent_start = CLOCK_BASE - 3 * A_DAY;
    let older_start = CLOCK_BASE - 6 * A_DAY;
    rig.write_block("front", recent_start, recent_start + 2_000, &piece);
    rig.write_block("front", older_start, older_start + 2_000, &piece);
    insert_rows(
        &rig.root,
        &[
            stored_row("front", 1, recent_start),
            stored_row("front", 2, older_start),
        ],
    );
    let thread = rig.spawn_thread();
    let recent_file = rig.final_path("front", recent_start, recent_start + 2_000);
    let older_file = rig.final_path("front", older_start, older_start + 2_000);
    wait_until("both backfilled files", || {
        recent_file.exists() && older_file.exists()
    });
    let lines = rig.argv_lines();
    let ran_at = |start_ms: i64| {
        lines
            .iter()
            .position(|line| line.contains(&start_ms.to_string()))
            .expect("the piece ran")
    };
    assert!(
        ran_at(recent_start) < ran_at(older_start),
        "the newer piece ran first"
    );
    assert_eq!(parsed_count(&recent_file), EXPECTED_PICTURES);
    assert_eq!(parsed_count(&older_file), EXPECTED_PICTURES);
    rig.close_queue();
    thread.join().expect("the thread ended");
}

#[test]
fn only_a_windowed_piece_without_a_picture_of_its_start_is_backfilled() {
    let mut rig = Rig::new("backfill-filters");
    rig.settings.ffmpeg_program = rig.picture_stub("filter-stub");
    rig.settings.clock = thread_now;
    let piece = fixture_piece();
    let wanted = CLOCK_BASE - 2 * A_DAY;
    let too_old = CLOCK_BASE - 30 * A_DAY;
    let already = CLOCK_BASE - A_DAY;
    let unlisted = CLOCK_BASE - 2 * A_DAY;
    rig.write_block("front", wanted, wanted + 2_000, &piece);
    rig.write_block("front", too_old, too_old + 2_000, &piece);
    rig.write_block("front", already, already + 2_000, &piece);
    rig.write_block("back", unlisted, unlisted + 2_000, &piece);
    let standing = rig.final_path("front", already, already + 999_000);
    fs::create_dir_all(
        standing
            .parent()
            .expect("a picture path names its directory"),
    )
    .expect("the hour dir was created");
    fs::write(&standing, b"a standing picture").expect("the standing picture was written");
    insert_rows(
        &rig.root,
        &[
            stored_row("front", 1, wanted),
            stored_row("front", 2, too_old),
            stored_row("front", 3, already),
            stored_row("back", 4, unlisted),
        ],
    );
    let thread = rig.spawn_thread();
    let wanted_file = rig.final_path("front", wanted, wanted + 2_000);
    wait_until("the one legal backfill file", || wanted_file.exists());
    std::thread::sleep(Duration::from_millis(1_500));
    let lines = rig.argv_lines();
    assert_eq!(
        lines.len(),
        1,
        "only the piece inside the window without a same-start picture ran: {lines:?}"
    );
    assert!(
        lines[0].contains(&wanted.to_string()),
        "the legal piece is the one that ran"
    );
    rig.close_queue();
    thread.join().expect("the thread ended");
}

#[test]
fn backfill_skips_pieces_the_expiry_rule_would_take_even_while_the_guard_refuses_the_pass() {
    let mut rig = Rig::new("backfill-guard");
    rig.settings.ffmpeg_program = rig.picture_stub("guard-stub");
    rig.settings.clock = thread_now;
    let piece = fixture_piece();
    let wanted = CLOCK_BASE - 2 * A_DAY;
    rig.write_block("front", wanted, wanted + 2_000, &piece);
    let mut rows = vec![stored_row("front", 11, wanted)];
    for seq in 1..=10_u64 {
        let old = CLOCK_BASE - 30 * A_DAY + i64::try_from(seq).expect("test seq fits") * AN_HOUR;
        rig.write_block("front", old, old + 2_000, &piece);
        rows.push(stored_row("front", seq, old));
    }
    insert_rows(&rig.root, &rows);
    let mut index = Index::open(&rig.root.join("index.sqlite"), &[]).expect("the index opens");
    let expiry_report = expiry::run_pass(
        &rig.root,
        &mut index,
        CLOCK_BASE,
        &class_days_map(&[("front", 7, 7, 7)]),
        true,
        &mut || 0,
    )
    .expect("the expiry pass runs");
    assert_eq!(
        expiry_report.refused_cameras, 1,
        "ten of eleven is past ninety percent"
    );
    assert_eq!(expiry_report.deleted, 0, "the guard holds the deletions");
    drop(index);
    let thread = rig.spawn_thread();
    let wanted_file = rig.final_path("front", wanted, wanted + 2_000);
    wait_until("the windowed piece backfilled", || wanted_file.exists());
    std::thread::sleep(Duration::from_millis(1_500));
    let lines = rig.argv_lines();
    assert_eq!(
        lines.len(),
        1,
        "a piece the expiry rule would take is never re-pictured, guard or no guard: {lines:?}"
    );
    rig.close_queue();
    thread.join().expect("the thread ended");
}

#[test]
fn backfill_repictures_a_piece_its_class_window_keeps_and_never_one_the_expiry_rule_would_take() {
    let mut rig = Rig::new("backfill-class-kept");
    rig.settings.ffmpeg_program = rig.picture_stub("kept-stub");
    rig.settings.clock = thread_now;
    let front = rig
        .settings
        .cameras
        .get_mut("front")
        .expect("the rig carries front");
    front.class_days = ClassDays {
        motion_days: 7,
        detection_days: 30,
        alert_days: 30,
    };
    let piece = fixture_piece();
    let wanted = CLOCK_BASE - 2 * A_DAY;
    let kept = CLOCK_BASE - 20 * A_DAY;
    let gone = CLOCK_BASE - 45 * A_DAY;
    for start in [wanted, kept, gone] {
        rig.write_block("front", start, start + 2_000, &piece);
    }
    insert_rows(
        &rig.root,
        &[
            stored_row("front", 10, wanted),
            stored_row("front", 20, kept),
            stored_row("front", 30, gone),
        ],
    );
    seed_review(
        &rig.root,
        "front",
        "alert",
        kept,
        Some(CLOCK_BASE - 10 * A_DAY),
        CLOCK_BASE - 10 * A_DAY,
    );
    let thread = rig.spawn_thread();
    let wanted_file = rig.final_path("front", wanted, wanted + 2_000);
    let kept_file = rig.final_path("front", kept, kept + 2_000);
    wait_until("both kept pieces backfilled", || {
        wanted_file.exists() && kept_file.exists()
    });
    std::thread::sleep(Duration::from_millis(1_500));
    let lines = rig.argv_lines();
    assert_eq!(
        lines.len(),
        2,
        "the alert keeps only the piece it overlaps: {lines:?}"
    );
    assert!(!rig.final_path("front", gone, gone + 2_000).exists());
    rig.close_queue();
    thread.join().expect("the thread ended");
}

#[test]
fn a_queued_live_piece_runs_before_a_backfill_piece() {
    let mut rig = Rig::new("live-before-backfill");
    rig.settings.ffmpeg_program = rig.picture_stub("order-stub");
    rig.settings.clock = thread_now;
    let piece = fixture_piece();
    let candidate = CLOCK_BASE - 2 * A_DAY;
    rig.write_block("front", candidate, candidate + 2_000, &piece);
    insert_rows(&rig.root, &[stored_row("front", 7, candidate)]);
    let live_start = CLOCK_BASE + AN_HOUR;
    let live = rig.job_with("front", 41, live_start, &piece);
    assert!(rig.submit(live));
    let thread = rig.spawn_thread();
    let live_file = rig.final_path("front", live_start, live_start + 2_000);
    let backfill_file = rig.final_path("front", candidate, candidate + 2_000);
    wait_until("live and backfilled files", || {
        live_file.exists() && backfill_file.exists()
    });
    let lines = rig.argv_lines();
    let live_at = lines
        .iter()
        .position(|line| line.contains(&live_start.to_string()))
        .expect("the live piece ran");
    let back_at = lines
        .iter()
        .position(|line| line.contains(&candidate.to_string()))
        .expect("the backfill piece ran");
    assert!(live_at < back_at, "the queued live piece went first");
    rig.close_queue();
    thread.join().expect("the thread ended");
}

#[test]
fn a_symlinked_date_directory_expires_nothing_behind_the_link() {
    let rig = Rig::new("expiry-symlink-date");
    let outside = temp_dir("expiry-symlink-date-target");
    let _ = fs::remove_dir_all(&outside);
    for index in 0..9 {
        fs::create_dir_all(outside.join(format!("{index:02}"))).expect("the hour dir was created");
    }
    let sentinel = outside.join("00").join("keep");
    fs::write(&sentinel, b"real data outside the tree").expect("the sentinel was written");
    let camera_dir = rig.root.join("scrub").join("front");
    fs::create_dir_all(&camera_dir).expect("the camera dir was created");
    let linked_date = camera_dir.join("2026-11-15");
    std::os::unix::fs::symlink(&outside, &linked_date).expect("the date link was planted");
    let kept = write_picture_hour(&rig, "front", CLOCK_BASE - 8 * A_DAY);
    let report = scrub_pictures::run_expiry_pass(
        &rig.root,
        &retention_map(&[("front", 8)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!(
        (report.removed_hours, report.refused_cameras),
        (0, 0),
        "a date that is a link offers no hours to expire"
    );
    assert!(sentinel.exists(), "nothing behind the link was deleted");
    assert!(
        fs::symlink_metadata(&linked_date).is_ok_and(|meta| meta.file_type().is_symlink()),
        "the planted date link is left alone"
    );
    assert!(kept.exists(), "the young real hour stays");
    let _ = fs::remove_dir_all(&outside);
}

#[test]
fn a_symlinked_hour_directory_stays_and_its_target_survives() {
    let rig = Rig::new("expiry-symlink-hour");
    let outside = temp_dir("expiry-symlink-hour-target");
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(&outside).expect("the target dir was created");
    let sentinel = outside.join("keep");
    fs::write(&sentinel, b"real data outside the tree").expect("the sentinel was written");
    let old_hours: Vec<PathBuf> = (0..9)
        .map(|index| {
            write_picture_hour(
                &rig,
                "front",
                CLOCK_BASE - 3 * A_DAY + i64::from(index) * AN_HOUR,
            )
        })
        .collect();
    let old_date = old_hours[0].parent().expect("an hour dir names its date");
    let linked_hour = old_date.join("09");
    std::os::unix::fs::symlink(&outside, &linked_hour).expect("the hour link was planted");
    for index in 0..2 {
        write_picture_hour(
            &rig,
            "front",
            CLOCK_BASE - 2 * A_DAY + i64::from(index) * AN_HOUR,
        );
    }
    let report = scrub_pictures::run_expiry_pass(
        &rig.root,
        &retention_map(&[("front", 2)]),
        &ScrubStore::default(),
        true,
        CLOCK_BASE,
        &mut HashSet::new(),
    );
    assert_eq!(
        (report.removed_hours, report.refused_cameras),
        (9, 0),
        "the nine real old hours went and the link was never counted"
    );
    assert!(
        fs::symlink_metadata(&linked_hour).is_ok_and(|meta| meta.file_type().is_symlink()),
        "the planted hour link is left alone"
    );
    assert!(sentinel.exists(), "nothing behind the link was deleted");
    let _ = fs::remove_dir_all(&outside);
}

/// A picture hour with planted files of the given sizes; the directory the `{hour_start_ms}` name falls in.
fn hour_planted(rig: &Rig, camera: &str, hour_start_ms: i64, sizes: &[usize]) -> PathBuf {
    let dir = write_picture_hour(rig, camera, hour_start_ms);
    for (index, size) in sizes.iter().enumerate() {
        fs::write(dir.join(format!("{index}.scrub")), vec![b'x'; *size])
            .expect("a picture file was planted");
    }
    dir
}

fn picture_hour(camera: &str, hour_end_ms: i64, bytes: u64) -> PictureHour {
    PictureHour {
        camera: camera.to_owned(),
        hour_start_ms: hour_end_ms - AN_HOUR,
        hour_end_ms,
        bytes,
    }
}

fn class_store_map(cameras: &[(&str, u32)]) -> std::collections::HashMap<String, ClassDays> {
    cameras
        .iter()
        .map(|(name, days)| ((*name).to_owned(), uniform_days(*days)))
        .collect()
}

fn day_map(cameras: &[(&str, u32)]) -> std::collections::HashMap<String, u32> {
    cameras
        .iter()
        .map(|(name, days)| ((*name).to_owned(), *days))
        .collect()
}

fn picture_store(
    pictures: &[PictureHour],
    retention: &std::collections::HashMap<String, u32>,
) -> ScrubStore {
    let store = ScrubStore::new(
        retention
            .iter()
            .map(|(camera, days)| (camera.clone(), uniform_days(*days)))
            .collect(),
    );
    store.replace(
        pictures
            .iter()
            .map(|hour| (hour.camera.clone(), hour.hour_end_ms, hour.bytes))
            .collect(),
    );
    store
}

fn piece_row(camera: &str, seq: u64, start_ms: i64, size_bytes: u64) -> PieceRow {
    let mut row = stored_row(camera, seq, start_ms);
    row.size_bytes = size_bytes;
    row
}

fn open_pressure_index(rig: &Rig, store: &ScrubStore) -> Index {
    let mut index = Index::open(&rig.root.join("index.sqlite"), &[]).expect("the index opens");
    index.attach_scrub_store(store.clone());
    index
}

#[test]
fn the_start_walk_tallies_picture_bytes_per_camera_and_hour() {
    let rig = Rig::new("tally-walk");
    let hour_a = CLOCK_BASE - 2 * AN_HOUR;
    let hour_b = CLOCK_BASE - AN_HOUR;
    hour_planted(&rig, "front", hour_a, &[1000, 2000]);
    hour_planted(&rig, "front", hour_b, &[500]);
    hour_planted(&rig, "ghost", CLOCK_BASE - 3 * AN_HOUR, &[777]);
    let outside = rig.root.join("outside-tree");
    let linked_date = outside.join("2026-11-15");
    fs::create_dir_all(linked_date.join("00")).expect("the linked hour dir was created");
    fs::write(linked_date.join("00/sentinel.scrub"), b"behind").expect("the sentinel was written");
    fs::create_dir_all(rig.root.join("scrub/front")).expect("the camera dir exists");
    std::os::unix::fs::symlink(&linked_date, rig.root.join("scrub/front/2000-01-01"))
        .expect("the date link was planted");
    let bogus = write_picture_hour(&rig, "front", CLOCK_BASE - 30 * A_DAY);
    fs::write(bogus.join("stray.scrub"), vec![b'x'; 60]).expect("the stray file was planted");
    fs::rename(
        bogus.parent().expect("the hour dir names a date"),
        rig.root.join("scrub/front/not-a-date"),
    )
    .expect("the date dir was renamed to garbage");
    let mut walked = scrub_pictures::tally_picture_bytes(&rig.root, &rig.settings.cameras);
    walked.sort();
    assert_eq!(
        walked,
        vec![
            ("front".to_owned(), hour_a + AN_HOUR, 3000),
            ("front".to_owned(), hour_b + AN_HOUR, 500),
        ],
        "only real hours of tallied cameras count, whole bytes per hour"
    );
    assert!(
        linked_date.join("00/sentinel.scrub").exists(),
        "the walk does not reach behind a planted link"
    );
}

#[test]
fn a_missing_picture_tree_tallies_zero_bytes() {
    let rig = Rig::new("tally-missing");
    assert!(
        scrub_pictures::tally_picture_bytes(&rig.root, &rig.settings.cameras).is_empty(),
        "no scrub directory is a tree of zero bytes"
    );
    let store = ScrubStore::default();
    assert_eq!(store.last_hour_bytes(CLOCK_BASE), 0);
    assert!(store.hours_snapshot().is_empty());
}

#[test]
fn a_written_picture_and_a_pressure_removal_update_the_tally() {
    let mut rig = Rig::new("tally-write-remove");
    rig.settings.store = ScrubStore::new(class_store_map(&[("front", 7)]));
    rig.settings.ffmpeg_program = rig.picture_stub("tally-stub");
    let old_end = CLOCK_BASE - 8 * A_DAY;
    let old = hour_planted(&rig, "front", old_end - AN_HOUR, &[400]);
    let thread = rig.spawn_thread();
    wait_until("the start walk tallies the planted hour", || {
        rig.settings.store.hour_bytes("front", old_end) == Some(400)
    });
    assert!(rig.submit(rig.job_at("front", 1, CLOCK_BASE)));
    let final_path = rig.final_path("front", CLOCK_BASE, CLOCK_BASE + 2_000);
    wait_until("the picture file is published", || final_path.exists());
    let written = fs::metadata(&final_path)
        .expect("the picture file is readable")
        .len();
    assert_eq!(
        rig.settings.store.hour_bytes("front", CLOCK_BASE + AN_HOUR),
        Some(written),
        "the publish grew the tally by the published bytes"
    );
    let mut index = open_pressure_index(&rig, &rig.settings.store.clone());
    let report = pressure::run_pressure_pass(
        &rig.root,
        &mut index,
        CLOCK_BASE,
        &day_map(&[]),
        &day_map(&[]),
        PressureBudget {
            recording_cameras: 0,
            free_bytes: 0,
        },
        true,
    )
    .expect("the pass runs");
    assert_eq!(report.would_delete, 0, "no piece row exists to delete");
    wait_until("the handed-off hour is removed", || !old.exists());
    assert_eq!(
        rig.settings.store.hour_bytes("front", old_end),
        None,
        "the removal cleared the hour from the tally"
    );
    assert_eq!(
        rig.settings.store.hour_bytes("front", CLOCK_BASE + AN_HOUR),
        Some(written),
        "the new picture stays counted"
    );
    rig.close_queue();
    thread.join().expect("the thread ends");
}

#[test]
fn a_planned_hour_waits_for_the_run_in_flight_to_finish() {
    let mut rig = Rig::new("pressure-mid-run");
    let started = rig.root.join("started");
    rig.settings.ffmpeg_program = rig.stub(
        "slow-stub",
        &format!(
            "touch {marker}\nsleep 2\n{print}",
            marker = started.display(),
            print = PICTURE_PRINTER,
        ),
    );
    rig.settings.store = ScrubStore::new(class_store_map(&[("front", 7)]));
    let old_end = CLOCK_BASE - 8 * A_DAY;
    let old = hour_planted(&rig, "front", old_end - AN_HOUR, &[400]);
    let recent = hour_planted(&rig, "front", CLOCK_BASE - AN_HOUR, &[300]);
    let thread = rig.spawn_thread();
    wait_until("the start walk tallies the planted hour", || {
        rig.settings.store.hour_bytes("front", old_end) == Some(400)
            && rig.settings.store.hour_bytes("front", CLOCK_BASE) == Some(300)
    });
    assert!(rig.submit(rig.job_at("front", 1, CLOCK_BASE)));
    wait_until("the child is mid-run", || started.exists());
    let mut index = open_pressure_index(&rig, &rig.settings.store.clone());
    let _ = pressure::run_pressure_pass(
        &rig.root,
        &mut index,
        CLOCK_BASE,
        &day_map(&[]),
        &day_map(&[]),
        PressureBudget {
            recording_cameras: 0,
            free_bytes: 0,
        },
        true,
    )
    .expect("the pass runs");
    std::thread::sleep(Duration::from_millis(300));
    assert!(old.exists(), "the hour stays while the run is mid-flight");
    assert!(
        rig.settings.store.hour_bytes("front", old_end).is_some(),
        "the tally keeps the hour until it is gone"
    );
    let final_path = rig.final_path("front", CLOCK_BASE, CLOCK_BASE + 2_000);
    wait_until("the run finishes and the hour goes", || {
        !old.exists() && final_path.exists()
    });
    assert!(
        final_path.exists(),
        "the run published its pictures before the removal"
    );
    assert_eq!(rig.settings.store.hour_bytes("front", old_end), None);
    assert!(
        recent.exists(),
        "the newest hour survived the pressure pass"
    );
    rig.close_queue();
    thread.join().expect("the thread ends");
}

#[test]
fn the_pressure_reserve_includes_the_last_picture_hour() {
    let rows = vec![
        piece_row("front", 1, CLOCK_BASE - 3 * A_DAY, 10),
        piece_row("front", 2, CLOCK_BASE - 1_800_000, 1000),
    ];
    let store = picture_store(
        &[
            picture_hour("front", CLOCK_BASE, 500),
            picture_hour("front", CLOCK_BASE - 2 * A_DAY, 400),
        ],
        &day_map(&[("front", 7)]),
    );
    assert_eq!(
        store.last_hour_bytes(CLOCK_BASE),
        500,
        "only the hour ending within the last hour counts"
    );
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &store,
        CLOCK_BASE,
        &day_map(&[("front", 7)]),
        &HashSet::new(),
        1,
        0,
    );
    assert_eq!(
        plan.floor_bytes, 1500,
        "the reserve is the pieces' hour plus the picture hour"
    );
    assert_eq!(plan.floor_bytes, 1000 + store.last_hour_bytes(CLOCK_BASE));
    assert_eq!(plan.hard_floor_bytes, 375);
    assert_eq!(
        pressure::plan_pressure(
            &rows,
            CLOCK_BASE,
            &day_map(&[("front", 7)]),
            &HashSet::new(),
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
}

#[test]
fn picture_hours_and_pieces_go_oldest_first_together_in_each_stage() {
    let rows = vec![
        piece_row("front", 1, CLOCK_BASE - 9 * A_DAY, 500),
        piece_row("front", 2, CLOCK_BASE - 1_800_000, 1000),
    ];
    let pictures = vec![
        picture_hour("front", CLOCK_BASE - 10 * A_DAY, 500),
        picture_hour("front", CLOCK_BASE - 8 * A_DAY, 500),
        picture_hour("front", CLOCK_BASE, 900),
    ];
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &picture_store(&pictures, &day_map(&[("front", 7)])),
        CLOCK_BASE,
        &day_map(&[("front", 7)]),
        &HashSet::new(),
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
        piece_row("front", 1, CLOCK_BASE - 9 * A_DAY, 50),
        piece_row("front", 2, CLOCK_BASE - 1_800_000, 600),
        piece_row("front", 3, CLOCK_BASE - 5 * A_DAY, 100),
    ];
    let pictures = vec![
        picture_hour("front", CLOCK_BASE - 4 * A_DAY, 100),
        picture_hour("front", CLOCK_BASE - 2 * A_DAY, 5000),
    ];
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &picture_store(&pictures, &day_map(&[("front", 7)])),
        CLOCK_BASE,
        &day_map(&[("front", 7)]),
        &HashSet::new(),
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
        piece_row("front", 1, CLOCK_BASE - 9 * A_DAY, 50),
        piece_row("front", 2, CLOCK_BASE - 1_800_000, 600),
    ];
    let pictures = vec![picture_hour("front", CLOCK_BASE - 2 * A_DAY, 5000)];
    let plan = pressure::plan_pressure_with_pictures(
        &rows,
        &picture_store(&pictures, &day_map(&[("front", 7)])),
        CLOCK_BASE,
        &day_map(&[("front", 7)]),
        &HashSet::new(),
        1,
        0,
    );
    assert_eq!(
        plan.deletions
            .iter()
            .map(|deletion| deletion.row.seq)
            .collect::<Vec<_>>(),
        vec![1],
        "the expired piece still goes"
    );
    assert!(
        plan.picture_hours.is_empty(),
        "the only hour is the camera's newest and it would buy the whole hard floor"
    );
}

#[test]
fn a_pressure_plan_with_enforce_off_touches_no_picture_hour() {
    let rig = Rig::new("pressure-enforce-off");
    let store = ScrubStore::new(class_store_map(&[("front", 7)]));
    store.replace(vec![
        ("front".to_owned(), CLOCK_BASE - 8 * A_DAY, 400),
        ("front".to_owned(), CLOCK_BASE, 300),
    ]);
    let old = hour_planted(&rig, "front", CLOCK_BASE - 8 * A_DAY - AN_HOUR, &[400]);
    let recent = hour_planted(&rig, "front", CLOCK_BASE - AN_HOUR, &[300]);
    let mut index = open_pressure_index(&rig, &store);
    let report = pressure::run_pressure_pass(
        &rig.root,
        &mut index,
        CLOCK_BASE,
        &day_map(&[]),
        &day_map(&[]),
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
    assert!(
        store.take_planned().is_empty(),
        "a dry pass hands nothing to the picture thread"
    );
    assert!(
        store
            .hours_snapshot()
            .iter()
            .any(|hour| hour.hour_end_ms == CLOCK_BASE - 8 * A_DAY),
        "the dry pass keeps the tally true"
    );
}

#[test]
fn a_camera_without_picture_settings_is_tallied_never() {
    let rig = Rig::new("tally-allow-list");
    let mine = hour_planted(&rig, "front", CLOCK_BASE - AN_HOUR, &[111]);
    let theirs = hour_planted(&rig, "ghost", CLOCK_BASE - 9 * A_DAY - AN_HOUR, &[400]);
    let mut walked = scrub_pictures::tally_picture_bytes(&rig.root, &rig.settings.cameras);
    walked.sort();
    assert_eq!(
        walked,
        vec![("front".to_owned(), CLOCK_BASE, 111)],
        "a camera without picture settings is never walked"
    );
    let store = ScrubStore::new(class_store_map(&[("front", 7)]));
    store.replace(walked);
    let mut index = open_pressure_index(&rig, &store);
    let _ = pressure::run_pressure_pass(
        &rig.root,
        &mut index,
        CLOCK_BASE,
        &day_map(&[]),
        &day_map(&[]),
        PressureBudget {
            recording_cameras: 0,
            free_bytes: 0,
        },
        true,
    )
    .expect("the pass runs");
    assert!(
        theirs.exists(),
        "pressure never plans a camera the tallier never walks"
    );
    assert!(mine.exists());
}

#[test]
fn a_symlinked_camera_directory_tallies_and_removes_nothing_behind_the_link() {
    let mut rig = Rig::new("pressure-camera-link");
    rig.settings.store = ScrubStore::new(class_store_map(&[("front", 7)]));
    let outside = rig.root.join("outside-camera-tree");
    let old_end = CLOCK_BASE - 8 * A_DAY;
    let new_end = CLOCK_BASE - 2 * A_DAY;
    let old_dir = linked_hour_dir(&outside, old_end - AN_HOUR);
    let new_dir = linked_hour_dir(&outside, new_end - AN_HOUR);
    let sentinel = old_dir.join("sentinel.scrub");
    fs::write(&sentinel, vec![b'x'; 400]).expect("the sentinel is planted");
    fs::write(new_dir.join("sentinel.scrub"), vec![b'x'; 300])
        .expect("the newest sentinel is planted");
    fs::create_dir_all(rig.root.join("scrub")).expect("the scrub dir exists");
    std::os::unix::fs::symlink(&outside, rig.root.join("scrub/front"))
        .expect("the camera link is planted");
    assert!(
        scrub_pictures::tally_picture_bytes(&rig.root, &rig.settings.cameras).is_empty(),
        "a symlinked camera directory is tallied as nothing"
    );
    let thread = rig.spawn_thread();
    let mut index = open_pressure_index(&rig, &rig.settings.store.clone());
    let _ = pressure::run_pressure_pass(
        &rig.root,
        &mut index,
        CLOCK_BASE,
        &day_map(&[]),
        &day_map(&[]),
        PressureBudget {
            recording_cameras: 0,
            free_bytes: 0,
        },
        true,
    )
    .expect("the pass runs");
    rig.settings
        .store
        .hand_off(std::iter::once(picture_hour("front", old_end, 400)));
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        sentinel.exists(),
        "a pressure hand-off removes nothing behind a camera link"
    );
    assert!(
        old_dir.exists() && new_dir.exists(),
        "the tree behind the link stays whole"
    );
    rig.close_queue();
    thread.join().expect("the thread ends");
}

/// An hour directory under a tree outside `scrub/`, built the way the picture paths name it.
fn linked_hour_dir(outside: &Path, start_ms: i64) -> PathBuf {
    let parts = utc_parts(start_ms);
    let dir = outside
        .join(format!(
            "{:04}-{:02}-{:02}",
            parts.year, parts.month, parts.day
        ))
        .join(format!("{:02}", parts.hour));
    fs::create_dir_all(&dir).expect("the linked hour dir exists");
    dir
}

#[test]
fn a_symlinked_camera_and_hour_are_logged_once_across_the_passes() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == TREE_TEST {
        let rig = Rig::built(
            TREE_TEST,
            &[("front", 5, Decode::Cpu), ("second", 5, Decode::Cpu)],
        );
        let target = rig.root.join("target");
        fs::create_dir_all(rig.root.join("scrub")).expect("the tree root was created");
        fs::create_dir_all(&target).expect("the link target was created");
        std::os::unix::fs::symlink(&target, rig.root.join("scrub/front")).expect("camera link");
        let hour_dir = write_picture_hour(&rig, "second", CLOCK_BASE - AN_HOUR);
        let date_dir = PathBuf::from(hour_dir.parent().expect("an hour dir names its date"));
        std::os::unix::fs::symlink(&target, date_dir.join("linked")).expect("hour link");
        let map = retention_map(&[("front", 7), ("second", 7)]);
        let store = ScrubStore::default();
        let mut shapes = HashSet::new();
        for _ in 0..2 {
            let _ = scrub_pictures::run_expiry_pass(
                &rig.root,
                &map,
                &store,
                true,
                CLOCK_BASE,
                &mut shapes,
            );
        }
        let tallied = scrub_pictures::tally_picture_bytes(&rig.root, &rig.settings.cameras);
        assert!(
            tallied.iter().all(|(camera, _, _)| camera == "second"),
            "only second tallies"
        );
        return;
    }
    let stderr = logged_stderr(TREE_TEST);
    assert_eq!(stderr.matches("linked kind=symlink").count(), 2);
    assert_eq!(stderr.matches("scrub/front kind=symlink").count(), 1);
}

#[test]
fn a_clean_picture_tree_logs_no_tree_shape_line() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == TREE_CLEAN_TEST {
        let cams = [("front", 5, Decode::Cpu), ("second", 5, Decode::Cpu)];
        let rig = Rig::built(TREE_CLEAN_TEST, &cams);
        write_picture_hour(&rig, "front", CLOCK_BASE - AN_HOUR);
        write_picture_hour(&rig, "second", CLOCK_BASE - AN_HOUR);
        let map = retention_map(&[("front", 7), ("second", 7)]);
        let store = ScrubStore::default();
        let mut shapes = HashSet::new();
        for _ in 0..2 {
            let _ = scrub_pictures::run_expiry_pass(
                &rig.root,
                &map,
                &store,
                true,
                CLOCK_BASE,
                &mut shapes,
            );
        }
        let _ = scrub_pictures::tally_picture_bytes(&rig.root, &rig.settings.cameras);
        return;
    }
    let stderr = logged_stderr(TREE_CLEAN_TEST);
    assert_eq!(
        count_word(&grammar_triples(&stderr), "scrub", "scrub-tree-shape"),
        0
    );
}

#[test]
fn a_backfill_row_without_its_piece_is_logged_once() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == SKIP_TEST {
        let mut rig = Rig::new(SKIP_TEST);
        rig.settings.ffmpeg_program = rig.picture_stub("skip-stub");
        rig.settings.clock = thread_now;
        let piece = fixture_piece();
        let missing = CLOCK_BASE - 2 * A_DAY;
        let present = CLOCK_BASE - 3 * A_DAY;
        rig.write_block("front", present, present + 2_000, &piece);
        let mut ghost = stored_row("front", 1, missing);
        ghost.path = format!("recordings/front/outside-the-layout/{missing}.txt");
        insert_rows(&rig.root, &[ghost, stored_row("front", 2, present)]);
        let thread = rig.spawn_thread();
        let ran = rig.final_path("front", present, present + 2_000);
        wait_until("the present piece backfilled", || ran.exists());
        std::thread::sleep(Duration::from_millis(1_500));
        rig.close_queue();
        thread.join().expect("the thread ended");
        return;
    }
    let stderr = logged_stderr(SKIP_TEST);
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the count below would be vacuous"
    );
    assert_eq!(
        count_prefix(
            &triples,
            "WARN ",
            "scrub",
            "front: scrub-backfill-skip start="
        ),
        1
    );
}

#[test]
fn backfill_rows_with_their_pieces_log_no_skip_line() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == SKIP_CLEAN_TEST {
        let mut rig = Rig::new(SKIP_CLEAN_TEST);
        rig.settings.ffmpeg_program = rig.picture_stub("clean-stub");
        rig.settings.clock = thread_now;
        let piece = fixture_piece();
        let older = CLOCK_BASE - 3 * A_DAY;
        let newer = CLOCK_BASE - 2 * A_DAY;
        rig.write_block("front", older, older + 2_000, &piece);
        rig.write_block("front", newer, newer + 2_000, &piece);
        let rows = [stored_row("front", 1, older), stored_row("front", 2, newer)];
        insert_rows(&rig.root, &rows);
        let thread = rig.spawn_thread();
        let older_file = rig.final_path("front", older, older + 2_000);
        let newer_file = rig.final_path("front", newer, newer + 2_000);
        wait_until("both pieces backfilled", || {
            older_file.exists() && newer_file.exists()
        });
        rig.close_queue();
        thread.join().expect("the thread ended");
        return;
    }
    let stderr = logged_stderr(SKIP_CLEAN_TEST);
    assert_eq!(
        count_word(&grammar_triples(&stderr), "scrub", "scrub-backfill-skip"),
        0
    );
}

const SUPPRESS_TEST: &str = "suppressed_mismatches_are_counted_and_reported_in_the_next_line";
static SUPPRESS_CLOCK: AtomicI64 = AtomicI64::new(CLOCK_BASE);

fn stub_clock() -> i64 {
    SUPPRESS_CLOCK.load(Ordering::SeqCst)
}

#[test]
fn suppressed_mismatches_are_counted_and_reported_in_the_next_line() {
    if std::env::var(CHILD_ENV).unwrap_or_default() == SUPPRESS_TEST {
        let mut rig = Rig::new("count-suppress");
        rig.settings.ffmpeg_program = rig.stub("count-stub", &printer(EXPECTED_PICTURES + 2));
        rig.settings.clock = stub_clock;
        let thread = rig.spawn_thread();
        let slots = [CLOCK_BASE, CLOCK_BASE + 2_000, CLOCK_BASE + 4_000];
        let clocks = [CLOCK_BASE, CLOCK_BASE + 100_000, CLOCK_BASE + 400_001];
        for (index, start) in slots.iter().enumerate() {
            SUPPRESS_CLOCK.store(clocks[index], Ordering::SeqCst);
            let job = rig.job_at("front", index as u64 + 1, *start);
            let done = rig.final_path("front", job.start_ms, job.end_ms);
            assert!(rig.submit(job));
            wait_until(&format!("piece {index} published"), || done.exists());
        }
        rig.close_queue();
        thread.join().expect("the picture thread ended");
        return;
    }
    let stderr = logged_stderr(SUPPRESS_TEST);
    let triples = grammar_triples(&stderr);
    assert!(
        !triples.is_empty(),
        "the child wrote no grammar line; the counts below would be vacuous"
    );
    assert_eq!(
        count_word(&triples, "scrub", "scrub-count-mismatch"),
        2,
        "one line at the first piece, the next only after the interval\n{stderr}"
    );
    assert!(
        stderr.contains("pieces=1"),
        "the first line counts its own piece\n{stderr}"
    );
    assert!(
        stderr.contains("pieces=2"),
        "the second line carries the suppressed piece\n{stderr}"
    );
}
