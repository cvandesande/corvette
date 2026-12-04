//! The login, session and logout routes driven over a real Unix socket.

use corvette_api::{CameraEntry, CameraList, FrigateConfig};
use corvette_nvr::api_server::auth::identity::{IdentityMode, IdentityState};
use corvette_nvr::api_server::auth::rate_limit::DEFAULT_PROXY_DEPTH;
use corvette_nvr::api_server::auth::session::{self, SigningKey};
use corvette_nvr::api_server::auth::store::{Store, User};
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

const PASSWORD: &str = "correct horse battery staple";
// Frigate's own wire format; this vector's digest comes from Python's hashlib.pbkdf2_hmac.
const LEGACY_HASH: &str = "pbkdf2_sha256$600000$0123456789abcdef0123456789abcdef$aM2JhQcxxYwH/Jg51/kLi1+1Afut6YTEsfC7KXetiU4=";
// Minted once for PASSWORD at a cheap stored cost; verify honours the stored parameters, so logins
// keep the real Argon2id path without every parallel test queueing a full-cost hash.
const SEEDED_HASH: &str = "$argon2id$v=19$m=8,t=1,p=1$bG9naW4tcm91dGVzLXNlZWQx$Z3xAoRpMHTxl+ChmorwZdYKJS51xxFOCAWdaSq2hQgk";
const BODY_LIMIT: usize = 262_144;

fn unique_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("corvette-login-test-{}-{}", std::process::id(), id))
}

fn login_config() -> std::sync::Arc<ConfigSource> {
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

fn json_body(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).expect("body is JSON")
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

fn login_body(username: &str, password: &str) -> Vec<u8> {
    format!(r#"{{"username":"{username}","password":"{password}"}}"#).into_bytes()
}

async fn post_json(socket: &Path, path: &str, body: &[u8], headers: &[&str]) -> Vec<u8> {
    let mut all: Vec<&str> = vec!["Content-Type: application/json"];
    all.extend_from_slice(headers);
    exchange(socket, &request_line("POST", path, &all, body)).await
}

async fn login(socket: &Path, username: &str, password: &str, headers: &[&str]) -> Vec<u8> {
    post_json(
        socket,
        "/corvette/api/v1/auth/login",
        &login_body(username, password),
        headers,
    )
    .await
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct LoginServer {
    socket: PathBuf,
    dir: PathBuf,
    store: Store,
    key: SigningKey,
    handle: JoinHandle<()>,
}

impl LoginServer {
    fn start(mode: IdentityMode) -> Self {
        Self::start_with_depth(mode, DEFAULT_PROXY_DEPTH)
    }

    fn start_with_depth(mode: IdentityMode, proxy_depth: usize) -> Self {
        let dir = unique_dir();
        std::fs::create_dir_all(&dir).expect("temp dir");
        let store_dir = dir.join("auth");
        std::fs::create_dir_all(&store_dir).expect("auth dir");
        let store = Store::open(&store_dir).expect("store opens");
        store
            .create(&User {
                name: "admin".to_owned(),
                password: SEEDED_HASH.to_owned(),
                role: "admin".to_owned(),
                session_generation: 0,
            })
            .expect("seed admin");
        store
            .create(&User {
                name: "legacy".to_owned(),
                password: LEGACY_HASH.to_owned(),
                role: "staff".to_owned(),
                session_generation: 0,
            })
            .expect("seed legacy");
        store
            .set_role("staff", &["front".to_owned()])
            .expect("seed grants");
        let key = SigningKey::load_or_create(&store_dir).expect("signing key");
        let server = ApiServer::bind(
            &dir.join("api.sock"),
            CONNECTION_TIMEOUT,
            login_config(),
            &dir.join("absent.db"),
        )
        .expect("bind")
        .with_identity(IdentityState::open(mode, Some(&store_dir)).expect("identity opens"))
        .with_proxy_depth(proxy_depth);
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            store,
            key,
            handle,
        }
    }

    fn user(&self, name: &str) -> User {
        self.store
            .users()
            .expect("store reads")
            .into_iter()
            .find(|user| user.name == name)
            .expect("seeded user")
    }

    fn stored_hash(&self, name: &str) -> String {
        self.user(name).password
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start_empty_with_depth(proxy_depth: usize) -> LoginServer {
    let dir = unique_dir();
    let store_dir = dir.join("auth");
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::create_dir_all(&store_dir).expect("auth dir");
    let server = ApiServer::bind(
        &dir.join("api.sock"),
        CONNECTION_TIMEOUT,
        login_config(),
        &dir.join("absent.db"),
    )
    .expect("bind")
    .with_identity(
        IdentityState::open(IdentityMode::Cookie, Some(&store_dir)).expect("identity opens"),
    )
    .with_proxy_depth(proxy_depth);
    let socket = server.socket_path().to_path_buf();
    let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
    LoginServer {
        socket,
        dir,
        store: Store::open(&store_dir).expect("store opens"),
        key: SigningKey::load_or_create(&store_dir).expect("signing key"),
        handle,
    }
}

async fn put_own_password(socket: &Path, body: &[u8], cookie: &str, headers: &[&str]) -> Vec<u8> {
    let mut all: Vec<&str> = vec!["Content-Type: application/json", cookie];
    all.extend_from_slice(headers);
    exchange(
        socket,
        &request_line(
            "PUT",
            "/corvette/api/v1/auth/users/admin/password",
            &all,
            body,
        ),
    )
    .await
}

fn start_plain() -> LoginServerPlain {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    let server = ApiServer::bind(
        &dir.join("api.sock"),
        CONNECTION_TIMEOUT,
        login_config(),
        &dir.join("absent.db"),
    )
    .expect("bind");
    let socket = server.socket_path().to_path_buf();
    let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
    LoginServerPlain {
        socket,
        dir,
        handle,
    }
}

struct LoginServerPlain {
    socket: PathBuf,
    dir: PathBuf,
    handle: JoinHandle<()>,
}

impl LoginServerPlain {
    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn camera_names(raw: &[u8]) -> Vec<String> {
    let list: CameraList = serde_json::from_slice(&http_parts(raw).2).expect("camera list body");
    list.cameras
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

#[tokio::test]
async fn login_issues_working_session() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let ok = login(&server.socket, "admin", PASSWORD, &[]).await;
    let (status, headers, body) = http_parts(&ok);
    assert_eq!(status, "HTTP/1.0 200 OK");
    let who = json_body(&body);
    assert_eq!(who["user"], "admin");
    assert_eq!(who["role"], "admin");
    let cookie_text = headers.get("set-cookie").expect("Set-Cookie on success");
    let token = cookie_token_value(cookie_text);
    assert_eq!(
        cookie_text,
        &format!("corvette_session={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=31536000")
    );
    let session = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/auth/session",
            &[&cookie_header(&token)],
            &[],
        ),
    )
    .await;
    let (status, _, body) = http_parts(&session);
    assert_eq!(status, "HTTP/1.0 200 OK");
    let who = json_body(&body);
    assert_eq!(who["user"], "admin");
    assert_eq!(who["role"], "admin");
    let cameras = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/cameras",
            &[&cookie_header(&token)],
            &[],
        ),
    )
    .await;
    assert_eq!(
        camera_names(&cameras),
        vec!["back".to_owned(), "front".to_owned()]
    );
    let staff = login(&server.socket, "legacy", PASSWORD, &[]).await;
    let staff_token = cookie_token_value(&set_cookie(&staff));
    let staff_cameras = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/cameras",
            &[&cookie_header(&staff_token)],
            &[],
        ),
    )
    .await;
    assert_eq!(camera_names(&staff_cameras), vec!["front".to_owned()]);
    server.finish();
}

#[tokio::test]
async fn login_generic_failure() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let unknown = login(&server.socket, "nobody", PASSWORD, &[]).await;
    let wrong = login(&server.socket, "admin", "a wrong password", &[]).await;
    assert_eq!(
        unknown, wrong,
        "unknown user and wrong password must be byte-identical"
    );
    let (status, headers, body) = http_parts(&wrong);
    assert_eq!(status, "HTTP/1.0 401 Unauthorized");
    assert_eq!(code_of(&body), "unauthorized");
    assert!(
        !headers.contains_key("set-cookie"),
        "failure must not set a cookie"
    );
    server.finish();
}

#[tokio::test]
async fn login_rate_limited_per_ip() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let attack = ["X-Forwarded-For: 7.7.7.7, 9.0.0.1"];
    for _ in 0..5 {
        let attempt = login(&server.socket, "admin", "a wrong password", &attack).await;
        assert_eq!(http_parts(&attempt).0, "HTTP/1.0 401 Unauthorized");
    }
    let sixth = login(&server.socket, "admin", PASSWORD, &attack).await;
    let (status, headers, _) = http_parts(&sixth);
    assert_eq!(status, "HTTP/1.0 429 Too Many Requests");
    assert!(
        headers.contains_key("retry-after"),
        "429 carries Retry-After"
    );
    let forged_left = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 6.6.6.6, 9.0.0.1"],
    )
    .await;
    assert_eq!(http_parts(&forged_left).0, "HTTP/1.0 429 Too Many Requests");
    let second_ip = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 9.0.0.2"],
    )
    .await;
    assert_eq!(http_parts(&second_ip).0, "HTTP/1.0 200 OK");
    let two_lines = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 5.5.5.5", "X-Forwarded-For: 9.0.0.3"],
    )
    .await;
    assert_eq!(http_parts(&two_lines).0, "HTTP/1.0 200 OK");
    server.finish();
}

#[tokio::test]
async fn login_rate_limited_at_depth_two() {
    let server = LoginServer::start_with_depth(IdentityMode::Cookie, 2);
    let behind = ["X-Forwarded-For: 198.51.100.11, 9.0.0.1"];
    for _ in 0..5 {
        let attempt = login(&server.socket, "admin", "a wrong password", &behind).await;
        assert_eq!(http_parts(&attempt).0, "HTTP/1.0 401 Unauthorized");
    }
    let sixth = login(&server.socket, "admin", PASSWORD, &behind).await;
    assert_eq!(http_parts(&sixth).0, "HTTP/1.0 429 Too Many Requests");
    let forged_left = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 6.6.6.6, 198.51.100.11, 9.0.0.1"],
    )
    .await;
    assert_eq!(
        http_parts(&forged_left).0,
        "HTTP/1.0 429 Too Many Requests",
        "a forged left entry cannot move the key at depth 2"
    );
    let second_client = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 198.51.100.12, 9.0.0.1"],
    )
    .await;
    assert_eq!(
        http_parts(&second_client).0,
        "HTTP/1.0 200 OK",
        "a second client behind the same ingress has its own bucket"
    );
    for octet in 1..=5u8 {
        let lone = format!("X-Forwarded-For: 203.0.113.{octet}");
        let attempt = login(&server.socket, "admin", "a wrong password", &[&lone]).await;
        assert_eq!(http_parts(&attempt).0, "HTTP/1.0 401 Unauthorized");
    }
    let sixth_lone = "X-Forwarded-For: 203.0.113.6";
    let shared = login(&server.socket, "admin", PASSWORD, &[sixth_lone]).await;
    assert_eq!(
        http_parts(&shared).0,
        "HTTP/1.0 429 Too Many Requests",
        "a lone entry at depth 2 falls to the one shared bucket"
    );
    server.finish();
}

#[tokio::test]
async fn setup_rate_limited_at_depth_two() {
    let server = start_empty_with_depth(2);
    let behind = ["X-Forwarded-For: 198.51.100.11, 9.0.0.1"];
    for _ in 0..5 {
        let malformed = post_json(
            &server.socket,
            "/corvette/api/v1/auth/setup",
            br#"{"username":"admin"}"#,
            &behind,
        )
        .await;
        assert_eq!(http_parts(&malformed).0, "HTTP/1.0 400 Bad Request");
    }
    let blocked = post_json(
        &server.socket,
        "/corvette/api/v1/auth/setup",
        &login_body("admin", PASSWORD),
        &behind,
    )
    .await;
    assert_eq!(http_parts(&blocked).0, "HTTP/1.0 429 Too Many Requests");
    let second_client = post_json(
        &server.socket,
        "/corvette/api/v1/auth/setup",
        &login_body("admin", PASSWORD),
        &["X-Forwarded-For: 198.51.100.12, 9.0.0.1"],
    )
    .await;
    assert_eq!(
        http_parts(&second_client).0,
        "HTTP/1.0 201 Created",
        "the setup limiter keys on the client, not the ingress"
    );
    server.finish();
}

#[tokio::test]
async fn own_password_rate_limited_at_depth_two() {
    let server = LoginServer::start_with_depth(IdentityMode::Cookie, 2);
    let behind = ["X-Forwarded-For: 198.51.100.11, 9.0.0.1"];
    let entry = login(&server.socket, "admin", PASSWORD, &behind).await;
    let token = cookie_token_value(&set_cookie(&entry));
    let cookie = cookie_header(&token);
    let wrong = br#"{"current_password":"a wrong current one","password":"a longer replacement"}"#;
    for _ in 0..5 {
        let attempt = put_own_password(&server.socket, wrong, &cookie, &behind).await;
        assert_eq!(http_parts(&attempt).0, "HTTP/1.0 403 Forbidden");
    }
    let right = format!(r#"{{"current_password":"{PASSWORD}","password":"a longer replacement"}}"#)
        .into_bytes();
    let blocked = put_own_password(&server.socket, &right, &cookie, &behind).await;
    assert_eq!(http_parts(&blocked).0, "HTTP/1.0 429 Too Many Requests");
    let second_client = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-For: 198.51.100.12, 9.0.0.1"],
    )
    .await;
    let second_token = cookie_token_value(&set_cookie(&second_client));
    let second_cookie = cookie_header(&second_token);
    let changed = put_own_password(
        &server.socket,
        &right,
        &second_cookie,
        &["X-Forwarded-For: 198.51.100.12, 9.0.0.1"],
    )
    .await;
    assert_eq!(
        http_parts(&changed).0,
        "HTTP/1.0 200 OK",
        "the own-password limiter keys on the client, not the ingress"
    );
    server.finish();
}

#[tokio::test]
async fn csrf_cross_site_form_rejected() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let form = "username=admin&password=correct+horse+battery+staple";
    for content_type in [
        "Content-Type: application/x-www-form-urlencoded",
        "Content-Type: text/plain",
        "Content-Type: multipart/form-data; boundary=x",
    ] {
        let refused = exchange(
            &server.socket,
            &request_line(
                "POST",
                "/corvette/api/v1/auth/login",
                &[content_type],
                form.as_bytes(),
            ),
        )
        .await;
        let (status, _, body) = http_parts(&refused);
        assert_eq!(
            status, "HTTP/1.0 415 Unsupported Media Type",
            "{content_type}"
        );
        assert_eq!(code_of(&body), "unsupported_media_type");
    }
    let ok = login(&server.socket, "admin", PASSWORD, &[]).await;
    let token = cookie_token_value(&set_cookie(&ok));
    let refused_logout = exchange(
        &server.socket,
        &request_line(
            "POST",
            "/corvette/api/v1/auth/logout",
            &[
                "Content-Type: application/x-www-form-urlencoded",
                &cookie_header(&token),
            ],
            b"x=1",
        ),
    )
    .await;
    assert_eq!(
        http_parts(&refused_logout).0,
        "HTTP/1.0 415 Unsupported Media Type"
    );
    server.finish();
}

#[tokio::test]
async fn pbkdf2_login_upgrades_to_argon2id() {
    let server = LoginServer::start(IdentityMode::Cookie);
    assert!(server.stored_hash("legacy").starts_with("pbkdf2_sha256$"));
    let first = login(&server.socket, "legacy", PASSWORD, &[]).await;
    assert_eq!(http_parts(&first).0, "HTTP/1.0 200 OK");
    let text = std::fs::read_to_string(server.store.dir().join("users.toml")).expect("store file");
    assert!(text.contains("$argon2id$"), "hash string became Argon2id");
    assert!(!text.contains("pbkdf2_sha256$"), "old hash string is gone");
    let first_token = cookie_token_value(&set_cookie(&first));
    let session = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/auth/session",
            &[&cookie_header(&first_token)],
            &[],
        ),
    )
    .await;
    assert_eq!(http_parts(&session).0, "HTTP/1.0 200 OK");
    let second = login(&server.socket, "legacy", PASSWORD, &[]).await;
    assert_eq!(http_parts(&second).0, "HTTP/1.0 200 OK");
    server.finish();
}

#[tokio::test]
async fn secure_cookie_follows_scheme() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let tls = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-Proto: https"],
    )
    .await;
    assert!(set_cookie(&tls).ends_with("; Secure"));
    let mixed = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-Proto: HTTPS"],
    )
    .await;
    assert!(set_cookie(&mixed).ends_with("; Secure"));
    let plain = login(&server.socket, "admin", PASSWORD, &[]).await;
    assert!(!set_cookie(&plain).contains("Secure"));
    let http = login(
        &server.socket,
        "admin",
        PASSWORD,
        &["X-Forwarded-Proto: http"],
    )
    .await;
    assert!(!set_cookie(&http).contains("Secure"));
    let stale = session::issue(
        &server.user("admin"),
        &server.key,
        unix_now().saturating_sub(2 * 86_400),
    );
    let refreshed_tls = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/auth/session",
            &[&cookie_header(&stale), "X-Forwarded-Proto: https"],
            &[],
        ),
    )
    .await;
    assert!(set_cookie(&refreshed_tls).ends_with("; Secure"));
    let refreshed_plain = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/auth/session",
            &[&cookie_header(&stale)],
            &[],
        ),
    )
    .await;
    assert!(!set_cookie(&refreshed_plain).contains("Secure"));
    server.finish();
}

#[tokio::test]
async fn logout_clears_cookie() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let ok = login(&server.socket, "admin", PASSWORD, &[]).await;
    let token = cookie_token_value(&set_cookie(&ok));
    let out = post_json(
        &server.socket,
        "/corvette/api/v1/auth/logout",
        &[],
        &[&cookie_header(&token)],
    )
    .await;
    let (status, headers, body) = http_parts(&out);
    assert_eq!(status, "HTTP/1.0 204 No Content");
    assert!(body.is_empty());
    assert_eq!(
        headers.get("set-cookie").expect("Set-Cookie"),
        "corvette_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"
    );
    let tls = post_json(
        &server.socket,
        "/corvette/api/v1/auth/logout",
        &[],
        &[&cookie_header(&token), "X-Forwarded-Proto: https"],
    )
    .await;
    let (_, headers, _) = http_parts(&tls);
    assert_eq!(
        headers.get("set-cookie").expect("Set-Cookie"),
        "corvette_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure"
    );
    server.finish();
}

#[tokio::test]
async fn auth_routes_inert_in_headers_mode() {
    let server = start_plain();
    let unknown = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/unknown-path",
            &["Remote-User: alice"],
            &[],
        ),
    )
    .await;
    assert_eq!(http_parts(&unknown).0, "HTTP/1.0 404 Not Found");
    for path in [
        "/corvette/api/v1/auth/login",
        "/corvette/api/v1/auth/session",
        "/corvette/api/v1/auth/logout",
    ] {
        let authed = exchange(
            &server.socket,
            &request_line("GET", path, &["Remote-User: alice"], &[]),
        )
        .await;
        assert_eq!(
            http_parts(&authed),
            http_parts(&unknown),
            "{path} answers like an unknown path"
        );
        let anon = exchange(&server.socket, &request_line("GET", path, &[], &[])).await;
        assert_eq!(http_parts(&anon).0, "HTTP/1.0 401 Unauthorized");
        let post_authed = exchange(
            &server.socket,
            &request_line("POST", path, &["Remote-User: alice"], &[]),
        )
        .await;
        let post_unknown = exchange(
            &server.socket,
            &request_line(
                "POST",
                "/corvette/api/v1/unknown-path",
                &["Remote-User: alice"],
                &[],
            ),
        )
        .await;
        assert_eq!(
            post_authed, post_unknown,
            "{path} POST keeps the parser's own answer"
        );
        assert_eq!(http_parts(&post_authed).0, "HTTP/1.0 400 Bad Request");
    }
    server.finish();
}

#[tokio::test]
async fn login_oversize_and_malformed_bodies() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let malformed: Vec<Vec<u8>> = vec![
        b"not json{".to_vec(),
        b"{}".to_vec(),
        br#"{"username":"admin"}"#.to_vec(),
        br#"{"username":5,"password":"x"}"#.to_vec(),
        Vec::new(),
    ];
    for body in malformed {
        let refused = post_json(&server.socket, "/corvette/api/v1/auth/login", &body, &[]).await;
        let (status, _, error_body) = http_parts(&refused);
        assert_eq!(status, "HTTP/1.0 400 Bad Request");
        assert_eq!(code_of(&error_body), "bad_request");
    }
    let at_limit = vec![b'x'; BODY_LIMIT];
    let refused = post_json(
        &server.socket,
        "/corvette/api/v1/auth/login",
        &at_limit,
        &[],
    )
    .await;
    assert_eq!(http_parts(&refused).0, "HTTP/1.0 400 Bad Request");
    let over = vec![b'x'; BODY_LIMIT + 1];
    let refused = post_json(&server.socket, "/corvette/api/v1/auth/login", &over, &[]).await;
    let (status, _, error_body) = http_parts(&refused);
    assert_eq!(status, "HTTP/1.0 413 Payload Too Large");
    assert_eq!(code_of(&error_body), "payload_too_large");
    server.finish();
}

#[tokio::test]
async fn auth_writes_pass_parser_and_nginx() {
    let server = LoginServer::start(IdentityMode::Cookie);
    let form_login = exchange(
        &server.socket,
        &request_line(
            "POST",
            "/corvette/api/v1/auth/login",
            &["Content-Type: text/plain"],
            b"x=1",
        ),
    )
    .await;
    assert_eq!(
        code_of(&http_parts(&form_login).2),
        "unsupported_media_type"
    );
    for (method, path) in [
        ("POST", "/corvette/api/v1/auth/session"),
        ("GET", "/corvette/api/v1/auth/login"),
        ("DELETE", "/corvette/api/v1/auth/login"),
        ("PUT", "/corvette/api/v1/auth/logout"),
    ] {
        let refused = exchange(&server.socket, &request_line(method, path, &[], &[])).await;
        let (status, _, body) = http_parts(&refused);
        assert_eq!(status, "HTTP/1.0 405 Method Not Allowed", "{method} {path}");
        assert_eq!(code_of(&body), "method_not_allowed");
    }
    let get_ok = exchange(
        &server.socket,
        &request_line("GET", "/corvette/api/v1/auth/session", &[], &[]),
    )
    .await;
    assert_eq!(http_parts(&get_ok).0, "HTTP/1.0 401 Unauthorized");
    for other_path in ["/corvette/api/v1/cameras", "/corvette/api/v1/unknown-path"] {
        let refused = exchange(&server.socket, &request_line("POST", other_path, &[], &[])).await;
        let (status, _, body) = http_parts(&refused);
        assert_eq!(status, "HTTP/1.0 400 Bad Request");
        let message = json_body(&body);
        assert_eq!(message["message"], "method POST is not GET");
    }
    server.finish();
}

fn spawn_binary(dir: &Path, db_path: &Path) -> std::process::Child {
    std::process::Command::new(env!("CARGO_BIN_EXE_corvette-api-server"))
        .env("CORVETTE_API_SOCKET", dir.join("api.sock"))
        .env("CORVETTE_AUTH_IDENTITY", "cookie")
        .env("CORVETTE_AUTH_DIR", dir.join("auth"))
        .env("CORVETTE_API_DB_PATH", db_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("binary spawns")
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

async fn run_binary_probe(
    dir: &Path,
    db_path: &Path,
    attempts: &[(&str, &str)],
) -> (Vec<u8>, Vec<u8>) {
    let mut child = spawn_binary(dir, db_path);
    wait_for_socket(&dir.join("api.sock")).await;
    let socket = dir.join("api.sock");
    let mut responses: Vec<u8> = Vec::new();
    for (user, password) in attempts {
        let raw = login(&socket, user, password, &[]).await;
        responses.extend_from_slice(&raw);
    }
    child.kill().expect("kill");
    let output = child.wait_with_output().expect("reaped");
    let mut transcript = responses;
    transcript.extend_from_slice(&output.stdout);
    transcript.extend_from_slice(&output.stderr);
    (transcript, output.stderr)
}

fn seed_store(dir: &Path) {
    std::fs::create_dir_all(dir.join("auth")).expect("auth dir");
    let store = Store::open(&dir.join("auth")).expect("store opens");
    store
        .create(&User {
            name: "admin".to_owned(),
            password: SEEDED_HASH.to_owned(),
            role: "admin".to_owned(),
            session_generation: 0,
        })
        .expect("seed");
}

#[tokio::test]
async fn no_secret_in_output() {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("temp dir");
    seed_store(&dir);
    let (transcript, _stderr) = run_binary_probe(
        &dir,
        &dir.join("absent.db"),
        &[
            ("nobody", PASSWORD),
            ("admin", "a wrong password"),
            ("admin", PASSWORD),
        ],
    )
    .await;
    let text = String::from_utf8_lossy(&transcript);
    assert!(!text.contains(PASSWORD), "password appears in output");
    assert!(!text.contains("$argon2id"), "hash text appears in output");
    assert!(
        !text.contains("pbkdf2_sha256$"),
        "hash text appears in output"
    );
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
async fn startup_import_fills_empty_store_once() {
    let dir = unique_dir();
    std::fs::create_dir_all(dir.join("auth")).expect("auth dir");
    let fixture = dir.join("frigate.db");
    write_frigate_fixture(&fixture);
    let (transcript, stderr) = run_binary_probe(&dir, &fixture, &[("legacy", PASSWORD)]).await;
    assert!(
        transcript.windows(6).any(|window| window == b"200 OK"),
        "the imported user logs in"
    );
    let log = String::from_utf8_lossy(&stderr);
    assert!(
        log.contains("frigate user import: 1 imported, 2 skipped"),
        "startup log names the counts: {log}"
    );
    assert!(
        !log.contains(PASSWORD) && !log.contains("pbkdf2_sha256$"),
        "counts line only"
    );
    let imported = Store::open(&dir.join("auth")).expect("store reopens");
    assert_eq!(imported.users().expect("imported users").len(), 1);
    let store_before_second = std::fs::read(dir.join("auth/users.toml")).expect("store file bytes");
    let (_second, second_stderr) =
        run_binary_probe(&dir, &fixture, &[("legacy", "a wrong password")]).await;
    let second_log = String::from_utf8_lossy(&second_stderr);
    assert!(
        !second_log.contains("import"),
        "no second import: {second_log}"
    );
    let store_after = std::fs::read(dir.join("auth/users.toml")).expect("store file bytes");
    assert_eq!(
        store_after, store_before_second,
        "store file untouched by the second start"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// Pins the flake cause: fifteen parallel suites each seeded through the one-permit hash queue,
// and a login queued past the 5 s connection deadline closed without a response. Mirrors that
// density with fifteen current-thread runtimes, each standing up a server and logging in.
#[test]
fn parallel_setups_answer_within_the_connection_deadline() {
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..15)
            .map(|_| {
                scope.spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime");
                    runtime.block_on(async {
                        let server = LoginServer::start(IdentityMode::Cookie);
                        let ok = login(&server.socket, "admin", PASSWORD, &[]).await;
                        let status = http_parts(&ok).0;
                        server.finish();
                        assert_eq!(status, "HTTP/1.0 200 OK");
                    });
                })
            })
            .collect();
        for worker in workers {
            worker.join().expect("setup and login beat the deadline");
        }
    });
}
