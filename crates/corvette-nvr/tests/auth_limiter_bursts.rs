//! Bursts of simultaneous submissions against the limiter, asserted at the route level.
//! This is its own test binary: its concurrent hashing does not share a process hash
//! queue with the route suites, where a burst would push connections past their timeout.

use corvette_api::{CameraEntry, FrigateConfig};
use corvette_nvr::api_server::auth::identity::{IdentityMode, IdentityState};
use corvette_nvr::api_server::auth::rate_limit::DEFAULT_PROXY_DEPTH;
use corvette_nvr::api_server::auth::store::{Store, User};
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

const PASSWORD: &str = "correct horse battery staple";
// Minted once for PASSWORD at a cheap stored cost; verify honours the stored parameters, so burst
// logins keep the real Argon2id path without every wrong attempt queueing a full-cost hash.
const SEEDED_HASH: &str = "$argon2id$v=19$m=8,t=1,p=1$bGltaXRlci1idXJzdC1zZWVk$TuCMf3CnvF6eMbRdlc+samp807YxfyFsebvjQynopbI";

fn unique_dir() -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("corvette-burst-test-{}-{}", std::process::id(), id))
}

fn test_config() -> std::sync::Arc<ConfigSource> {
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

struct Server {
    socket: PathBuf,
    dir: PathBuf,
    handle: JoinHandle<()>,
}

impl Server {
    fn with_admin() -> Self {
        let server = Self::start_empty();
        let store = Store::open(&server.dir.join("auth")).expect("store opens");
        store
            .create(&User {
                name: "admin".to_owned(),
                password: SEEDED_HASH.to_owned(),
                role: "admin".to_owned(),
                session_generation: 0,
            })
            .expect("seed admin");
        server
    }

    fn start_empty() -> Self {
        let dir = unique_dir();
        let store_dir = dir.join("auth");
        std::fs::create_dir_all(&store_dir).expect("temp dir");
        let server = ApiServer::bind(
            &dir.join("api.sock"),
            CONNECTION_TIMEOUT,
            test_config(),
            &dir.join("absent.db"),
        )
        .expect("bind")
        .with_identity(
            IdentityState::open(IdentityMode::Cookie, Some(&store_dir)).expect("identity opens"),
        )
        .with_proxy_depth(DEFAULT_PROXY_DEPTH);
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            handle,
        }
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_wrong_logins_counts_at_admission_and_refuses_the_rest() {
    let server = Server::with_admin();
    let mut attempts = Vec::new();
    for _ in 0..12 {
        let socket = server.socket.clone();
        attempts.push(tokio::spawn(async move {
            login(
                &socket,
                "admin",
                "a wrong password",
                &["X-Forwarded-For: 9.0.0.1"],
            )
            .await
        }));
    }
    let mut unauthorized = 0;
    let mut refused = 0;
    let mut other = Vec::new();
    for attempt in attempts {
        let response = attempt.await.expect("attempt task");
        let (status, headers, _) = http_parts(&response);
        match status.as_str() {
            "HTTP/1.0 401 Unauthorized" => unauthorized += 1,
            "HTTP/1.0 429 Too Many Requests" => {
                refused += 1;
                assert!(
                    headers.contains_key("retry-after"),
                    "429 carries Retry-After"
                );
            }
            other_status => other.push(other_status.to_owned()),
        }
    }
    assert!(other.is_empty(), "no other answers: {other:?}");
    assert_eq!(
        unauthorized, 5,
        "five concurrent failures each consume a slot"
    );
    assert_eq!(
        refused, 7,
        "the sixth and later concurrent attempts are refused before hashing"
    );
    server.finish();
}

#[tokio::test]
async fn a_successful_login_gives_its_budget_back() {
    let server = Server::with_admin();
    let client = ["X-Forwarded-For: 9.0.0.1"];
    let ok = login(&server.socket, "admin", PASSWORD, &client).await;
    assert_eq!(http_parts(&ok).0, "HTTP/1.0 200 OK");
    for _ in 0..5 {
        let attempt = login(&server.socket, "admin", "a wrong password", &client).await;
        assert_eq!(http_parts(&attempt).0, "HTTP/1.0 401 Unauthorized");
    }
    let sixth = login(&server.socket, "admin", "a wrong password", &client).await;
    assert_eq!(http_parts(&sixth).0, "HTTP/1.0 429 Too Many Requests");
    server.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_setup_submissions_counts_at_admission_and_refuses_the_rest() {
    let server = Server::start_empty();
    let mut attempts = Vec::new();
    for _ in 0..12 {
        let socket = server.socket.clone();
        attempts.push(tokio::spawn(async move {
            post_json(
                &socket,
                "/corvette/api/v1/auth/setup",
                &login_body("admin", PASSWORD),
                &["X-Forwarded-For: 9.0.0.1"],
            )
            .await
        }));
    }
    let mut created = 0;
    let mut superseded = 0;
    let mut refused = 0;
    let mut other = Vec::new();
    for attempt in attempts {
        let response = attempt.await.expect("attempt task");
        match http_parts(&response).0.as_str() {
            "HTTP/1.0 201 Created" => created += 1,
            "HTTP/1.0 410 Gone" => superseded += 1,
            "HTTP/1.0 429 Too Many Requests" => refused += 1,
            other_status => other.push(other_status.to_owned()),
        }
    }
    assert!(other.is_empty(), "no other answers: {other:?}");
    assert_eq!(created, 1, "one first-run account wins the store");
    assert_eq!(
        superseded, 4,
        "the other admitted attempts see the account exists"
    );
    assert_eq!(
        refused, 7,
        "the sixth and later concurrent attempts are refused"
    );
    server.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_burst_of_wrong_current_passwords_counts_at_admission_and_refuses_the_rest() {
    let server = Server::with_admin();
    let client = ["X-Forwarded-For: 9.0.0.1"];
    let entry = login(&server.socket, "admin", PASSWORD, &client).await;
    let cookie = cookie_header(&cookie_token_value(&set_cookie(&entry)));
    let wrong = br#"{"current_password":"a wrong current one","password":"a longer replacement"}"#;
    let mut attempts = Vec::new();
    for _ in 0..12 {
        let socket = server.socket.clone();
        let cookie = cookie.clone();
        attempts.push(tokio::spawn(async move {
            put_own_password(&socket, wrong, &cookie, &client).await
        }));
    }
    let mut forbidden = 0;
    let mut refused = 0;
    let mut other = Vec::new();
    for attempt in attempts {
        let response = attempt.await.expect("attempt task");
        match http_parts(&response).0.as_str() {
            "HTTP/1.0 403 Forbidden" => forbidden += 1,
            "HTTP/1.0 429 Too Many Requests" => refused += 1,
            other_status => other.push(other_status.to_owned()),
        }
    }
    assert!(other.is_empty(), "no other answers: {other:?}");
    assert_eq!(
        forbidden, 5,
        "five concurrent wrong ones each consume a slot"
    );
    assert_eq!(
        refused, 7,
        "the sixth and later concurrent attempts are refused before hashing"
    );
    server.finish();
}
