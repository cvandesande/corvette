// Tests may unwrap, expect and index: `docs/standards/STYLE.md` states
// "Tests may unwrap, expect and index", and the crate lints do not forbid them.
use corvette_detect_proto::{HEADER_LEN, Reply, Request, Row, parse_header};
use corvette_nvr::detect_service::{DetectionHandle, ToggleError, run_until_with_ready};
use std::ffi::OsString;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::watch;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "corvette-detect-handle-{tag}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn write_config(dir: &Path) {
    fs::write(dir.join("labels.txt"), "0 person\n").unwrap();
    let text = format!(
        "worker_socket = \"{w}\"\nlabels = \"{l}\"\ndeadline_ms = 5000\n\n[[cameras]]\nname = \"front\"\nwidth = 160\nheight = 120\nfps = 5\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n",
        w = dir.join("worker.sock").display(),
        l = dir.join("labels.txt").display(),
    );
    fs::write(dir.join("config.toml"), text).unwrap();
}

// Streams 160x120 YUV420p frames for a bounded time, ending when its reader is gone.
fn streaming_ffmpeg(dir: &Path) -> PathBuf {
    executable(
        dir,
        "stream-ffmpeg",
        "#!/bin/sh\nhead -c 14400000 /dev/zero | tr '\\0' '\\200'\n",
    )
}

// Answers every infer request with one confirmed person, the reply shape `tests/../corvette-detect` fixtures use.
fn answer_worker(dir: &Path) {
    let listener = StdUnixListener::bind(dir.join("worker.sock")).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            thread::spawn(move || {
                loop {
                    let mut header = [0u8; HEADER_LEN];
                    if stream.read_exact(&mut header).is_err() {
                        break;
                    }
                    let Ok(parsed) = parse_header(&header) else {
                        break;
                    };
                    let mut body = vec![0u8; parsed.body_len];
                    if stream.read_exact(&mut body).is_err() {
                        break;
                    }
                    let mut request = header.to_vec();
                    request.extend_from_slice(&body);
                    let Ok(Request::InferRequest { id, .. }) = Request::decode(&request) else {
                        break;
                    };
                    let reply = Reply::Rows {
                        id,
                        worker_ms: 0,
                        rows: vec![Row {
                            class_id: 0,
                            score: 0.9,
                            y_min: 0.25,
                            x_min: 0.25,
                            y_max: 0.75,
                            x_max: 0.75,
                        }],
                    };
                    if stream.write_all(&reply.encode().unwrap()).is_err() {
                        break;
                    }
                }
            });
        }
    });
}

struct StopGuard {
    trigger: watch::Sender<bool>,
    runner: Option<thread::JoinHandle<()>>,
}

// Covers a failed assertion: the stop handle ends the library call, whose own drain stops worker and cameras.
impl Drop for StopGuard {
    fn drop(&mut self) {
        let _ = self.trigger.send(true);
        let Some(runner) = self.runner.take() else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(5);
        while !runner.is_finished() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        if runner.is_finished() {
            let _ = runner.join();
        }
    }
}

#[test]
fn the_detection_handle_toggles_snapshots_subscribes_and_ends_with_the_service() {
    let dir = temp_dir("handle");
    write_config(&dir);
    answer_worker(&dir);
    let ffmpeg = streaming_ffmpeg(&dir);
    let socket = dir.join("service.sock");
    let ipc_socket = dir.join("ipc").join("ipc.sock");
    let args: Vec<OsString> = [
        "--config",
        dir.join("config.toml").to_str().unwrap(),
        "--socket",
        socket.to_str().unwrap(),
        "--ipc-socket",
        ipc_socket.to_str().unwrap(),
        "--ffmpeg",
        ffmpeg.to_str().unwrap(),
        "--restream-address",
        "127.0.0.1:8554",
        "--stop-timeout-ms",
        "2000",
        "--dial-only",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let (trigger, stop) = watch::channel(false);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let runner = thread::spawn(move || {
        let code = run_until_with_ready(&args, None, None, |_name| None, stop, Some(ready_tx));
        let _ = done_tx.send(code);
    });
    let _guard = StopGuard {
        trigger: trigger.clone(),
        runner: Some(runner),
    };
    let handle: DetectionHandle = ready_rx
        .blocking_recv()
        .expect("the handle arrives before the first request is served");
    assert_eq!(
        handle.enabled_snapshot(),
        vec![("front".to_owned(), true)],
        "the configured camera is live"
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let stream = handle.subscribe_tracks().expect("a free queue");
    let line = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(15), stream.next_line())
            .await
            .ok()
            .flatten()
    });
    let line = line.expect("the camera's track line reaches the handle subscription");
    assert!(
        String::from_utf8_lossy(&line).contains("front"),
        "the line names the camera: {line:?}"
    );

    let toggled = rt.block_on(handle.set_enabled("front", false, "handle-user"));
    assert!(matches!(toggled, Ok(outcome) if !outcome.enabled));
    assert_eq!(handle.enabled_snapshot(), vec![("front".to_owned(), false)]);
    let back = rt.block_on(handle.set_enabled("front", true, "handle-user"));
    assert!(matches!(back, Ok(outcome) if outcome.enabled));
    assert_eq!(handle.enabled_snapshot(), vec![("front".to_owned(), true)]);

    trigger.send(true).unwrap();
    let code = done_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("the library call returned after the handle");
    assert_eq!(code, ExitCode::SUCCESS);
    let after = rt.block_on(handle.set_enabled("front", false, "handle-user"));
    assert!(matches!(after, Err(ToggleError::Stopping)));
    assert!(
        handle.subscribe_tracks().is_none(),
        "no new queue after the end"
    );
    let drained = rt.block_on(stream.next_line());
    assert!(
        drained.is_none(),
        "the open subscription closed with the service"
    );
    handle.release_tracks(&stream);
    let _ = fs::remove_dir_all(&dir);
}
