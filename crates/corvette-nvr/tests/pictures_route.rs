//! Exercises the pictures route against hand-built strip store files on disk.

use corvette_api::ErrorBody;
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use corvette_nvr::strip_store;
use serde_json::json;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::task::JoinHandle;

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    root: PathBuf,
    handle: JoinHandle<()>,
    detection: Arc<Mutex<Vec<u8>>>,
}

impl TestEnv {
    async fn start(tag: &str) -> Self {
        let config_addr = start_config_backing().await;
        let dir = unique_dir(tag);
        let root = dir.join("storage");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&root).expect("create storage root");
        let socket = dir.join("api.sock");
        let config = Arc::new(ConfigSource::new(config_addr, DEFAULT_CACHE_TTL));
        let detection = Arc::new(Mutex::new(detection_response(br#"{"cameras":[]}"#)));
        let detection_socket = dir.join("detection.sock");
        serve_detection_fixture(&detection_socket, Arc::clone(&detection));
        let server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &dir.join("absent.db"))
            .expect("bind")
            .with_media_root(&root)
            .with_detection_socket(detection_socket);
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            root,
            handle,
            detection,
        }
    }

    fn set_detection(&self, body: &[u8]) {
        *self.detection.lock().expect("detection cell") = detection_response(body);
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn record(&self, camera: &str, wall_ms: i64, jpeg: &[u8]) {
        strip_store::append(&self.root, camera, wall_ms, jpeg).expect("store a record");
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-pictures-test-{}-{tag}-{id}",
        std::process::id()
    ))
}

async fn exchange(socket: &Path, path: &str) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let request =
        format!("GET {path} HTTP/1.0\r\nRemote-User: alice\r\nRemote-Role: admin\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read to end");
    response
}

async fn ask(env: &TestEnv, camera: &str, epoch: &str, role: &str) -> Vec<u8> {
    let mut stream = UnixStream::connect(&env.socket).await.expect("connect");
    let request = format!(
        "GET /corvette/api/v1/pictures/{camera}/{epoch} HTTP/1.0\r\nRemote-User: alice\r\nRemote-Role: {role}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.expect("write");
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

fn assert_error(raw: &[u8], code: &str) {
    let (status, headers, body) = http_parts(raw);
    let code_number = match code {
        "no_preview" | "not_found" | "no_picture" => "404",
        "bad_request" => "400",
        "recording_unavailable" => "503",
        _ => panic!("unknown fixture code {code}"),
    };
    assert_eq!(status_code(&status), code_number, "status {status:?}");
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let error: ErrorBody = serde_json::from_slice(&body).expect("error body parses");
    assert_eq!(error.code, code);
}

fn fixture_config() -> String {
    json!({
        "auth": { "roles": {
            "admin": [],
            "frontonly": ["front"]
        } },
        "cameras": {
            "front": { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                       "detect": { "width": 704, "height": 576 } },
            "back":  { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                       "detect": { "width": 704, "height": 576 } },
            "a.b":   { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                       "detect": { "width": 704, "height": 576 } }
        }
    })
    .to_string()
}

async fn start_config_backing() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind config backing");
    let addr = listener
        .local_addr()
        .expect("config backing addr")
        .to_string();
    let body = format!(
        "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        fixture_config().len(),
        fixture_config()
    );
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let response = body.clone().into_bytes();
            tokio::spawn(async move {
                let mut request = [0_u8; 512];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

fn detection_response(body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    [head.into_bytes(), body.to_vec()].concat()
}

fn serve_detection_fixture(path: &Path, answer: Arc<Mutex<Vec<u8>>>) {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).expect("bind detection fixture");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let answer = Arc::clone(&answer);
            tokio::spawn(async move {
                let mut request = [0_u8; 512];
                let _ = stream.read(&mut request).await;
                let response = answer.lock().expect("detection cell").clone();
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
}

#[tokio::test]
async fn the_answer_is_the_stored_bytes_with_image_headers() {
    let env = TestEnv::start("shape").await;
    env.record("front", 10_000, b"jpeg-bytes");
    let raw = ask(&env, "front", "10000", "admin").await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(body, b"jpeg-bytes");
    env.finish();
}

#[tokio::test]
async fn the_closer_record_on_either_side_wins_and_the_two_second_edge_is_included() {
    // asked, only stored record, its body when it is inside two seconds either way.
    let cases: [(i64, i64, Option<&[u8]>); 5] = [
        (10_000, 8_000, Some(b"solo")),
        (10_000, 12_000, Some(b"solo")),
        (10_000, 7_999, None),
        (10_000, 12_001, None),
        (10_000, 10_500, Some(b"solo")),
    ];
    for (asked, stored, expected) in cases {
        let env = TestEnv::start("side").await;
        env.record("front", stored, b"solo");
        let raw = ask(&env, "front", &asked.to_string(), "admin").await;
        match expected {
            Some(body) => {
                let (status, _, answered) = http_parts(&raw);
                assert_eq!(
                    status_code(&status),
                    "200",
                    "asked {asked}: status {status:?}"
                );
                assert_eq!(answered, body, "asked {asked}");
            }
            None => assert_error(&raw, "no_preview"),
        }
        env.finish();
    }
}

#[tokio::test]
async fn the_earlier_record_wins_an_equal_distance() {
    let env = TestEnv::start("tie").await;
    env.record("front", 9_000, b"earlier");
    env.record("front", 11_000, b"later");
    let raw = ask(&env, "front", "10000", "admin").await;
    let (status, _, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(
        body, b"earlier",
        "an equal distance answers the earlier record"
    );
    env.finish();
}

#[tokio::test]
async fn a_picture_in_the_next_minute_file_is_found() {
    let env = TestEnv::start("minute-edge").await;
    env.record("front", 59_500, b"previous-minute");
    env.record("front", 60_500, b"next-minute");
    let raw = ask(&env, "front", "60100", "admin").await;
    let (status, _, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(body, b"next-minute");
    env.finish();
}

#[tokio::test]
async fn an_unknown_camera_a_denied_role_and_an_unnameable_answer_no_such_camera() {
    let env = TestEnv::start("grant").await;
    env.record("back", 10_000, b"x");
    assert_error(&ask(&env, "back", "10000", "frontonly").await, "not_found");
    assert_error(&ask(&env, "gone", "10000", "admin").await, "not_found");
    assert_error(&ask(&env, "%2e%2e", "10000", "admin").await, "not_found");
    assert_error(&ask(&env, "a.b", "10000", "admin").await, "not_found");
    assert_error(&ask(&env, "%zz", "10000", "admin").await, "bad_request");
    env.finish();
}

#[tokio::test]
async fn an_epoch_that_is_not_a_whole_number_and_extra_segments_are_refused() {
    let env = TestEnv::start("epoch").await;
    env.record("front", 10_000, b"x");
    for epoch in ["abc", "-1", "1.5", "+1", "0x10"] {
        let raw = ask(&env, "front", epoch, "admin").await;
        assert_error(&raw, "bad_request");
    }
    // An absent epoch is not this route at all, like an absent span bound in the chunk route.
    assert_error(
        &exchange(&env.socket, "/corvette/api/v1/pictures/front").await,
        "not_found",
    );
    assert_error(
        &exchange(&env.socket, "/corvette/api/v1/pictures/front/").await,
        "not_found",
    );
    assert_error(
        &exchange(
            &env.socket,
            "/corvette/api/v1/pictures/front/10000/one-more",
        )
        .await,
        "not_found",
    );
    env.finish();
}

#[tokio::test]
async fn a_camera_the_service_reports_off_answers_no_picture() {
    let env = TestEnv::start("privacy").await;
    env.record("front", 10_000, b"x");
    env.set_detection(br#"{"cameras":[{"camera":"front","state":"off"}]}"#);
    let raw = ask(&env, "front", "10000", "admin").await;
    assert_error(&raw, "no_picture");
    env.finish();
}

#[tokio::test]
async fn a_time_without_any_record_in_the_window_answers_no_preview() {
    let env = TestEnv::start("empty").await;
    let raw = ask(&env, "front", "10000", "admin").await;
    assert_error(&raw, "no_preview");
    env.finish();
}

#[tokio::test]
async fn a_minute_file_that_cannot_be_read_answers_recording_unavailable() {
    let env = TestEnv::start("unreadable").await;
    env.record("front", 10_000, b"x");
    let blocked = strip_store::minute_path(&env.root, "front", 10_000);
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))
        .expect("block minute file");
    let raw = ask(&env, "front", "10000", "admin").await;
    assert_error(&raw, "recording_unavailable");
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644))
        .expect("restore minute file");
    env.finish();
}
