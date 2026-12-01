//! The static camera source must answer what the fetched source answers for one fixture.

use corvette_api::{CameraEntry, CameraList, FrigateConfig};
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::task::JoinHandle;

const CACHE_TTL: Duration = Duration::from_secs(10);
const DEAD_ADDR: &str = "127.0.0.1:1";

struct Row {
    name: &'static str,
    display: Option<&'static str>,
    order: i32,
    width: u32,
    height: u32,
    enabled: bool,
}

const ROWS: [Row; 3] = [
    Row {
        name: "front",
        display: Some("Front door"),
        order: 0,
        width: 704,
        height: 576,
        enabled: true,
    },
    Row {
        name: "back",
        display: None,
        order: 0,
        width: 1280,
        height: 720,
        enabled: true,
    },
    Row {
        name: "living",
        display: Some("Living room"),
        order: 5,
        width: 640,
        height: 480,
        enabled: false,
    },
];

const ROLES: [(&str, &[&str]); 3] = [
    ("admin", &[]),
    ("viewer", &["front", "living"]),
    ("only_back", &["back"]),
];

fn entries() -> Vec<CameraEntry> {
    ROWS.iter()
        .map(|row| CameraEntry {
            name: row.name.to_owned(),
            display_name: row.display.unwrap_or(row.name).to_owned(),
            order: row.order,
            detect_width: row.width,
            detect_height: row.height,
            enabled: row.enabled,
        })
        .collect()
}

fn role_map() -> std::collections::BTreeMap<String, Vec<String>> {
    ROLES
        .iter()
        .map(|(role, names)| {
            (
                role.to_string(),
                names.iter().map(ToString::to_string).collect(),
            )
        })
        .collect()
}

fn static_config() -> FrigateConfig {
    FrigateConfig::from_camera_entries(entries(), role_map())
}

fn frigate_json() -> String {
    let roles = ROLES
        .iter()
        .map(|(role, names)| (role.to_string(), json!(names)))
        .collect::<serde_json::Map<_, _>>();
    json!({
        "auth": { "roles": roles },
        "cameras": ROWS.iter().map(|row| {
            (
                row.name.to_string(),
                json!({
                    "enabled": row.enabled,
                    "friendly_name": row.display,
                    "ui": { "order": row.order },
                    "detect": { "width": row.width, "height": row.height },
                }),
            )
        }).collect::<serde_json::Map<_, _>>()
    })
    .to_string()
}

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
    std::env::temp_dir().join(format!(
        "corvette-cameras-static-{}-{}",
        std::process::id(),
        id
    ))
}

fn start_api(config: ConfigSource) -> TestServer {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let socket = dir.join("api.sock");
    let server = ApiServer::bind(
        &socket,
        CONNECTION_TIMEOUT,
        std::sync::Arc::new(config),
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

async fn start_config_server(body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    tokio::spawn(async move {
        let response = format!(
            "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let response = response.clone();
            tokio::spawn(async move {
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

/// A fake detection service answering the camera status with `answer`.
fn start_detection(answer: String) -> PathBuf {
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let socket = dir.join("detection.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind detection");
    tokio::spawn(async move {
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
            answer.len()
        );
        while let Ok((mut stream, _peer)) = listener.accept().await {
            let response = response.clone();
            tokio::spawn(async move {
                let mut request = [0_u8; 512];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    socket
}

fn get(path: &str, role: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.0\r\nRemote-User: alice\r\nRemote-Role: {role}\r\n\r\n").into_bytes()
}

async fn exchange(socket: &Path, request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read");
    response
}

async fn camera_list(socket: &Path, role: &str) -> Vec<u8> {
    let raw = exchange(socket, &get("/corvette/api/v1/cameras", role)).await;
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("head/body separator");
    assert!(
        raw[..end].starts_with(b"HTTP/1.0 200 OK"),
        "status: {raw:?}"
    );
    raw[end + 4..].to_vec()
}

#[tokio::test]
async fn the_static_source_answers_the_fetched_source_bytes_for_every_role() {
    let addr = start_config_server(frigate_json()).await;
    let fetched = start_api(ConfigSource::new(addr, CACHE_TTL));
    let quiet = start_api(ConfigSource::with_config(
        static_config(),
        DEAD_ADDR.to_owned(),
    ));

    for role in ["admin", "viewer", "only_back", "auditor"] {
        let from_fetch = camera_list(&fetched.socket, role).await;
        let from_file = camera_list(&quiet.socket, role).await;
        assert_eq!(from_file, from_fetch, "role {role:?} differs");
    }
    fetched.finish();
    quiet.finish();
}

#[tokio::test]
async fn the_static_list_orders_and_labels_like_the_file() {
    let quiet = start_api(ConfigSource::with_config(
        static_config(),
        DEAD_ADDR.to_owned(),
    ));

    let list: CameraList =
        serde_json::from_slice(&camera_list(&quiet.socket, "admin").await).expect("camera list");
    assert_eq!(
        list.cameras
            .iter()
            .map(|entry| (
                entry.name.as_str(),
                entry.display_name.as_str(),
                entry.enabled
            ))
            .collect::<Vec<_>>(),
        [
            ("back", "back", true),
            ("front", "Front door", true),
            ("living", "Living room", false),
        ]
    );

    let viewer: CameraList =
        serde_json::from_slice(&camera_list(&quiet.socket, "viewer").await).expect("camera list");
    assert_eq!(
        viewer
            .cameras
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
        ["front", "living"]
    );
    let auditor = camera_list(&quiet.socket, "auditor").await;
    assert_eq!(auditor, br#"{"cameras":[]}"#);
    quiet.finish();
}

#[tokio::test]
async fn the_runtime_enabled_overlay_still_applies_to_the_static_list() {
    let detection = start_detection(
        r#"{"cameras":[{"camera":"front","state":"live"},{"camera":"back","state":"off"}]}"#
            .to_owned(),
    );
    let dir = unique_dir();
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let socket = dir.join("api.sock");
    let server = ApiServer::bind(
        &socket,
        CONNECTION_TIMEOUT,
        std::sync::Arc::new(ConfigSource::with_config(
            static_config(),
            DEAD_ADDR.to_owned(),
        )),
        &dir.join("absent.db"),
    )
    .expect("bind")
    .with_detection_socket(detection.clone());
    let api_socket = server.socket_path().to_path_buf();
    let handle: JoinHandle<()> = tokio::spawn(server.serve_until(std::future::pending::<()>()));

    let list: CameraList =
        serde_json::from_slice(&camera_list(&api_socket, "admin").await).expect("camera list");
    assert_eq!(
        list.cameras
            .iter()
            .map(|entry| (entry.name.as_str(), entry.enabled))
            .collect::<Vec<_>>(),
        [("back", false), ("front", true), ("living", false)],
        "status flags apply over the file's boot values"
    );
    handle.abort();
    let _ = std::fs::remove_file(detection);
    let _ = std::fs::remove_dir_all(dir);
}
