//! Starts the three components with the smallest local fakes and proves the stop handle ends all three and releases their sockets.
//! Each crate's richer helpers live inside its own tests directory and are not reusable from another crate, so the fakes here are minimal.

use corvette_media_bridge::config::{CameraSpec, Config};
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use corvette_nvr::{Components, Outcome, run, wait_flag};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::timeout;

const STOP_DEADLINE: Duration = Duration::from_secs(20);
const READY_BUDGET: Duration = Duration::from_secs(15);

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("corvette-nvr-wiring-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), port)
}

fn components(dir: &Path) -> Components {
    fs::write(dir.join("labels.txt"), "0 person\n").unwrap();
    fs::write(
        dir.join("config.toml"),
        format!(
            "worker_socket = \"{w}\"\nlabels = \"{l}\"\ndeadline_ms = 5000\n\n[[cameras]]\nname = \"front\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\n",
            w = dir.join("worker.sock").display(),
            l = dir.join("labels.txt").display(),
        ),
    )
    .unwrap();
    let ffmpeg = executable(dir, "fake-ffmpeg", "#!/bin/sh\nexec sleep 5\n");
    let detect_args: Vec<std::ffi::OsString> = [
        "--config".to_owned(),
        dir.join("config.toml").display().to_string(),
        "--socket".to_owned(),
        dir.join("service.sock").display().to_string(),
        "--ipc-socket".to_owned(),
        dir.join("ipc").join("ipc.sock").display().to_string(),
        "--ffmpeg".to_owned(),
        ffmpeg.display().to_string(),
        "--restream-address".to_owned(),
        "127.0.0.1:8554".to_owned(),
        "--dial-only".to_owned(),
        "--stop-timeout-ms".to_owned(),
        "2000".to_owned(),
    ]
    .iter()
    .map(std::ffi::OsString::from)
    .collect();
    let api = ApiServer::bind(
        &dir.join("api.sock"),
        CONNECTION_TIMEOUT,
        std::sync::Arc::new(ConfigSource::new(
            "127.0.0.1:1".to_owned(),
            DEFAULT_CACHE_TTL,
        )),
        &dir.join("absent.db"),
    )
    .expect("bind the api socket");
    Components {
        api,
        bridge_config: Config {
            rtsp_bind_addr: local(0),
            fmp4_ws_bind_addr: local(0),
            hls_bind_addr: local(0),
            cameras: Vec::<CameraSpec>::new(),
        },
        bridge_hls_store: std::sync::Arc::new(
            corvette_media_bridge::hls::MultiCameraHlsStore::default(),
        ),
        bridge_recording: None,
        bridge_boot_off: Vec::new(),
        bridge_switch_names: std::collections::HashMap::new(),
        review_transitions: None,
        window_stills: std::sync::Arc::new(
            corvette_nvr::api_server::window_still::WindowStills::new(
                Path::new("ffmpeg"),
                Duration::from_secs(5),
                corvette_nvr::api_server::window_still::DECODE_DEADLINE,
                std::collections::HashMap::new(),
                std::sync::Arc::new(|_camera| None),
            ),
        ),
        detect_args,
        detect_env_socket: None,
        detect_env_ipc_socket: None,
        mqtt: None,
        review_store: None,
        public_url: None,
    }
}

async fn wait_file(path: &Path) {
    let end = tokio::time::Instant::now() + READY_BUDGET;
    while !path.exists() {
        assert!(
            tokio::time::Instant::now() < end,
            "timed out waiting for {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn the_stop_handle_ends_all_three_and_releases_their_sockets() {
    let dir = temp_dir("stop");
    let api_socket = dir.join("api.sock");
    let status_socket = dir.join("service.sock");
    let ipc_socket = dir.join("ipc").join("ipc.sock");
    let (trigger, stop_rx) = watch::channel(false);
    let running = tokio::spawn(run(components(&dir), wait_flag(stop_rx)));
    wait_file(&api_socket).await;
    wait_file(&status_socket).await;
    wait_file(&ipc_socket).await;

    trigger.send(true).unwrap();
    let outcome: Outcome = timeout(STOP_DEADLINE, running)
        .await
        .expect("the run ended within the stop deadline")
        .expect("the wiring returned")
        .expect("the components started");
    assert_eq!(outcome.ended_first, None, "nothing ended before the stop");
    assert_eq!(outcome.exit, ExitCode::SUCCESS);
    assert!(!api_socket.exists(), "the drain unlinked the api socket");
    assert!(
        !status_socket.exists(),
        "the drain unlinked the status socket"
    );
    assert!(!ipc_socket.exists(), "the drain unlinked the ipc socket");
    let _ = fs::remove_dir_all(&dir);
}
