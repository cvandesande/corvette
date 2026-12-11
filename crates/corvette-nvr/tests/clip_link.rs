//! Tests the clip-link route against a fixture config server and a recording index.

use corvette_api::ErrorBody;
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use corvette_nvr::strip_store;
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::task::JoinHandle;

/// Long enough that every request in one test shares a single config fetch.
const CACHE_TTL: Duration = Duration::from_mins(5);

/// The recording index's DDL for the tables the footage and window reads use.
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
CREATE TABLE IF NOT EXISTS motion (
    camera TEXT NOT NULL,
    second INTEGER NOT NULL,
    UNIQUE (camera, second)
);
";

/// A backing database with its own tables: a handler reading it instead of the
/// index fails instead of passing on seeded rows.
fn seed_frigate_database(path: &Path) {
    let db = Connection::open(path).expect("create backing database");
    db.execute_batch("CREATE TABLE events (id INTEGER PRIMARY KEY, camera TEXT);")
        .expect("create backing schema");
}

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    index_path: PathBuf,
    root: PathBuf,
    handle: JoinHandle<()>,
}

impl TestEnv {
    async fn start(tag: &str) -> Self {
        Self::with_config(tag, Some(config_response(&fixture_config())), None).await
    }

    /// A server whose clock answers `now` for every request.
    async fn start_with_clock(tag: &str, now: f64) -> Self {
        Self::with_config(tag, Some(config_response(&fixture_config())), Some(now)).await
    }

    /// A config address where nothing answers, as a stopped backing would.
    async fn refusing(tag: &str) -> Self {
        Self::with_config(tag, None, None).await
    }

    async fn with_config(tag: &str, config_response: Option<Vec<u8>>, clock: Option<f64>) -> Self {
        let config_addr = Fixture::start(config_response).await;
        let dir = unique_dir(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test directory");
        let socket = dir.join("api.sock");
        let db_path = dir.join("frigate.db");
        let index_path = dir.join("index.sqlite");
        let root = dir.join("storage");
        std::fs::create_dir_all(&root).expect("create media root");
        seed_frigate_database(&db_path);
        let config = Arc::new(ConfigSource::new(config_addr, CACHE_TTL));
        let server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &db_path)
            .expect("bind")
            .with_index_path(&index_path)
            .with_media_root(&root);
        let server = match clock {
            Some(now) => server.with_clock(move || now),
            None => server,
        };
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            index_path,
            root,
            handle,
        }
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// Creates the recording index and inserts one piece per `(camera, start_ms, end_ms)` row.
    fn seed(&self, rows: &[(&str, i64, i64)]) {
        let db = Connection::open(&self.index_path).expect("create test index");
        db.execute_batch(INDEX_SCHEMA).expect("create index schema");
        for (index, (camera, start_ms, end_ms)) in rows.iter().enumerate() {
            let seq =
                i64::try_from(index).expect("a fixture holds fewer pieces than an i64 counts");
            db.execute(
                "INSERT INTO pieces \
                 (camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec) \
                 VALUES (?, ?, ?, ?, 4.0, ?, 4096, 'h264')",
                params![
                    camera,
                    seq,
                    start_ms,
                    end_ms,
                    format!("/recordings/{camera}/{seq}.mp4")
                ],
            )
            .expect("insert piece");
        }
    }

    /// Adds motion seconds to the index seeded by `seed`.
    fn seed_motion(&self, rows: &[(&str, i64)]) {
        let db = Connection::open(&self.index_path).expect("open test index");
        for (camera, second) in rows {
            db.execute(
                "INSERT INTO motion (camera, second) VALUES (?, ?)",
                params![camera, second],
            )
            .expect("insert motion second");
        }
    }

    /// Stores one picture at a wall time, the way the picture writer does.
    fn store(&self, camera: &str, wall_ms: i64, jpeg: &[u8]) {
        strip_store::append(&self.root, camera, wall_ms, jpeg).expect("store a picture");
    }

    async fn clip_link(&self, role: &str, query: &str) -> Vec<u8> {
        exchange(&self.socket, &clip_link_request(role, query)).await
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-clip-link-test-{}-{tag}-{id}",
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

fn clip_link_request(role: &str, query: &str) -> Vec<u8> {
    get(
        &format!("/corvette/api/v1/clip-link?{query}"),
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

fn assert_framing(headers: &HashMap<String, String>, body: &[u8]) {
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "Content-Type must be exactly application/json"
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

/// A link answer: the exact playlist address, plus the range-still address or its absence.
fn assert_clip_link(raw: &[u8], url: &str, still: Option<&str>) {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert_framing(&headers, &body);
    let still = still.map_or_else(|| "null".to_owned(), |still| format!(r#""{still}""#));
    assert_eq!(
        String::from_utf8_lossy(&body),
        format!(r#"{{"url":"{url}","still":{still}}}"#),
        "body must be the playlist address, the still and nothing else"
    );
}

/// A table row's answer, with the query named in every failure message.
fn assert_bad_request(raw: &[u8], query: &str) {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(
        status_code(&status),
        "400",
        "query {query:?} answered {status:?}"
    );
    assert_framing(&headers, &body);
    let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
    assert_eq!(
        error.code, "bad_request",
        "query {query:?} answered {error:?}"
    );
}

fn assert_error_shape(raw: &[u8], status_prefix: &str, code: &str) {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(
        status_code(&status),
        status_prefix,
        "status line {status:?}"
    );
    assert_framing(&headers, &body);
    let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
    assert_eq!(error.code, code);
}

/// A config server: `Some` answers every fetch, `None` closes each connection at once.
struct Fixture;

impl Fixture {
    async fn start(response: Option<Vec<u8>>) -> String {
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
                    let Some(response) = response else {
                        drop(stream);
                        return;
                    };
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
async fn clip_link_answers_the_playlist_address_for_a_recorded_range() {
    let env = TestEnv::start("playlist").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);
    env.store("front", 1_100_500, b"j");

    let raw = env
        .clip_link("admin", "camera=front&start=1100&end=1400")
        .await;
    assert_clip_link(
        &raw,
        "/corvette/api/v1/media/front/start/1096/end/1404/master.m3u8",
        Some("/corvette/api/v1/pictures/front/1100500"),
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_pads_the_address_by_four_seconds_on_each_side() {
    let env = TestEnv::start("padding").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);
    env.store("front", 1_000_000, b"j");

    let raw = env
        .clip_link("admin", "camera=front&start=1000&end=1010")
        .await;
    assert_clip_link(
        &raw,
        "/corvette/api/v1/media/front/start/996/end/1014/master.m3u8",
        Some("/corvette/api/v1/pictures/front/1000000"),
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_caps_the_padded_end_at_the_request_moment() {
    for (now, end) in [(1_100.0, "1014"), (1_012.0, "1012"), (1_005.0, "1010")] {
        let env = TestEnv::start_with_clock("tail-cap", now).await;
        env.seed(&[("front", 1_000_000, 1_500_000)]);
        env.store("front", 1_000_000, b"j");
        let raw = env
            .clip_link("admin", "camera=front&start=1000&end=1010")
            .await;
        assert_clip_link(
            &raw,
            &format!("/corvette/api/v1/media/front/start/996/end/{end}/master.m3u8"),
            Some("/corvette/api/v1/pictures/front/1000000"),
        );
        env.finish();
    }
}

#[tokio::test]
async fn clip_link_percent_encodes_the_camera_name_in_the_address() {
    let env = TestEnv::start("space-name").await;
    env.seed(&[("back yard", 1_000_000, 1_500_000)]);
    env.store("back yard", 1_100_000, b"j");

    let raw = env
        .clip_link("admin", "camera=back%20yard&start=1100&end=1400")
        .await;
    assert_clip_link(
        &raw,
        "/corvette/api/v1/media/back%20yard/start/1096/end/1404/master.m3u8",
        Some("/corvette/api/v1/pictures/back%20yard/1100000"),
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_for_a_camera_outside_the_role_answers_not_found() {
    let env = TestEnv::start("outside-role").await;
    env.seed(&[("back", 1_000_000, 1_500_000)]);

    let raw = env
        .clip_link("frontonly", "camera=back&start=1100&end=1400")
        .await;
    assert_error_shape(&raw, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn clip_link_answers_the_same_body_for_every_not_found_case() {
    let env = TestEnv::start("same-not-found").await;
    env.seed(&[
        ("front", 1_000_000, 1_500_000),
        ("back", 1_000_000, 1_500_000),
    ]);

    let unknown_camera = env
        .clip_link("admin", "camera=ghost&start=1100&end=1400")
        .await;
    let outside_role = env
        .clip_link("frontonly", "camera=back&start=1100&end=1400")
        .await;
    let no_footage_in_range = env
        .clip_link("admin", "camera=front&start=5000&end=5100")
        .await;

    let mut first: Option<(String, Vec<u8>)> = None;
    for raw in [&unknown_camera, &outside_role, &no_footage_in_range] {
        let (status, headers, body) = http_parts(raw);
        assert_eq!(status_code(&status), "404", "status line {status:?}");
        assert_framing(&headers, &body);
        let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
        assert_eq!(error.code, "not_found");
        match &first {
            Some((first_status, first_body)) => {
                assert_eq!(status, *first_status);
                assert_eq!(body, *first_body);
            }
            None => first = Some((status, body)),
        }
    }
    env.finish();
}

#[tokio::test]
async fn clip_link_overlap_is_half_open_at_both_ends() {
    let env = TestEnv::start("half-open").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);

    for query in [
        "camera=front&start=1500&end=1600",
        "camera=front&start=900&end=1000",
    ] {
        let raw = env.clip_link("admin", query).await;
        assert_error_shape(&raw, "404", "not_found");
    }
    for (query, url) in [
        (
            "camera=front&start=1499&end=1600",
            "/corvette/api/v1/media/front/start/1495/end/1604/master.m3u8",
        ),
        (
            "camera=front&start=900&end=1001",
            "/corvette/api/v1/media/front/start/896/end/1005/master.m3u8",
        ),
    ] {
        let raw = env.clip_link("admin", query).await;
        assert_clip_link(&raw, url, None);
    }
    env.finish();
}

#[tokio::test]
async fn clip_link_serves_a_camera_that_is_switched_off_when_the_role_may_see_it() {
    let env = TestEnv::start("off-camera").await;
    env.seed(&[("living", 1_000_000, 1_500_000)]);

    let raw = env
        .clip_link("admin", "camera=living&start=1100&end=1400")
        .await;
    // A switched-off camera stores no pictures, so its link carries no still.
    assert_clip_link(
        &raw,
        "/corvette/api/v1/media/living/start/1096/end/1404/master.m3u8",
        None,
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_uses_the_requested_range_in_the_address_not_the_recording() {
    let env = TestEnv::start("requested-range").await;
    env.seed(&[("front", 1_000_000, 5_000_000)]);
    env.store("front", 1_250_500, b"j");

    let raw = env
        .clip_link("admin", "camera=front&start=1250.5&end=1260")
        .await;
    assert_clip_link(
        &raw,
        "/corvette/api/v1/media/front/start/1246.5/end/1264/master.m3u8",
        Some("/corvette/api/v1/pictures/front/1250500"),
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_refuses_the_retired_height_parameter_before_any_lookup() {
    let env = TestEnv::refusing("height-retired").await;

    assert_bad_request(
        &env.clip_link("admin", "camera=front&start=1100&end=1400&height=360")
            .await,
        "camera=front&start=1100&end=1400&height=360",
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_omits_the_still_when_the_window_holds_no_record() {
    let env = TestEnv::start("still-gap").await;
    env.seed(&[("front", 1_000_000, 1_100_000)]);

    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=1000&end=2000")
            .await,
        "/corvette/api/v1/media/front/start/996/end/2004/master.m3u8",
        None,
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_refuses_a_malformed_height_before_any_lookup() {
    let env = TestEnv::refusing("height-before-lookup").await;

    for query in [
        "camera=front&start=1100&end=1400&height=0",
        "camera=front&start=1100&end=1400&height=721",
        "camera=front&start=1100&end=1400&height=2.0",
        "camera=front&start=1100&end=1400&height=+5",
    ] {
        assert_bad_request(&env.clip_link("admin", query).await, query);
    }
    env.finish();
}

#[tokio::test]
async fn clip_link_answers_bad_request_for_every_malformed_query() {
    const BAD_QUERIES: &[&str] = &[
        "start=1100&end=1400",
        "camera=front&end=1400",
        "camera=front&start=1100",
        "",
        "camera=front&start=1100&end=1400&after=1",
        "camera=front&camera=back&start=1100&end=1400",
        "camera=front&start=1100&start=1200&end=1400",
        "camera=front&start=1100&end=1400&end=1500",
        "camera&start=1100&end=1400",
        "camera=front&start&end=1400",
        "camera=front&start=1100&end",
        "&camera=front&start=1100&end=1400",
        "camera=front&&start=1100&end=1400",
        "camera=front&start=1100&end=1400&",
        "camera=&start=1100&end=1400",
        "camera=front&start=&end=1400",
        "camera=%zz&start=1100&end=1400",
        "camera=front%&start=1100&end=1400",
        "camera=front%2&start=1100&end=1400",
        "camera=%ff&start=1100&end=1400",
        "camera=front&start=abc&end=1400",
        "camera=front&start=1100&end=1e",
        "camera=front&start=-1&end=1400",
        "camera=front&start=inf&end=1400",
        "camera=front&start=1100&end=NaN",
        "camera=front&start=1100&end=infinity",
        "camera=front&start=1400&end=1400",
        "camera=front&start=1400&end=1100",
        "camera=front&start=0&end=2678400.5",
        "camera=front&start=1100&end=1400&height=0",
        "camera=front&start=1100&end=1400&height=721",
        "camera=front&start=1100&end=1400&height=abc",
        "camera=front&start=1100&end=1400&height=",
    ];
    let env = TestEnv::start("bad-request").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);

    for query in BAD_QUERIES {
        assert_bad_request(&env.clip_link("admin", query).await, query);
    }

    let no_question_mark = exchange(
        &env.socket,
        &get(
            "/corvette/api/v1/clip-link",
            &["Remote-User: alice", "Remote-Role: admin"],
        ),
    )
    .await;
    assert_error_shape(&no_question_mark, "400", "bad_request");
    env.finish();
}

#[tokio::test]
async fn clip_link_names_start_and_end_in_its_bad_request_messages() {
    let env = TestEnv::start("bad-request-messages").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);

    for (query, message) in [
        ("start=1100&end=1400", "missing query parameter `camera`"),
        (
            "camera=&start=1100&end=1400",
            "`camera` must name one camera",
        ),
        (
            "camera=front&start=1400&end=1100",
            "`end` must be greater than `start`",
        ),
        (
            "camera=front&start=0&end=2678400.5",
            "`end` is more than 2678400 seconds after `start`",
        ),
        (
            "camera=front&start=1100&end=1400&height=0",
            "unknown query parameter `height`",
        ),
    ] {
        let raw = env.clip_link("admin", query).await;
        assert_error_shape(&raw, "400", "bad_request");
        let (_, _, body) = http_parts(&raw);
        let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
        assert_eq!(error.message, message, "query {query:?}");
    }
    env.finish();
}

#[tokio::test]
async fn clip_link_accepts_a_range_of_exactly_thirty_one_days() {
    let env = TestEnv::start("thirty-one-days").await;
    env.seed(&[("front", 1_000_000, 3_000_000_000)]);

    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=1000&end=2679400")
            .await,
        "/corvette/api/v1/media/front/start/996/end/2679404/master.m3u8",
        None,
    );
    assert_error_shape(
        &env.clip_link("admin", "camera=front&start=1000&end=2679400.5")
            .await,
        "400",
        "bad_request",
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_keeps_a_plus_sign_in_the_camera_name() {
    let env = TestEnv::start("plus-in-name").await;
    env.seed(&[("back yard", 1_000_000, 1_500_000)]);

    assert_error_shape(
        &env.clip_link("admin", "camera=back+yard&start=1100&end=1400")
            .await,
        "404",
        "not_found",
    );
    env.store("back yard", 1_100_000, b"j");
    assert_clip_link(
        &env.clip_link("admin", "camera=back%20yard&start=1100&end=1400")
            .await,
        "/corvette/api/v1/media/back%20yard/start/1096/end/1404/master.m3u8",
        Some("/corvette/api/v1/pictures/back%20yard/1100000"),
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_still_answers_real_picture_bytes_when_fetched() {
    let env = TestEnv::start("still-fetched").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);
    env.store("front", 1_000_200, b"the-picture");

    let raw = env
        .clip_link("admin", "camera=front&start=1000&end=1010")
        .await;
    let (_, _, body) = http_parts(&raw);
    let link: serde_json::Value = serde_json::from_slice(&body).expect("link body parses");
    let still = link["still"].as_str().expect("a still address").to_owned();
    assert_eq!(still, "/corvette/api/v1/pictures/front/1000200");
    let fetched = exchange(
        &env.socket,
        &get(&still, &["Remote-User: alice", "Remote-Role: admin"]),
    )
    .await;
    let (status, headers, picture) = http_parts(&fetched);
    assert_eq!(status_code(&status), "200", "status {status:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("image/jpeg")
    );
    assert_eq!(picture, b"the-picture");
    env.finish();
}

#[tokio::test]
async fn a_motion_window_reaches_one_second_back_and_a_quiet_one_starts_at_its_start() {
    let env = TestEnv::start("motion-window").await;
    env.seed(&[("front", 3_000_000, 4_000_000)]);
    env.seed_motion(&[("front", 3_600)]);
    env.store("front", 3_599_500, b"back");
    env.store("front", 3_605_001, b"past-the-old-edge");

    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=3600&end=3700")
            .await,
        "/corvette/api/v1/media/front/start/3596/end/3704/master.m3u8",
        Some("/corvette/api/v1/pictures/front/3599500"),
    );
    // Without a motion second in the range the reach starts at the range start,
    // so the earlier back record is out and the later record stands alone.
    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=3601&end=3700")
            .await,
        "/corvette/api/v1/media/front/start/3597/end/3704/master.m3u8",
        Some("/corvette/api/v1/pictures/front/3605001"),
    );
    env.finish();
}

#[tokio::test]
async fn a_window_answers_a_record_eight_seconds_after_its_start() {
    for tag in ["quiet", "motion"] {
        let env = TestEnv::start(tag).await;
        env.seed(&[("front", 1_000_000, 1_500_000)]);
        if tag == "motion" {
            env.seed_motion(&[("front", 1_000)]);
        }
        env.store("front", 1_008_000, b"j");

        assert_clip_link(
            &env.clip_link("admin", "camera=front&start=1000&end=1030")
                .await,
            "/corvette/api/v1/media/front/start/996/end/1034/master.m3u8",
            Some("/corvette/api/v1/pictures/front/1008000"),
        );
        env.finish();
    }
}

#[tokio::test]
async fn a_window_answers_the_middle_record_and_the_earlier_of_two() {
    let env = TestEnv::start("median").await;
    env.seed(&[
        ("front", 1_000_000, 1_500_000),
        ("back", 1_000_000, 1_500_000),
    ]);
    env.seed_motion(&[("front", 1_000), ("back", 1_000)]);
    for offset in [500, 5_000, 10_000, 15_000, 20_000] {
        env.store("front", 1_000_000 + offset, b"j");
    }
    env.store("back", 1_005_000, b"j");
    env.store("back", 1_020_000, b"j");

    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=1000&end=1030")
            .await,
        "/corvette/api/v1/media/front/start/996/end/1034/master.m3u8",
        Some("/corvette/api/v1/pictures/front/1010000"),
    );
    assert_clip_link(
        &env.clip_link("admin", "camera=back&start=1000&end=1030")
            .await,
        "/corvette/api/v1/media/back/start/996/end/1034/master.m3u8",
        Some("/corvette/api/v1/pictures/back/1005000"),
    );
    env.finish();
}

#[tokio::test]
async fn a_window_reaches_from_one_second_back_to_its_end_inclusive() {
    let env = TestEnv::start("reach-bounds").await;
    env.seed(&[
        ("front", 1_000_000, 1_500_000),
        ("back", 1_000_000, 1_500_000),
        ("back yard", 1_000_000, 1_500_000),
    ]);
    env.seed_motion(&[("front", 1_000)]);
    env.store("front", 998_999, b"too-early");
    env.store("front", 1_030_001, b"too-late");
    env.store("back", 1_030_000, b"at-the-end");
    env.store("back yard", 1_029_500, b"half-a-second-early");

    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=1000&end=1030")
            .await,
        "/corvette/api/v1/media/front/start/996/end/1034/master.m3u8",
        None,
    );
    assert_clip_link(
        &env.clip_link("admin", "camera=back&start=1000&end=1030")
            .await,
        "/corvette/api/v1/media/back/start/996/end/1034/master.m3u8",
        Some("/corvette/api/v1/pictures/back/1030000"),
    );
    assert_clip_link(
        &env.clip_link("admin", "camera=back%20yard&start=1000&end=1030")
            .await,
        "/corvette/api/v1/media/back%20yard/start/996/end/1034/master.m3u8",
        Some("/corvette/api/v1/pictures/back%20yard/1029500"),
    );
    env.finish();
}

#[tokio::test]
async fn a_window_longer_than_two_minutes_reads_and_answers_only_its_first_two() {
    let env = TestEnv::start("two-minute-cap").await;
    env.seed(&[
        ("front", 1_000_000, 3_000_000_000),
        ("back", 1_000_000, 3_000_000_000),
        ("back yard", 1_000_000, 3_000_000_000),
    ]);
    env.store("front", 1_010_000, b"ten-seconds-in");
    env.store("front", 260_200_000, b"three-days-in");
    env.store("back", 1_120_000, b"at-the-capped-end");
    env.store("back yard", 1_120_001, b"past-the-capped-end");

    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=1000&end=2679400")
            .await,
        "/corvette/api/v1/media/front/start/996/end/2679404/master.m3u8",
        Some("/corvette/api/v1/pictures/front/1010000"),
    );
    assert_clip_link(
        &env.clip_link("admin", "camera=back&start=1000&end=2679400")
            .await,
        "/corvette/api/v1/media/back/start/996/end/2679404/master.m3u8",
        Some("/corvette/api/v1/pictures/back/1120000"),
    );
    assert_clip_link(
        &env.clip_link("admin", "camera=back%20yard&start=1000&end=2679400")
            .await,
        "/corvette/api/v1/media/back%20yard/start/996/end/2679404/master.m3u8",
        None,
    );
    env.finish();
}

#[tokio::test]
async fn an_unreadable_store_answers_no_still_and_the_link_still_plays() {
    let env = TestEnv::start("unreadable-store").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);
    std::fs::write(env.root.join("strip"), b"not-a-directory").expect("occupy the strip path");

    assert_clip_link(
        &env.clip_link("admin", "camera=front&start=1000&end=1030")
            .await,
        "/corvette/api/v1/media/front/start/996/end/1034/master.m3u8",
        None,
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_reports_a_malformed_query_before_the_config_fetch() {
    let env = TestEnv::refusing("malformed-first").await;

    assert_error_shape(
        &env.clip_link("admin", "camera=front&start=x&end=1400")
            .await,
        "400",
        "bad_request",
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_with_a_refusing_config_server_answers_config_unavailable() {
    let env = TestEnv::refusing("config-down").await;
    env.seed(&[("front", 1_000_000, 1_500_000)]);

    assert_error_shape(
        &env.clip_link("admin", "camera=front&start=1100&end=1400")
            .await,
        "503",
        "config_unavailable",
    );
    env.finish();
}

#[tokio::test]
async fn clip_link_with_a_missing_database_answers_database_unavailable() {
    let env = TestEnv::start("db-missing").await;

    let raw = env
        .clip_link("admin", "camera=front&start=1100&end=1400")
        .await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "503", "status line {status:?}");
    assert_framing(&headers, &body);
    let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
    assert_eq!(error.code, "database_unavailable");
    assert_eq!(error.message, "Frigate's database could not be read.");
    env.finish();
}
