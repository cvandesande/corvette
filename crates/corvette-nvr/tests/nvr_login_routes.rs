//! A thin second harness: the merged binary's router shape — camera facts from a
//! camera file through `api_source`, identity from the same store the merged
//! binary opens — driven by the login-route checks that matter there.
//! The full suite runs once against `login_routes.rs`; doubling it there proved
//! timing-fragile under parallel load (server connection timeouts at 5 s).

use corvette_api::CameraList;
use corvette_nvr::api_server::auth::hash;
use corvette_nvr::api_server::auth::identity::{IdentityMode, IdentityState};
use corvette_nvr::api_server::auth::rate_limit::DEFAULT_PROXY_DEPTH;
use corvette_nvr::api_server::auth::store::{Store, User};
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::task::JoinHandle;

include!("support/login.rs");

const TOML: &str = r#"
worker_socket = "/unused/worker.sock"
labels = "/unused/labels.txt"
deadline_ms = 5000

[access]
roles = { admin = [] }

[[cameras]]
name = "back"
enabled = true
width = 640
height = 480
fps = 5

[cameras.source.main]
host = "cam.test"

[[cameras]]
name = "yard"
enabled = false
width = 640
height = 480
fps = 5
"#;

fn camera_file_config() -> std::sync::Arc<ConfigSource> {
    let file = corvette_nvr::detect::Config::from_toml(TOML).expect("camera file parses");
    std::sync::Arc::new(ConfigSource::with_config(
        corvette_nvr::api_source::from_camera_file(&file),
        "127.0.0.1:1".to_owned(),
    ))
}

struct MergedRouter {
    socket: PathBuf,
    dir: PathBuf,
    handle: JoinHandle<()>,
}

impl MergedRouter {
    async fn start() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("corvette-nvr-router-{id}"));
        let _ = std::fs::remove_dir_all(&dir);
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
        let server = ApiServer::bind(
            &dir.join("api.sock"),
            CONNECTION_TIMEOUT,
            camera_file_config(),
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

async fn get(socket: &Path, path: &str, token: &str) -> Vec<u8> {
    let request = format!("GET {path} HTTP/1.0\r\nCookie: corvette_session={token}\r\n\r\n");
    exchange(socket, request.as_bytes()).await
}

#[tokio::test]
async fn login_from_the_camera_file_router_issues_working_session() {
    let server = MergedRouter::start().await;
    let ok = login(&server.socket, "admin", PASSWORD).await;
    let (status, headers, body) = http_parts(&ok);
    assert_eq!(status, "HTTP/1.0 200 OK");
    let who: serde_json::Value = serde_json::from_slice(&body).expect("whoami json");
    assert_eq!(who["user"], "admin");
    assert_eq!(who["role"], "admin");
    let token = cookie_token(&headers);
    let session = get(&server.socket, "/corvette/api/v1/auth/session", &token).await;
    let (status, _, body) = http_parts(&session);
    assert_eq!(status, "HTTP/1.0 200 OK");
    let who: serde_json::Value = serde_json::from_slice(&body).expect("session json");
    assert_eq!(who["user"], "admin");
    let cameras = get(&server.socket, "/corvette/api/v1/cameras", &token).await;
    let (status, _, body) = http_parts(&cameras);
    assert_eq!(status, "HTTP/1.0 200 OK");
    let list: CameraList = serde_json::from_slice(&body).expect("camera list body");
    let entries: Vec<(String, bool)> = list
        .cameras
        .iter()
        .map(|entry| (entry.name.clone(), entry.enabled))
        .collect();
    assert_eq!(
        entries,
        vec![("back".to_owned(), true), ("yard".to_owned(), false)],
        "names and boot values come from the camera file"
    );
    server.finish();
}

#[tokio::test]
async fn login_generic_failure_on_the_camera_file_router() {
    let server = MergedRouter::start().await;
    let unknown = login(&server.socket, "nobody", PASSWORD).await;
    let wrong = login(&server.socket, "admin", "a wrong password").await;
    assert_eq!(unknown, wrong, "must be byte-identical");
    let (status, headers, _) = http_parts(&wrong);
    assert_eq!(status, "HTTP/1.0 401 Unauthorized");
    assert!(
        !headers.contains_key("set-cookie"),
        "failure must not set a cookie"
    );
    server.finish();
}

#[tokio::test]
async fn logout_clears_the_camera_file_router_cookie() {
    let server = MergedRouter::start().await;
    let ok = login(&server.socket, "admin", PASSWORD).await;
    let token = cookie_token(&http_parts(&ok).1);
    let request = format!(
        "POST /corvette/api/v1/auth/logout HTTP/1.0\r\nContent-Type: application/json\r\nCookie: corvette_session={token}\r\nContent-Length: 0\r\n\r\n"
    );
    let out = exchange(&server.socket, request.as_bytes()).await;
    let (status, headers, body) = http_parts(&out);
    assert_eq!(status, "HTTP/1.0 204 No Content");
    assert!(body.is_empty());
    assert_eq!(
        headers.get("set-cookie").expect("Set-Cookie"),
        "corvette_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"
    );
    server.finish();
}
