//! The privacy switch state file: the real detection service started twice over one
//! temporary data directory, and the api boot values the fallback reads there.

use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use corvette_nvr::api_source::from_camera_file;
use corvette_nvr::detect::state_path_in;
use corvette_nvr::detect::{AccessConfig, CameraConfig, Config, DEFAULT_RENDER_NODE, Decode};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_corvette-detect-service");
const STATUS: &str = "/corvette/api/v1/detection/status";
const WAIT: Duration = Duration::from_secs(15);

fn temp_dir(tag: &str) -> PathBuf {
    static UNIQUE: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "corvette-enabled-state-{tag}-{}-{}",
        std::process::id(),
        UNIQUE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("data")).unwrap();
    dir
}

fn write_fixtures(dir: &Path) {
    fs::write(dir.join("labels.txt"), "0 person\n").unwrap();
    let text = format!(
        "worker_socket = \"{w}\"\nlabels = \"{l}\"\ndeadline_ms = 5000\n\n[[cameras]]\nname = \"front\"\nwidth = 160\nheight = 120\nfps = 5\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n\n[[cameras]]\nname = \"back\"\nwidth = 160\nheight = 120\nfps = 5\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n",
        w = dir.join("worker.sock").display(),
        l = dir.join("labels.txt").display(),
    );
    fs::write(dir.join("config.toml"), text).unwrap();
    let stub = dir.join("fake-ffmpeg");
    fs::write(&stub, "#!/bin/sh\nexec sleep 30\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    let worker = dir.join("fake-worker");
    fs::write(&worker, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();
}

fn start(dir: &Path, tag: &str) -> Child {
    let log = fs::File::create(dir.join(format!("stderr-{tag}.log"))).unwrap();
    let child = Command::new(BIN)
        .env_remove("CORVETTE_DETECTION_SOCKET")
        .env_remove("CORVETTE_IPC_SOCKET")
        .arg("--config")
        .arg(dir.join("config.toml"))
        .arg("--socket")
        .arg(dir.join("service.sock"))
        .arg("--ipc-socket")
        .arg(dir.join("ipc").join("ipc.sock"))
        .arg("--ffmpeg")
        .arg(dir.join("fake-ffmpeg"))
        .arg("--restream-address")
        .arg("127.0.0.1:8554")
        .arg("--worker")
        .arg(dir.join("fake-worker"))
        .arg("--worker-param")
        .arg(dir.join("param"))
        .arg("--worker-bin")
        .arg(dir.join("bin"))
        .arg("--worker-max-deadline-ms")
        .arg("5000")
        .arg("--enabled-state")
        .arg(state_path_in(&dir.join("data")))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    let socket = ipc_socket(dir);
    wait_until("the ipc socket", || socket.exists());
    child
}

fn stop(child: Child) {
    let mut child = child;
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_until(what: &str, mut probe: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !probe() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ipc_socket(dir: &Path) -> PathBuf {
    dir.join("ipc").join("ipc.sock")
}

fn connect_ipc(dir: &Path) -> std::os::unix::net::UnixStream {
    let socket = ipc_socket(dir);
    let end = Instant::now() + WAIT;
    loop {
        match std::os::unix::net::UnixStream::connect(&socket) {
            Ok(stream) => return stream,
            Err(err) if Instant::now() < end => {
                let _ = err;
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => panic!("{}: {err}", socket.display()),
        }
    }
}

fn exchange(dir: &Path, request: &[u8]) -> (u16, String) {
    let mut stream = connect_ipc(dir);
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request).unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("a head and a body");
    let code: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (code, body.to_owned())
}

fn post_enabled(dir: &Path, camera: &str, enabled: bool) -> (u16, String) {
    let body = format!("{{\"enabled\":{enabled}}}");
    let request = format!(
        "POST /corvette/api/v1/cameras/{camera}/enabled HTTP/1.1\r\nHost: service\r\nRemote-User: operator\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    exchange(dir, request.as_bytes())
}

fn status_body(dir: &Path) -> String {
    let (code, body) = exchange(
        dir,
        format!("GET {STATUS} HTTP/1.1\r\nHost: service\r\nConnection: close\r\n\r\n").as_bytes(),
    );
    assert_eq!(code, 200);
    body
}

fn is_on(body: &str, camera: &str) -> bool {
    let value: Value = serde_json::from_str(body).expect("a status body");
    let entry = value["cameras"]
        .as_array()
        .expect("a camera list")
        .iter()
        .find(|entry| entry["camera"] == camera)
        .unwrap_or_else(|| panic!("camera {camera} in the status answer"));
    entry["state"].as_str().expect("a state") != "off"
}

fn read_state(dir: &Path) -> Value {
    let text = fs::read_to_string(state_path_in(&dir.join("data"))).expect("the state file");
    serde_json::from_str(&text).expect("a switch map")
}

fn write_state(dir: &Path, text: &str) {
    fs::write(state_path_in(&dir.join("data")), text).unwrap();
}

#[test]
fn a_toggle_off_survives_a_restart_and_the_camera_file_stays_as_written() {
    let dir = temp_dir("restart");
    write_fixtures(&dir);
    let camera_file_before = fs::read(dir.join("config.toml")).unwrap();
    let first = start(&dir, "first");
    let (code, body) = post_enabled(&dir, "front", false);
    assert_eq!(
        (code, body.as_str()),
        (200, "{\"camera\":\"front\",\"enabled\":false}")
    );
    assert_eq!(read_state(&dir), json!({"back": true, "front": false}));
    stop(first);
    let second = start(&dir, "second");
    let body = status_body(&dir);
    assert!(
        !is_on(&body, "front"),
        "front must start off from the state file"
    );
    assert!(is_on(&body, "back"), "back keeps its camera-file value");
    stop(second);
    assert_eq!(
        fs::read(dir.join("config.toml")).unwrap(),
        camera_file_before
    );
}

#[test]
fn a_state_directory_that_refuses_the_write_answers_service_unavailable_and_changes_nothing() {
    let dir = temp_dir("read-only");
    write_fixtures(&dir);
    let child = start(&dir, "first");
    assert!(is_on(&status_body(&dir), "front"));
    fs::set_permissions(dir.join("data"), fs::Permissions::from_mode(0o555)).unwrap();
    let (code, body) = post_enabled(&dir, "front", false);
    assert_eq!(
        (code, body.as_str()),
        (503, "{\"reason\":\"state_write_failed\"}")
    );
    assert!(
        is_on(&status_body(&dir), "front"),
        "the camera keeps its previous state"
    );
    fs::set_permissions(dir.join("data"), fs::Permissions::from_mode(0o755)).unwrap();
    let left: Vec<String> = fs::read_dir(dir.join("data"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        left.is_empty(),
        "no temp or state file survives the failed write: {left:?}"
    );
    let (code, _) = post_enabled(&dir, "front", false);
    assert_eq!(
        code, 200,
        "the same toggle lands once the write is possible again"
    );
    stop(child);
}

#[test]
fn a_missing_or_incomplete_state_file_leaves_the_camera_file_values_in_place() {
    let dir = temp_dir("missing-entry");
    write_fixtures(&dir);
    let child = start(&dir, "first");
    let body = status_body(&dir);
    assert!(
        is_on(&body, "front") && is_on(&body, "back"),
        "no file: both cameras keep the camera-file value"
    );
    stop(child);
    write_state(&dir, "{\"front\":false}");
    let child = start(&dir, "second");
    let body = status_body(&dir);
    assert!(!is_on(&body, "front"));
    assert!(
        is_on(&body, "back"),
        "an entry for no other camera changes nothing else"
    );
    stop(child);
    fs::remove_file(state_path_in(&dir.join("data"))).unwrap();
    let child = start(&dir, "third");
    let body = status_body(&dir);
    assert!(
        is_on(&body, "front"),
        "removing the state file returns every camera to the camera file"
    );
    stop(child);
}

#[test]
fn an_unreadable_state_file_starts_every_camera_off_with_one_logged_line_and_writes_nothing() {
    let dir = temp_dir("fail-closed");
    write_fixtures(&dir);
    write_state(&dir, "not a switch map");
    let before = fs::read(state_path_in(&dir.join("data"))).unwrap();
    let child = start(&dir, "first");
    let body = status_body(&dir);
    assert!(
        !is_on(&body, "front") && !is_on(&body, "back"),
        "a fail-closed start leaves every camera off"
    );
    stop(child);
    let log = fs::read_to_string(dir.join("stderr-first.log")).unwrap();
    assert_eq!(
        log.lines()
            .filter(|line| {
                line.contains("ERROR detect") && line.contains("service: enabled-state-fail-closed")
            })
            .count(),
        1,
        "{log}"
    );
    assert_eq!(
        fs::read(state_path_in(&dir.join("data"))).unwrap(),
        before,
        "startup rewrites nothing"
    );
    let child = start(&dir, "second");
    let (code, _) = post_enabled(&dir, "front", true);
    assert_eq!(code, 200);
    assert_eq!(
        read_state(&dir),
        json!({"back": false, "front": true}),
        "the first write records every camera's current state"
    );
    stop(child);
}

#[test]
fn an_entry_for_a_camera_not_in_the_camera_file_is_ignored_and_dropped_at_the_next_write() {
    let dir = temp_dir("unknown-camera");
    write_fixtures(&dir);
    write_state(&dir, "{\"back\":false,\"ghost\":true}");
    let child = start(&dir, "first");
    let body = status_body(&dir);
    assert!(
        !is_on(&body, "back") && is_on(&body, "front"),
        "the unknown entry changes no startup outcome"
    );
    let (code, _) = post_enabled(&dir, "front", false);
    assert_eq!(code, 200);
    assert_eq!(
        read_state(&dir),
        json!({"back": false, "front": false}),
        "the next write drops the unknown entry"
    );
    stop(child);
}

fn api_camera_config(enabled: bool) -> Config {
    let camera = |name: &str| CameraConfig {
        track: vec!["person".to_owned()],
        alert_labels: vec!["person".to_owned(), "car".to_owned()],
        name: name.to_owned(),
        display: name.to_owned(),
        order: 0,
        width: 640,
        height: 480,
        fps: 5,
        decode: Decode::Cpu,
        render_node: DEFAULT_RENDER_NODE.to_owned(),
        enabled,
        confirm_threshold: 0.7,
        area: None,
        source: None,
    };
    Config {
        worker_socket: PathBuf::from("/unused/worker.sock"),
        labels: PathBuf::from("/unused/labels.txt"),
        deadline: Duration::from_secs(1),
        access: Some(AccessConfig {
            roles: json!({"admin": []}),
        }),
        media: None,
        cameras: vec![camera("front"), camera("back")],
        mqtt: None,
        web: None,
        log: corvette_nvr::detect::LogConfig::default(),
    }
}

async fn boot_values(state_text: Option<&str>) -> Value {
    let dir = temp_dir("api-boot");
    let state_path = state_path_in(&dir.join("data"));
    match state_text {
        Some(text) => fs::write(&state_path, text).unwrap(),
        None => {
            let _ = fs::remove_file(&state_path);
        }
    }
    let config = Arc::new(
        ConfigSource::with_config(
            from_camera_file(&api_camera_config(true)),
            "unused".to_owned(),
        )
        .with_enabled_state_path(state_path),
    );
    let socket = dir.join("api.sock");
    let server =
        ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &dir.join("absent.db")).expect("bind");
    let path = server.socket_path().to_path_buf();
    let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
    let request = b"GET /corvette/api/v1/cameras HTTP/1.0\r\nRemote-User: alice\r\nRemote-Role: admin\r\n\r\n";
    let answer = exchange_over_socket(&path, request).await;
    handle.abort();
    let (_head, body) = answer.split_once("\r\n\r\n").expect("a head and a body");
    let list: Value = serde_json::from_str(body).expect("a camera list");
    let mut flags = serde_json::Map::new();
    for entry in list["cameras"].as_array().unwrap() {
        flags.insert(
            entry["name"].as_str().unwrap().to_owned(),
            entry["enabled"].clone(),
        );
    }
    Value::Object(flags)
}

async fn exchange_over_socket(socket: &Path, request: &[u8]) -> String {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut stream, request)
        .await
        .unwrap();
    let mut response = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response)
        .await
        .unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn the_status_fallback_boot_value_is_the_state_entry_else_the_camera_file_value() {
    assert_eq!(
        boot_values(Some("{\"front\":false}")).await,
        json!({"front": false, "back": true})
    );
    assert_eq!(
        boot_values(None).await,
        json!({"front": true, "back": true})
    );
}

#[tokio::test]
async fn an_unreadable_state_file_makes_the_boot_value_off_for_every_camera() {
    assert_eq!(
        boot_values(Some("not a switch map")).await,
        json!({"front": false, "back": false})
    );
}
