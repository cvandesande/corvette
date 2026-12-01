//! The stop handle ends `serve_until`, and the binary exits zero on SIGTERM.

use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT, SOCKET_PATH_ENV};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const DEADLINE: Duration = Duration::from_secs(8);

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "corvette-api-shutdown-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn absent_db(dir: &Path) -> PathBuf {
    dir.join("absent.db")
}

fn unreachable_config() -> Arc<ConfigSource> {
    Arc::new(ConfigSource::new(
        "127.0.0.1:1".to_owned(),
        DEFAULT_CACHE_TTL,
    ))
}

#[tokio::test]
async fn a_resolved_stop_handle_ends_serving_and_unlinks_the_socket() {
    let dir = unique_dir("handle");
    let socket = dir.join("api.sock");
    let server = ApiServer::bind(
        &socket,
        CONNECTION_TIMEOUT,
        unreachable_config(),
        &absent_db(&dir),
    )
    .expect("bind");
    assert!(socket.exists(), "bind leaves the socket file");
    let stop = Arc::new(Notify::new());
    let awaited = stop.clone();
    let handle = tokio::spawn(server.serve_until(async move {
        awaited.notified().await;
    }));
    stop.notify_one();
    tokio::time::timeout(DEADLINE, handle)
        .await
        .expect("serve_until returned after the handle")
        .expect("the serve task ends cleanly");
    assert!(!socket.exists(), "ending serve unlinks the socket path");
    let reborn = ApiServer::bind(
        &socket,
        CONNECTION_TIMEOUT,
        unreachable_config(),
        &absent_db(&dir),
    );
    assert!(
        reborn.is_ok(),
        "the path is free for a fresh bind after shutdown"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_process_exits_zero_on_sigterm() {
    let dir = unique_dir("sigterm");
    let socket = dir.join("api.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_corvette-api-server"))
        .env(SOCKET_PATH_ENV, &socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the api-server binary starts");
    let mut guard = Running(child);
    let started = Instant::now();
    while !socket.exists() && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(socket.exists(), "the process bound its socket");
    // The kill utility is the signal sender: std has no SIGTERM API.
    let sent = Command::new("kill")
        .args(["-TERM", &guard.0.id().to_string()])
        .status()
        .expect("the kill utility ran");
    assert!(sent.success(), "SIGTERM was delivered");
    let signaled = Instant::now();
    let status = loop {
        if let Some(status) = guard.0.try_wait().expect("child status readable") {
            break status;
        }
        assert!(
            signaled.elapsed() < DEADLINE,
            "the process is still running {DEADLINE:?} after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "the process exited {status} after SIGTERM"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
