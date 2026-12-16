//! A stop signal must end the process cleanly: the open piece is finalized and
//! its index row committed, and the real binary exits zero within the deadline.

use corvette_media_bridge::record_config::{
    CameraRecord, Gating, RecordConfig, RecordKeep, RecordMode, Saved, Scrub, Storage, Streams,
    WhenDetectionDown,
};
use corvette_media_bridge::{record_role, shutdown};
use corvette_rtsp_client::depacketize::{Codec, Frame as ClientFrame};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::broadcast;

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

fn annex_b(nal: &[u8]) -> bytes::Bytes {
    let mut payload = Vec::with_capacity(nal.len().saturating_add(4));
    payload.extend_from_slice(&[0, 0, 0, 1]);
    payload.extend_from_slice(nal);
    bytes::Bytes::from(payload)
}

fn frame(nal: &[u8], timestamp: u32) -> ClientFrame {
    ClientFrame {
        codec: Codec::H264,
        timestamp,
        payload: annex_b(nal),
    }
}

fn temp_root(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("corvette-shutdown-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).expect("temp root created");
    root
}

fn recording_config(root: &Path) -> RecordConfig {
    RecordConfig {
        saved: Saved::default(),
        cameras: vec![CameraRecord {
            name: "gate".to_owned(),
            enabled: true,
            record_enabled: true,
            piece_seconds: 4,
            motion_retention_days: 7,
            detection_retention_days: 30,
            alert_retention_days: 30,
            decode: corvette_media_bridge::record_config::Decode::Cpu,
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
            review: corvette_media_bridge::record_config::Review::default(),
        }],
        storage: Storage {
            block_path: Some(root.to_path_buf()),
            index_dir: None,
            retention_enforce: false,
            staging_path: None,
            staging_max_mb: 640,
        },
        warnings: Vec::new(),
    }
}

fn video_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            video_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "mp4") {
            found.push(path);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_after_frames_finalizes_the_open_piece_and_its_index_row() {
    let root = temp_root("piece");
    let runtime = record_role::prepare(&recording_config(&root))
        .expect("prepare succeeds")
        .expect("a recording camera prepares");
    let recorder = runtime.recorder_for("gate").expect("gate records");
    let (sender, receiver) = broadcast::channel::<ClientFrame>(64);
    sender.send(frame(SPS, 0)).expect("accepted");
    sender.send(frame(PPS, 0)).expect("accepted");
    sender.send(frame(IDR, 0)).expect("accepted");
    sender.send(frame(NON_IDR, 3_000)).expect("accepted");
    sender.send(frame(NON_IDR, 6_000)).expect("accepted");

    let (trigger, stop) = shutdown::Shutdown::channel();
    let (settled_tx, mut settled_rx) = tokio::sync::watch::channel(false);
    let role = tokio::spawn(record_role::run_record(
        "gate".to_string(),
        receiver,
        recorder,
        record_role::WATCHDOG_SILENCE,
        stop.clone(),
        stop,
        settled_tx,
    ));
    trigger.trigger();
    // Same signal the stop drain waits on: the role parks after finalizing.
    tokio::time::timeout(Duration::from_secs(5), settled_rx.wait_for(|done| *done))
        .await
        .expect("the record role settles on the stop signal")
        .expect("the settle watch is alive");
    role.abort();

    let mut pieces = Vec::new();
    video_files(&root.join("recordings"), &mut pieces);
    assert_eq!(pieces.len(), 1, "the open piece reached the visible tree");
    let part_dir = root.join("recordings/.part");
    let parts_left = part_dir.read_dir().map_or(0, std::iter::Iterator::count);
    assert_eq!(parts_left, 0, "the finalized piece left no .part file");

    let index = record_role::RecordingRuntime::into_writer(runtime)
        .join()
        .expect("the index writer thread joins");
    let rows = index.all_pieces().expect("pieces readable");
    assert_eq!(rows.len(), 1, "the piece's index row was committed");
    assert_eq!(rows[0].camera, "gate");
    assert!(
        root.join(&rows[0].path).is_file(),
        "the committed row names a file on disk"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

fn send_sigterm_and_expect_zero(child: &mut std::process::Child) {
    std::thread::sleep(Duration::from_millis(300));
    if let Ok(Some(status)) = child.try_wait() {
        panic!("the bridge exited before the signal: {status}");
    }
    // kill is a shell builtin on this host, so the signal goes through /bin/sh.
    let delivered = std::process::Command::new("/bin/sh")
        .args(["-c", "kill -TERM \"$0\""])
        .arg(child.id().to_string())
        .status()
        .expect("the signal-delivering shell runs");
    assert!(
        delivered.success(),
        "the shell reported SIGTERM was delivered"
    );
    let started = std::time::Instant::now();
    loop {
        let polled = child.try_wait().expect("child status readable");
        if let Some(status) = polled {
            let elapsed = started.elapsed();
            assert!(
                status.success(),
                "the bridge exited {status} after {} ms",
                elapsed.as_millis()
            );
            assert!(
                elapsed < Duration::from_secs(8),
                "the bridge took {elapsed:?} to exit after SIGTERM"
            );
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the bridge is still running 10 s after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_bridge(
    dir: &Path,
    cameras_json: &str,
    camera_toml: Option<&str>,
    stderr: std::process::Stdio,
) -> std::process::Child {
    let bridge_cfg = dir.join("bridge.json");
    std::fs::write(
        &bridge_cfg,
        format!(
            "{{\"rtsp_bind_addr\":\"127.0.0.1:0\",\"fmp4_ws_bind_addr\":\"127.0.0.1:0\",\"hls_bind_addr\":\"127.0.0.1:0\",\"cameras\":{cameras_json}}}"
        ),
    )
    .expect("bridge config written");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_corvette-media-bridge"));
    command
        .env(
            corvette_media_bridge::config::CONFIG_PATH_ENV_VAR,
            &bridge_cfg,
        )
        .env_remove(corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR)
        .env_remove(corvette_media_bridge::event_consumer::TRACK_EVENTS_SOCKET_ENV_VAR)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(stderr);
    if let Some(toml) = camera_toml {
        command.env(
            corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR,
            toml,
        );
    }
    command.spawn().expect("the bridge binary starts")
}

#[test]
fn the_bridge_process_exits_zero_on_sigterm_without_recording() {
    let dir = temp_root("sigterm-off");
    let mut child = spawn_bridge(&dir, "[]", None, std::process::Stdio::null());
    send_sigterm_and_expect_zero(&mut child);
    std::fs::remove_dir_all(&dir).expect("temp dir removed");
}

#[test]
fn the_bridge_process_exits_zero_on_sigterm_with_recording_configured() {
    // No frame source: the mock camera server carries no real parameter sets
    // (see g2_integration's own note), so no piece opens. What this proves is
    // the recording path's shutdown: record role, index writer thread and all.
    let dir = temp_root("sigterm-on");
    let block_root = dir.join("blocks");
    std::fs::create_dir_all(&block_root).expect("block root created");
    let camera_toml = dir.join("cameras.toml");
    std::fs::write(
        &camera_toml,
        format!(
            "[[cameras]]\nname = \"gate\"\n\n[cameras.source]\nmain = \"rtsp://127.0.0.1:1/\"\n\n[storage.block]\npath = \"{}\"\n",
            block_root.display()
        ),
    )
    .expect("camera toml written");
    let mut child = spawn_bridge(
        &dir,
        r#"[{"name":"gate","host":"127.0.0.1","port":1,"path":"/"}]"#,
        Some(camera_toml.to_str().expect("utf-8 path")),
        std::process::Stdio::null(),
    );
    send_sigterm_and_expect_zero(&mut child);
    assert!(
        block_root.join("index.sqlite").is_file(),
        "the recording index was created while the bridge ran"
    );
    std::fs::remove_dir_all(&dir).expect("temp dir removed");
}

const PANIC_CHILD_ENV: &str = "CORVETTE_SHUTDOWN_PANIC_CHILD";
const PANIC_TOKEN: &str = "maintenance-panic-child";
const PANIC_TEST: &str =
    "a_maintenance_thread_panic_exits_the_process_with_the_notice_and_code_one";

/// A maintenance thread that dies silently would stall retention without a restart; the death notice must write its grammar line and exit nonzero.
#[test]
fn a_maintenance_thread_panic_exits_the_process_with_the_notice_and_code_one() {
    if std::env::var(PANIC_CHILD_ENV).unwrap_or_default() == PANIC_TOKEN {
        let root = temp_root("panic-child");
        let path = root.join("index.sqlite");
        let index = corvette_media_bridge::index::Index::open(&path, &[("front".to_owned(), 4u32)])
            .expect("index opens");
        let maintenance = corvette_media_bridge::index::Index::open_secondary(&path)
            .expect("the companion connection opens");
        let wiring = corvette_media_bridge::index::ExpiryWiring {
            root,
            class_days: std::collections::HashMap::new(),
            enforce: false,
            clock: Box::new(corvette_media_bridge::recorder::PieceRecorder::wall_clock_ms),
            recording_cameras: 0,
            free_space: Box::new(|_root| panic!("the maintenance thread hits its seam")),
        };
        let (_rows, threads) = corvette_media_bridge::gate_pass::spawn_writer_with_gating(
            index,
            maintenance,
            8,
            wiring,
            corvette_media_bridge::coverage::Coverage::new(),
            None,
            corvette_media_bridge::gate_pass::WriterDeath::exit_process_maintenance(),
        )
        .expect("the index threads start");
        threads.maintenance.join().expect(
            "the panic must end the process; returning from the join means the death notice did not exit it",
        );
        std::process::exit(0);
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test binary path"))
        .arg("--exact")
        .arg(PANIC_TEST)
        .arg("--nocapture")
        .env_remove(PANIC_CHILD_ENV)
        .env(PANIC_CHILD_ENV, PANIC_TOKEN)
        .output()
        .expect("the child test runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.trim().is_empty(),
        "the child wrote nothing to stderr; the line check below would be vacuous"
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "the process exits nonzero so the platform restarts it\n{stderr}"
    );
    assert!(
        stderr.lines().any(|line| {
            line.get(9..14) == Some("ERROR")
                && line
                    .get(15..)
                    .is_some_and(|rest| rest.contains("index maintenance panicked; exiting"))
        }),
        "the panic is announced through the one-line grammar: {stderr}"
    );
}

/// The running process writes its stderr only through the one-line grammar, startup and stop lines alike.
#[test]
fn every_line_the_bridge_process_writes_has_the_one_line_shape() {
    let dir = temp_root("shape");
    let block_root = dir.join("blocks");
    std::fs::create_dir_all(&block_root).expect("block root created");
    let camera_toml = dir.join("cameras.toml");
    std::fs::write(
        &camera_toml,
        format!(
            "[[cameras]]\nname = \"gate\"\n\n[cameras.source]\nmain = \"rtsp://127.0.0.1:1/\"\n\n[storage.block]\npath = \"{}\"\n",
            block_root.display()
        ),
    )
    .expect("camera toml written");
    let mut child = spawn_bridge(
        &dir,
        r#"[{"name":"gate","host":"127.0.0.1","port":1,"path":"/"}]"#,
        Some(camera_toml.to_str().expect("utf-8 path")),
        std::process::Stdio::piped(),
    );
    send_sigterm_and_expect_zero(&mut child);
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut stderr, &mut text).expect("stderr readable");
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        !lines.is_empty(),
        "the bridge wrote nothing to stderr; the shape checks below would be vacuous"
    );
    for line in &lines {
        let bytes = line.as_bytes();
        assert!(
            bytes.len() > 25,
            "not `HH:MM:SS LEVEL component sentence`: {line}"
        );
        let shaped = bytes[..2].iter().all(u8::is_ascii_digit)
            && bytes[2] == b':'
            && bytes[3..5].iter().all(u8::is_ascii_digit)
            && bytes[5] == b':'
            && bytes[6..8].iter().all(u8::is_ascii_digit)
            && bytes[8] == b' '
            && matches!(
                bytes.get(9..14),
                Some(b"ERROR" | b"WARN " | b"INFO " | b"DEBUG" | b"TRACE")
            )
            && bytes[14] == b' '
            && bytes[24] == b' ';
        assert!(shaped, "not `HH:MM:SS LEVEL component sentence`: {line}");
    }
    std::fs::remove_dir_all(&dir).expect("temp dir removed");
}
