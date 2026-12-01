//! First-run and user-management routes driven over a real Unix socket.

use corvette_api::{CameraEntry, CameraList, FrigateConfig};
use corvette_nvr::api_server::ApiServer;
use corvette_nvr::api_server::auth::hash;
use corvette_nvr::api_server::auth::identity::{IdentityMode, IdentityState};
use corvette_nvr::api_server::auth::session::{self, SigningKey};
use corvette_nvr::api_server::auth::store::{Store, User};
use corvette_nvr::api_server::config::ConfigSource;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

const PASSWORD: &str = "correct horse battery staple";

async fn password_hash() -> String {
    static MINTED: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();
    MINTED
        .get_or_init(|| async { hash::mint(PASSWORD).await.expect("mint") })
        .await
        .clone()
}

fn unique_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("corvette-users-test-{}-{}", std::process::id(), id))
}

fn users_config() -> std::sync::Arc<ConfigSource> {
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

fn code_of(raw: &[u8]) -> u16 {
    http_parts(raw)
        .0
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("status code")
}

fn body_of(raw: &[u8]) -> Vec<u8> {
    http_parts(raw).2
}

fn json_body(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).expect("body is JSON")
}

fn set_cookie(raw: &[u8]) -> Option<String> {
    http_parts(raw).1.get("set-cookie").cloned()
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

async fn get(socket: &Path, path: &str, cookie: Option<&str>) -> Vec<u8> {
    let mut headers = Vec::new();
    let owned;
    if let Some(token) = cookie {
        owned = cookie_header(token);
        headers.push(owned.as_str());
    }
    exchange(socket, &request_line("GET", path, &headers, &[])).await
}

async fn post_json(socket: &Path, path: &str, body: &[u8], cookie: Option<&str>) -> Vec<u8> {
    let mut headers = vec!["Content-Type: application/json"];
    let owned;
    if let Some(token) = cookie {
        owned = cookie_header(token);
        headers.push(owned.as_str());
    }
    exchange(socket, &request_line("POST", path, &headers, body)).await
}

async fn put_json(socket: &Path, path: &str, body: &[u8], cookie: Option<&str>) -> Vec<u8> {
    let mut headers = vec!["Content-Type: application/json"];
    let owned;
    if let Some(token) = cookie {
        owned = cookie_header(token);
        headers.push(owned.as_str());
    }
    exchange(socket, &request_line("PUT", path, &headers, body)).await
}

async fn delete_route(socket: &Path, path: &str, cookie: Option<&str>) -> Vec<u8> {
    let mut headers = vec!["Content-Type: application/json"];
    let owned;
    if let Some(token) = cookie {
        owned = cookie_header(token);
        headers.push(owned.as_str());
    }
    exchange(socket, &request_line("DELETE", path, &headers, &[])).await
}

async fn login(socket: &Path, username: &str, password: &str) -> String {
    let raw = post_json(
        socket,
        "/corvette/api/v1/auth/login",
        &login_body(username, password),
        None,
    )
    .await;
    assert_eq!(code_of(&raw), 200, "login should succeed");
    cookie_token_value(&set_cookie(&raw).expect("login sets a cookie"))
}

async fn login_code(socket: &Path, username: &str, password: &str) -> u16 {
    let raw = post_json(
        socket,
        "/corvette/api/v1/auth/login",
        &login_body(username, password),
        None,
    )
    .await;
    code_of(&raw)
}

struct TestServer {
    socket: PathBuf,
    store_dir: PathBuf,
    dir: PathBuf,
    handle: JoinHandle<()>,
    keep_dir: bool,
}

impl TestServer {
    async fn start(mode: IdentityMode) -> Self {
        let dir = unique_dir();
        let store_dir = dir.join("auth");
        std::fs::create_dir_all(&store_dir).expect("auth dir");
        let store = Store::open(&store_dir).expect("store opens");
        for (name, role) in [("admin", "admin"), ("staff", "staff"), ("viewer", "viewer")] {
            store
                .create(&User {
                    name: name.to_owned(),
                    password: password_hash().await,
                    role: role.to_owned(),
                    session_generation: 0,
                })
                .expect("seed user");
        }
        store
            .set_role("staff", &["front".to_owned()])
            .expect("seed grants");
        Self::open(dir, store_dir, mode, None)
    }

    fn start_empty(mode: IdentityMode) -> Self {
        let dir = unique_dir();
        let store_dir = dir.join("auth");
        std::fs::create_dir_all(&store_dir).expect("auth dir");
        Self::open(dir, store_dir, mode, None)
    }

    fn open(
        dir: PathBuf,
        store_dir: PathBuf,
        mode: IdentityMode,
        previous_key: Option<SigningKey>,
    ) -> Self {
        let identity = IdentityState::open(mode, Some(&store_dir)).expect("identity opens");
        let identity = match previous_key {
            Some(key) => identity.with_previous_key(key),
            None => identity,
        };
        let server = ApiServer::bind(
            &dir.join("api.sock"),
            std::time::Duration::from_mins(1),
            users_config(),
            &dir.join("absent.db"),
        )
        .expect("bind")
        .with_identity(identity);
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            store_dir,
            dir,
            handle,
            keep_dir: false,
        }
    }

    fn store(&self) -> Store {
        Store::open(&self.store_dir).expect("store reopens")
    }

    fn user(&self, name: &str) -> Option<User> {
        self.store()
            .users()
            .expect("store reads")
            .into_iter()
            .find(|user| user.name == name)
    }

    async fn admin_cookie(&self) -> String {
        login(&self.socket, "admin", PASSWORD).await
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
        if !self.keep_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn camera_names(raw: &[u8]) -> Vec<String> {
    let list: CameraList = serde_json::from_slice(&body_of(raw)).expect("camera list body");
    list.cameras
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

fn hex_key(byte: u8) -> String {
    let mut text = String::new();
    for _ in 0..32 {
        text.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        text.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0F)]));
    }
    text
}

fn write_key_file(store_dir: &Path, byte: u8) {
    std::fs::write(
        store_dir.join("session.key"),
        format!("{}\n", hex_key(byte)),
    )
    .expect("key file");
}

#[tokio::test]
async fn first_run_only_while_empty() {
    let server = TestServer::start_empty(IdentityMode::Cookie);
    let raw = get(&server.socket, "/corvette/api/v1/auth/setup", None).await;
    assert_eq!(code_of(&raw), 200);
    assert_eq!(json_body(&body_of(&raw))["first_run"], true);
    let created = post_json(
        &server.socket,
        "/corvette/api/v1/auth/setup",
        &login_body("admin", PASSWORD),
        None,
    )
    .await;
    assert_eq!(code_of(&created), 201);
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/auth/setup", None).await),
        410
    );
    assert_eq!(
        code_of(
            &post_json(
                &server.socket,
                "/corvette/api/v1/auth/setup",
                &login_body("late", PASSWORD),
                None,
            )
            .await
        ),
        410
    );
    let other = TestServer::start_empty(IdentityMode::Cookie);
    other
        .store()
        .create(&User {
            name: "imported".to_owned(),
            password: password_hash().await,
            role: "admin".to_owned(),
            session_generation: 0,
        })
        .expect("simulated import row");
    assert_eq!(
        code_of(&get(&other.socket, "/corvette/api/v1/auth/setup", None).await),
        410
    );
}

#[tokio::test]
async fn first_run_concurrent_posts_one_wins() {
    let server = TestServer::start_empty(IdentityMode::Cookie);
    let socket = server.socket.clone();
    let first = tokio::spawn(async move {
        code_of(
            &post_json(
                &socket,
                "/corvette/api/v1/auth/setup",
                &login_body("admin", PASSWORD),
                None,
            )
            .await,
        )
    });
    let socket = server.socket.clone();
    let second = tokio::spawn(async move {
        code_of(
            &post_json(
                &socket,
                "/corvette/api/v1/auth/setup",
                &login_body("other", PASSWORD),
                None,
            )
            .await,
        )
    });
    let (one, two) = tokio::join!(first, second);
    let mut codes = [one.expect("first joins"), two.expect("second joins")];
    codes.sort_unstable();
    assert_eq!(codes, [201, 410], "exactly one POST may create");
    assert_eq!(server.store().users().expect("store reads").len(), 1);
}

#[tokio::test]
async fn first_run_signs_straight_in() {
    let server = TestServer::start_empty(IdentityMode::Cookie);
    let created = post_json(
        &server.socket,
        "/corvette/api/v1/auth/setup",
        &login_body("admin", PASSWORD),
        None,
    )
    .await;
    assert_eq!(code_of(&created), 201);
    let who = json_body(&body_of(&created));
    assert_eq!(who["user"], "admin");
    assert_eq!(who["role"], "admin");
    let token = cookie_token_value(&set_cookie(&created).expect("setup signs in"));
    let session = get(
        &server.socket,
        "/corvette/api/v1/auth/session",
        Some(&token),
    )
    .await;
    assert_eq!(code_of(&session), 200);
    assert_eq!(json_body(&body_of(&session))["user"], "admin");
    let flags = set_cookie(&created).expect("setup sets a cookie");
    assert!(
        flags.contains("Path=/") && flags.contains("HttpOnly") && flags.contains("SameSite=Lax")
    );
    assert!(!flags.contains("Secure"), "plain request carries no Secure");
}

#[tokio::test]
async fn no_self_role_escalation() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let viewer = login(&server.socket, "viewer", PASSWORD).await;
    let raised = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/viewer",
        br#"{"role":"admin"}"#,
        Some(&viewer),
    )
    .await;
    assert_eq!(code_of(&raised), 403);
    assert_eq!(server.user("viewer").expect("viewer").role, "viewer");
    let self_admin = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/admin",
        br#"{"role":"viewer"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&self_admin), 403);
    assert_eq!(server.user("admin").expect("admin").role, "admin");
    let second_created = post_json(
        &server.socket,
        "/corvette/api/v1/auth/users",
        br#"{"username":"second","password":"correct horse battery staple","role":"admin"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&second_created), 201);
    let second = login(&server.socket, "second", PASSWORD).await;
    let self_edit_two_admins = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/second",
        br#"{"role":"staff"}"#,
        Some(&second),
    )
    .await;
    assert_eq!(
        code_of(&self_edit_two_admins),
        403,
        "a second admin still cannot change their own role"
    );
    assert_eq!(server.user("second").expect("second").role, "admin");
}

#[tokio::test]
async fn last_admin_undeletable() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let self_delete = delete_route(
        &server.socket,
        "/corvette/api/v1/auth/users/admin",
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&self_delete), 403);
    assert!(server.user("admin").is_some());
    let created = post_json(
        &server.socket,
        "/corvette/api/v1/auth/users",
        br#"{"username":"second","password":"correct horse battery staple","role":"admin"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&created), 201);
    let demote = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/second",
        br#"{"role":"staff"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&demote), 200, "one of two admins may be demoted");
    let second = login(&server.socket, "second", PASSWORD).await;
    let demote_last = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/admin",
        br#"{"role":"staff"}"#,
        Some(&second),
    )
    .await;
    assert_eq!(
        code_of(&demote_last),
        403,
        "the last admin cannot be demoted"
    );
    let delete_non_last = delete_route(
        &server.socket,
        "/corvette/api/v1/auth/users/staff",
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&delete_non_last), 204);
    let delete_last = delete_route(
        &server.socket,
        "/corvette/api/v1/auth/users/admin",
        Some(&second),
    )
    .await;
    assert_eq!(code_of(&delete_last), 403);
}

#[tokio::test]
async fn non_admin_gets_403_on_user_routes() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let viewer = login(&server.socket, "viewer", PASSWORD).await;
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/auth/users", Some(&viewer)).await),
        403
    );
    assert_eq!(
        code_of(
            &post_json(
                &server.socket,
                "/corvette/api/v1/auth/users",
                br#"{"username":"sneak","password":"correct horse battery staple","role":"viewer"}"#,
                Some(&viewer)
            )
            .await
        ),
        403
    );
    assert_eq!(
        code_of(
            &put_json(
                &server.socket,
                "/corvette/api/v1/auth/users/viewer",
                br#"{"role":"admin"}"#,
                Some(&viewer)
            )
            .await
        ),
        403
    );
    assert_eq!(
        code_of(
            &put_json(
                &server.socket,
                "/corvette/api/v1/auth/users/admin/password",
                br#"{"password":"another correct horse"}"#,
                Some(&viewer)
            )
            .await
        ),
        403
    );
    assert_eq!(
        code_of(
            &delete_route(
                &server.socket,
                "/corvette/api/v1/auth/users/admin",
                Some(&viewer)
            )
            .await
        ),
        403
    );
    assert_eq!(
        code_of(
            &put_json(
                &server.socket,
                "/corvette/api/v1/auth/roles/staff",
                br#"{"cameras":["front","back"]}"#,
                Some(&viewer)
            )
            .await
        ),
        403
    );
    assert_eq!(
        code_of(
            &delete_route(
                &server.socket,
                "/corvette/api/v1/auth/users/viewer/sessions",
                Some(&viewer)
            )
            .await
        ),
        204
    );
}

#[tokio::test]
async fn unauthenticated_gets_the_identical_401() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let unknown = get(&server.socket, "/corvette/api/v1/no-such-route", None).await;
    let expected = body_of(&unknown);
    for (method, path) in [
        ("GET", "/corvette/api/v1/auth/users"),
        ("POST", "/corvette/api/v1/auth/users"),
        ("PUT", "/corvette/api/v1/auth/users/other/password"),
        ("DELETE", "/corvette/api/v1/auth/users/other/sessions"),
        ("PUT", "/corvette/api/v1/auth/roles/staff"),
    ] {
        let raw = exchange(
            &server.socket,
            &request_line(
                method,
                path,
                &["Content-Type: application/json"],
                if *method == *"DELETE" || *method == *"GET" {
                    &[]
                } else {
                    b"{}"
                },
            ),
        )
        .await;
        assert_eq!(code_of(&raw), 401, "{method} {path}");
        assert_eq!(body_of(&raw), expected, "{method} {path} body differs");
    }
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/auth/login", None).await),
        405
    );
}

#[tokio::test]
async fn own_password_change_requires_current_password() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let staff = login(&server.socket, "staff", PASSWORD).await;
    assert_eq!(server.user("staff").expect("staff").session_generation, 0);
    let missing = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"password":"another correct horse"}"#,
        Some(&staff),
    )
    .await;
    assert_eq!(code_of(&missing), 400);
    let mut wrong_attempts = 0;
    for current in [
        "not the password",
        "still wrong",
        "even more wrong",
        "wrong again",
    ] {
        let body =
            format!(r#"{{"current_password":"{current}","password":"another correct horse"}}"#);
        let raw = put_json(
            &server.socket,
            "/corvette/api/v1/auth/users/staff/password",
            body.as_bytes(),
            Some(&staff),
        )
        .await;
        assert_eq!(code_of(&raw), 403, "{current}");
        wrong_attempts += 1;
    }
    assert_eq!(wrong_attempts, 4);
    let good = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"current_password":"correct horse battery staple","password":"another correct horse"}"#,
        Some(&staff),
    )
    .await;
    assert_eq!(code_of(&good), 200);
    assert!(
        set_cookie(&good).is_some(),
        "own change re-issues the cookie"
    );
    assert_eq!(server.user("staff").expect("staff").session_generation, 1);
    let fresh = cookie_token_value(&set_cookie(&good).expect("re-issued cookie"));
    let short = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"current_password":"another correct horse","password":"short"}"#,
        Some(&fresh),
    )
    .await;
    assert_eq!(code_of(&short), 400);
    let fifth = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"current_password":"counts too","password":"another correct horse"}"#,
        Some(&fresh),
    )
    .await;
    assert_eq!(code_of(&fifth), 429);
    let blocked = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"current_password":"another correct horse","password":"yet another correct"}"#,
        Some(&fresh),
    )
    .await;
    assert_eq!(
        code_of(&blocked),
        429,
        "the limiter keys the client across attempts"
    );
}

#[tokio::test]
async fn old_generation_cookie_refused() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let staff = login(&server.socket, "staff", PASSWORD).await;
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&staff)
            )
            .await
        ),
        200
    );
    let changed = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"current_password":"correct horse battery staple","password":"another correct horse"}"#,
        Some(&staff),
    )
    .await;
    let fresh = cookie_token_value(&set_cookie(&changed).expect("re-issued cookie"));
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&staff)
            )
            .await
        ),
        401,
        "the pre-change cookie is refused"
    );
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&fresh)
            )
            .await
        ),
        200
    );
}

#[tokio::test]
async fn admin_reset_signs_user_out_everywhere() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let staff = login(&server.socket, "staff", PASSWORD).await;
    let reset = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"password":"another correct horse"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&reset), 200);
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&staff)
            )
            .await
        ),
        401
    );
    assert_eq!(server.user("staff").expect("staff").session_generation, 1);
    assert_eq!(
        login_code(&server.socket, "staff", "another correct horse").await,
        200
    );
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&admin)
            )
            .await
        ),
        200,
        "the admin's own session is untouched"
    );
}

#[tokio::test]
async fn logout_everywhere_route() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let staff = login(&server.socket, "staff", PASSWORD).await;
    let logged = delete_route(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/sessions",
        Some(&staff),
    )
    .await;
    assert_eq!(code_of(&logged), 204);
    assert!(
        set_cookie(&logged).is_some(),
        "the own call re-issues the acting cookie"
    );
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&staff)
            )
            .await
        ),
        401,
        "the old cookie died"
    );
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&admin)
            )
            .await
        ),
        200
    );
    let fresh = cookie_token_value(&set_cookie(&logged).expect("re-issued cookie"));
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&fresh)
            )
            .await
        ),
        200
    );
    let admin_again = delete_route(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/sessions",
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&admin_again), 204);
    assert!(set_cookie(&admin_again).is_none());
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&fresh)
            )
            .await
        ),
        401
    );
}

#[tokio::test]
async fn deleted_user_cookie_refused() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let staff = login(&server.socket, "staff", PASSWORD).await;
    let deleted = delete_route(
        &server.socket,
        "/corvette/api/v1/auth/users/staff",
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&deleted), 204);
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&staff)
            )
            .await
        ),
        401
    );
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/auth/users", Some(&staff)).await),
        401
    );
    assert_eq!(
        code_of(
            &delete_route(
                &server.socket,
                "/corvette/api/v1/auth/users/staff",
                Some(&admin)
            )
            .await
        ),
        404
    );
    let listed = body_of(&get(&server.socket, "/corvette/api/v1/auth/users", Some(&admin)).await);
    assert_eq!(json_body(&listed).as_array().expect("list").len(), 2);
}

#[tokio::test]
async fn user_list_has_no_hashes() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let raw = get(&server.socket, "/corvette/api/v1/auth/users", Some(&admin)).await;
    assert_eq!(code_of(&raw), 200);
    let body = body_of(&raw);
    let text = String::from_utf8(body.clone()).expect("utf8 list");
    assert!(!text.contains("pbkdf2_sha256"), "{text}");
    assert!(!text.contains("$argon2id"), "{text}");
    assert!(!text.contains("session_generation"), "{text}");
    assert!(!text.contains(PASSWORD), "{text}");
    let listed = json_body(&body);
    let array = listed.as_array().expect("array");
    assert_eq!(array.len(), 3);
    for entry in array {
        let keys: Vec<&str> = entry
            .as_object()
            .expect("entry")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 2, "{entry}");
        assert!(keys.contains(&"user") && keys.contains(&"role"), "{entry}");
    }
}

#[tokio::test]
async fn create_user_rejects_unknown_role_duplicate_short_password() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let ghost_role = post_json(
        &server.socket,
        "/corvette/api/v1/auth/users",
        br#"{"username":"ghosty","password":"correct horse battery staple","role":"ghost"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&ghost_role), 400);
    let duplicate = post_json(
        &server.socket,
        "/corvette/api/v1/auth/users",
        br#"{"username":"admin","password":"correct horse battery staple","role":"staff"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&duplicate), 409);
    let short = post_json(
        &server.socket,
        "/corvette/api/v1/auth/users",
        br#"{"username":"tiny","password":"short","role":"staff"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&short), 400);
    let bad_name = post_json(
        &server.socket,
        "/corvette/api/v1/auth/users",
        br#"{"username":"n%20o","password":"correct horse battery staple","role":"staff"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&bad_name), 400);
    let created = post_json(
        &server.socket,
        "/corvette/api/v1/auth/users",
        br#"{"username":"newstaff","password":"correct horse battery staple","role":"staff"}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&created), 201);
    assert_eq!(server.user("newstaff").expect("created").role, "staff");
    assert_eq!(login_code(&server.socket, "newstaff", PASSWORD).await, 200);
}

#[tokio::test]
async fn role_camera_edit_applies_next_request_sessions_intact() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let staff = login(&server.socket, "staff", PASSWORD).await;
    let before = get(&server.socket, "/corvette/api/v1/cameras", Some(&staff)).await;
    assert_eq!(code_of(&before), 200);
    assert_eq!(camera_names(&before), vec!["front".to_owned()]);
    let edited = put_json(
        &server.socket,
        "/corvette/api/v1/auth/roles/staff",
        br#"{"cameras":["back"]}"#,
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&edited), 200);
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&staff)
            )
            .await
        ),
        200,
        "the session survives the role edit"
    );
    let after = get(&server.socket, "/corvette/api/v1/cameras", Some(&staff)).await;
    assert_eq!(camera_names(&after), vec!["back".to_owned()]);
    let stored = server.store().roles().expect("roles read");
    assert_eq!(stored.get("staff").cloned(), Some(vec!["back".to_owned()]));
}

#[tokio::test]
async fn fixed_roles_cannot_be_edited() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    assert_eq!(
        code_of(
            &put_json(
                &server.socket,
                "/corvette/api/v1/auth/roles/admin",
                br#"{"cameras":["front"]}"#,
                Some(&admin)
            )
            .await
        ),
        403
    );
    assert_eq!(
        code_of(
            &put_json(
                &server.socket,
                "/corvette/api/v1/auth/roles/viewer",
                br#"{"cameras":["front"]}"#,
                Some(&admin)
            )
            .await
        ),
        403
    );
    assert_eq!(
        code_of(
            &put_json(
                &server.socket,
                "/corvette/api/v1/auth/roles/nightshift",
                br#"{"cameras":["front"]}"#,
                Some(&admin)
            )
            .await
        ),
        200
    );
    assert_eq!(
        code_of(
            &put_json(
                &server.socket,
                "/corvette/api/v1/auth/roles/nightshift",
                br#"{"cameras":[42]}"#,
                Some(&admin)
            )
            .await
        ),
        400
    );
}

#[tokio::test]
async fn csrf_form_encoded_user_writes_refused() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let write_cases = [
        (
            "POST",
            "/corvette/api/v1/auth/users",
            "username=x&password=y",
        ),
        ("PUT", "/corvette/api/v1/auth/users/staff", "role=admin"),
        (
            "PUT",
            "/corvette/api/v1/auth/users/staff/password",
            "password=somecorrectlength",
        ),
        ("DELETE", "/corvette/api/v1/auth/users/staff", ""),
        ("DELETE", "/corvette/api/v1/auth/users/staff/sessions", ""),
    ];
    for (method, path, body) in write_cases {
        let raw = exchange(
            &server.socket,
            &request_line(
                method,
                path,
                &[
                    "Content-Type: application/x-www-form-urlencoded",
                    &cookie_header(&admin),
                ],
                body.as_bytes(),
            ),
        )
        .await;
        assert_eq!(code_of(&raw), 415, "{method} {path}");
    }
    assert_eq!(server.user("staff").expect("staff").role, "staff");
    assert!(server.user("x").is_none());
    let bad_json = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff",
        b"{not json",
        Some(&admin),
    )
    .await;
    assert_eq!(code_of(&bad_json), 400);
    let no_type = exchange(
        &server.socket,
        &request_line(
            "DELETE",
            "/corvette/api/v1/auth/users/staff",
            &[&cookie_header(&admin)],
            &[],
        ),
    )
    .await;
    assert_eq!(
        code_of(&no_type),
        415,
        "a bodiless delete holds to the same content-type rule as logout"
    );
    assert!(server.user("staff").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn store_writes_are_serialized() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let mut handles = Vec::new();
    for index in 0..8 {
        let socket = server.socket.clone();
        let admin = admin.clone();
        handles.push(tokio::spawn(async move {
            post_json(
                &socket,
                "/corvette/api/v1/auth/users",
                format!(r#"{{"username":"n{index}","password":"correct horse battery staple","role":"staff"}}"#).as_bytes(),
                Some(&admin),
            )
            .await;
        }));
    }
    {
        let socket = server.socket.clone();
        let admin = admin.clone();
        handles.push(tokio::spawn(async move {
            delete_route(&socket, "/corvette/api/v1/auth/users/viewer", Some(&admin)).await;
        }));
    }
    for _ in 0..4 {
        let socket = server.socket.clone();
        let admin = admin.clone();
        handles.push(tokio::spawn(async move {
            delete_route(
                &socket,
                "/corvette/api/v1/auth/users/staff/sessions",
                Some(&admin),
            )
            .await;
        }));
    }
    for handle in handles {
        handle.await.expect("writer joins");
    }
    let names: Vec<String> = server
        .store()
        .users()
        .expect("store file still parses")
        .into_iter()
        .map(|user| user.name)
        .collect();
    let mut sorted = names;
    sorted.sort();
    let mut expected = vec!["admin".to_owned(), "staff".to_owned()];
    expected.extend((0..8).map(|index| format!("n{index}")));
    expected.sort();
    assert_eq!(sorted, expected, "no create was lost");
    assert_eq!(server.user("staff").expect("staff").session_generation, 4);
}

#[tokio::test]
async fn session_survives_key_rotation() {
    let dir = unique_dir();
    let store_dir = dir.join("auth");
    std::fs::create_dir_all(&store_dir).expect("auth dir");
    write_key_file(&store_dir, 7);
    let store = Store::open(&store_dir).expect("store opens");
    store
        .create(&User {
            name: "admin".to_owned(),
            password: password_hash().await,
            role: "admin".to_owned(),
            session_generation: 0,
        })
        .expect("seed admin");
    let mut first = TestServer::open(dir.clone(), store_dir.clone(), IdentityMode::Cookie, None);
    first.keep_dir = true;
    let token = login(&first.socket, "admin", PASSWORD).await;
    drop(first);
    write_key_file(&store_dir, 9);
    let previous = SigningKey::from_hex(&hex_key(7)).expect("previous key");
    let second = TestServer::open(
        dir.clone(),
        store_dir.clone(),
        IdentityMode::Cookie,
        Some(previous),
    );
    let raw = get(
        &second.socket,
        "/corvette/api/v1/auth/session",
        Some(&token),
    )
    .await;
    assert_eq!(
        code_of(&raw),
        200,
        "the old key still verifies while configured"
    );
    let relogged = login(&second.socket, "admin", PASSWORD).await;
    assert_eq!(
        code_of(
            &get(
                &second.socket,
                "/corvette/api/v1/auth/session",
                Some(&relogged)
            )
            .await
        ),
        200
    );
}

#[tokio::test]
async fn session_rejected_after_key_dropped() {
    let dir = unique_dir();
    let store_dir = dir.join("auth");
    std::fs::create_dir_all(&store_dir).expect("auth dir");
    write_key_file(&store_dir, 7);
    let store = Store::open(&store_dir).expect("store opens");
    store
        .create(&User {
            name: "admin".to_owned(),
            password: password_hash().await,
            role: "admin".to_owned(),
            session_generation: 0,
        })
        .expect("seed admin");
    let mut first = TestServer::open(dir.clone(), store_dir.clone(), IdentityMode::Cookie, None);
    first.keep_dir = true;
    let token = login(&first.socket, "admin", PASSWORD).await;
    drop(first);
    write_key_file(&store_dir, 9);
    let second = TestServer::open(dir.clone(), store_dir.clone(), IdentityMode::Cookie, None);
    assert_eq!(
        code_of(
            &get(
                &second.socket,
                "/corvette/api/v1/auth/session",
                Some(&token)
            )
            .await
        ),
        401,
        "the old cookie dies once the key is dropped"
    );
    assert_eq!(
        code_of(
            &delete_route(
                &second.socket,
                "/corvette/api/v1/auth/users/admin/sessions",
                Some(&token)
            )
            .await
        ),
        401
    );
}

#[tokio::test]
async fn user_routes_inert_in_headers_mode() {
    let server = TestServer::start(IdentityMode::Headers).await;
    let unknown_post = exchange(
        &server.socket,
        &request_line("POST", "/corvette/api/v1/no-such-route", &[], b"{}"),
    )
    .await;
    assert_eq!(code_of(&unknown_post), 400);
    for path in [
        "/corvette/api/v1/auth/setup",
        "/corvette/api/v1/auth/users",
        "/corvette/api/v1/auth/users/other/password",
    ] {
        let raw = exchange(
            &server.socket,
            &request_line("POST", path, &["Content-Type: application/json"], b"{}"),
        )
        .await;
        assert_eq!(code_of(&raw), 400, "{path}");
        assert_eq!(body_of(&raw), body_of(&unknown_post), "{path}");
    }
    let unknown_get = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/no-such-route",
            &["Remote-User: anyone"],
            &[],
        ),
    )
    .await;
    let authed_get = exchange(
        &server.socket,
        &request_line(
            "GET",
            "/corvette/api/v1/auth/setup",
            &["Remote-User: anyone"],
            &[],
        ),
    )
    .await;
    assert_eq!(code_of(&authed_get), 404);
    assert_eq!(body_of(&authed_get), body_of(&unknown_get));
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/auth/setup", None).await),
        401
    );
    assert_eq!(
        code_of(
            &exchange(
                &server.socket,
                &request_line(
                    "GET",
                    "/corvette/api/v1/auth/users",
                    &["Remote-User: anyone"],
                    &[]
                ),
            )
            .await
        ),
        404
    );
}

#[tokio::test]
async fn no_secret_in_output() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let staff = login(&server.socket, "staff", PASSWORD).await;
    let mut bodies: Vec<Vec<u8>> = Vec::new();
    bodies.push(body_of(
        &put_json(
            &server.socket,
            "/corvette/api/v1/auth/users/staff/password",
            br#"{"current_password":"not the password","password":"another correct horse"}"#,
            Some(&staff),
        )
        .await,
    ));
    bodies.push(body_of(
        &get(&server.socket, "/corvette/api/v1/auth/users", Some(&admin)).await,
    ));
    bodies.push(body_of(
        &put_json(
            &server.socket,
            "/corvette/api/v1/auth/users/staff/password",
            br#"{"password":"a fourth correct horse"}"#,
            Some(&admin),
        )
        .await,
    ));
    bodies.push(body_of(
        &post_json(
            &server.socket,
            "/corvette/api/v1/auth/users",
            &login_body("admin", PASSWORD),
            Some(&admin),
        )
        .await,
    ));
    bodies.push(body_of(
        &put_json(
            &server.socket,
            "/corvette/api/v1/auth/users/nothere",
            br#"{"role":"staff"}"#,
            Some(&admin),
        )
        .await,
    ));
    for body in bodies {
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains(PASSWORD), "{text}");
        assert!(!text.contains("another correct horse"), "{text}");
        assert!(!text.contains("$argon2id"), "{text}");
        assert!(!text.contains("pbkdf2_sha256"), "{text}");
    }
}

#[tokio::test]
async fn existing_routes_unchanged() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/cameras", Some(&admin)).await),
        200
    );
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&admin)
            )
            .await
        ),
        200
    );
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/no-such-route",
                Some(&admin)
            )
            .await
        ),
        404
    );
}

fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock is after 1970")
        .as_secs()
}

// A token whose last refresh is two days old still validates and is due for refresh.
fn aged_token(server: &TestServer, name: &str) -> String {
    let user = server.user(name).expect("stored user");
    let key = SigningKey::load_or_create(&server.store_dir).expect("session key");
    session::issue(&user, &key, epoch_secs() - 2 * 86_400)
}

fn session_cookie_lines(raw: &[u8]) -> Vec<String> {
    let head = &raw[..raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("header separator")];
    std::str::from_utf8(head)
        .expect("response head is ASCII")
        .lines()
        .filter_map(|line| line.strip_prefix("Set-Cookie: "))
        .filter(|value| value.starts_with("corvette_session="))
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn aged_password_change_response_carries_one_session_cookie() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let aged = aged_token(&server, "staff");
    let changed = put_json(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/password",
        br#"{"current_password":"correct horse battery staple","password":"another correct horse"}"#,
        Some(&aged),
    )
    .await;
    assert_eq!(code_of(&changed), 200);
    let cookies = session_cookie_lines(&changed);
    assert_eq!(
        cookies.len(),
        1,
        "the handler's cookie is the only session cookie"
    );
    let fresh = cookie_token_value(cookies.first().expect("one cookie"));
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&fresh)
            )
            .await
        ),
        200,
        "the acting device stays signed in on its next request"
    );
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/auth/session", Some(&aged)).await),
        401,
        "the aged cookie is refused after the change"
    );
}

#[tokio::test]
async fn aged_logout_everywhere_response_carries_one_session_cookie() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let aged = aged_token(&server, "staff");
    let logged = delete_route(
        &server.socket,
        "/corvette/api/v1/auth/users/staff/sessions",
        Some(&aged),
    )
    .await;
    assert_eq!(code_of(&logged), 204);
    let cookies = session_cookie_lines(&logged);
    assert_eq!(
        cookies.len(),
        1,
        "the handler's cookie is the only session cookie"
    );
    let fresh = cookie_token_value(cookies.first().expect("one cookie"));
    assert_eq!(
        code_of(
            &get(
                &server.socket,
                "/corvette/api/v1/auth/session",
                Some(&fresh)
            )
            .await
        ),
        200,
        "the acting device stays signed in on its next request"
    );
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/auth/session", Some(&aged)).await),
        401,
        "the aged cookie is refused after the generation moved"
    );
}

#[tokio::test]
async fn aged_session_gets_one_cookie_on_ordinary_reads() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let aged = aged_token(&server, "staff");
    let read = get(&server.socket, "/corvette/api/v1/auth/session", Some(&aged)).await;
    assert_eq!(code_of(&read), 200);
    let cookies = session_cookie_lines(&read);
    assert_eq!(cookies.len(), 1, "the refresh cookie arrives exactly once");
    let refreshed = cookie_token_value(cookies.first().expect("one cookie"));
    assert_eq!(
        code_of(&get(&server.socket, "/corvette/api/v1/cameras", Some(&refreshed)).await),
        200,
        "the refreshed cookie authenticates"
    );
    let plain = get(&server.socket, "/corvette/api/v1/cameras", Some(&refreshed)).await;
    assert_eq!(code_of(&plain), 200);
    assert!(
        session_cookie_lines(&plain).is_empty(),
        "a fresh token gets no refresh cookie"
    );
}

#[tokio::test]
async fn every_auth_write_target_with_a_query_is_a_parser_rejection() {
    let server = TestServer::start(IdentityMode::Cookie).await;
    let admin = server.admin_cookie().await;
    let login_refused = post_json(
        &server.socket,
        "/corvette/api/v1/auth/login?x=1",
        &login_body("admin", PASSWORD),
        None,
    )
    .await;
    assert_eq!(code_of(&login_refused), 400);
    assert_eq!(
        json_body(&body_of(&login_refused))["message"],
        "method POST is not GET"
    );
    let query_rows: [(&str, &str, &[u8]); 4] = [
        (
            "PUT",
            "/corvette/api/v1/auth/users/staff",
            br#"{"role":"admin"}"#,
        ),
        (
            "PUT",
            "/corvette/api/v1/auth/users/staff/password",
            br#"{"password":"another correct horse"}"#,
        ),
        ("DELETE", "/corvette/api/v1/auth/users/staff/sessions", b""),
        (
            "PUT",
            "/corvette/api/v1/auth/roles/staff",
            br#"{"cameras":["back"]}"#,
        ),
    ];
    for (method, path, body) in query_rows {
        let refused = exchange(
            &server.socket,
            &request_line(
                method,
                &format!("{path}?x=1"),
                &["Content-Type: application/json"],
                body,
            ),
        )
        .await;
        assert_eq!(code_of(&refused), 400, "{method} {path} with a query");
        let parsed = json_body(&body_of(&refused));
        assert_eq!(parsed["code"], "bad_request", "{method} {path}");
        assert_eq!(
            parsed["message"],
            format!("method {method} is not GET"),
            "{method} {path} answers byte for byte like login?x=1"
        );
    }
    let plain_rows: [(&str, &str, &[u8], u16); 4] = [
        (
            "PUT",
            "/corvette/api/v1/auth/users/staff",
            br#"{"role":"admin"}"#,
            200,
        ),
        (
            "PUT",
            "/corvette/api/v1/auth/users/staff/password",
            br#"{"password":"another correct horse"}"#,
            200,
        ),
        (
            "DELETE",
            "/corvette/api/v1/auth/users/staff/sessions",
            b"",
            204,
        ),
        (
            "PUT",
            "/corvette/api/v1/auth/roles/staff",
            br#"{"cameras":["back"]}"#,
            200,
        ),
    ];
    let cookie = cookie_header(&admin);
    for (method, path, body, want) in plain_rows {
        let raw = exchange(
            &server.socket,
            &request_line(
                method,
                path,
                &["Content-Type: application/json", &cookie],
                body,
            ),
        )
        .await;
        assert_eq!(
            code_of(&raw),
            want,
            "{method} {path} without a query still works"
        );
    }
}
