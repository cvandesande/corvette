//! Exercises the scrub chunk route against hand-built picture files on disk.

use corvette_api::ErrorBody;
use corvette_api::scrub::{self, Picture};
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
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

const BUILD_CHILD: &str = "coalesced_build_child";
const BUILD_CHILD_ENV: &str = "CORVETTE_SCRUB_BUILD_CHILD";

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    root: PathBuf,
    handle: JoinHandle<()>,
    /// The exact bytes the detection fixture answers a status request with.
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
        // The fixture lists no camera, so every camera keeps its file value unless a test says otherwise.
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

    /// Replaces what the detection fixture answers; before the first request of a test only,
    /// because the server holds a flag read for a short window.
    fn set_detection(&self, body: &[u8]) {
        *self.detection.lock().expect("detection cell") = detection_response(body);
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn hour_dir(&self, camera: &str, date: &str, hour: &str) -> PathBuf {
        let dir = self.root.join("scrub").join(camera).join(date).join(hour);
        std::fs::create_dir_all(&dir).expect("picture directory");
        dir
    }

    fn picture_file(
        &self,
        camera: &str,
        date: &str,
        hour: &str,
        start_ms: i64,
        end_ms: i64,
        pictures: &[(u64, &[u8])],
    ) -> PathBuf {
        let owned: Vec<Picture<'_>> = pictures
            .iter()
            .map(|(offset_ms, jpeg)| Picture {
                offset_ms: *offset_ms,
                jpeg,
            })
            .collect();
        let bytes = scrub::encode(&owned).expect("fixture file encodes");
        self.raw_file(
            camera,
            date,
            hour,
            &format!("{start_ms}-{end_ms}.scrub"),
            &bytes,
        )
    }

    fn raw_file(&self, camera: &str, date: &str, hour: &str, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.hour_dir(camera, date, hour).join(name);
        std::fs::write(&path, bytes).expect("write picture file");
        path
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-scrub-chunk-test-{}-{tag}-{id}",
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

fn scrub_request(camera: &str, start: &str, end: &str, role: &str) -> Vec<u8> {
    get(
        &format!("/corvette/api/v1/scrub/{camera}/{start}/{end}"),
        &["Remote-User: alice", &format!("Remote-Role: {role}")],
    )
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
        headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "error body is JSON"
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let error: ErrorBody = serde_json::from_slice(&body).expect("error body parses");
    assert_eq!(error.code, code);
}

fn assert_chunk_head(headers: &HashMap<String, String>) {
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/octet-stream")
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
}

/// The chunk body as entries: millisecond offset from the span start, then the picture.
fn parse_chunk(body: &[u8]) -> Vec<(i64, Vec<u8>)> {
    assert_eq!(&body[..4], b"SCRH", "chunk magic");
    assert_eq!(&body[4..8], &[0, 0, 0, 1], "chunk version");
    let count = u32::from_be_bytes(body[8..12].try_into().expect("count")) as usize;
    let mut entries = Vec::new();
    let mut sizes = Vec::new();
    let mut at = 12;
    for _ in 0..count {
        entries.push(i64::from_be_bytes(
            body[at..at + 8].try_into().expect("offset"),
        ));
        sizes.push(u32::from_be_bytes(body[at + 8..at + 12].try_into().expect("length")) as usize);
        at += 12;
    }
    let mut out = Vec::new();
    for (offset, len) in entries.into_iter().zip(sizes) {
        out.push((offset, body[at..at + len].to_vec()));
        at += len;
    }
    assert_eq!(at, body.len(), "the header accounts for every byte");
    out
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

/// A detection service fixture answering every status request from its cell.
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
async fn the_chunk_answer_lists_millisecond_offsets_then_the_pictures_in_time_order() {
    let env = TestEnv::start("shape").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(123, b"first"), (2_000, b"second"), (4_000, b"third")],
    );
    let raw = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1004", "admin"),
    )
    .await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_chunk_head(&headers);
    assert_eq!(
        parse_chunk(&body),
        vec![
            (123, b"first".to_vec()),
            (2_000, b"second".to_vec()),
            (4_000, b"third".to_vec()),
        ]
    );
    env.finish();
}

#[tokio::test]
async fn span_ends_hold_at_millisecond_resolution_and_pictures_outside_are_absent() {
    let env = TestEnv::start("bounds").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        996_000,
        1_004_000,
        &[
            (3_999, b"just-before"),
            (4_000, b"first-millisecond"),
            (6_000, b"last-millisecond"),
            (6_001, b"just-after"),
        ],
    );
    let raw = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1002", "admin"),
    )
    .await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_chunk_head(&headers);
    assert_eq!(
        parse_chunk(&body),
        vec![
            (0, b"first-millisecond".to_vec()),
            (2_000, b"last-millisecond".to_vec())
        ]
    );
    env.finish();
}

#[tokio::test]
async fn a_span_widened_at_the_front_draws_the_previous_hour_and_keeps_time_order() {
    let env = TestEnv::start("wide").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        3_480_000,
        3_601_000,
        &[(120_000, b"a"), (121_000, b"b")],
    );
    env.picture_file(
        "front",
        "1970-01-01",
        "01",
        3_602_000,
        3_606_000,
        &[(0, b"c"), (4_000, b"d")],
    );
    let raw = exchange(
        &env.socket,
        &scrub_request("front", "3600", "3900", "admin"),
    )
    .await;
    let (status, _, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(
        parse_chunk(&body),
        vec![
            (0, b"a".to_vec()),
            (1_000, b"b".to_vec()),
            (2_000, b"c".to_vec()),
            (6_000, b"d".to_vec()),
        ]
    );
    env.finish();
}

#[tokio::test]
async fn a_span_without_pictures_answers_no_preview() {
    let env = TestEnv::start("gap").await;
    let missing = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1010", "admin"),
    )
    .await;
    assert_error(&missing, "no_preview");
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        0,
        500_000,
        &[(400_000, b"early")],
    );
    let outside = exchange(&env.socket, &scrub_request("front", "800", "900", "admin")).await;
    assert_error(&outside, "no_preview");
    env.finish();
}

#[tokio::test]
async fn a_three_hundred_second_span_is_answered_and_wider_or_unparsable_ranges_are_bad_requests() {
    let env = TestEnv::start("cap").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_301_000,
        &[(0, b"first"), (300_000, b"last")],
    );
    let exact = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1300", "admin"),
    )
    .await;
    let (status, _, body) = http_parts(&exact);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(parse_chunk(&body).len(), 2);
    for (start, end) in [
        ("1000", "1301"),
        ("1300", "1000"),
        ("abc", "1300"),
        ("1000", "1.5"),
        ("-1", "10"),
        ("+1", "10"),
        ("99999999999999999999", "100000000000000000000"),
    ] {
        let raw = exchange(&env.socket, &scrub_request("front", start, end, "admin")).await;
        assert_error(&raw, "bad_request");
    }
    env.finish();
}

#[tokio::test]
async fn a_camera_outside_the_role_or_unnameable_answers_no_such_camera() {
    let env = TestEnv::start("grant").await;
    let denied = exchange(
        &env.socket,
        &scrub_request("back", "1000", "1300", "frontonly"),
    )
    .await;
    assert_error(&denied, "not_found");
    let gone = exchange(&env.socket, &scrub_request("gone", "1000", "1300", "admin")).await;
    assert_error(&gone, "not_found");
    let traversal = exchange(
        &env.socket,
        &scrub_request("%2e%2e", "1000", "1300", "admin"),
    )
    .await;
    assert_error(&traversal, "not_found");
    // The camera exists in config, so only the plain-name allow-list can refuse it.
    let dotted = exchange(&env.socket, &scrub_request("a.b", "1000", "1300", "admin")).await;
    assert_error(&dotted, "not_found");
    let bad_escape = exchange(&env.socket, &scrub_request("%zz", "1000", "1300", "admin")).await;
    assert_error(&bad_escape, "bad_request");
    env.finish();
}

#[tokio::test]
async fn a_picture_tree_that_cannot_be_listed_answers_recording_unavailable() {
    let env = TestEnv::start("listing").await;
    let file = env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(0, b"one")],
    );
    let hour = file.parent().expect("hour directory");
    std::fs::set_permissions(hour, std::fs::Permissions::from_mode(0o000)).expect("block hour");
    let raw = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1004", "admin"),
    )
    .await;
    assert_error(&raw, "recording_unavailable");
    std::fs::set_permissions(hour, std::fs::Permissions::from_mode(0o755)).expect("restore hour");
    env.finish();
}

#[tokio::test]
async fn a_picture_file_that_cannot_be_read_answers_recording_unavailable() {
    let env = TestEnv::start("file-read").await;
    let good = env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(0, b"one")],
    );
    let blocked = env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_004_000,
        1_008_000,
        &[(0, b"two")],
    );
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))
        .expect("block picture file");
    let raw = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1006", "admin"),
    )
    .await;
    assert_error(&raw, "recording_unavailable");
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o644))
        .expect("restore picture file");
    let _ = good;
    env.finish();
}

#[tokio::test]
async fn an_unparsable_picture_file_is_skipped_and_the_rest_of_the_span_is_served() {
    let env = TestEnv::start("skip").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(0, b"one"), (4_000, b"two")],
    );
    env.raw_file(
        "front",
        "1970-01-01",
        "00",
        "1_000_000-1_004_000.txt",
        b"not a scrub file",
    );
    env.raw_file(
        "front",
        "1970-01-01",
        "00",
        "1004000-1008000.scrub",
        b"garbage inside a picture name",
    );
    let raw = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1004", "admin"),
    )
    .await;
    let (status, _, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(
        parse_chunk(&body),
        vec![(0, b"one".to_vec()), (4_000, b"two".to_vec())]
    );
    let only_junk = env.picture_file(
        "back",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(0, b"x")],
    );
    let bytes = std::fs::read(&only_junk).expect("fixture reads back");
    std::fs::write(&only_junk, &bytes[..bytes.len() / 2]).expect("truncate");
    let truncated = exchange(&env.socket, &scrub_request("back", "1000", "1004", "admin")).await;
    assert_error(&truncated, "no_preview");
    env.finish();
}

#[tokio::test]
async fn a_span_whose_picture_files_exceed_the_read_cap_answers_recording_unavailable() {
    let env = TestEnv::start("bytes-cap").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(0, b"one")],
    );
    let fat = env.raw_file("front", "1970-01-01", "00", "1000000-1008000.scrub", b"");
    std::fs::File::options()
        .write(true)
        .open(&fat)
        .expect("open the sparse file")
        .set_len(64 * 1024 * 1024 + 1)
        .expect("grow the sparse file");
    let raw = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1004", "admin"),
    )
    .await;
    assert_error(&raw, "recording_unavailable");
    env.finish();
}

#[tokio::test]
async fn two_identical_in_flight_requests_share_one_build_and_answer_identically() {
    let child = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", BUILD_CHILD, "--nocapture"])
        .env(BUILD_CHILD_ENV, "1")
        .output()
        .expect("run the build child");
    let stderr = String::from_utf8_lossy(&child.stderr);
    assert!(child.status.success(), "child failed:\n{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("DEBUG api") && line.contains("scrub: chunk-built")),
        "no chunk line in the child's stderr; the count below would be vacuous: {stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.contains("DEBUG api") && line.contains("scrub: chunk-built"))
            .count(),
        1,
        "exactly one build for two identical requests:\n{stderr}"
    );
}

#[tokio::test]
async fn coalesced_build_child() {
    if std::env::var(BUILD_CHILD_ENV).is_err() {
        return;
    }
    // The chunk line sits at debug; the child raises the api level as `[log] api = "debug"` would.
    corvette_log::set_level(corvette_log::Component::Api, corvette_log::Level::Debug);
    let env = TestEnv::start("coalesce").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_300_000,
        &[(0, b"one"), (150_000, b"two"), (300_000, b"three")],
    );
    let request = scrub_request("front", "1000", "1300", "admin");
    let mut first = UnixStream::connect(&env.socket).await.expect("connect");
    let mut second = UnixStream::connect(&env.socket).await.expect("connect");
    first.write_all(&request).await.expect("first request");
    second.write_all(&request).await.expect("second request");
    let mut a = Vec::new();
    first.read_to_end(&mut a).await.expect("first answer");
    let mut b = Vec::new();
    second.read_to_end(&mut b).await.expect("second answer");
    let (status, headers, body) = http_parts(&a);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_chunk_head(&headers);
    let (_, _, second_body) = http_parts(&b);
    assert_eq!(body, second_body, "both requests get the same chunk bytes");
    env.finish();
}

#[tokio::test]
async fn a_span_for_a_camera_the_service_reports_off_answers_no_picture() {
    let env = TestEnv::start("off-by-service").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(123, b"first")],
    );
    env.set_detection(br#"{"cameras":[{"camera":"front","state":"off"}]}"#);

    let refused = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1004", "admin"),
    )
    .await;
    assert_error(&refused, "no_picture");
    env.finish();
}

#[tokio::test]
async fn a_span_for_a_camera_the_service_reports_on_is_served() {
    let env = TestEnv::start("on-by-service").await;
    env.picture_file(
        "front",
        "1970-01-01",
        "00",
        1_000_000,
        1_004_000,
        &[(123, b"first")],
    );
    env.set_detection(br#"{"cameras":[{"camera":"front","state":"running","fps_in":5.1}]}"#);

    let served = exchange(
        &env.socket,
        &scrub_request("front", "1000", "1004", "admin"),
    )
    .await;
    let (status, _headers, _body) = http_parts(&served);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    env.finish();
}
