//! Tests the scrub-preview routes against a fixture config server, a seeded
//! Frigate-shaped database and a temporary media root of real files.

use corvette_api::ErrorBody;
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::task::JoinHandle;

const CACHE_TTL: Duration = Duration::from_mins(5);

const LIST: &str = "/corvette/api/v1/previews";
const FILES: &str = "/corvette/api/v1/previews/";

const PREVIEWS_SCHEMA: &str = "
CREATE TABLE previews (
    id TEXT PRIMARY KEY,
    camera TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    start_time REAL NOT NULL,
    end_time REAL NOT NULL,
    duration REAL NOT NULL
);
";

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    db_path: PathBuf,
    media_root: PathBuf,
    handle: JoinHandle<()>,
}

impl TestEnv {
    async fn start(tag: &str) -> Self {
        let config_addr = Fixture::start(config_response(&fixture_config())).await;
        let dir = unique_dir(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test directory");
        let socket = dir.join("api.sock");
        let db_path = dir.join("frigate.db");
        let media_root = dir.join("media");
        std::fs::create_dir_all(&media_root).expect("create media root");
        let config = Arc::new(ConfigSource::new(config_addr, CACHE_TTL));
        let server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &db_path)
            .expect("bind")
            .with_media_root(&media_root);
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            db_path,
            media_root,
            handle,
        }
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Inserts one `previews` row per (camera, start, end, path) tuple.
    fn seed(&self, rows: &[(&str, f64, f64, &str)]) {
        let db = Connection::open(&self.db_path).expect("create test database");
        db.execute_batch(PREVIEWS_SCHEMA)
            .expect("create previews schema");
        for (index, (camera, start, end, path)) in rows.iter().enumerate() {
            db.execute(
                "INSERT INTO previews (id, camera, path, start_time, end_time, duration) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    format!("row-{index}"),
                    camera,
                    path,
                    start,
                    end,
                    end - start
                ],
            )
            .expect("insert preview row");
        }
    }

    /// Writes `<media root>/clips/previews/<camera>/<name>` and returns its bytes.
    fn write_file(&self, camera: &str, name: &str) -> Vec<u8> {
        let dir = self.media_root.join("clips").join("previews").join(camera);
        std::fs::create_dir_all(&dir).expect("create previews directory");
        let bytes: Vec<u8> = (0_u8..100).collect();
        std::fs::write(dir.join(name), &bytes).expect("write preview file");
        bytes
    }

    async fn get(&self, path: &str, role: &str, headers: &[&str]) -> Vec<u8> {
        let mut request =
            format!("GET {path} HTTP/1.0\r\nRemote-User: alice\r\nRemote-Role: {role}\r\n");
        for header in headers {
            request.push_str(header);
            request.push_str("\r\n");
        }
        request.push_str("\r\n");
        exchange(&self.socket, request.as_bytes()).await
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-previews-test-{}-{tag}-{id}",
        std::process::id()
    ))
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

fn assert_json_framing(headers: &HashMap<String, String>, body: &[u8]) {
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "Content-Type must be exactly application/json"
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let declared: usize = headers
        .get("content-length")
        .expect("response carries a Content-Length")
        .parse()
        .expect("Content-Length is a number");
    assert_eq!(declared, body.len(), "Content-Length must match the body");
}

fn assert_error(raw: &[u8], status_prefix: &str, code: &str) {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(
        status_code(&status),
        status_prefix,
        "status line {status:?}"
    );
    assert_json_framing(&headers, &body);
    let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
    assert_eq!(error.code, code);
}

struct Fixture;

impl Fixture {
    async fn start(response: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture server");
        let addr = listener.local_addr().expect("fixture addr").to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _peer)) = listener.accept().await else {
                    break;
                };
                let response = response.clone();
                tokio::spawn(async move {
                    read_request(&mut stream).await;
                    let _ = stream.write_all(&response).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }
}

async fn read_request(stream: &mut TcpStream) {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            return;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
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

/// Enables `front`, `back` and `back yard`; `frontonly` sees only `front`.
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
async fn previews_list_answers_overlapping_rows_in_start_order() {
    let env = TestEnv::start("overlap").await;
    env.seed(&[
        (
            "front",
            1100.0,
            1300.0,
            "/media/frigate/clips/previews/front/1100.0-1300.0.mp4",
        ),
        (
            "front",
            900.0,
            1600.0,
            "/media/frigate/clips/previews/front/900.0-1600.0.mp4",
        ),
        (
            "front",
            2000.0,
            2200.0,
            "/media/frigate/clips/previews/front/2000.0-2200.0.mp4",
        ),
        (
            "front",
            1050.0,
            1150.0,
            "/media/frigate/clips/previews/front/preview_broken.mp4",
        ),
        (
            "front",
            1060.0,
            1070.0,
            "/media/frigate/clips/previews/back/1060.0-1070.0.mp4",
        ),
    ]);

    let raw = env
        .get(
            &format!("{LIST}?camera=front&start=1000&end=1500"),
            "admin",
            &[],
        )
        .await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert_json_framing(&headers, &body);
    assert_eq!(
        String::from_utf8_lossy(&body),
        r#"{"previews":[{"camera":"front","start":900.0,"end":1600.0,"url":"/corvette/api/v1/previews/front/900.0-1600.0.mp4"},{"camera":"front","start":1100.0,"end":1300.0,"url":"/corvette/api/v1/previews/front/1100.0-1300.0.mp4"}]}"#,
        "spanning row first by start, the outside row and both bad-path rows absent"
    );
    env.finish();
}

#[tokio::test]
async fn previews_list_accepts_equal_bounds_and_the_longest_allowed_range() {
    let env = TestEnv::start("bounds").await;
    env.seed(&[(
        "front",
        900.0,
        1600.0,
        "/media/frigate/clips/previews/front/900.0-1600.0.mp4",
    )]);

    let equal = env
        .get(
            &format!("{LIST}?camera=front&start=1000&end=1000"),
            "admin",
            &[],
        )
        .await;
    let (status, headers, body) = http_parts(&equal);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert_json_framing(&headers, &body);
    assert!(
        String::from_utf8_lossy(&body).contains("900.0-1600.0.mp4"),
        "a preview spanning the moment is an answer for equal bounds: {body:?}"
    );

    let longest = env
        .get(
            &format!("{LIST}?camera=front&start=0&end=2678400"),
            "admin",
            &[],
        )
        .await;
    let (status, _, _) = http_parts(&longest);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    env.finish();
}

#[tokio::test]
async fn previews_list_rejects_malformed_queries() {
    let env = TestEnv::start("bad-queries").await;
    for query in [
        "",
        "start=1000&end=1500",
        "camera=&start=1000&end=1500",
        "camera=front&camera=back&start=1000&end=1500",
        "camera=front&start=abc&end=1500",
        "camera=front&start=1500&end=1000",
        "camera=front&start=0&end=2678400.1",
        "camera=front&start=inf&end=1500",
        "camera=front&start=-1&end=1500",
        "camera=front&start=1000&end=1500&height=5",
    ] {
        let raw = env.get(&format!("{LIST}?{query}"), "admin", &[]).await;
        assert_error(&raw, "400", "bad_request");
    }
    env.finish();
}

#[tokio::test]
async fn previews_list_answers_the_same_empty_list_for_hidden_and_unknown_camera() {
    let env = TestEnv::start("hidden").await;
    env.seed(&[(
        "back",
        1000.0,
        1100.0,
        "/media/frigate/clips/previews/back/1000.0-1100.0.mp4",
    )]);

    let hidden = env
        .get(
            &format!("{LIST}?camera=back&start=1000&end=1100"),
            "frontonly",
            &[],
        )
        .await;
    let unknown = env
        .get(
            &format!("{LIST}?camera=ghost&start=1000&end=1100"),
            "admin",
            &[],
        )
        .await;
    for raw in [&hidden, &unknown] {
        let (status, headers, body) = http_parts(raw);
        assert_eq!(status_code(&status), "200", "status line {status:?}");
        assert_json_framing(&headers, &body);
        assert_eq!(String::from_utf8_lossy(&body), r#"{"previews":[]}"#);
    }
    let (_, _, hidden_body) = http_parts(&hidden);
    let (_, _, unknown_body) = http_parts(&unknown);
    assert_eq!(
        hidden_body, unknown_body,
        "a hidden camera must not be distinguishable"
    );
    env.finish();
}

#[tokio::test]
async fn previews_list_percent_decodes_the_camera_name() {
    let env = TestEnv::start("space-name").await;
    env.seed(&[(
        "back yard",
        900.0,
        1600.0,
        "/media/frigate/clips/previews/back yard/900.0-1600.0.mp4",
    )]);

    let raw = env
        .get(
            &format!("{LIST}?camera=back%20yard&start=1000&end=1500"),
            "admin",
            &[],
        )
        .await;
    let (status, _, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert!(
        String::from_utf8_lossy(&body)
            .contains(r#""url":"/corvette/api/v1/previews/back%20yard/900.0-1600.0.mp4""#),
        "the answer re-encodes the camera name: {body:?}"
    );
    env.finish();
}

#[tokio::test]
async fn preview_bytes_answers_the_whole_file() {
    let env = TestEnv::start("whole").await;
    let bytes = env.write_file("front", "1100.0-1300.0.mp4");

    let raw = env
        .get(&format!("{FILES}front/1100.0-1300.0.mp4"), "admin", &[])
        .await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("video/mp4")
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(
        headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(body, bytes, "the served bytes are the file's bytes");
    env.finish();
}

#[tokio::test]
async fn preview_bytes_answers_byte_ranges() {
    let env = TestEnv::start("ranges").await;
    let bytes = env.write_file("front", "1100.0-1300.0.mp4");

    for (spec, range) in [
        ("bytes=10-19", "bytes 10-19/100"),
        ("bytes=95-", "bytes 95-99/100"),
        ("bytes=-5", "bytes 95-99/100"),
        ("bytes=0-0", "bytes 0-0/100"),
    ] {
        let raw = env
            .get(
                &format!("{FILES}front/1100.0-1300.0.mp4"),
                "admin",
                &[&format!("Range: {spec}")],
            )
            .await;
        let (status, headers, body) = http_parts(&raw);
        assert_eq!(
            status_code(&status),
            "206",
            "range {spec}: status line {status:?}"
        );
        assert_eq!(
            headers.get("content-range").map(String::as_str),
            Some(range),
            "range {spec}"
        );
        assert_eq!(
            headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        let (start, rest) = range["bytes ".len()..].split_once('-').expect("range text");
        let start: usize = start.parse().expect("range start");
        let end: usize = rest[..rest.find('/').expect("total separator")]
            .parse()
            .expect("range end");
        assert_eq!(body, bytes[start..=end], "range {spec} body");
    }
    env.finish();
}

#[tokio::test]
async fn preview_bytes_rejects_an_unsatisfiable_range() {
    let env = TestEnv::start("unsatisfiable").await;
    env.write_file("front", "1100.0-1300.0.mp4");

    for spec in ["bytes=100-", "bytes=1000-1100"] {
        let raw = env
            .get(
                &format!("{FILES}front/1100.0-1300.0.mp4"),
                "admin",
                &[&format!("Range: {spec}")],
            )
            .await;
        let (status, headers, body) = http_parts(&raw);
        assert_eq!(
            status_code(&status),
            "416",
            "range {spec}: status line {status:?}"
        );
        assert_eq!(
            headers.get("content-range").map(String::as_str),
            Some("bytes */100"),
            "range {spec}"
        );
        let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
        assert_eq!(error.code, "range_unsatisfiable");
    }
    env.finish();
}

#[tokio::test]
async fn preview_bytes_rejects_names_outside_the_preview_shape() {
    let env = TestEnv::start("bad-names").await;
    env.write_file("front", "1100.0-1300.0.mp4");

    for path in [
        format!("{FILES}front/.."),
        format!("{FILES}front/1.2.3-4.mp4"),
        format!("{FILES}front/1100.0%2F1300.0.mp4"),
        format!("{FILES}front/1100.0-1300.mkv"),
        format!("{FILES}front/1100.0-1300.MP4"),
        format!("{FILES}front/1100.0-1300.0.mp4.mp4"),
        format!("{FILES}front/"),
        format!("{FILES}../1100.0-1300.0.mp4"),
    ] {
        let raw = env.get(&path, "admin", &[]).await;
        assert_error(&raw, "404", "not_found");
    }
    env.finish();
}

#[tokio::test]
async fn preview_bytes_answers_the_same_not_found_for_hidden_camera_and_missing_file() {
    let env = TestEnv::start("same-404").await;
    env.write_file("back", "1000.0-1100.0.mp4");

    let missing = env
        .get(&format!("{FILES}front/9999.0-9999.5.mp4"), "admin", &[])
        .await;
    let hidden = env
        .get(&format!("{FILES}back/1000.0-1100.0.mp4"), "frontonly", &[])
        .await;
    let unknown = env
        .get(&format!("{FILES}ghost/1000.0-1100.0.mp4"), "admin", &[])
        .await;
    let (missing_status, _, missing_body) = http_parts(&missing);
    for raw in [&hidden, &unknown] {
        let (status, _, body) = http_parts(raw);
        assert_eq!(status, missing_status);
        assert_eq!(body, missing_body, "every absence answers identically");
    }
    assert_error(&missing, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn preview_bytes_refuses_a_symlink_pointing_out_of_the_media_root() {
    let env = TestEnv::start("symlink").await;
    let outside = env.dir.join("outside.mp4");
    std::fs::write(&outside, b"outside bytes").expect("write outside file");
    let previews_dir = env.media_root.join("clips").join("previews").join("front");
    std::fs::create_dir_all(&previews_dir).expect("create previews directory");
    std::os::unix::fs::symlink(&outside, previews_dir.join("2000.0-2100.0.mp4"))
        .expect("create symlink");

    let raw = env
        .get(&format!("{FILES}front/2000.0-2100.0.mp4"), "admin", &[])
        .await;
    assert_error(&raw, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn preview_bytes_serves_a_percent_encoded_camera_name() {
    let env = TestEnv::start("space-name").await;
    let bytes = env.write_file("back yard", "900.0-1600.0.mp4");

    let raw = env
        .get(
            &format!("{FILES}back%20yard/900.0-1600.0.mp4"),
            "admin",
            &[],
        )
        .await;
    let (status, _, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert_eq!(body, bytes);
    env.finish();
}
