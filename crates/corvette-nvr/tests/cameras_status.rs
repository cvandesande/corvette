//! Tests the camera status route against a fixture backing serving config and a replaceable
//! detection status answer, with captures driven through a stub decoder and a window cell.

use corvette_api::{CameraEntry, ErrorBody, FrigateConfig};
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::window_still::{DECODE_DEADLINE, PictureBytes, WindowStills};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};

use tokio::task::JoinHandle;

/// Long enough that every request in one test shares a single config fetch.
const CACHE_TTL: Duration = Duration::from_mins(5);

const STATUS_PATH: &str = "/corvette/api/v1/cameras/status";

/// Env var that makes the streak child test run its work instead of resting.
const STREAK_CHILD_ENV: &str = "CORVETTE_STATUS_STREAK_CHILD";

/// Tables as crates/corvette-media-bridge/src/index.rs:14-29 creates them.
const INDEX_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pieces (
    camera TEXT NOT NULL,
    seq INTEGER NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    duration_s REAL NOT NULL,
    path TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    codec TEXT NOT NULL,
    upload_state TEXT NOT NULL DEFAULT 'local',
    PRIMARY KEY (camera, seq)
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    handle: JoinHandle<()>,
    /// The request line of every request the backing received.
    backing: Arc<Mutex<Vec<String>>>,
    /// The exact bytes the detection fixture answers a status request with.
    detection: Arc<Mutex<Vec<u8>>>,
    /// The request line of every request the detection fixture received.
    detection_lines: Arc<Mutex<Vec<String>>>,
    /// The exact bytes the backing answers `GET /api/config` with.
    config: Arc<Mutex<Vec<u8>>>,
    /// The bytes the window holds for every camera; a run starting with FAIL fails the stub decoder.
    still: Arc<Mutex<Vec<u8>>>,
    clock: Arc<AtomicU64>,
}

impl TestEnv {
    async fn start(tag: &str) -> Self {
        let detection = Arc::new(Mutex::new(default_detection()));
        let config = Arc::new(Mutex::new(config_response(&fixture_config())));
        let still = Arc::new(Mutex::new(default_still()));
        let (addr, backing) = start_backing(Arc::clone(&config)).await;
        Self::build(tag, addr, backing, detection, config, still)
    }

    /// A server whose configuration address accepts no connection at all.
    async fn start_refused_config(tag: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("reserve an address");
        let addr = listener.local_addr().expect("reserved address").to_string();
        drop(listener);
        let detection = Arc::new(Mutex::new(default_detection()));
        let config = Arc::new(Mutex::new(config_response(&fixture_config())));
        let still = Arc::new(Mutex::new(default_still()));
        let backing = Arc::new(Mutex::new(Vec::new()));
        Self::build(tag, addr, backing, detection, config, still)
    }

    fn build(
        tag: &str,
        addr: String,
        backing: Arc<Mutex<Vec<String>>>,
        detection: Arc<Mutex<Vec<u8>>>,
        config: Arc<Mutex<Vec<u8>>>,
        still: Arc<Mutex<Vec<u8>>>,
    ) -> Self {
        let clock = Arc::new(AtomicU64::new(1000));
        let dir = unique_dir(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test directory");
        let socket = dir.join("api.sock");
        let db_path = dir.join("frigate.db");
        let decoder = dir.join("stub-ffmpeg.sh");
        std::fs::write(
            &decoder,
            "#!/bin/sh\nin=$(cat)\ncase \"$in\" in\nFAIL*) exit 1 ;;\nesac\nprintf '\\377\\330\\377\\340 status stub jpeg'\n",
        )
        .expect("write decoder stub");
        std::fs::set_permissions(&decoder, std::fs::Permissions::from_mode(0o755))
            .expect("chmod decoder stub");
        let window = Arc::clone(&still);
        let source_bytes: PictureBytes = Arc::new(move |_camera| {
            let bytes = window.lock().expect("still cell").clone();
            (!bytes.is_empty()).then_some(bytes)
        });
        // A zero fresh window re-decodes every request, so a flipped cell takes effect at once.
        let stills = Arc::new(WindowStills::new(
            &decoder,
            Duration::ZERO,
            DECODE_DEADLINE,
            HashMap::new(),
            source_bytes,
        ));
        let detection_socket = dir.join("detection.sock");
        let detection_lines = serve_detection_fixture(&detection_socket, Arc::clone(&detection));
        let source = Arc::new(ConfigSource::new(addr, CACHE_TTL));
        let server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, source, &db_path)
            .expect("bind")
            .with_clock({
                let clock = Arc::clone(&clock);
                move || Duration::from_secs(clock.load(Ordering::Relaxed)).as_secs_f64()
            })
            .with_index_path(&dir.join("index.sqlite"))
            .with_window_stills(stills)
            .with_detection_socket(detection_socket);
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            handle,
            backing,
            detection,
            detection_lines,
            config,
            still,
            clock,
        }
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn set_rates(&self, cameras: &[(&str, Option<f64>)]) {
        *self.detection.lock().expect("detection cell") =
            detection_response(&detection_body(cameras));
    }

    fn set_detection_raw(&self, raw: &[u8]) {
        *self.detection.lock().expect("detection cell") = raw.to_vec();
    }

    fn set_still_raw(&self, raw: &[u8]) {
        *self.still.lock().expect("still cell") = raw.to_vec();
    }

    fn set_config_raw(&self, raw: &[u8]) {
        *self.config.lock().expect("config cell") = raw.to_vec();
    }

    fn set_clock(&self, seconds: u64) {
        self.clock.store(seconds, Ordering::Relaxed);
    }

    /// Writes piece-length meta and pieces of `(camera, start_ms, end_ms)` into the server's index.
    fn seed_index(&self, piece_seconds: &[(&str, i64)], pieces: &[(&str, i64, i64)]) {
        let index = Connection::open(self.dir.join("index.sqlite")).expect("create index");
        index
            .execute_batch(INDEX_SCHEMA)
            .expect("create index schema");
        for (camera, seconds) in piece_seconds {
            index
                .execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                    params![format!("piece_seconds:{camera}"), seconds.to_string()],
                )
                .expect("insert piece length");
        }
        for (n, (camera, start, end)) in pieces.iter().enumerate() {
            let seq = i64::try_from(n).expect("piece count fits i64") + 1;
            index
                .execute(
                    "INSERT INTO pieces \
                     (camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 'h264')",
                    params![
                        camera,
                        seq,
                        start,
                        end,
                        1.0,
                        format!("/{camera}/{start}.mp4")
                    ],
                )
                .expect("insert piece");
        }
    }

    fn detection_request_lines(&self) -> Vec<String> {
        self.detection_lines
            .lock()
            .expect("detection log")
            .iter()
            .filter(|line| line.starts_with("GET /corvette/api/v1/detection/status"))
            .cloned()
            .collect()
    }

    fn backing_request_lines(&self) -> Vec<String> {
        self.backing.lock().expect("backing log").clone()
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-cameras-status-test-{}-{tag}-{id}",
        std::process::id()
    ))
}

fn get(path: &str, headers: &[&str]) -> Vec<u8> {
    let mut request = format!("GET {path} HTTP/1.0\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.into_bytes()
}

async fn exchange(socket: &Path, request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read to end");
    response
}

fn http_parts(raw: &[u8]) -> (String, HashMap<String, String>, Vec<u8>) {
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response has no header/body separator");
    let head = &raw[..separator];
    let body = raw[separator + 4..].to_vec();
    let mut lines = std::str::from_utf8(head)
        .expect("response head is ASCII")
        .split("\r\n");
    let status = lines.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    (status, headers, body)
}

fn status_code(status: &str) -> &str {
    status.split_whitespace().nth(1).unwrap_or_default()
}

fn assert_framing(headers: &HashMap<String, String>, content_type: &str, body: &[u8]) {
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some(content_type),
        "Content-Type must be exactly {content_type}"
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(headers.get("connection").map(String::as_str), Some("close"));
    let declared: usize = headers
        .get("content-length")
        .expect("response carries a Content-Length")
        .parse()
        .expect("Content-Length is a number");
    assert_eq!(declared, body.len(), "Content-Length must match the body");
}

fn assert_error_shape(raw: &[u8], status_prefix: &str, code: &str) {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(
        status_code(&status),
        status_prefix,
        "status line {status:?}"
    );
    assert_framing(&headers, "application/json", &body);
    let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
    assert_eq!(error.code, code);
}

fn status_request() -> Vec<u8> {
    get(STATUS_PATH, &["Remote-User: alice", "Remote-Role: admin"])
}

/// An `admin` request for one camera's still route, as raw bytes.
fn still_request(camera: &str) -> Vec<u8> {
    get(
        &format!("/corvette/api/v1/cameras/{camera}/still.jpg"),
        &["Remote-User: alice", "Remote-Role: admin"],
    )
}

async fn still_code(env: &TestEnv, camera: &str) -> String {
    let raw = exchange(&env.socket, &still_request(camera)).await;
    let (status_line, _headers, _body) = http_parts(&raw);
    status_code(&status_line).to_owned()
}

/// The request as `alice` with the given role; returns the parsed `200` answer.
async fn status(env: &TestEnv, role: &str) -> Value {
    let raw = exchange(
        &env.socket,
        &get(
            STATUS_PATH,
            &["Remote-User: alice", &format!("Remote-Role: {role}")],
        ),
    )
    .await;
    let (status_line, _headers, body) = http_parts(&raw);
    assert_eq!(
        status_code(&status_line),
        "200",
        "status line {status_line:?}"
    );
    serde_json::from_slice(&body).expect("status answer is JSON")
}

fn entry<'a>(answer: &'a Value, name: &str) -> &'a Value {
    answer["cameras"]
        .as_array()
        .expect("cameras array")
        .iter()
        .find(|camera| camera["name"] == name)
        .unwrap_or_else(|| panic!("{name} is absent from {answer}"))
}

/// The backing: answers config requests from its cell and records every request line.
async fn start_backing(config: Arc<Mutex<Vec<u8>>>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backing fixture");
    let addr = listener.local_addr().expect("backing addr").to_string();
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let recorded = Arc::clone(&recorded);
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                let request_line = read_request_line(&mut stream).await;
                recorded.lock().expect("record").push(request_line.clone());
                let response = config.lock().expect("config cell").clone();
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, requests)
}

/// A detection-service fixture answering every status request with the answer cell; records every request line.
fn serve_detection_fixture(path: &Path, answer: Arc<Mutex<Vec<u8>>>) -> Arc<Mutex<Vec<String>>> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).expect("bind detection fixture");
    let lines = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&lines);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let recorded = Arc::clone(&recorded);
            let answer = Arc::clone(&answer);
            tokio::spawn(async move {
                let request_line = read_request_line(&mut stream).await;
                recorded.lock().expect("record").push(request_line);
                let response = answer.lock().expect("detection cell").clone();
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    lines
}

async fn read_request_line(stream: &mut (impl AsyncReadExt + Unpin)) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = &request[..end];
            let line_end = head
                .windows(2)
                .position(|window| window == b"\r\n")
                .unwrap_or(head.len());
            return String::from_utf8_lossy(&head[..line_end]).into_owned();
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&request).into_owned(),
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
}

fn config_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn detection_response(body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    [head.into_bytes(), body.to_vec()].concat()
}

/// A raw response with the given status line and headers, so a case can declare a
/// head the route must refuse.
fn raw_response(status_line: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut head = format!("{status_line}\r\n");
    for header in headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    [head.into_bytes(), body.to_vec()].concat()
}

/// One camera of the detection status answer; `None` rate is the service's off entry.
fn detection_body(cameras: &[(&str, Option<f64>)]) -> Vec<u8> {
    let entries: Vec<Value> = cameras
        .iter()
        .map(|(name, fps)| {
            fps.map_or_else(
                || json!({"camera": name, "state": "off"}),
                |rate| json!({"camera": name, "state": "running", "fps_in": rate}),
            )
        })
        .collect();
    json!({ "cameras": entries }).to_string().into_bytes()
}

/// front at 5.1, back measured stopped, living off with no rate; back yard absent.
fn default_detection() -> Vec<u8> {
    detection_response(&detection_body(&[
        ("front", Some(5.1)),
        ("back", Some(0.0)),
        ("living", None),
    ]))
}

/// Window bytes the stub decoder captures to a JPEG: a camera with a live segment.
fn default_still() -> Vec<u8> {
    b"live-window-segment".to_vec()
}

/// Window bytes whose capture fails, so a test can drive a run of failures.
fn still_failure() -> Vec<u8> {
    b"FAIL-window-segment".to_vec()
}

/// The fixture cameras as a built config, for a server whose address must never be contacted.
fn static_fixture_config() -> FrigateConfig {
    let entry = |name: &str, enabled: bool| CameraEntry {
        name: name.to_owned(),
        display_name: name.to_owned(),
        order: 0,
        detect_width: 704,
        detect_height: 576,
        enabled,
    };
    let mut roles = std::collections::BTreeMap::new();
    roles.insert("admin".to_owned(), Vec::new());
    roles.insert("frontonly".to_owned(), vec!["front".to_owned()]);
    FrigateConfig::from_camera_entries(
        [
            entry("front", true),
            entry("back", true),
            entry("back yard", true),
            entry("living", false),
        ],
        roles,
    )
}

/// Enables `front`, `back` and `back yard`; disables `living`; `ghost` names no camera.
fn fixture_config() -> String {
    serde_json::json!({
        "auth": { "roles": {
            "admin": [],
            "frontonly": ["front"]
        } },
        "cameras": {
            "front":     { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 704, "height": 576 } },
            "back":      { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 704, "height": 576 } },
            "back yard": { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 704, "height": 576 } },
            "living":    { "enabled": false, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 640, "height": 480 } }
        }
    })
    .to_string()
}

#[tokio::test]
async fn status_lists_only_the_role_cameras_with_their_state() {
    let env = TestEnv::start("role-list").await;

    let listed = exchange(
        &env.socket,
        &get(
            "/corvette/api/v1/cameras",
            &["Remote-User: alice", "Remote-Role: admin"],
        ),
    )
    .await;
    let (status_line, _headers, body) = http_parts(&listed);
    assert_eq!(
        status_code(&status_line),
        "200",
        "status line {status_line:?}"
    );
    let listed: Value = serde_json::from_slice(&body).expect("cameras answer is JSON");
    let listed_names: Vec<&Value> = listed["cameras"]
        .as_array()
        .expect("cameras array")
        .iter()
        .map(|camera| &camera["name"])
        .collect();

    let answer = status(&env, "admin").await;
    let names: Vec<&Value> = answer["cameras"]
        .as_array()
        .expect("cameras array")
        .iter()
        .map(|camera| &camera["name"])
        .collect();
    assert_eq!(
        names, listed_names,
        "the names come in the cameras answer's order"
    );

    assert_eq!(
        answer["cameras"],
        json!([
            {"name": "back", "state": "no_picture", "since": 1000.0, "recording": false, "fps": 0.0},
            {"name": "back yard", "state": "no_picture", "since": 1000.0, "recording": false, "fps": null},
            {"name": "front", "state": "live", "since": 1000.0, "recording": false, "fps": 5.1},
            {"name": "living", "state": "off_by_choice", "since": 1000.0, "recording": false, "fps": null}
        ])
    );

    assert_eq!(
        status(&env, "frontonly").await,
        json!({"cameras": [{"name": "front", "state": "live", "since": 1000.0, "recording": false, "fps": 5.1}]})
    );
    assert_eq!(status(&env, "ghost").await, json!({"cameras": []}));

    assert!(
        env.backing_request_lines()
            .iter()
            .all(|line| line.starts_with("GET /api/config")),
        "the status route asked the backing for something: {:?}",
        env.backing_request_lines()
    );
    env.finish();
}

#[tokio::test]
async fn status_reports_a_switched_off_camera_as_off_by_choice_even_when_the_service_omits_it() {
    let env = TestEnv::start("off-omitted-from-service").await;
    env.set_rates(&[("front", Some(5.1)), ("back", Some(0.0))]);

    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "living")["state"], "off_by_choice");
    env.finish();
}

#[tokio::test]
async fn status_reports_an_enabled_camera_missing_from_the_service_list_as_no_picture() {
    let env = TestEnv::start("absent-from-service").await;
    env.set_rates(&[("front", Some(5.1))]);

    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "back")["state"], "no_picture");
    assert_eq!(entry(&answer, "back yard")["state"], "no_picture");
    assert_eq!(entry(&answer, "front")["state"], "live");
    env.finish();
}

#[tokio::test]
async fn status_reports_an_enabled_camera_with_a_zero_frame_rate_as_no_picture() {
    let env = TestEnv::start("zero-frame-rate").await;
    env.set_rates(&[("front", Some(0.0)), ("back", Some(5.1)), ("living", None)]);

    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "no_picture");
    assert_eq!(entry(&answer, "back")["state"], "live");
    env.finish();
}

#[tokio::test]
async fn status_keeps_since_while_a_state_holds_and_moves_it_when_the_state_changes() {
    let env = TestEnv::start("since-moves").await;

    let answer = status(&env, "admin").await;
    for camera in answer["cameras"].as_array().expect("cameras array") {
        assert_eq!(camera["since"], 1000.0);
    }

    env.set_clock(1030);
    let answer = status(&env, "admin").await;
    for camera in answer["cameras"].as_array().expect("cameras array") {
        assert_eq!(camera["since"], 1000.0, "an unchanged state keeps its time");
    }

    env.set_rates(&[("front", Some(0.0)), ("back", Some(0.0)), ("living", None)]);
    env.set_clock(1060);
    let answer = status(&env, "admin").await;
    assert_eq!(
        *entry(&answer, "front"),
        json!({"name": "front", "state": "no_picture", "since": 1060.0, "recording": false, "fps": 0.0})
    );
    assert_eq!(entry(&answer, "back")["since"], 1000.0);
    assert_eq!(entry(&answer, "living")["since"], 1000.0);

    env.set_rates(&[("front", Some(5.1)), ("back", Some(0.0)), ("living", None)]);
    env.set_clock(1090);
    let answer = status(&env, "admin").await;
    assert_eq!(
        *entry(&answer, "front"),
        json!({"name": "front", "state": "live", "since": 1090.0, "recording": false, "fps": 5.1})
    );
    env.finish();
}

#[tokio::test]
async fn status_answers_config_unavailable_without_reading_the_detection_service() {
    let env = TestEnv::start("config-500").await;
    env.set_config_raw(&raw_response(
        "HTTP/1.0 500 Internal Server Error",
        &["Content-Length: 7"],
        b"failure",
    ));

    let raw = exchange(&env.socket, &status_request()).await;
    assert_error_shape(&raw, "503", "config_unavailable");
    assert!(
        env.detection_request_lines().is_empty(),
        "no status read may be made: {:?}",
        env.detection_request_lines()
    );
    env.finish();

    let refused = TestEnv::start_refused_config("config-refused").await;
    let raw = exchange(&refused.socket, &status_request()).await;
    assert_error_shape(&raw, "503", "config_unavailable");
    assert!(refused.detection_request_lines().is_empty());
    refused.finish();
}

#[tokio::test]
async fn status_serves_fps_unknown_for_every_unusable_detection_answer() {
    const SERVICE_SECRET: &str = "SERVICE_SECRET";
    let cases: [(&str, Vec<u8>); 9] = [
        (
            "500 with a body",
            raw_response(
                "HTTP/1.1 500 Internal Server Error",
                &["Content-Length: 14"],
                SERVICE_SECRET.as_bytes(),
            ),
        ),
        (
            "404 with a body",
            raw_response(
                "HTTP/1.1 404 Not Found",
                &["Content-Length: 14"],
                SERVICE_SECRET.as_bytes(),
            ),
        ),
        (
            "200 that is not JSON",
            detection_response(SERVICE_SECRET.as_bytes()),
        ),
        (
            "JSON without a cameras member",
            detection_response(br#"{"service":{}}"#),
        ),
        (
            "cameras is not an array",
            detection_response(br#"{"cameras":{}}"#),
        ),
        (
            "an entry without a camera name",
            detection_response(br#"{"cameras":[{"fps_in":5.1}]}"#),
        ),
        (
            "an entry with a non-numeric fps_in",
            detection_response(br#"{"cameras":[{"camera":"front","fps_in":"5.1"}]}"#),
        ),
        ("connection closed without an answer", Vec::new()),
        ("answer over the relay's size limit", {
            let prefix = br#"{"cameras":[{"camera":"front","fps_in":5.1}],"pad":""#;
            let pad = vec![b'a'; 1024 * 1024];
            let body = [prefix.as_slice(), pad.as_slice(), b"\"}"].concat();
            detection_response(&body)
        }),
    ];
    for (index, (label, answer)) in cases.into_iter().enumerate() {
        let env = TestEnv::start(&format!("case-{index}")).await;
        env.set_detection_raw(&answer);

        let raw = exchange(&env.socket, &status_request()).await;
        let (status_line, _headers, body) = http_parts(&raw);
        assert_eq!(status_code(&status_line), "200", "case {label}");
        let answer: Value = serde_json::from_slice(&body).expect("status answer is JSON");
        for camera in answer["cameras"].as_array().expect("cameras array") {
            assert!(
                camera["fps"].is_null(),
                "case {label}: no measurement means null fps: {camera}"
            );
            let expected = if camera["name"] == "living" {
                "off_by_choice"
            } else {
                "no_picture"
            };
            assert_eq!(camera["state"], expected, "case {label}: {camera}");
        }
        assert!(
            !String::from_utf8_lossy(&raw).contains(SERVICE_SECRET),
            "case {label}: the service's own text reached the answer"
        );
        assert_eq!(
            env.detection_request_lines(),
            ["GET /corvette/api/v1/detection/status HTTP/1.1"],
            "case {label}: one status read"
        );
        env.finish();
    }
}

/// The static source never contacts its address, so the rates must stand on the detection socket alone.
#[tokio::test]
async fn status_answers_measured_fps_when_the_backing_address_refuses_every_connection() {
    let dir = unique_dir("dead-backing");
    std::fs::create_dir_all(&dir).expect("create test directory");
    let detection_socket = dir.join("detection.sock");
    let detection_lines =
        serve_detection_fixture(&detection_socket, Arc::new(Mutex::new(default_detection())));
    let source = Arc::new(ConfigSource::with_config(
        static_fixture_config(),
        "127.0.0.1:1".to_owned(),
    ));
    let socket = dir.join("api.sock");
    let server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, source, &dir.join("absent.db"))
        .expect("bind")
        .with_clock(|| 1000.0)
        .with_detection_socket(detection_socket);
    let api_socket = server.socket_path().to_path_buf();
    let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));

    let raw = tokio::time::timeout(
        Duration::from_secs(2),
        exchange(&api_socket, &status_request()),
    )
    .await
    .expect("the route answers within two seconds");
    let (status_line, _headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status_line), "200");
    let answer: Value = serde_json::from_slice(&body).expect("status answer is JSON");
    assert_eq!(
        *entry(&answer, "front"),
        json!({"name": "front", "state": "live", "since": 1000.0, "recording": false, "fps": 5.1})
    );
    assert_eq!(entry(&answer, "living")["state"], "off_by_choice");
    assert!(entry(&answer, "living")["fps"].is_null());
    assert_eq!(entry(&answer, "back yard")["fps"], Value::Null);
    assert_eq!(detection_lines.lock().expect("detection log").len(), 1);
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn status_reports_stale_when_a_live_cameras_stills_have_failed_for_over_a_minute() {
    let env = TestEnv::start("stale-after-a-minute").await;
    env.set_still_raw(&still_failure());

    let raw = exchange(&env.socket, &still_request("front")).await;
    assert_error_shape(&raw, "503", "picture_unavailable");
    let answer = status(&env, "admin").await;
    assert_eq!(
        *entry(&answer, "front"),
        json!({"name": "front", "state": "live", "since": 1000.0, "recording": false, "fps": 5.1})
    );

    env.set_clock(1030);
    assert_eq!(still_code(&env, "front").await, "503");
    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "live");

    env.set_clock(1060);
    assert_eq!(still_code(&env, "front").await, "503");
    // The run began at 1000, so at 1060 it is exactly 60 s, not over a minute.
    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "live");

    env.set_clock(1070);
    assert_eq!(still_code(&env, "front").await, "503");
    let answer = status(&env, "admin").await;
    assert_eq!(
        *entry(&answer, "front"),
        json!({"name": "front", "state": "stale", "since": 1070.0, "recording": false, "fps": 5.1})
    );
    assert_eq!(
        *entry(&answer, "back"),
        json!({"name": "back", "state": "no_picture", "since": 1000.0, "recording": false, "fps": 0.0})
    );
    env.finish();
}

#[tokio::test]
async fn status_returns_a_stale_camera_to_live_when_a_still_is_delivered() {
    let env = TestEnv::start("stale-to-live").await;
    env.set_still_raw(&still_failure());
    for seconds in [1000, 1030, 1060, 1070] {
        env.set_clock(seconds);
        assert_eq!(still_code(&env, "front").await, "503");
    }
    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "stale");

    env.set_still_raw(&default_still());
    env.set_clock(1080);
    assert_eq!(still_code(&env, "front").await, "200");
    let answer = status(&env, "admin").await;
    assert_eq!(
        *entry(&answer, "front"),
        json!({"name": "front", "state": "live", "since": 1080.0, "recording": false, "fps": 5.1})
    );
    env.finish();
}

#[tokio::test]
async fn status_reports_stale_for_the_camera_whose_stills_failed_and_no_other() {
    let env = TestEnv::start("stale-attribution").await;
    env.set_rates(&[("front", Some(5.1)), ("back", Some(5.1)), ("living", None)]);
    env.set_still_raw(&still_failure());

    assert_eq!(still_code(&env, "back").await, "503");
    env.set_clock(1070);
    assert_eq!(still_code(&env, "back").await, "503");

    let answer = status(&env, "admin").await;
    assert_eq!(
        entry(&answer, "back")["state"],
        "stale",
        "back's own failures made it stale"
    );
    assert_eq!(
        entry(&answer, "front")["state"],
        "live",
        "front never fetched a picture"
    );

    env.set_still_raw(&default_still());
    env.set_clock(1080);
    assert_eq!(still_code(&env, "front").await, "200");
    let answer = status(&env, "admin").await;
    assert_eq!(
        entry(&answer, "back")["state"],
        "stale",
        "back's run outlives front's delivery"
    );
    assert_eq!(
        entry(&answer, "front")["state"],
        "live",
        "front delivered, its state is live"
    );
    env.finish();
}

#[tokio::test]
async fn status_stops_reporting_stale_when_the_last_failure_is_over_a_minute_old() {
    let env = TestEnv::start("stale-evidence-ages-out").await;
    env.set_still_raw(&still_failure());
    for seconds in [1000, 1070] {
        env.set_clock(seconds);
        assert_eq!(still_code(&env, "front").await, "503");
    }
    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "stale");

    // At 1130 the last failure is exactly 60 s old, so the evidence still counts.
    env.set_clock(1130);
    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "stale");
    env.set_clock(1131);
    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "live");
    env.finish();
}

#[tokio::test]
async fn status_does_not_report_stale_for_a_first_failure_after_a_long_quiet_time() {
    let env = TestEnv::start("first-failure-after-quiet").await;
    assert_eq!(still_code(&env, "front").await, "200");
    env.set_still_raw(&still_failure());
    env.set_clock(5000);
    assert_eq!(still_code(&env, "front").await, "503");
    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "live");
    env.finish();
}

#[tokio::test]
async fn status_never_reports_stale_for_a_camera_that_is_off_or_has_no_picture_and_tracks_each_camera_alone()
 {
    let env = TestEnv::start("stale-per-camera").await;
    env.set_rates(&[("front", Some(5.1)), ("back", Some(5.1)), ("living", None)]);
    env.set_still_raw(&still_failure());

    for camera in ["front", "back", "back%20yard"] {
        assert_eq!(still_code(&env, camera).await, "503");
    }

    env.set_clock(1070);
    for camera in ["front", "back%20yard"] {
        assert_eq!(still_code(&env, camera).await, "503");
    }
    env.set_still_raw(&default_still());
    assert_eq!(still_code(&env, "back").await, "200");
    let off = exchange(&env.socket, &still_request("living")).await;
    assert_error_shape(&off, "404", "no_picture");

    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "stale");
    assert_eq!(entry(&answer, "back")["state"], "live");
    assert_eq!(entry(&answer, "living")["state"], "off_by_choice");
    assert_eq!(entry(&answer, "back yard")["state"], "no_picture");
    env.finish();
}

#[tokio::test]
async fn status_marks_recording_only_for_a_camera_whose_last_piece_ended_recently() {
    let env = TestEnv::start("recording-fresh-and-old").await;
    // The clock reads 1000 s; front's piece ends 990 s, within 3 * 10 s,
    // and back's ended at 900 s, beyond it.
    env.seed_index(
        &[("front", 10), ("back", 10)],
        &[("front", 900_000, 990_000), ("back", 800_000, 900_000)],
    );

    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["recording"], json!(true));
    assert_eq!(entry(&answer, "back")["recording"], json!(false));
    assert_eq!(entry(&answer, "living")["recording"], json!(false));
    env.finish();
}

#[tokio::test]
async fn status_answers_recording_false_for_every_camera_without_an_index() {
    let env = TestEnv::start("recording-no-index").await;

    let answer = status(&env, "admin").await;
    for camera in answer["cameras"].as_array().expect("cameras array") {
        assert_eq!(camera["recording"], json!(false));
    }
    env.finish();
}

#[tokio::test]
async fn an_index_adds_the_recording_field_and_changes_nothing_else_in_the_answer() {
    let env = TestEnv::start("recording-field-identity").await;
    let without = exchange(&env.socket, &status_request()).await;
    env.seed_index(&[("front", 10)], &[("front", 900_000, 990_000)]);
    let with = exchange(&env.socket, &status_request()).await;

    let strip = |raw: &[u8]| -> String {
        let (_status, _headers, body) = http_parts(raw);
        let mut answer: Value = serde_json::from_slice(&body).expect("status answer is JSON");
        for camera in answer["cameras"].as_array_mut().expect("cameras array") {
            camera
                .as_object_mut()
                .expect("camera object")
                .remove("recording");
        }
        answer.to_string()
    };
    assert_eq!(
        strip(&without),
        strip(&with),
        "only the recording field differs"
    );
    let with: Value = serde_json::from_slice(&http_parts(&with).2).expect("status answer is JSON");
    assert_eq!(entry(&with, "front")["recording"], json!(true));
    env.finish();
}

#[tokio::test]
async fn the_recording_index_logs_one_failure_line_per_run_and_one_on_recovery() {
    for (mode, unreadable, readable) in [("fail", 1_usize, 0_usize), ("recover", 1, 1)] {
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "recording_index_streak_child", "--nocapture"])
            .env(STREAK_CHILD_ENV, mode)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("run the streak child");
        assert!(output.status.success(), "mode {mode}:\n{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.lines().any(|line| line.contains("WARN  api")
                && line.contains("status: recording-index-unreadable")),
            "no unreadable line in the child's stderr; the counts below would be vacuous: {stderr}"
        );
        assert_eq!(
            stderr
                .lines()
                .filter(|line| {
                    line.contains("WARN  api")
                        && line.contains("status: recording-index-unreadable")
                })
                .count(),
            unreadable,
            "mode {mode}: {stderr}"
        );
        assert_eq!(
            stderr
                .lines()
                .filter(|line| {
                    line.contains("INFO  api") && line.contains("status: recording-index-readable")
                })
                .count(),
            readable,
            "mode {mode}: {stderr}"
        );
    }
}

/// Child of the streak test: two status requests; in `recover` the index appears between them.
#[tokio::test]
async fn recording_index_streak_child() {
    let Ok(mode) = std::env::var(STREAK_CHILD_ENV) else {
        return;
    };
    let env = TestEnv::start("streak-child").await;
    let _ = status(&env, "admin").await;
    if mode == "recover" {
        env.seed_index(&[], &[]);
    }
    let _ = status(&env, "admin").await;
    env.finish();
}

#[tokio::test]
async fn status_marks_a_camera_the_service_reports_off_as_off_by_choice() {
    let env = TestEnv::start("service-reports-off").await;
    env.set_rates(&[
        ("front", None),
        ("back", Some(5.1)),
        ("back yard", Some(4.0)),
        ("living", None),
    ]);

    let answer = status(&env, "admin").await;
    assert_eq!(entry(&answer, "front")["state"], "off_by_choice");
    assert_eq!(entry(&answer, "back")["state"], "live");
    assert_eq!(entry(&answer, "back yard")["state"], "live");
    assert_eq!(entry(&answer, "living")["state"], "off_by_choice");
    env.finish();
}

#[tokio::test]
async fn still_refuses_a_camera_the_service_reports_off_and_serves_one_it_reports_on() {
    let env = TestEnv::start("still-service-flag").await;
    env.set_rates(&[("front", None), ("back", Some(5.1)), ("living", None)]);

    let refused = exchange(&env.socket, &still_request("front")).await;
    assert_error_shape(&refused, "404", "no_picture");
    assert_eq!(still_code(&env, "back").await, "200");
    env.finish();
}

#[tokio::test]
async fn a_still_honours_a_service_flag_turn_off_once_the_flag_window_has_passed() {
    let env = TestEnv::start("flag-window").await;
    env.set_rates(&[("front", Some(5.1)), ("back", Some(5.1)), ("living", None)]);
    assert_eq!(still_code(&env, "front").await, "200");

    env.set_rates(&[("front", None), ("back", Some(5.1)), ("living", None)]);
    // 2.2 s: the 2 s flag cache window plus margin for the fetch that filled it.
    tokio::time::sleep(std::time::Duration::from_millis(2_200)).await;
    let refused = exchange(&env.socket, &still_request("front")).await;
    assert_error_shape(&refused, "404", "no_picture");
    env.finish();
}

#[tokio::test]
async fn still_keeps_the_file_value_for_every_camera_when_the_service_answer_is_unreadable() {
    let env = TestEnv::start("still-unreadable-service").await;
    env.set_detection_raw(b"not json at all");

    // A file-on camera is served; the route answers as it does with no service to ask.
    assert_eq!(still_code(&env, "front").await, "200");
    let off = exchange(&env.socket, &still_request("living")).await;
    assert_error_shape(&off, "404", "no_picture");
    env.finish();
}
