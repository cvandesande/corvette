//! Integration tests: the service over a real Unix socket in a temp directory.

use corvette_api::ErrorBody;
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT, Route};
use std::collections::HashMap;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

struct TestServer {
    socket: PathBuf,
    dir: PathBuf,
    handle: JoinHandle<()>,
}

impl TestServer {
    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unique_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("corvette-api-test-{}-{}", std::process::id(), id))
}

/// No request survives the gate, prefix check or parser: no fetch is made.
fn unreachable_config() -> std::sync::Arc<ConfigSource> {
    std::sync::Arc::new(ConfigSource::new(
        "127.0.0.1:1".to_owned(),
        DEFAULT_CACHE_TTL,
    ))
}

/// The database path names no file: no test reaches a route that probes it.
fn start_server(timeout: Duration) -> TestServer {
    let dir = unique_dir();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let socket = dir.join("api.sock");
    let server = ApiServer::bind(
        &socket,
        timeout,
        unreachable_config(),
        &dir.join("absent.db"),
    )
    .expect("bind");
    let path = server.socket_path().to_path_buf();
    let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
    TestServer {
        socket: path,
        dir,
        handle,
    }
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

/// Sends `request`, ignoring write errors: a rejecting server may close early.
async fn exchange(socket: &Path, request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    let _ = stream.write_all(request).await;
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

fn sized_request(total: usize) -> Vec<u8> {
    let mut request = b"GET /x HTTP/1.0\r\nRemote-User: alice\r\nX-Pad: ".to_vec();
    let pad = total - request.len() - b"\r\n\r\n".len();
    request.extend(std::iter::repeat_n(b'a', pad));
    request.extend_from_slice(b"\r\n\r\n");
    assert_eq!(request.len(), total);
    request
}

fn assert_error_shape(raw: &[u8], status_prefix: &str, code: &str) {
    let (status, headers, body) = http_parts(raw);
    let actual = status.split_whitespace().nth(1).unwrap_or_default();
    assert_eq!(actual, status_prefix, "status line {status:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "Content-Type must be exactly application/json"
    );
    let declared: usize = headers
        .get("content-length")
        .expect("response carries a Content-Length")
        .parse()
        .expect("Content-Length is a number");
    assert_eq!(declared, body.len(), "Content-Length must match the body");
    let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
    assert_eq!(error.code, code);
}

#[tokio::test]
async fn every_route_requires_remote_user() {
    let server = start_server(CONNECTION_TIMEOUT);
    // Paths come from the table itself, so a new route is checked here.
    let mut paths: Vec<String> = Route::ALL.map(Route::path).to_vec();
    paths.push("/corvette/api/v1/unknown-path".to_owned());
    // The scrub chunk address is parameterized, so it joins the table by hand.
    paths.push("/corvette/api/v1/scrub/front/1000/1300".to_owned());
    for path in &paths {
        let response = exchange(&server.socket, &get(path, &[])).await;
        assert_error_shape(&response, "401", "unauthorized");
    }
    // An empty `Remote-User` is treated the same as an absent one.
    let empty = exchange(
        &server.socket,
        &get("/corvette/api/v1/cameras", &["Remote-User:"]),
    )
    .await;
    assert_error_shape(&empty, "401", "unauthorized");
    server.finish();
}

#[tokio::test]
async fn authenticated_requests_to_unknown_routes_are_not_found() {
    let server = start_server(CONNECTION_TIMEOUT);
    let with_role = exchange(
        &server.socket,
        &get(
            "/corvette/api/v1/unknown-path",
            &["Remote-User: alice", "Remote-Role: viewer"],
        ),
    )
    .await;
    assert_error_shape(&with_role, "404", "not_found");

    let without_role = exchange(
        &server.socket,
        &get("/corvette/api/v1/unknown-path", &["Remote-User: alice"]),
    )
    .await;
    assert_error_shape(&without_role, "404", "not_found");
    server.finish();
}

#[tokio::test]
async fn the_retired_previews_paths_answer_exactly_like_unknown_routes() {
    let server = start_server(CONNECTION_TIMEOUT);
    let unknown = exchange(
        &server.socket,
        &get(
            "/corvette/api/v1/unknown-path",
            &["Remote-User: alice", "Remote-Role: viewer"],
        ),
    )
    .await;
    for path in [
        "/corvette/api/v1/previews?camera=front&start=1000&end=2000",
        "/corvette/api/v1/previews/front/1000.0-1060.0.mp4",
    ] {
        let answer = exchange(
            &server.socket,
            &get(path, &["Remote-User: alice", "Remote-Role: viewer"]),
        )
        .await;
        assert_error_shape(&answer, "404", "not_found");
        assert_eq!(
            http_parts(&answer).2,
            http_parts(&unknown).2,
            "{path} differs from an unknown route"
        );
    }
    server.finish();
}

#[tokio::test]
async fn the_public_socket_has_no_metrics_route() {
    let server = start_server(CONNECTION_TIMEOUT);
    let answer = exchange(
        &server.socket,
        &get("/corvette/api/v1/metrics", &["Remote-User: alice"]),
    )
    .await;
    assert_error_shape(&answer, "404", "not_found");
    server.finish();
}

#[tokio::test]
async fn the_remote_user_header_name_is_case_insensitive() {
    let server = start_server(CONNECTION_TIMEOUT);
    // A non-401 answer proves the header passed the identity gate.
    let response = exchange(
        &server.socket,
        &get("/corvette/api/v1/unknown-path", &["remote-user: alice"]),
    )
    .await;
    assert_error_shape(&response, "404", "not_found");
    server.finish();
}

#[tokio::test]
async fn every_malformed_request_is_bad_request() {
    let server = start_server(CONNECTION_TIMEOUT);

    let mut oversized = b"GET /x HTTP/1.0\r\nX-Pad: ".to_vec();
    oversized.extend(std::iter::repeat_n(b'a', 9000));
    oversized.extend_from_slice(b"\r\n\r\n");

    let bad_requests: Vec<Vec<u8>> = vec![
        b"POST /x HTTP/1.0\r\nRemote-User: a\r\n\r\n".to_vec(),
        b"GET /x\r\n\r\n".to_vec(),
        b"GET  /x HTTP/1.0\r\n\r\n".to_vec(),
        b"GET /x HTTP/2.0\r\n\r\n".to_vec(),
        b"GET /x HTTP/1.0\r\nnocolon\r\nRemote-User: a\r\n\r\n".to_vec(),
        b"GET /x HTTP/1.0\r\n folded-continuation\r\n\r\n".to_vec(),
        oversized,
        b"GET /x HTTP/1.0\r\nRemote-User: a\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
        b"GET /x HTTP/1.0\r\nRemote-User: a\r\nContent-Length: 5\r\n\r\n".to_vec(),
        b"GET /x HTTP/1.0\r\nRemote-User: a\r\nRemote-User: b\r\n\r\n".to_vec(),
        b"GET /x HTTP/1.0\r\nRemote-User: a\r\nRemote-Role: r\r\nRemote-Role: s\r\n\r\n".to_vec(),
        b"GET /x HTTP/1.0\r\nRemote-User: \xff\r\n\r\n".to_vec(),
    ];

    for request in bad_requests {
        let response = exchange(&server.socket, &request).await;
        assert_error_shape(&response, "400", "bad_request");
    }
    server.finish();
}

#[tokio::test]
async fn a_stalled_sender_is_closed_by_the_timeout() {
    let server = start_server(Duration::from_millis(50));
    let mut stream = UnixStream::connect(&server.socket).await.expect("connect");
    // Half a request, then nothing: no terminating blank line is ever sent.
    stream
        .write_all(b"GET /corvette/api/v1/cameras HTTP/1.0\r\nRemote-Us")
        .await
        .expect("partial write");

    let started = Instant::now();
    let mut response = Vec::new();
    let closed =
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await;
    let elapsed = started.elapsed();

    assert!(
        closed.is_ok(),
        "the server must close a stalled connection within its timeout"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "closed after {elapsed:?}, not promptly"
    );
    assert!(
        response.is_empty(),
        "a stalled request must get no response: {response:?}"
    );
    server.finish();
}

#[tokio::test]
async fn a_stale_socket_file_at_the_path_is_replaced() {
    let dir = unique_dir();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let socket = dir.join("api.sock");
    std::fs::write(&socket, b"left over from a previous run").expect("write stale file");

    let server = ApiServer::bind(
        &socket,
        CONNECTION_TIMEOUT,
        unreachable_config(),
        &dir.join("absent.db"),
    )
    .expect("binding must replace a stale socket file");
    let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));

    let response = exchange(
        &socket,
        &get("/corvette/api/v1/unknown-path", &["Remote-User: alice"]),
    )
    .await;
    assert_error_shape(&response, "404", "not_found");

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_bound_socket_file_is_writable_by_every_user() {
    let dir = unique_dir();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let socket = dir.join("api.sock");

    let server = ApiServer::bind(
        &socket,
        CONNECTION_TIMEOUT,
        unreachable_config(),
        &dir.join("absent.db"),
    )
    .expect("bind");

    let metadata = std::fs::metadata(&socket).expect("stat the socket file");
    assert!(
        metadata.file_type().is_socket(),
        "bound path is not a socket"
    );
    assert_eq!(
        metadata.permissions().mode() & 0o777,
        0o666,
        "nginx has no CAP_DAC_OVERRIDE, so it needs write on the socket file"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_header_block_exactly_at_the_size_limit_is_accepted() {
    let server = start_server(CONNECTION_TIMEOUT);
    let response = exchange(&server.socket, &sized_request(8192)).await;
    assert_error_shape(&response, "404", "not_found");
    server.finish();
}

#[tokio::test]
async fn a_header_block_at_the_limit_split_across_writes_is_accepted() {
    let server = start_server(CONNECTION_TIMEOUT);
    let request = sized_request(8192);
    let mut stream = UnixStream::connect(&server.socket).await.expect("connect");
    // Pause so the first part is read alone; the kernel may merge the writes.
    let (head, tail) = request.split_at(request.len() - 1);
    stream.write_all(head).await.expect("first write");
    tokio::time::sleep(Duration::from_millis(200)).await;
    stream.write_all(tail).await.expect("second write");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read to end");
    assert_error_shape(&response, "404", "not_found");
    server.finish();
}

#[tokio::test]
async fn a_header_block_one_byte_over_the_size_limit_is_rejected() {
    let server = start_server(CONNECTION_TIMEOUT);
    let response = exchange(&server.socket, &sized_request(8193)).await;
    assert_error_shape(&response, "400", "bad_request");
    server.finish();
}

#[tokio::test]
async fn an_over_limit_terminator_split_across_writes_is_rejected() {
    let server = start_server(CONNECTION_TIMEOUT);
    let request = sized_request(8193);
    let mut stream = UnixStream::connect(&server.socket).await.expect("connect");
    // Pause so the head is read alone; a cap-free read would grab the tail.
    let (head, tail) = request.split_at(request.len() - 2);
    stream.write_all(head).await.expect("first write");
    tokio::time::sleep(Duration::from_millis(200)).await;
    stream.write_all(tail).await.expect("second write");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read to end");
    assert_error_shape(&response, "400", "bad_request");
    server.finish();
}

#[tokio::test]
async fn a_peer_that_closes_before_the_header_block_ends_gets_no_response() {
    let server = start_server(CONNECTION_TIMEOUT);
    let mut stream = UnixStream::connect(&server.socket).await.expect("connect");
    stream
        .write_all(b"GET /corvette/api/v1/cameras HTTP/1.0\r\nRemote-User: al")
        .await
        .expect("partial write");
    // Half-close: the server sees EOF mid-block, not a timeout.
    stream.shutdown().await.expect("shutdown");

    let started = Instant::now();
    let mut response = Vec::new();
    let closed =
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await;
    assert!(
        closed.is_ok() && started.elapsed() < Duration::from_secs(2),
        "the server must close an early-closed connection promptly"
    );
    assert!(
        response.is_empty(),
        "an early close must get no response: {response:?}"
    );
    server.finish();
}

use corvette_api::{CameraEntry, CameraList, FrigateConfig};
use corvette_nvr::api_server::auth::identity::{IdentityMode, IdentityState};
use corvette_nvr::api_server::auth::session::{self, SigningKey};
use corvette_nvr::api_server::auth::store::{AUTH_DIR_ENV, Store, User};
use std::collections::BTreeMap;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn gate_users() -> Vec<User> {
    let base = [
        ("boss", "admin", 0),
        ("view", "viewer", 0),
        ("alice", "gate", 0),
        ("ghosty", "phantom", 0),
        ("old", "gate", 3),
    ];
    base.into_iter()
        .map(|(name, role, generation)| User {
            name: name.to_owned(),
            password: format!("argon2id-placeholder-{name}"),
            role: role.to_owned(),
            session_generation: generation,
        })
        .collect()
}

fn gate_config() -> std::sync::Arc<ConfigSource> {
    let entries = ["back", "front"].iter().map(|name| CameraEntry {
        name: (*name).to_owned(),
        display_name: (*name).to_owned(),
        order: 0,
        detect_width: 640,
        detect_height: 480,
        enabled: true,
    });
    let roles = BTreeMap::from([("admin".to_owned(), Vec::new())]);
    std::sync::Arc::new(ConfigSource::with_config(
        FrigateConfig::from_camera_entries(entries, roles),
        "127.0.0.1:1".to_owned(),
    ))
}

struct GateServer {
    socket: PathBuf,
    dir: PathBuf,
    key: SigningKey,
    handle: JoinHandle<()>,
}

impl GateServer {
    fn start(mode: IdentityMode) -> Self {
        let dir = unique_dir();
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store_dir = dir.join("auth");
        std::fs::create_dir_all(&store_dir).expect("auth dir");
        let store = Store::open(&store_dir).expect("store opens");
        for user in gate_users() {
            store.create(&user).expect("seed user");
        }
        store
            .set_role("gate", &["front".to_owned()])
            .expect("seed store role");
        store
            .set_role("viewer", &["front".to_owned()])
            .expect("fixed role may sit in the table");
        let key = SigningKey::load_or_create(&store_dir).expect("signing key");
        let server = ApiServer::bind(
            &dir.join("api.sock"),
            CONNECTION_TIMEOUT,
            gate_config(),
            &dir.join("absent.db"),
        )
        .expect("bind")
        .with_identity(IdentityState::open(mode, Some(&store_dir)).expect("identity opens"));
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            key,
            handle,
        }
    }

    fn token_for(&self, user: &User, age_secs: u64) -> String {
        session::issue(user, &self.key, unix_now().saturating_sub(age_secs))
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn gate_user(name: &str) -> User {
    gate_users()
        .into_iter()
        .find(|user| user.name == name)
        .expect("seeded user")
}

fn cookie_header(token: &str) -> String {
    format!("Cookie: corvette_session={token}")
}

fn camera_names(raw: &[u8]) -> Vec<String> {
    let (status, _, body) = http_parts(raw);
    let list: CameraList =
        serde_json::from_slice(&body).unwrap_or_else(|e| panic!("not a camera list {status}: {e}"));
    list.cameras
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

#[tokio::test]
async fn unauthenticated_blocked_before_routing() {
    let plain = start_server(CONNECTION_TIMEOUT);
    let window = GateServer::start(IdentityMode::HeadersCookie);
    let token_server = GateServer::start(IdentityMode::Cookie);
    let mut paths = Route::ALL.map(Route::path).to_vec();
    paths.push("/corvette/api/v1/unknown-path".to_owned());
    // A forwarded identity is legitimate identity outside cookie mode; only the
    // cookie mode must refuse it. An empty `Remote-User` is an absent identity.
    let forged: &[&str] = &["Remote-User: boss", "Remote-Role: admin"];
    let empty: &[&str] = &["Remote-User:"];
    let none: &[&str] = &[];
    let mut first: Option<Vec<u8>> = None;
    let cases: [(&std::path::Path, &[&[&str]]); 3] = [
        (plain.socket.as_path(), &[none, empty]),
        (window.socket.as_path(), &[none, empty]),
        (token_server.socket.as_path(), &[none, empty, forged]),
    ];
    for path in &paths {
        for (socket, header_cases) in cases {
            for headers in header_cases {
                let raw = exchange(socket, &get(path, headers)).await;
                assert_error_shape(&raw, "401", "unauthorized");
                let (_, _, body) = http_parts(&raw);
                match &first {
                    None => first = Some(body),
                    Some(wanted) => assert_eq!(&body, wanted, "{path} via {socket:?} differs"),
                }
            }
        }
    }
    plain.finish();
    window.finish();
    token_server.finish();
}

#[tokio::test]
async fn missing_store_volume_refuses_startup() {
    let missing = unique_dir();
    let plain = start_server(CONNECTION_TIMEOUT);
    for mode in [IdentityMode::HeadersCookie, IdentityMode::Cookie] {
        let refused = IdentityState::open(mode, Some(&missing)).expect_err("missing store");
        assert!(
            refused.contains(&missing.display().to_string()),
            "{mode}: {refused}"
        );
        let unnamed = IdentityState::open(mode, None).expect_err("unconfigured store folder");
        assert!(unnamed.contains(AUTH_DIR_ENV), "{mode}: {unnamed}");
    }
    let not_a_directory = unique_dir();
    std::fs::write(&not_a_directory, b"x").expect("plain file");
    let refused = IdentityState::open(IdentityMode::Cookie, Some(&not_a_directory))
        .expect_err("a file is not a store folder");
    assert!(
        refused.contains(&not_a_directory.display().to_string()),
        "{refused}"
    );
    std::fs::remove_file(&not_a_directory).expect("remove file");
    let locked = unique_dir();
    std::fs::create_dir_all(&locked).expect("create locked dir");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500))
        .expect("lock the folder");
    let unwritable = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(locked.join("probe"))
        .is_err();
    if unwritable {
        let refused = IdentityState::open(IdentityMode::Cookie, Some(&locked))
            .expect_err("unwritable store folder");
        assert!(refused.contains(&locked.display().to_string()), "{refused}");
    } else {
        eprintln!("running as root: an owned folder cannot be made unwritable here");
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
        .expect("unlock for cleanup");
    std::fs::remove_dir_all(&locked).expect("cleanup locked");
    IdentityState::open(IdentityMode::Headers, None).expect("headers mode opens nothing");
    IdentityState::open(IdentityMode::Headers, Some(&missing))
        .expect("headers mode never looks at the store folder");
    let response = exchange(&plain.socket, &get("/corvette/api/v1/cameras", &[])).await;
    assert_error_shape(&response, "401", "unauthorized");
    plain.finish();
}

#[tokio::test]
async fn auth_routes_inert_in_headers_mode() {
    let server = start_server(CONNECTION_TIMEOUT);
    let unknown = exchange(
        &server.socket,
        &get("/corvette/api/v1/unknown-path", &["Remote-User: alice"]),
    )
    .await;
    assert_error_shape(&unknown, "404", "not_found");
    for auth_path in [
        "/corvette/api/v1/auth/setup",
        "/corvette/api/v1/auth/login",
        "/corvette/api/v1/auth/session",
    ] {
        let inert = exchange(&server.socket, &get(auth_path, &["Remote-User: alice"])).await;
        assert_error_shape(&inert, "404", "not_found");
        let (_, _, body) = http_parts(&inert);
        let (_, _, wanted) = http_parts(&unknown);
        assert_eq!(body, wanted, "{auth_path} answers like an unknown path");
        let anonymous = exchange(&server.socket, &get(auth_path, &[])).await;
        assert_error_shape(&anonymous, "401", "unauthorized");
    }
    assert!(
        !server.dir.join("users.toml").exists(),
        "headers mode never opens the store"
    );
    server.finish();
}

#[tokio::test]
async fn both_identity_sources_active() {
    let window = GateServer::start(IdentityMode::HeadersCookie);
    let cookie = cookie_header(&window.token_for(&gate_user("alice"), 0));
    let both = exchange(
        &window.socket,
        &get(
            "/corvette/api/v1/cameras",
            &["Remote-User: bob", "Remote-Role: admin", &cookie],
        ),
    )
    .await;
    assert_eq!(
        camera_names(&both),
        ["back", "front"],
        "a forwarded identity wins"
    );
    let alone = exchange(&window.socket, &get("/corvette/api/v1/cameras", &[&cookie])).await;
    assert_eq!(
        camera_names(&alone),
        ["front"],
        "a store role sees its listed cameras"
    );
    let bearer = exchange(
        &window.socket,
        &get(
            "/corvette/api/v1/cameras",
            &[&format!(
                "Authorization: Bearer {}",
                window.token_for(&gate_user("alice"), 0)
            )],
        ),
    )
    .await;
    assert_eq!(
        camera_names(&bearer),
        ["front"],
        "the token is accepted as a bearer value"
    );
    let empty_header = exchange(
        &window.socket,
        &get("/corvette/api/v1/cameras", &["Remote-User:", &cookie]),
    )
    .await;
    assert_eq!(
        camera_names(&empty_header),
        ["front"],
        "an empty forwarded identity is treated as absent and the token decides"
    );
    let token_mode = GateServer::start(IdentityMode::Cookie);
    let token_mode_cookie = cookie_header(&token_mode.token_for(&gate_user("alice"), 0));
    let forged_both = exchange(
        &token_mode.socket,
        &get(
            "/corvette/api/v1/cameras",
            &["Remote-User: bob", "Remote-Role: admin", &token_mode_cookie],
        ),
    )
    .await;
    assert_eq!(
        camera_names(&forged_both),
        ["front"],
        "the cookie mode ignores forwarded identity headers"
    );
    window.finish();
    token_mode.finish();
}

#[tokio::test]
async fn cookie_role_feeds_allowed_cameras() {
    let server = GateServer::start(IdentityMode::Cookie);
    for (name, expected) in [
        ("alice", vec!["front".to_owned()]),
        ("view", vec!["back".to_owned(), "front".to_owned()]),
        ("boss", vec!["back".to_owned(), "front".to_owned()]),
        ("ghosty", vec![]),
    ] {
        let token = server.token_for(&gate_user(name), 0);
        let raw = exchange(
            &server.socket,
            &get("/corvette/api/v1/cameras", &[&cookie_header(&token)]),
        )
        .await;
        assert_eq!(camera_names(&raw), expected, "cameras for user {name}");
    }
    server.finish();
}

#[tokio::test]
async fn expired_and_tampered_cookie_refused_in_gate() {
    let server = GateServer::start(IdentityMode::Cookie);
    let alice = gate_user("alice");
    let working = server.token_for(&alice, 0);
    let ok = exchange(
        &server.socket,
        &get("/corvette/api/v1/cameras", &[&cookie_header(&working)]),
    )
    .await;
    assert_eq!(camera_names(&ok), ["front"], "the working cookie signs in");
    let mut tampered: Vec<char> = working.chars().collect();
    let last = tampered.len() - 1;
    tampered[last] = if tampered[last] == 'a' { 'b' } else { 'a' };
    let mut rotated = alice.clone();
    rotated.password.push('x');
    let stale = gate_user("old");
    let mut stale_token_user = stale.clone();
    stale_token_user.session_generation -= 1;
    let refused = vec![
        server.token_for(&alice, 400 * 86_400),
        tampered.into_iter().collect(),
        session::issue(&rotated, &server.key, unix_now()),
        session::issue(&stale_token_user, &server.key, unix_now()),
        "not.a.real.token".to_owned(),
    ];
    for token in refused {
        let raw = exchange(
            &server.socket,
            &get("/corvette/api/v1/cameras", &[&cookie_header(&token)]),
        )
        .await;
        assert_error_shape(&raw, "401", "unauthorized");
    }
    server.finish();
}

#[tokio::test]
async fn reissued_token_attached_to_response() {
    let server = GateServer::start(IdentityMode::Cookie);
    let alice = gate_user("alice");
    let aged = server.token_for(&alice, 2 * 86_400);
    let raw = exchange(
        &server.socket,
        &get("/corvette/api/v1/cameras", &[&cookie_header(&aged)]),
    )
    .await;
    let (status, headers, _) = http_parts(&raw);
    assert!(status.ends_with("200 OK"), "{status}");
    let set_cookie = headers
        .get("set-cookie")
        .expect("an aged token comes back re-issued")
        .clone();
    assert!(
        set_cookie.starts_with("corvette_session=")
            && set_cookie.ends_with("; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000"),
        "{set_cookie}"
    );
    let issued =
        set_cookie["corvette_session=".len()..set_cookie.find(';').expect("attributes")].to_owned();
    assert_ne!(issued, aged, "the re-issued token is a new token");
    let fresh = server.token_for(&alice, 0);
    let raw = exchange(
        &server.socket,
        &get("/corvette/api/v1/cameras", &[&cookie_header(&fresh)]),
    )
    .await;
    let (_, headers, _) = http_parts(&raw);
    assert!(
        !headers.contains_key("set-cookie"),
        "a token younger than the refresh age is answered without a cookie"
    );
    server.finish();
}
