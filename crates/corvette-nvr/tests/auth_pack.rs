//! Identity end-to-end pack: the built binary over its Unix socket in every
//! identity mode, with the test itself playing the front (setting or omitting
//! the identity and forwarded headers exactly as nginx would).

use corvette_nvr::api_server::Route;
use corvette_nvr::api_server::auth::hash;
use corvette_nvr::api_server::auth::session::{self, SigningKey};
use corvette_nvr::api_server::auth::store::Store;
use corvette_nvr::api_server::auth::store::User;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const PASSWORD: &str = "correct horse battery staple";
const NEW_PASSWORD: &str = "replacement passphrase";
// Frigate's own wire format; this vector's digest comes from Python's hashlib.pbkdf2_hmac.
const LEGACY_HASH: &str = "pbkdf2_sha256$600000$0123456789abcdef0123456789abcdef$aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=";
const ROTATED_KEY_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const FORGED_ADMIN: &[&str] = &["Remote-User: boss", "Remote-Role: admin"];
const COOKIE_ATTRS: &str = "Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000";
const DAY: u64 = 86_400;

fn unique_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-authpack-test-{}-{}",
        std::process::id(),
        id
    ))
}

fn request_line(method: &str, path: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut head = format!("{method} {path} HTTP/1.0\r\n");
    for header in headers {
        head.push_str(header);
        head.push_str("\r\n");
    }
    if !body.is_empty() {
        head.push_str("Content-Length: ");
        head.push_str(&body.len().to_string());
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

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

async fn get(socket: &Path, path: &str, headers: &[&str]) -> Vec<u8> {
    exchange(socket, &request_line("GET", path, headers, &[])).await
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

fn code_of(body: &[u8]) -> String {
    let parsed: serde_json::Value = serde_json::from_slice(body).expect("error body is JSON");
    parsed
        .get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn json_field(body: &[u8], field: &str) -> String {
    let parsed: serde_json::Value = serde_json::from_slice(body).expect("body is JSON");
    parsed
        .get(field)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn set_cookie(raw: &[u8]) -> String {
    let (_, headers, _) = http_parts(raw);
    headers
        .get("set-cookie")
        .expect("no Set-Cookie header")
        .clone()
}

fn cookie_token_value(cookie_text: &str) -> String {
    cookie_text
        .split(';')
        .next()
        .expect("cookie attribute list")
        .split_once('=')
        .expect("cookie name=value")
        .1
        .to_owned()
}

fn cookie_header(token: &str) -> String {
    format!("Cookie: corvette_session={token}")
}

async fn post_json(socket: &Path, path: &str, body: &[u8], headers: &[&str]) -> Vec<u8> {
    let mut all: Vec<&str> = vec!["Content-Type: application/json"];
    all.extend_from_slice(headers);
    exchange(socket, &request_line("POST", path, &all, body)).await
}

async fn put_json(socket: &Path, path: &str, body: &[u8], headers: &[&str]) -> Vec<u8> {
    let mut all: Vec<&str> = vec!["Content-Type: application/json"];
    all.extend_from_slice(headers);
    exchange(socket, &request_line("PUT", path, &all, body)).await
}

async fn login(socket: &Path, username: &str, password: &str, headers: &[&str]) -> Vec<u8> {
    let body = format!(r#"{{"username":"{username}","password":"{password}"}}"#).into_bytes();
    post_json(socket, "/corvette/api/v1/auth/login", &body, headers).await
}

async fn session_user(socket: &Path, token: &str) -> String {
    let raw = get(
        socket,
        "/corvette/api/v1/auth/session",
        &[&cookie_header(token)],
    )
    .await;
    assert_eq!(http_parts(&raw).0, "HTTP/1.0 200 OK");
    json_field(&http_parts(&raw).2, "user")
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn seed_store(dir: &Path) {
    std::fs::create_dir_all(dir).expect("auth dir");
    let store = Store::open(dir).expect("store opens");
    store
        .create(&User {
            name: "admin".to_owned(),
            password: hash::mint(PASSWORD).await.expect("mint"),
            role: "admin".to_owned(),
            session_generation: 0,
        })
        .expect("seed admin");
}

struct Spawn<'a> {
    dir: &'a Path,
    identity: &'a str,
    auth_dir: Option<&'a Path>,
    db: Option<&'a Path>,
    previous_key: Option<&'a str>,
    proxy_depth: Option<&'a str>,
}

struct Bin {
    child: Option<std::process::Child>,
    socket: PathBuf,
}

impl Bin {
    fn socket(&self) -> &Path {
        &self.socket
    }

    fn take_output(&mut self) -> std::process::Output {
        let Some(mut child) = self.child.take() else {
            panic!("binary already reaped");
        };
        let _ = child.kill();
        child.wait_with_output().expect("reaped")
    }
}

impl Drop for Bin {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_bin(spec: &Spawn) -> Bin {
    let socket = spec.dir.join("api.sock");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_corvette-api-server"));
    command
        .env("CORVETTE_API_SOCKET", &socket)
        .env("CORVETTE_AUTH_IDENTITY", spec.identity)
        .env(
            "CORVETTE_API_DB_PATH",
            spec.db.unwrap_or(&spec.dir.join("absent.db")),
        )
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = spec.auth_dir {
        command.env("CORVETTE_AUTH_DIR", dir);
    }
    if let Some(key) = spec.previous_key {
        command.env("CORVETTE_AUTH_PREVIOUS_SESSION_KEY", key);
    }
    if let Some(depth) = spec.proxy_depth {
        command.env("CORVETTE_AUTH_PROXY_DEPTH", depth);
    }
    let child = command.spawn().expect("binary spawns");
    Bin {
        child: Some(child),
        socket,
    }
}

// A binary that starts instead of refusing would never exit, so the wait for its
// refusal is bounded: the failure must name the case, not hang the suite.
const REFUSAL_WAIT: Duration = Duration::from_secs(10);
const REFUSAL_POLL: Duration = Duration::from_millis(50);

fn spawn_refused(spec: &Spawn, case: &str) -> std::process::Output {
    let mut bin = spawn_bin(spec);
    let mut child = bin.child.take().expect("child");
    let started = std::time::Instant::now();
    loop {
        match child.try_wait().expect("child polled") {
            Some(_) => break,
            None if started.elapsed() < REFUSAL_WAIT => std::thread::sleep(REFUSAL_POLL),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{case}: expected startup refusal, server kept running");
            }
        }
    }
    child.wait_with_output().expect("reaped")
}

async fn wait_for_socket(socket: &Path) {
    for _ in 0..400 {
        if UnixStream::connect(socket).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("binary never bound its socket");
}

async fn start_cookie(dir: &Path) -> Bin {
    seed_store(&dir.join("auth")).await;

    let bin = spawn_bin(&Spawn {
        dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    bin
}

fn store_user(dir: &Path, name: &str) -> User {
    Store::open(&dir.join("auth"))
        .expect("store opens")
        .users()
        .expect("store reads")
        .into_iter()
        .find(|user| user.name == name)
        .expect("seeded user")
}

fn signed_token_for(dir: &Path, name: &str, age_secs: u64) -> String {
    let key = SigningKey::load_or_create(&dir.join("auth")).expect("key reads");
    let user = store_user(dir, name);
    session::issue(&user, &key, unix_now().saturating_sub(age_secs))
}

fn key_hex(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("auth").join("session.key"))
        .expect("key file")
        .trim()
        .to_owned()
}

#[tokio::test]
async fn every_route_answers_one_identical_401_body_in_cookie_mode() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let bin = start_cookie(&dir).await;
    let mut paths: Vec<String> = Route::ALL.map(Route::path).to_vec();
    paths.extend(
        [
            "/corvette/api/v1/unknown-path",
            "/corvette/api/v1/auth/session",
            "/corvette/api/v1/auth/users",
        ]
        .map(str::to_owned),
    );
    let mut first: Option<Vec<u8>> = None;
    for path in &paths {
        for headers in [&[][..], &["Remote-User:"][..], FORGED_ADMIN] {
            let raw = get(bin.socket(), path, headers).await;
            let (status, _, body) = http_parts(&raw);
            assert_eq!(status, "HTTP/1.0 401 Unauthorized", "{path} {headers:?}");
            assert_eq!(code_of(&body), "unauthorized");
            match &first {
                None => first = Some(body.clone()),
                Some(wanted) => assert_eq!(body, *wanted, "{path} {headers:?} differs"),
            }
        }
    }
    drop(bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cookie_only_request_works_in_cookie_mode() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let bin = start_cookie(&dir).await;
    let ok = login(bin.socket(), "admin", PASSWORD, &[]).await;
    assert_eq!(http_parts(&ok).0, "HTTP/1.0 200 OK");
    let token = cookie_token_value(&set_cookie(&ok));
    assert_eq!(session_user(bin.socket(), &token).await, "admin");
    let cameras = get(
        bin.socket(),
        "/corvette/api/v1/cameras",
        &[&cookie_header(&token)],
    )
    .await;
    // The binary has no config source, so an authenticated cameras read answers
    // the config-unavailable error; anything other than 401 means the gate let it through.
    assert_ne!(http_parts(&cameras).0, "HTTP/1.0 401 Unauthorized");
    drop(bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn forged_headers_never_win_cookie_identity_in_cookie_mode() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let bin = start_cookie(&dir).await;
    let ok = login(bin.socket(), "admin", PASSWORD, &[]).await;
    let token = cookie_token_value(&set_cookie(&ok));
    let both = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&token), FORGED_ADMIN[0], FORGED_ADMIN[1]],
    )
    .await;
    assert_eq!(http_parts(&both).0, "HTTP/1.0 200 OK");
    assert_eq!(
        json_field(&http_parts(&both).2, "user"),
        "admin",
        "a forged Remote-User must not displace the cookie identity"
    );
    let no_cookie = get(bin.socket(), "/corvette/api/v1/auth/session", FORGED_ADMIN).await;
    assert_eq!(http_parts(&no_cookie).0, "HTTP/1.0 401 Unauthorized");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn headers_win_the_parallel_window_and_cookies_still_work() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir.join("auth")).await;
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "headers+cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let ok = login(bin.socket(), "admin", PASSWORD, &[]).await;
    let token = cookie_token_value(&set_cookie(&ok));
    assert_eq!(session_user(bin.socket(), &token).await, "admin");
    let headered = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[FORGED_ADMIN[0], FORGED_ADMIN[1]],
    )
    .await;
    assert_eq!(http_parts(&headered).0, "HTTP/1.0 200 OK");
    assert_eq!(json_field(&http_parts(&headered).2, "user"), "boss");
    let header_over_cookie = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&token), FORGED_ADMIN[0], FORGED_ADMIN[1]],
    )
    .await;
    assert_eq!(
        json_field(&http_parts(&header_over_cookie).2, "user"),
        "boss"
    );
    let plain = get(bin.socket(), "/corvette/api/v1/auth/session", &[]).await;
    assert_eq!(http_parts(&plain).0, "HTTP/1.0 401 Unauthorized");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cookie_ignored_in_headers_mode() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir.join("auth")).await;
    let token = signed_token_for(&dir, "admin", 0);
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "headers",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let cookie_only = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&token)],
    )
    .await;
    let (status, _, body) = http_parts(&cookie_only);
    assert_eq!(
        status, "HTTP/1.0 401 Unauthorized",
        "a cookie is not identity in headers mode"
    );
    assert_eq!(code_of(&body), "unauthorized");
    let login_attempt = login(bin.socket(), "admin", PASSWORD, &[]).await;
    assert_eq!(http_parts(&login_attempt).0, "HTTP/1.0 400 Bad Request");
    // In headers mode the auth routes are inert, so the forwarded-identity pass
    // is shown on an ordinary route: past the gate means any answer but 401.
    let headered = get(bin.socket(), "/corvette/api/v1/cameras", FORGED_ADMIN).await;
    assert_ne!(http_parts(&headered).0, "HTTP/1.0 401 Unauthorized");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn auth_routes_inert_in_headers_mode() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir.join("auth")).await;
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "headers",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let setup = get(
        bin.socket(),
        "/corvette/api/v1/auth/setup",
        &["Remote-User: boss"],
    )
    .await;
    let unknown = get(
        bin.socket(),
        "/corvette/api/v1/unknown-path",
        &["Remote-User: boss"],
    )
    .await;
    assert_eq!(
        http_parts(&setup).2,
        http_parts(&unknown).2,
        "the first-run route answers like an unknown path"
    );
    assert_eq!(http_parts(&setup).0, "HTTP/1.0 404 Not Found");
    assert_eq!(code_of(&http_parts(&setup).2), "not_found");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn headers_mode_starts_without_any_store() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let missing = dir.join("auth");
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "headers",
        auth_dir: Some(&missing),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let unknown = get(
        bin.socket(),
        "/corvette/api/v1/unknown-path",
        &["Remote-User: boss"],
    )
    .await;
    assert_eq!(http_parts(&unknown).0, "HTTP/1.0 404 Not Found");
    assert!(
        std::fs::metadata(&missing).is_err(),
        "headers mode must not create the store it never opens"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_store_volume_refuses_startup() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let missing = dir.join("absent-store");
    for identity in ["headers+cookie", "cookie"] {
        let output = spawn_refused(
            &Spawn {
                dir: &dir,
                identity,
                auth_dir: Some(&missing),
                db: None,
                previous_key: None,
                proxy_depth: None,
            },
            &format!("{identity} mode, CORVETTE_AUTH_DIR={}", missing.display()),
        );
        assert!(!output.status.success(), "{identity} must refuse to start");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            log.contains(&missing.display().to_string()),
            "{identity} names the path: {log}"
        );
    }
    let output = spawn_refused(
        &Spawn {
            dir: &dir,
            identity: "cookie",
            auth_dir: None,
            db: None,
            previous_key: None,
            proxy_depth: None,
        },
        "cookie mode, CORVETTE_AUTH_DIR unset",
    );
    assert!(!output.status.success(), "no folder set is a refusal");
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.contains("CORVETTE_AUTH_DIR"),
        "the refusal names the config key: {log}"
    );
    for name in ["users.toml", "session.key"] {
        assert!(
            std::fs::metadata(missing.join(name)).is_err(),
            "the refusal creates no store file: {name}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unwritable_store_volume_refuses_startup() {
    let dir = unique_dir();
    let store_dir = dir.join("auth");
    std::fs::create_dir_all(&store_dir).expect("store dir");
    std::fs::set_permissions(&store_dir, std::fs::Permissions::from_mode(0o555))
        .expect("read-only store dir");
    let output = spawn_refused(
        &Spawn {
            dir: &dir,
            identity: "cookie",
            auth_dir: Some(&store_dir),
            db: None,
            previous_key: None,
            proxy_depth: None,
        },
        &format!(
            "cookie mode, CORVETTE_AUTH_DIR={} unwritable",
            store_dir.display()
        ),
    );
    std::fs::set_permissions(&store_dir, std::fs::Permissions::from_mode(0o755))
        .expect("restore store dir");
    assert!(
        !output.status.success(),
        "an unwritable store refuses startup"
    );
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.contains(&store_dir.display().to_string()),
        "the refusal names the path: {log}"
    );
    for name in ["users.toml", "session.key"] {
        assert!(
            std::fs::metadata(store_dir.join(name)).is_err(),
            "the refusal creates no store file: {name}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn malformed_proxy_depth_refuses_startup_in_every_mode() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let store_dir = dir.join("auth");
    std::fs::create_dir_all(&store_dir).expect("auth dir");
    for identity in ["headers", "headers+cookie", "cookie"] {
        for bad in ["", "0", "-1", "17", "abc", " 2"] {
            let output = spawn_refused(
                &Spawn {
                    dir: &dir,
                    identity,
                    auth_dir: Some(&store_dir),
                    db: None,
                    previous_key: None,
                    proxy_depth: Some(bad),
                },
                &format!("{identity} mode, CORVETTE_AUTH_PROXY_DEPTH={bad:?}"),
            );
            assert!(!output.status.success(), "{identity} {bad:?} must refuse");
            let log = String::from_utf8_lossy(&output.stderr);
            assert!(
                log.contains("CORVETTE_AUTH_PROXY_DEPTH"),
                "{identity} {bad:?} names the variable: {log}"
            );
        }
    }
    for name in ["users.toml", "session.key"] {
        assert!(
            std::fs::metadata(store_dir.join(name)).is_err(),
            "the refusal creates no store file: {name}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn valid_proxy_depth_starts() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir.join("auth")).await;
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: Some("2"),
    });
    wait_for_socket(bin.socket()).await;
    let anonymous = get(bin.socket(), "/corvette/api/v1/unknown-path", &[]).await;
    assert_eq!(http_parts(&anonymous).0, "HTTP/1.0 401 Unauthorized");
    drop(bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn env_proxy_depth_keys_logins_at_that_depth() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir.join("auth")).await;
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: Some("2"),
    });
    wait_for_socket(bin.socket()).await;
    let behind = ["X-Forwarded-For: 198.51.100.11, 9.0.0.1"];
    for _ in 0..5 {
        let attempt = login(bin.socket(), "admin", "a wrong password", &behind).await;
        assert_eq!(http_parts(&attempt).0, "HTTP/1.0 401 Unauthorized");
    }
    let blocked = login(bin.socket(), "admin", PASSWORD, &behind).await;
    assert_eq!(http_parts(&blocked).0, "HTTP/1.0 429 Too Many Requests");
    let second_client = login(
        bin.socket(),
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 198.51.100.12, 9.0.0.1"],
    )
    .await;
    assert_eq!(http_parts(&second_client).0, "HTTP/1.0 200 OK");
    drop(bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_expiry_and_refresh() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let bin = start_cookie(&dir).await;
    let expired = signed_token_for(&dir, "admin", 367 * DAY);
    let expired_raw = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&expired)],
    )
    .await;
    assert_eq!(http_parts(&expired_raw).0, "HTTP/1.0 401 Unauthorized");
    let aged = signed_token_for(&dir, "admin", 2 * DAY);
    let aged_raw = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&aged)],
    )
    .await;
    assert_eq!(http_parts(&aged_raw).0, "HTTP/1.0 200 OK");
    let refreshed = set_cookie(&aged_raw);
    assert!(
        refreshed.starts_with("corvette_session=") && refreshed.contains(COOKIE_ATTRS),
        "the used token is refreshed with the fixed attributes"
    );
    let fresh = signed_token_for(&dir, "admin", 0);
    assert_eq!(session_user(bin.socket(), &fresh).await, "admin");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_invalidated_by_password_change() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let bin = start_cookie(&dir).await;
    let ok = login(bin.socket(), "admin", PASSWORD, &[]).await;
    let token = cookie_token_value(&set_cookie(&ok));
    assert_eq!(session_user(bin.socket(), &token).await, "admin");
    let body =
        format!(r#"{{"current_password":"{PASSWORD}","password":"{NEW_PASSWORD}"}}"#).into_bytes();
    let changed = put_json(
        bin.socket(),
        "/corvette/api/v1/auth/users/admin/password",
        &body,
        &[&cookie_header(&token)],
    )
    .await;
    assert_eq!(http_parts(&changed).0, "HTTP/1.0 200 OK");
    let old = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&token)],
    )
    .await;
    assert_eq!(http_parts(&old).0, "HTTP/1.0 401 Unauthorized");
    let old_password = login(bin.socket(), "admin", PASSWORD, &[]).await;
    assert_eq!(http_parts(&old_password).0, "HTTP/1.0 401 Unauthorized");
    let new_login = login(bin.socket(), "admin", NEW_PASSWORD, &[]).await;
    assert_eq!(http_parts(&new_login).0, "HTTP/1.0 200 OK");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn old_generation_cookie_refused() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let bin = start_cookie(&dir).await;
    let ok = login(bin.socket(), "admin", PASSWORD, &[]).await;
    let token = cookie_token_value(&set_cookie(&ok));
    assert_eq!(session_user(bin.socket(), &token).await, "admin");
    let everywhere = exchange(
        bin.socket(),
        &request_line(
            "DELETE",
            "/corvette/api/v1/auth/users/admin/sessions",
            &["Content-Type: application/json", &cookie_header(&token)],
            &[],
        ),
    )
    .await;
    assert_eq!(http_parts(&everywhere).0, "HTTP/1.0 204 No Content");
    let stale = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&token)],
    )
    .await;
    assert_eq!(http_parts(&stale).0, "HTTP/1.0 401 Unauthorized");
    let fresh = cookie_token_value(&set_cookie(&everywhere));
    assert_eq!(session_user(bin.socket(), &fresh).await, "admin");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_survives_key_rotation() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir.join("auth")).await;
    let token = signed_token_for(&dir, "admin", 0);
    let previous_key = key_hex(&dir);
    std::fs::write(
        dir.join("auth").join("session.key"),
        format!("{ROTATED_KEY_HEX}\n"),
    )
    .expect("rotate key");
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: Some(&previous_key),
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    assert_eq!(session_user(bin.socket(), &token).await, "admin");
    let fresh = login(bin.socket(), "admin", PASSWORD, &[]).await;
    assert_eq!(http_parts(&fresh).0, "HTTP/1.0 200 OK");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_rejected_after_key_dropped() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir.join("auth")).await;
    let token = signed_token_for(&dir, "admin", 0);
    std::fs::write(
        dir.join("auth").join("session.key"),
        format!("{ROTATED_KEY_HEX}\n"),
    )
    .expect("rotate key");
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let raw = get(
        bin.socket(),
        "/corvette/api/v1/auth/session",
        &[&cookie_header(&token)],
    )
    .await;
    assert_eq!(http_parts(&raw).0, "HTTP/1.0 401 Unauthorized");
    let fresh = login(bin.socket(), "admin", PASSWORD, &[]).await;
    assert_eq!(http_parts(&fresh).0, "HTTP/1.0 200 OK");
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_frigate_fixture(db_path: &Path) {
    let connection = rusqlite::Connection::open(db_path).expect("fixture db");
    connection
        .execute_batch("CREATE TABLE user (username TEXT, role TEXT, password_hash TEXT);")
        .expect("fixture schema");
    let mut statement = connection
        .prepare("INSERT INTO user VALUES (?1, ?2, ?3)")
        .expect("prepare");
    statement
        .execute(rusqlite::params!["legacy", "staff", LEGACY_HASH])
        .expect("importable row");
    statement
        .execute(rusqlite::params![None::<String>, "staff", "y"])
        .expect("nameless row");
    statement
        .execute(rusqlite::params!["bad", "staff", "not-a-hash-shape"])
        .expect("malformed row");
}

#[tokio::test]
async fn imported_frigate_user_logs_in() {
    let dir = unique_dir();
    std::fs::create_dir_all(dir.join("auth")).expect("auth dir");
    let fixture = dir.join("frigate.db");
    write_frigate_fixture(&fixture);
    let mut bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: Some(&fixture),
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let ok = login(bin.socket(), "legacy", PASSWORD, &[]).await;
    assert_eq!(http_parts(&ok).0, "HTTP/1.0 200 OK");
    let token = cookie_token_value(&set_cookie(&ok));
    assert_eq!(session_user(bin.socket(), &token).await, "legacy");
    let output = bin.take_output();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(
        log.contains("1 imported, 2 skipped"),
        "startup names the counts: {log}"
    );
    let imported = Store::open(&dir.join("auth")).expect("store reopens");
    assert_eq!(imported.users().expect("imported users").len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn first_run_only_while_empty() {
    let dir = unique_dir();
    std::fs::create_dir_all(dir.join("auth")).expect("auth dir");
    let bin = spawn_bin(&Spawn {
        dir: &dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let open = get(bin.socket(), "/corvette/api/v1/auth/setup", &[]).await;
    assert_eq!(http_parts(&open).0, "HTTP/1.0 200 OK");
    let open_body: serde_json::Value =
        serde_json::from_slice(&http_parts(&open).2).expect("first-run body");
    assert_eq!(open_body["first_run"], true);
    let create_body = format!(r#"{{"username":"admin","password":"{PASSWORD}"}}"#).into_bytes();
    let created = post_json(
        bin.socket(),
        "/corvette/api/v1/auth/setup",
        &create_body,
        &[],
    )
    .await;
    assert_eq!(http_parts(&created).0, "HTTP/1.0 201 Created");
    let token = cookie_token_value(&set_cookie(&created));
    assert_eq!(session_user(bin.socket(), &token).await, "admin");
    let gone = get(bin.socket(), "/corvette/api/v1/auth/setup", &[]).await;
    assert_eq!(http_parts(&gone).0, "HTTP/1.0 410 Gone");
    drop(bin);
    let second = spawn_bin(&Spawn {
        dir: &dir,
        identity: "cookie",
        auth_dir: Some(&dir.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(second.socket()).await;
    let gone_again = get(second.socket(), "/corvette/api/v1/auth/setup", &[]).await;
    assert_eq!(http_parts(&gone_again).0, "HTTP/1.0 410 Gone");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn login_rate_limited_per_ip() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let bin = start_cookie(&dir).await;
    let attack = ["X-Forwarded-For: 203.0.113.7, 198.51.100.9"];
    for _ in 0..5 {
        let attempt = login(bin.socket(), "admin", "a wrong password", &attack).await;
        assert_eq!(http_parts(&attempt).0, "HTTP/1.0 401 Unauthorized");
    }
    let sixth = login(bin.socket(), "admin", PASSWORD, &attack).await;
    let (status, headers, _) = http_parts(&sixth);
    assert_eq!(status, "HTTP/1.0 429 Too Many Requests");
    assert!(
        headers.contains_key("retry-after"),
        "429 carries Retry-After"
    );
    let second_ip = login(
        bin.socket(),
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 198.51.100.10"],
    )
    .await;
    assert_eq!(http_parts(&second_ip).0, "HTTP/1.0 200 OK");
    let _ = std::fs::remove_dir_all(&dir);
}

fn transcript_of(responses: &[Vec<u8>], output: &std::process::Output) -> String {
    let mut text = String::new();
    for raw in responses {
        text.push_str(&String::from_utf8_lossy(raw));
    }
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text
}

#[tokio::test]
async fn no_secret_in_output() {
    let transcript = collect_pack_transcripts().await;
    for secret in ["correct horse battery staple", "pbkdf2_sha256$", "$argon2"] {
        assert!(
            !transcript.contains(secret),
            "the secret {secret:?} appears in pack output"
        );
    }
}

async fn collect_pack_transcripts() -> String {
    let mut transcripts = String::new();

    let wrong_login = unique_dir();
    std::fs::create_dir_all(&wrong_login).expect("temp dir");
    let mut bin = start_cookie(&wrong_login).await;
    let responses = vec![
        login(bin.socket(), "nobody", PASSWORD, &[]).await,
        login(bin.socket(), "admin", "a wrong password", &[]).await,
    ];
    transcripts.push_str(&transcript_of(&responses, &bin.take_output()));
    let _ = std::fs::remove_dir_all(&wrong_login);

    let first_run = unique_dir();
    std::fs::create_dir_all(first_run.join("auth")).expect("auth dir");
    let mut bin = spawn_bin(&Spawn {
        dir: &first_run,
        identity: "cookie",
        auth_dir: Some(&first_run.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let responses = vec![
        post_json(
            bin.socket(),
            "/corvette/api/v1/auth/setup",
            &format!(r#"{{"username":"admin","password":"{PASSWORD}"}}"#).into_bytes(),
            &[],
        )
        .await,
    ];
    transcripts.push_str(&transcript_of(&responses, &bin.take_output()));
    let _ = std::fs::remove_dir_all(&first_run);

    let import = unique_dir();
    std::fs::create_dir_all(import.join("auth")).expect("auth dir");
    let fixture = import.join("frigate.db");
    write_frigate_fixture(&fixture);
    let mut bin = spawn_bin(&Spawn {
        dir: &import,
        identity: "cookie",
        auth_dir: Some(&import.join("auth")),
        db: Some(&fixture),
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let responses = vec![login(bin.socket(), "legacy", PASSWORD, &[]).await];
    transcripts.push_str(&transcript_of(&responses, &bin.take_output()));
    let _ = std::fs::remove_dir_all(&import);

    let corrupt = unique_dir();
    std::fs::create_dir_all(corrupt.join("auth")).expect("auth dir");
    std::fs::write(
        corrupt.join("auth").join("users.toml"),
        format!(
            "[[user]]\nname = \"admin\"\npassword = \"{PASSWORD}\"\nlegacy = \"{LEGACY_HASH}\"\nother = \"$argon2id$unclosed\n"
        ),
    )
    .expect("corrupt store");
    let mut bin = spawn_bin(&Spawn {
        dir: &corrupt,
        identity: "cookie",
        auth_dir: Some(&corrupt.join("auth")),
        db: None,
        previous_key: None,
        proxy_depth: None,
    });
    wait_for_socket(bin.socket()).await;
    let responses = vec![get(bin.socket(), "/corvette/api/v1/auth/setup", &[]).await];
    transcripts.push_str(&transcript_of(&responses, &bin.take_output()));
    let _ = std::fs::remove_dir_all(&corrupt);
    transcripts
}
