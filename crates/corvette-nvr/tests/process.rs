//! Runs the real binary and proves the process's signal contract: a first stop signal drains within the budget, a second one exits with code 1 mid-drain.
//! Every child this test starts is held by a Drop guard and the stubs carry a hard ceiling, so nothing outlives the test.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_corvette-nvr");
const DRAIN_BUDGET: Duration = Duration::from_secs(24);
const READY_BUDGET: Duration = Duration::from_secs(15);
const HOLD_MS: u64 = 5000;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("corvette-nvr-proc-{tag}-{}", std::process::id()));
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

fn write_detect_config(dir: &Path) {
    fs::write(dir.join("labels.txt"), "0 person\n").unwrap();
    fs::write(
        dir.join("config.toml"),
        format!(
            "worker_socket = \"{w}\"\nlabels = \"{l}\"\ndeadline_ms = 5000\n\n[media]\nrtsp_bind = \"127.0.0.1:0\"\nfmp4_ws_bind = \"127.0.0.1:0\"\nhls_bind = \"127.0.0.1:0\"\n\n[[cameras]]\nname = \"front\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\n",
            w = dir.join("worker.sock").display(),
            l = dir.join("labels.txt").display(),
        ),
    )
    .unwrap();
}

struct ProcessGuard {
    child: Option<Child>,
}

// Covers a failed assertion on the way out: the child is killed and waited, bounded so a stuck kill cannot hang the run.
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

fn base_args(dir: &Path) -> Vec<String> {
    let ffmpeg = executable(dir, "fake-ffmpeg", "#!/bin/sh\nexec sleep 5\n");
    vec![
        "--config".to_owned(),
        dir.join("config.toml").display().to_string(),
        "--socket".to_owned(),
        dir.join("service.sock").display().to_string(),
        "--ipc-socket".to_owned(),
        dir.join("ipc").join("ipc.sock").display().to_string(),
        "--ffmpeg".to_owned(),
        ffmpeg.display().to_string(),
        "--restream-address".to_owned(),
        "127.0.0.1:8554".to_owned(),
        "--stop-timeout-ms".to_owned(),
        "2000".to_owned(),
    ]
}

fn spawn_nvr(dir: &Path, extra_args: &[&str], drain_hold_ms: Option<u64>) -> Child {
    let mut command = Command::new(BIN);
    command
        .env(
            corvette_nvr::api_server::SOCKET_PATH_ENV,
            dir.join("api.sock"),
        )
        .env_remove(corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR)
        .env_remove("CORVETTE_DETECTION_SOCKET")
        .env_remove("CORVETTE_IPC_SOCKET")
        .args(base_args(dir))
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(hold) = drain_hold_ms {
        command.env("CORVETTE_NVR_DRAIN_HOLD_MS", hold.to_string());
    }
    command.spawn().expect("the nvr starts")
}

fn wait_file(child: &mut Child, path: &Path) {
    let end = Instant::now() + READY_BUDGET;
    while !path.exists() {
        assert!(
            Instant::now() < end,
            "timed out waiting for {}",
            path.display()
        );
        assert!(
            child.try_wait().expect("status readable").is_none(),
            "the nvr exited while waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Harness {
    dir: PathBuf,
    guard: ProcessGuard,
    _stub: ProcessGuard,
}

impl Harness {
    fn start(tag: &str, drain_hold_ms: Option<u64>) -> Self {
        let dir = temp_dir(tag);
        write_detect_config(&dir);
        let stub = Command::new(env!("CARGO_BIN_EXE_stub-worker"))
            .arg(dir.join("worker.sock"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the stub worker starts");
        let child = spawn_nvr(&dir, &["--dial-only"], drain_hold_ms);
        let mut harness = Self {
            dir,
            guard: ProcessGuard { child: Some(child) },
            _stub: ProcessGuard { child: Some(stub) },
        };
        let api_socket = harness.dir.join("api.sock");
        let status_socket = harness.dir.join("service.sock");
        let ipc_socket = harness.dir.join("ipc").join("ipc.sock");
        wait_file(harness.child(), &api_socket);
        wait_file(harness.child(), &status_socket);
        wait_file(harness.child(), &ipc_socket);
        harness
    }

    const fn child(&mut self) -> &mut Child {
        self.guard.child.as_mut().expect("the child is still held")
    }

    fn send_signal(&self, signal: i32) {
        let child = self.guard.child.as_ref().expect("the child is still held");
        // SAFETY: the pid belongs to the child process this test spawned and owns.
        let sent = unsafe { libc::kill(child.id() as libc::pid_t, signal) };
        assert_eq!(sent, 0, "sending the stop signal");
    }

    fn wait_exit(&mut self, budget: Duration) -> ExitStatus {
        let started = Instant::now();
        loop {
            if let Some(status) = self.child().try_wait().expect("status readable") {
                return status;
            }
            assert!(
                started.elapsed() < budget,
                "the nvr is still running after {budget:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_stop_signal_drains_every_component_and_exits_zero() {
    let mut harness = Harness::start("clean", None);
    let started = Instant::now();
    harness.send_signal(libc::SIGTERM);
    let status = harness.wait_exit(DRAIN_BUDGET);
    println!("drain took {:?}", started.elapsed());
    assert!(status.success(), "the nvr exited {status}");
    assert!(
        !harness.dir.join("api.sock").exists(),
        "api socket unlinked"
    );
    assert!(
        !harness.dir.join("service.sock").exists(),
        "status socket unlinked"
    );
    assert!(
        !harness.dir.join("ipc").join("ipc.sock").exists(),
        "ipc socket unlinked"
    );
    let _ = fs::remove_dir_all(&harness.dir);
}

#[test]
fn a_second_stop_signal_during_the_drain_exits_with_code_one() {
    // The hold stops the drain after the bridge step for HOLD_MS, so the second signal lands mid-drain without racing it.
    let mut harness = Harness::start("twice", Some(HOLD_MS));
    harness.send_signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(HOLD_MS / 10));
    assert!(
        harness
            .child()
            .try_wait()
            .expect("status readable")
            .is_none(),
        "the held drain released early"
    );
    harness.send_signal(libc::SIGTERM);
    let status = harness.wait_exit(Duration::from_secs(5));
    assert_eq!(status.code(), Some(1), "a second stop signal forces code 1");
    let _ = fs::remove_dir_all(&harness.dir);
}

#[test]
fn the_binary_passes_worker_flags_through_so_the_worker_child_starts() {
    let dir = temp_dir("worker-passthrough");
    write_detect_config(&dir);
    let marker = dir.join("worker-ran");
    let worker = executable(
        &dir,
        "marker-worker",
        &format!("#!/bin/sh\ntouch {}\n", marker.display()),
    );
    let mut guard = ProcessGuard {
        child: Some(spawn_nvr(
            &dir,
            &[
                "--worker",
                worker.to_str().unwrap(),
                "--worker-param",
                "/w.param",
                "--worker-bin",
                "/w.bin",
                "--worker-max-deadline-ms",
                "5000",
            ],
            None,
        )),
    };
    wait_file(guard.child.as_mut().expect("the child is held"), &marker);
    assert!(
        marker.exists(),
        "the worker flags reached the detection service and a worker child started"
    );
    // The stop signal drains the service, which ends the worker it supervises.
    let pid = guard.child.as_ref().expect("the child is held").id();
    // SAFETY: the pid belongs to the child process this test spawned and owns.
    let sent = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(sent, 0, "sending the stop signal");
    let status = guard.wait_exit_child(Duration::from_secs(30));
    assert!(
        status.success(),
        "the drain after a spawned worker exits zero: {status}"
    );
    let _ = fs::remove_dir_all(&dir);
}

impl ProcessGuard {
    fn wait_exit_child(&mut self, budget: Duration) -> ExitStatus {
        let started = Instant::now();
        let child = self.child.as_mut().expect("the child is held");
        loop {
            if let Some(status) = child.try_wait().expect("status readable") {
                return status;
            }
            assert!(started.elapsed() < budget, "the child is still running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn a_failed_bridge_start_leaves_no_stale_api_socket() {
    // rtsp_bind is an unroutable test-net address, so the bridge fails to bind after the api socket was claimed.
    let dir = temp_dir("bstart");
    write_detect_config(&dir);
    let toml = fs::read_to_string(dir.join("config.toml")).unwrap();
    fs::write(
        dir.join("config.toml"),
        toml.replace(
            "rtsp_bind = \"127.0.0.1:0\"",
            "rtsp_bind = \"192.0.2.1:9554\"",
        ),
    )
    .unwrap();
    let mut guard = ProcessGuard {
        child: Some(spawn_nvr(&dir, &["--dial-only"], None)),
    };
    let status = guard.wait_exit_child(READY_BUDGET);
    assert!(
        !status.success(),
        "the bridge bind failure must not exit zero"
    );
    assert!(
        !dir.join("api.sock").exists(),
        "the startup failure unlinks the api socket it created"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Writes the camera file with kernel-chosen [media] ports; returns the HLS port to probe.
fn write_registered_config(dir: &Path) -> u16 {
    fs::write(dir.join("labels.txt"), "0 person\n").unwrap();
    let rtsp_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let fmp4_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hls_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rtsp_port = rtsp_listener.local_addr().unwrap().port();
    let fmp4_port = fmp4_listener.local_addr().unwrap().port();
    let hls_port = hls_listener.local_addr().unwrap().port();
    drop([rtsp_listener, fmp4_listener, hls_listener]);
    fs::write(
        dir.join("config.toml"),
        format!(
            "worker_socket = \"{w}\"\nlabels = \"{l}\"\ndeadline_ms = 5000\n\n[media]\nrtsp_bind = \"127.0.0.1:{rtsp_port}\"\nfmp4_ws_bind = \"127.0.0.1:{fmp4_port}\"\nhls_bind = \"127.0.0.1:{hls_port}\"\n\n[[cameras]]\nname = \"front\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\nsource = {{ main = {{ host = \"127.0.0.1\", port = 1 }}, sub = {{ host = \"127.0.0.1\", port = 1 }} }}\n",
            w = dir.join("worker.sock").display(),
            l = dir.join("labels.txt").display(),
        ),
    )
    .unwrap();
    hls_port
}

fn hls_get(hls_port: u16, path: &str) -> String {
    use std::io::{Read, Write};
    // The disallowed TcpStream::connect is banned for the RTSP session crate's
    // tokio tasks; this sync test process uses the timed variant, no bypass.
    let hls_addr = std::net::SocketAddr::from(([127, 0, 0, 1], hls_port));
    for _ in 0..100 {
        if let Ok(mut stream) =
            std::net::TcpStream::connect_timeout(&hls_addr, Duration::from_millis(500))
        {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let request = format!("GET {path} HTTP/1.0\r\nHost: test\r\nConnection: close\r\n\r\n");
            if stream.write_all(request.as_bytes()).is_ok() {
                let mut text = String::new();
                let _ = stream.read_to_string(&mut text);
                return text;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the HLS server never answered on port {hls_port}");
}

#[test]
fn the_bridge_serves_the_camera_and_sub_registrations_from_the_file() {
    let dir = temp_dir("register");
    let hls_port = write_registered_config(&dir);
    let stub = Command::new(env!("CARGO_BIN_EXE_stub-worker"))
        .arg(dir.join("worker.sock"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the stub worker starts");
    let _stub = ProcessGuard { child: Some(stub) };
    let mut guard = ProcessGuard {
        child: Some(spawn_nvr(&dir, &["--dial-only"], None)),
    };
    wait_file(
        guard.child.as_mut().expect("the nvr is held"),
        &dir.join("api.sock"),
    );
    assert!(
        hls_get(hls_port, "/front/playlist.m3u8").contains("#EXTM3U"),
        "main registered as front"
    );
    assert!(
        hls_get(hls_port, "/front_sub/playlist.m3u8").contains("#EXTM3U"),
        "sub registered as front_sub"
    );
    assert!(
        hls_get(hls_port, "/nothing/playlist.m3u8").contains("404"),
        "an unlisted name serves nothing"
    );
    let pid = guard.child.as_ref().expect("the nvr is held").id();
    // SAFETY: the pid belongs to the child process this test spawned and owns.
    let sent = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(sent, 0, "sending the stop signal");
    let status = guard.wait_exit_child(Duration::from_secs(30));
    assert!(
        status.success(),
        "the drain after the registered start exits zero: {status}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_config_flag_refuses_naming_the_flag() {
    let dir = temp_dir("noconfig");
    write_detect_config(&dir);
    let mut args = base_args(&dir);
    args.remove(0);
    args.remove(0);
    let output = Command::new(BIN)
        .env(
            corvette_nvr::api_server::SOCKET_PATH_ENV,
            dir.join("api.sock"),
        )
        .env_remove(corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR)
        .env_remove("CORVETTE_DETECTION_SOCKET")
        .env_remove("CORVETTE_IPC_SOCKET")
        .args(&args)
        .output()
        .expect("the nvr runs");
    assert!(
        !output.status.success(),
        "a missing --config refuses startup"
    );
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        shown.contains("--config"),
        "the refusal names the flag: {shown}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn an_invalid_camera_file_refuses_without_quoting_a_line() {
    let dir = temp_dir("badfile");
    fs::write(dir.join("config.toml"), "not valid toml = =\n").unwrap();
    let output = Command::new(BIN)
        .env(
            corvette_nvr::api_server::SOCKET_PATH_ENV,
            dir.join("api.sock"),
        )
        .env_remove(corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR)
        .env_remove("CORVETTE_DETECTION_SOCKET")
        .env_remove("CORVETTE_IPC_SOCKET")
        .args(base_args(&dir))
        .arg("--dial-only")
        .output()
        .expect("the nvr runs");
    assert!(!output.status.success(), "an invalid camera file refuses");
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(shown.contains("invalid TOML"), "{shown}");
    assert!(
        !shown.contains("not valid toml"),
        "no file line is quoted: {shown}"
    );
    assert!(
        shown.contains(&dir.join("config.toml").display().to_string()),
        "the refusal names the path: {shown}"
    );
    let _ = fs::remove_dir_all(&dir);
}
