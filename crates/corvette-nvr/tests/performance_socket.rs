//! The metrics route over the detection service's own Unix socket, served the way the service socket tests serve.

use corvette_nvr::detect::{Performance, ServiceState, serve_with_timeout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

const PERFORMANCE_PATH: &str = "/corvette/api/v1/performance";
const READ_TIMEOUT: Duration = Duration::from_secs(5);

fn serve_empty_ring(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "corvette-performance-socket-{}-{tag}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create test directory");
    let socket = dir.join("detect.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind service socket");
    let state = Arc::new(ServiceState::new(Vec::new()).with_performance(Performance::new()));
    tokio::spawn(serve_with_timeout(
        listener,
        state,
        READ_TIMEOUT,
        None,
        None,
    ));
    socket
}

async fn request(socket: &Path, request: &str) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read to end");
    response
}

fn split(raw: &[u8]) -> (String, String) {
    let text = String::from_utf8(raw.to_vec()).expect("response is UTF-8");
    let (head, body) = text.split_once("\r\n\r\n").expect("header terminator");
    (head.to_owned(), body.to_owned())
}

#[tokio::test]
async fn the_socket_answers_the_empty_ring() {
    let socket = serve_empty_ring("empty");
    let raw = request(&socket, &format!("GET {PERFORMANCE_PATH} HTTP/1.1\r\n\r\n")).await;
    let (head, body) = split(&raw);
    assert!(head.starts_with("HTTP/1.1 200 OK"));
    assert!(head.contains("Content-Type: application/json"));
    assert!(head.contains("Cache-Control: no-store"));
    let value: serde_json::Value = serde_json::from_str(&body).expect("reply parses");
    assert_eq!(value["now"], serde_json::json!({}));
    assert_eq!(value["series"]["interval_seconds"], 10);
    assert_eq!(value["series"]["worker_load_tenths"], serde_json::json!([]));
}

#[tokio::test]
async fn the_socket_refuses_a_post() {
    let socket = serve_empty_ring("post");
    let raw = request(
        &socket,
        &format!("POST {PERFORMANCE_PATH} HTTP/1.1\r\n\r\n"),
    )
    .await;
    let (head, body) = split(&raw);
    assert!(head.starts_with("HTTP/1.1 405"));
    assert!(head.contains("Allow: GET"));
    assert_eq!(body, "{\"reason\":\"method_not_allowed\"}");
}
