//! The relayed state-changing writes answered over a real Unix socket: a
//! cookie-mode request whose `Content-Type` is not `application/json` answers 415
//! before the detection service is contacted, and a `headers`-mode request is
//! forwarded exactly as before.

use corvette_nvr::api_server::ApiServer;
use corvette_nvr::api_server::auth::hash;
use corvette_nvr::api_server::auth::identity::{IdentityMode, IdentityState};
use corvette_nvr::api_server::auth::store::{Store, User};
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;

const PASSWORD: &str = "correct horse battery staple";
const LOGIN: &str = "/corvette/api/v1/auth/login";
const FRONT: &str = "/corvette/api/v1/cameras/front/enabled";
const CONFIG: &str = "/corvette/api/v1/detection/config";
const IF_MATCH: &str = "If-Match: \"sha256:aa\"";
const ENABLED_BODY: &str = r#"{"enabled":false}"#;
const CONFIG_BODY: &str = r#"{"detect":{"enabled":true}}"#;
const UPSTREAM_BODY: &str = r#"{"camera":"front","enabled":false}"#;

struct Backend {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<String>>>,
    connections: Arc<AtomicUsize>,
    handle: JoinHandle<()>,
}

impl Backend {
    fn start(dir: &Path) -> Self {
        let socket = dir.join("detection.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind fake detection service");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let (requests_loop, connections_loop) = (Arc::clone(&requests), Arc::clone(&connections));
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _peer)) = listener.accept().await {
                connections_loop.fetch_add(1, Ordering::SeqCst);
                let mut buffer = Vec::new();
                let mut chunk = [0_u8; 1024];
                while !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&buffer).into_owned();
                requests_loop.lock().expect("requests").push(head);
                let body = UPSTREAM_BODY.as_bytes();
                let _ = stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
                let _ = stream.write_all(body).await;
            }
        });
        Self {
            socket,
            requests,
            connections,
            handle,
        }
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<String> {
        self.requests.lock().expect("requests").clone()
    }
}

struct Env {
    socket: PathBuf,
    dir: PathBuf,
    server: JoinHandle<()>,
    backend: Backend,
}

impl Env {
    async fn build(tag: &str, mode: Option<IdentityMode>) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "corvette-relay-content-{}-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create test directory");
        let backend = Backend::start(&dir);
        let mut server = ApiServer::bind(
            &dir.join("api.sock"),
            Duration::from_mins(1),
            std::sync::Arc::new(ConfigSource::new(
                "127.0.0.1:1".to_owned(),
                DEFAULT_CACHE_TTL,
            )),
            &dir.join("absent.db"),
        )
        .expect("bind")
        .with_detection_socket(backend.socket.clone());
        if let Some(mode) = mode {
            let store_dir = dir.join("auth");
            std::fs::create_dir_all(&store_dir).expect("auth dir");
            let store = Store::open(&store_dir).expect("store opens");
            store
                .create(&User {
                    name: "admin".to_owned(),
                    password: hash::mint(PASSWORD).await.expect("mint"),
                    role: "admin".to_owned(),
                    session_generation: 0,
                })
                .expect("seed admin");
            server = server.with_identity(
                IdentityState::open(mode, Some(&store_dir)).expect("identity opens"),
            );
        }
        let socket = server.socket_path().to_path_buf();
        let server_handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            server: server_handle,
            backend,
        }
    }

    fn finish(self) {
        self.server.abort();
        self.backend.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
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

fn request_bytes(method: &str, path: &str, headers: &[String], body: Option<&str>) -> Vec<u8> {
    let mut head = format!("{method} {path} HTTP/1.1\r\n");
    for header in headers {
        let _ = write!(head, "{header}\r\n");
    }
    match body {
        Some(body) => {
            let _ = write!(head, "Content-Length: {}\r\n\r\n{body}", body.len());
        }
        None => head.push_str("\r\n"),
    }
    head.into_bytes()
}

fn http_parts(raw: &[u8]) -> (u16, HashMap<String, String>, Vec<u8>) {
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response has no header/body separator");
    let head = &raw[..separator];
    let mut lines = std::str::from_utf8(head)
        .expect("response head is ASCII")
        .split("\r\n");
    let status = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("status code");
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    (status, headers, raw[separator + 4..].to_vec())
}

async fn login(env: &Env) -> String {
    let body = format!(r#"{{"username":"admin","password":"{PASSWORD}"}}"#);
    let raw = exchange(
        &env.socket,
        &request_bytes(
            "POST",
            LOGIN,
            &["Content-Type: application/json".to_owned()],
            Some(&body),
        ),
    )
    .await;
    let (_code, headers, _body) = http_parts(&raw);
    let cookie = headers
        .get("set-cookie")
        .expect("login sets a cookie")
        .clone();
    let token = cookie
        .split(';')
        .next()
        .expect("cookie attribute list")
        .split_once('=')
        .expect("cookie name=value")
        .1
        .to_owned();
    format!("Cookie: corvette_session={token}")
}

fn denial_code(body: &[u8]) -> String {
    let value: serde_json::Value = serde_json::from_slice(body).expect("denial body is JSON");
    value
        .get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

const BAD_TYPES: [(&str, Option<&str>); 4] = [
    ("text/plain", Some("text/plain")),
    (
        "application/x-www-form-urlencoded",
        Some("application/x-www-form-urlencoded"),
    ),
    (
        "multipart/form-data",
        Some("multipart/form-data; boundary=x"),
    ),
    ("no Content-Type", None),
];

fn write_rows() -> Vec<(&'static str, &'static str, &'static str, Vec<String>)> {
    vec![
        ("POST", FRONT, ENABLED_BODY, Vec::new()),
        ("PUT", CONFIG, CONFIG_BODY, vec![IF_MATCH.to_owned()]),
    ]
}

fn bad_headers(content_type: Option<&str>, cookie: &str) -> Vec<String> {
    let mut headers = vec![cookie.to_owned()];
    if let Some(value) = content_type {
        headers.push(format!("Content-Type: {value}"));
    }
    headers
}

#[tokio::test]
async fn cookie_mode_refuses_every_non_json_write_before_the_detection_service() {
    let env = Env::build("refuse", Some(IdentityMode::Cookie)).await;
    let cookie = login(&env).await;
    for (method, path, body, extras) in write_rows() {
        for (label, content_type) in BAD_TYPES {
            let mut headers = bad_headers(content_type, &cookie);
            headers.extend(extras.iter().cloned());
            let raw = exchange(
                &env.socket,
                &request_bytes(method, path, &headers, Some(body)),
            )
            .await;
            let (status, _headers, denial) = http_parts(&raw);
            assert_eq!(status, 415, "{method} {path} with {label} must be 415");
            assert_eq!(
                denial_code(&denial),
                "unsupported_media_type",
                "{method} {path} with {label}"
            );
            assert_eq!(
                env.backend.connections(),
                0,
                "the detection service must not be contacted after {label}"
            );
            assert!(env.backend.seen().is_empty(), "no request reached the stub");
        }
    }
    env.finish();
}

#[tokio::test]
async fn cookie_mode_forwards_json_writes_to_both_relayed_routes() {
    let env = Env::build("json", Some(IdentityMode::Cookie)).await;
    let cookie = login(&env).await;
    let raw = exchange(
        &env.socket,
        &request_bytes(
            "POST",
            FRONT,
            &[cookie.clone(), "Content-Type: application/json".to_owned()],
            Some(ENABLED_BODY),
        ),
    )
    .await;
    let (status, _headers, body) = http_parts(&raw);
    assert_eq!(status, 200);
    assert_eq!(body, UPSTREAM_BODY.as_bytes());
    let raw = exchange(
        &env.socket,
        &request_bytes(
            "PUT",
            CONFIG,
            &[
                cookie,
                "Content-Type: application/json".to_owned(),
                IF_MATCH.to_owned(),
            ],
            Some(CONFIG_BODY),
        ),
    )
    .await;
    let (status, _headers, body) = http_parts(&raw);
    assert_eq!(status, 200);
    assert_eq!(body, UPSTREAM_BODY.as_bytes());
    assert_eq!(env.backend.connections(), 2, "both writes reached the stub");
    let seen = env.backend.seen();
    assert!(
        seen.iter()
            .any(|head| head.starts_with("POST /corvette/api/v1/cameras/front/enabled")),
        "the toggle is forwarded: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|head| head.starts_with("PUT /corvette/api/v1/detection/config")),
        "the configuration apply is forwarded: {seen:?}"
    );
    env.finish();
}

#[tokio::test]
async fn cookie_mode_forwards_json_with_a_charset_parameter() {
    let env = Env::build("charset", Some(IdentityMode::Cookie)).await;
    let cookie = login(&env).await;
    let raw = exchange(
        &env.socket,
        &request_bytes(
            "POST",
            FRONT,
            &[
                cookie,
                "Content-Type: application/json; charset=utf-8".to_owned(),
            ],
            Some(ENABLED_BODY),
        ),
    )
    .await;
    let (status, _headers, body) = http_parts(&raw);
    assert_eq!(status, 200);
    assert_eq!(body, UPSTREAM_BODY.as_bytes());
    assert_eq!(env.backend.connections(), 1);
    env.finish();
}

#[tokio::test]
async fn headers_plus_cookie_mode_refuses_a_non_json_write() {
    let env = Env::build("hc", Some(IdentityMode::HeadersCookie)).await;
    let cookie = login(&env).await;
    let raw = exchange(
        &env.socket,
        &request_bytes(
            "POST",
            FRONT,
            &[cookie, "Content-Type: text/plain".to_owned()],
            Some(ENABLED_BODY),
        ),
    )
    .await;
    let (status, _headers, denial) = http_parts(&raw);
    assert_eq!(status, 415);
    assert_eq!(denial_code(&denial), "unsupported_media_type");
    assert_eq!(env.backend.connections(), 0);
    env.finish();
}

#[tokio::test]
async fn headers_mode_forwards_writes_whatever_the_content_type() {
    let env = Env::build("headers", None).await;
    for content_type in [
        Some("Content-Type: text/plain"),
        Some("Content-Type: application/x-www-form-urlencoded"),
        None,
    ] {
        let mut headers = vec![
            "Remote-User: door-front".to_owned(),
            "Remote-Role: admin".to_owned(),
        ];
        if let Some(header) = content_type {
            headers.push(header.to_owned());
        }
        let raw = exchange(
            &env.socket,
            &request_bytes("POST", FRONT, &headers, Some(ENABLED_BODY)),
        )
        .await;
        let (status, _headers, body) = http_parts(&raw);
        assert_eq!(status, 200, "headers mode forwards without a JSON type");
        assert_eq!(body, UPSTREAM_BODY.as_bytes());
    }
    assert_eq!(env.backend.connections(), 3);
    env.finish();
}
