//! Drives the range-still route against a fixture index, stub decoders, and real `ffmpeg` when present.

use corvette_api::ErrorBody;
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as SystemCommand;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::task::JoinHandle;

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

const BASE_SECONDS: i64 = 1_700_000_000;
const BASE_MILLIS: i64 = 1_700_000_000_000;
const FOUR_SECONDS: f64 = 4.0;

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    root: PathBuf,
    index_path: PathBuf,
    handle: JoinHandle<()>,
    /// The exact bytes the detection fixture answers a status request with.
    detection: Arc<Mutex<Vec<u8>>>,
}

impl TestEnv {
    async fn start(tag: &str) -> Self {
        let config_addr = start_config_backing().await;
        Self::start_with_config(tag, &config_addr)
    }

    fn start_with_config(tag: &str, config_addr: &str) -> Self {
        Self::build(tag, config_addr, None)
    }

    async fn start_with_program(tag: &str, program: &Path) -> Self {
        let config_addr = start_config_backing().await;
        Self::build(tag, &config_addr, Some(program))
    }

    fn build(tag: &str, config_addr: &str, program: Option<&Path>) -> Self {
        let dir = unique_dir(tag);
        let root = dir.join("storage");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&root).expect("create storage root");
        let socket = dir.join("api.sock");
        let index_path = root.join("index.sqlite");
        let config = Arc::new(ConfigSource::new(config_addr.to_owned(), DEFAULT_CACHE_TTL));
        // The fixture lists no camera, so every camera keeps its file value unless a test says otherwise.
        let detection = Arc::new(Mutex::new(detection_response(br#"{"cameras":[]}"#)));
        let detection_socket = dir.join("detection.sock");
        serve_detection_fixture(&detection_socket, Arc::clone(&detection));
        let mut server =
            ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &dir.join("absent.db"))
                .expect("bind")
                .with_index_path(&index_path)
                .with_detection_socket(detection_socket);
        if let Some(program) = program {
            server = server.with_ffmpeg_program(program);
        }
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            root,
            index_path,
            handle,
            detection,
        }
    }

    /// Replaces what the detection fixture answers; before the first request of a test only,
    /// because the server holds a flag read for a short window.
    fn set_detection(&self, body: &[u8]) {
        *self.detection.lock().expect("detection cell") = detection_response(body);
    }

    fn finish(&self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn seed_piece(&self, camera: &str, seq: i64, start_ms: i64, end_ms: i64, bytes: &[u8]) {
        let relative = piece_relative(camera, start_ms, seq);
        let path = self.root.join(&relative);
        std::fs::create_dir_all(path.parent().expect("piece directory")).expect("piece dirs");
        std::fs::write(&path, bytes).expect("write piece");
        self.insert_row(camera, seq, start_ms, end_ms, &relative);
    }

    fn seed_real_piece(&self, camera: &str, seq: i64, start_ms: i64, end_ms: i64) {
        let relative = piece_relative(camera, start_ms, seq);
        let path = self.root.join(&relative);
        std::fs::create_dir_all(path.parent().expect("piece directory")).expect("piece dirs");
        build_four_second_piece(&path);
        self.insert_row(camera, seq, start_ms, end_ms, &relative);
    }

    fn seed_missing_piece(&self, camera: &str, seq: i64, start_ms: i64, end_ms: i64) {
        self.insert_row(
            camera,
            seq,
            start_ms,
            end_ms,
            &piece_relative(camera, start_ms, seq),
        );
    }

    fn seed_piece_at_path(&self, camera: &str, seq: i64, start_ms: i64, end_ms: i64, path: &str) {
        self.insert_row(camera, seq, start_ms, end_ms, path);
    }

    fn insert_row(&self, camera: &str, seq: i64, start_ms: i64, end_ms: i64, path: &str) {
        let index = Connection::open(&self.index_path).expect("open index");
        index
            .execute_batch(INDEX_SCHEMA)
            .expect("create index schema");
        index
            .execute(
                "INSERT INTO pieces \
                 (camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 4096, 'h264')",
                params![camera, seq, start_ms, end_ms, FOUR_SECONDS, path],
            )
            .expect("insert piece");
    }

    async fn still(
        &self,
        role: &str,
        camera: &str,
        start: &str,
        end: &str,
        query: &str,
        extra: &[&str],
    ) -> Vec<u8> {
        let path =
            format!("/corvette/api/v1/media/{camera}/start/{start}/end/{end}/still.jpg{query}");
        let role_header = format!("Remote-Role: {role}");
        let mut headers = vec!["Remote-User: alice", role_header.as_str()];
        headers.extend(extra);
        let mut request = format!("GET {path} HTTP/1.0\r\n");
        for header in &headers {
            request.push_str(header);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        self.exchange(request.as_bytes()).await
    }

    async fn exchange(&self, request: &[u8]) -> Vec<u8> {
        let mut stream = UnixStream::connect(&self.socket).await.expect("connect");
        stream.write_all(request).await.expect("write");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("read to end");
        response
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-range-still-test-{}-{tag}-{id}",
        std::process::id()
    ))
}

fn piece_relative(camera: &str, start_ms: i64, seq: i64) -> String {
    format!("recordings/{camera}/2023-11-14/22/{start_ms}-{seq}.mp4")
}

fn base_plus(seconds: i64) -> String {
    (BASE_SECONDS + seconds).to_string()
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

fn assert_error(raw: &[u8], status_prefix: &str, code: &str) {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(status_code(&status), status_prefix, "status {status:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "error body is JSON"
    );
    let error: ErrorBody = serde_json::from_slice(&body).expect("error body parses");
    assert_eq!(error.code, code);
}

fn assert_jpeg(raw: &[u8]) -> Vec<u8> {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(headers.get("connection").map(String::as_str), Some("close"));
    assert!(
        body.starts_with(&[0xFF, 0xD8, 0xFF]),
        "body starts with JPEG magic"
    );
    body
}

fn jpeg_dimensions(body: &[u8]) -> (u32, u32) {
    let mut index = 2;
    while index + 9 < body.len() {
        if body[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = body[index + 1];
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let height = u32::from(u16::from_be_bytes([body[index + 5], body[index + 6]]));
            let width = u32::from(u16::from_be_bytes([body[index + 7], body[index + 8]]));
            return (width, height);
        }
        let segment_len = usize::from(u16::from_be_bytes([body[index + 2], body[index + 3]]));
        index += 2 + segment_len;
    }
    panic!("fixture picture carries no start-of-frame marker");
}

fn write_stub(tag: &str, body: &str) -> PathBuf {
    let path = unique_dir(tag).join("stub.sh");
    std::fs::create_dir_all(path.parent().expect("stub directory")).expect("stub directory");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    path
}

fn ffmpeg_available() -> bool {
    SystemCommand::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

fn build_four_second_piece(path: &Path) {
    let status = SystemCommand::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=15:duration=4",
        ])
        .args(["-c:v", "libx264", "-preset", "ultrafast"])
        .args([
            "-f",
            "mp4",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg fixture");
    assert!(status.success(), "fixture ffmpeg failed");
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
            "living": { "enabled": false, "friendly_name": null, "ui": { "order": 1 },
                        "detect": { "width": 640, "height": 480 } }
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

#[tokio::test]
async fn malformed_parameters_and_impossible_ranges_answer_before_any_read() {
    // A configuration address nothing listens on proves these answers arrive before any fetch.
    let env = TestEnv::start_with_config("malformed", "127.0.0.1:1");
    for (camera, start, end, query) in [
        ("fr%zzont", "1", "2", ""),
        ("front", "abc", "2", ""),
        ("front", "-1", "2", ""),
        ("front", "1", "1e999", ""),
        ("front", "1", "2", "?height=0"),
        ("front", "1", "2", "?height=721"),
        ("front", "1", "2", "?height=abc"),
        ("front", "1", "2", "?height="),
        ("front", "1", "2", "?height=-1"),
        ("front", "1", "2", "?height=1.5"),
        ("front", "1", "2", "?width=1"),
        ("front", "1", "2", "?height=1&height=2"),
    ] {
        let raw = env.still("admin", camera, start, end, query, &[]).await;
        assert_error(&raw, "400", "bad_request");
    }
    let inverted = env.still("admin", "front", "5000", "4000", "", &[]).await;
    assert_error(&inverted, "404", "not_found");
    let too_long = env.still("admin", "front", "0", "2678401", "", &[]).await;
    assert_error(&too_long, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn unknown_and_hidden_cameras_answer_not_found() {
    let env = TestEnv::start("hidden").await;
    let ghost = env.still("admin", "ghost", "1000", "2000", "", &[]).await;
    assert_error(&ghost, "404", "not_found");
    let (_, _, body) = http_parts(&ghost);
    let error: ErrorBody = serde_json::from_slice(&body).expect("error body parses");
    assert_eq!(error.message, "No such camera.");
    let hidden = env
        .still("frontonly", "back", "1000", "2000", "", &[])
        .await;
    assert_error(&hidden, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn a_range_no_stored_piece_covers_answers_not_found() {
    let env = TestEnv::start("no-piece").await;
    env.seed_piece(
        "front",
        0,
        BASE_MILLIS,
        BASE_MILLIS + 1_000,
        b"not-a-real-piece",
    );
    let raw = env
        .still("admin", "front", &base_plus(5), &base_plus(9), "", &[])
        .await;
    assert_error(&raw, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn bounds_past_every_storable_millisecond_answer_not_found() {
    let env = TestEnv::start("max-millis").await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 1_000, b"x");
    // These seconds saturate `to_millis` at `i64::MAX`; no piece can end past it.
    let bound = "9223372036854775.807";
    let raw = env.still("admin", "front", bound, bound, "", &[]).await;
    assert_error(&raw, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn a_real_piece_answers_one_jpeg_at_the_requested_height() {
    if !ffmpeg_available() {
        eprintln!("skipping: ffmpeg is not in this environment");
        return;
    }
    let env = TestEnv::start("real").await;
    env.seed_real_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 4_000);
    let raw = env
        .still(
            "admin",
            "front",
            &base_plus(0),
            &base_plus(4),
            "?height=120",
            &[],
        )
        .await;
    let body = assert_jpeg(&raw);
    let (width, height) = jpeg_dimensions(&body);
    assert_eq!(height, 120);
    assert_eq!(width % 2, 0, "scaled width is even");
    let range_ignored = env
        .still(
            "admin",
            "front",
            &base_plus(0),
            &base_plus(4),
            "?height=120",
            &["Range: bytes=0-9"],
        )
        .await;
    let (status, headers, body_again) = http_parts(&range_ignored);
    assert_eq!(status_code(&status), "200", "a Range header is ignored");
    assert!(!headers.contains_key("content-range"));
    assert_eq!(body_again, body);
    let point = base_plus(2);
    let equal_bounds = env
        .still("admin", "front", &point, &point, "?height=120", &[])
        .await;
    assert_jpeg(&equal_bounds);
    env.finish();
}

#[tokio::test]
async fn a_mis_pathed_or_missing_piece_answers_recording_unavailable() {
    let env = TestEnv::start("bad-path").await;
    env.seed_piece_at_path(
        "front",
        0,
        BASE_MILLIS,
        BASE_MILLIS + 4_000,
        "elsewhere/front.mp4",
    );
    let raw = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert_error(&raw, "503", "recording_unavailable");
    env.seed_missing_piece("front", 1, BASE_MILLIS + 4_000, BASE_MILLIS + 8_000);
    let missing = env
        .still("admin", "front", &base_plus(5), &base_plus(7), "", &[])
        .await;
    assert_error(&missing, "503", "recording_unavailable");
    env.finish();
}

#[tokio::test]
async fn a_failing_or_absent_decoder_answers_frame_unavailable() {
    let failing = write_stub("failing", "echo boom >&2\nexit 1");
    let env = TestEnv::start_with_program("decoder-fails", &failing).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 4_000, b"stub-input");
    let raw = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert_error(&raw, "503", "frame_unavailable");
    env.finish();

    let env =
        TestEnv::start_with_program("decoder-absent", Path::new("/nonexistent/ffmpeg-ghost")).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 4_000, b"stub-input");
    let raw = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert_error(&raw, "503", "frame_unavailable");
    env.finish();
}

async fn wait_for_pid_file(path: &Path) -> String {
    for _ in 0..80 {
        match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => return text,
            _ => tokio::time::sleep(tokio::time::Duration::from_millis(100)).await,
        }
    }
    panic!("the stub never reported its pid");
}

#[tokio::test]
async fn a_decoder_past_the_connection_deadline_is_killed() {
    let pid_file = unique_dir("deadline-pid").join("child.pid");
    let _ = std::fs::create_dir_all(pid_file.parent().expect("pid directory"));
    let stub = write_stub(
        "deadline",
        &format!("echo $$ > '{}'\nexec sleep 30", pid_file.display()),
    );
    let env = TestEnv::start_with_program("deadline", &stub).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 4_000, b"stub-input");
    let raw = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert!(
        !raw.starts_with(b"HTTP/1.0 200"),
        "the deadline closes the connection without an answer"
    );
    let child_pid = wait_for_pid_file(&pid_file).await.trim().to_owned();
    let mut killed = false;
    for _ in 0..60 {
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        let alive = SystemCommand::new("sh")
            .args(["-c", &format!("kill -0 {child_pid} 2>/dev/null")])
            .status()
            .is_ok_and(|status| status.success());
        if !alive {
            killed = true;
            break;
        }
    }
    assert!(
        killed,
        "the stub child {child_pid} outlived the connection deadline"
    );
    env.finish();
}

#[tokio::test]
async fn a_third_concurrent_decoder_waits_for_a_free_slot() {
    let stub = write_stub("slow", "sleep 1\nprintf '\\377\\330\\377'");
    let env = TestEnv::start_with_program("slow", &stub).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 10_000, b"stub-input");
    let started = Instant::now();
    // Three distinct ranges so no request can be answered from the cache.
    let (s1, e1) = (base_plus(0), base_plus(1));
    let (s2, e2) = (base_plus(2), base_plus(3));
    let (s3, e3) = (base_plus(4), base_plus(5));
    let (first, second, third) = tokio::join!(
        env.still("admin", "front", &s1, &e1, "", &[]),
        env.still("admin", "front", &s2, &e2, "", &[]),
        env.still("admin", "front", &s3, &e3, "", &[]),
    );
    let elapsed = started.elapsed();
    for raw in <[Vec<u8>; 3]>::from((first, second, third)) {
        assert_jpeg(&raw);
    }
    assert!(
        elapsed.as_millis() >= 1_800,
        "three decoders under a cap of two need two waves, took {elapsed:?}"
    );
    env.finish();
}

#[tokio::test]
async fn a_cached_frame_is_answered_without_running_the_decoder_again() {
    let counter = unique_dir("cache-counter").join("runs.txt");
    std::fs::create_dir_all(counter.parent().expect("counter directory")).expect("counter dir");
    let stub = write_stub(
        "cache",
        &format!(
            "echo run >> '{}'\nprintf '\\377\\330\\377'",
            counter.display()
        ),
    );
    let env = TestEnv::start_with_program("cache", &stub).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 4_000, b"stub-input");
    let first = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert_jpeg(&first);
    let second = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert_jpeg(&second);
    let runs = std::fs::read_to_string(&counter).expect("read counter");
    assert_eq!(
        runs.matches("run").count(),
        1,
        "the stub ran more than once"
    );
    env.finish();
}

#[tokio::test]
async fn a_failed_decode_is_not_cached_and_the_next_attempt_decodes_again() {
    let runs = unique_dir("fail-once-runs").join("runs.txt");
    std::fs::create_dir_all(runs.parent().expect("runs directory")).expect("runs directory");
    let stub = write_stub(
        "fail-once",
        &format!(
            "n=$(cat '{}' 2>/dev/null || echo 0)\nn=$((n + 1))\necho $n > '{}'\n[ \"$n\" -gt 1 ] || exit 1\nprintf '\\377\\330\\377'",
            runs.display(),
            runs.display()
        ),
    );
    let env = TestEnv::start_with_program("fail-once", &stub).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 4_000, b"stub-input");
    let first = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert_error(&first, "503", "frame_unavailable");
    let second = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    assert_jpeg(&second);
    let attempts = std::fs::read_to_string(&runs).expect("read run counter");
    assert_eq!(
        attempts.trim(),
        "2",
        "the second request must run the stub again"
    );
    env.finish();
}

#[tokio::test]
async fn the_decoded_frame_sits_at_the_range_midpoint_not_its_start() {
    let argv = unique_dir("midpoint-argv").join("argv.txt");
    std::fs::create_dir_all(argv.parent().expect("argv directory")).expect("argv directory");
    let stub = write_stub(
        "midpoint",
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\nprintf '\\377\\330\\377'",
            argv.display()
        ),
    );
    let env = TestEnv::start_with_program("midpoint", &stub).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 6_000, b"stub-input");
    let raw = env
        .still("admin", "front", &base_plus(0), &base_plus(5), "", &[])
        .await;
    assert_jpeg(&raw);
    let recorded: Vec<String> = std::fs::read_to_string(&argv)
        .expect("read stub argv")
        .lines()
        .map(str::to_owned)
        .collect();
    let index = recorded
        .iter()
        .position(|arg| arg == "-ss")
        .expect("the stub records its -ss argument");
    assert_eq!(
        recorded[index + 1],
        "2.500",
        "the seek names the midpoint offset, not the range start"
    );
    env.finish();
}

#[tokio::test]
async fn a_decoder_filling_its_stderr_pipe_still_answers_well_inside_the_deadline() {
    let stub = write_stub(
        "stderr-flood",
        "head -c 70000 /dev/zero >&2\nprintf '\\377\\330\\377'",
    );
    let env = TestEnv::start_with_program("stderr-flood", &stub).await;
    env.seed_piece("front", 0, BASE_MILLIS, BASE_MILLIS + 4_000, b"stub-input");
    let started = Instant::now();
    let raw = env
        .still("admin", "front", &base_plus(0), &base_plus(4), "", &[])
        .await;
    let elapsed = started.elapsed();
    assert_jpeg(&raw);
    assert!(
        elapsed < CONNECTION_TIMEOUT / 2,
        "the stderr flood stalled the request: {elapsed:?}"
    );
    env.finish();
}

#[tokio::test]
async fn a_range_still_for_a_camera_that_is_off_answers_no_picture() {
    let env = TestEnv::start("off-camera").await;
    let raw = env.still("admin", "living", "1000", "2000", "", &[]).await;
    assert_error(&raw, "404", "no_picture");
    env.finish();
}

#[tokio::test]
async fn a_range_still_for_a_camera_the_service_reports_off_answers_no_picture() {
    let env = TestEnv::start("off-by-service").await;
    env.set_detection(br#"{"cameras":[{"camera":"front","state":"off"}]}"#);
    let raw = env.still("admin", "front", "1000", "2000", "", &[]).await;
    assert_error(&raw, "404", "no_picture");
    env.finish();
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
