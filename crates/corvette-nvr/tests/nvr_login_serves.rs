//! The merged binary owns the API socket with login wired: cookie login works
//! and /cameras comes from the camera TOML.

use corvette_nvr::api_server::auth::hash;
use corvette_nvr::api_server::auth::store::{Store, User};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

include!("support/login.rs");

struct ProcessGuard(Option<Child>);

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("corvette-nvr-login-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_files(dir: &Path) {
    fs::write(dir.join("labels.txt"), "0 person\n").unwrap();
    fs::write(
        dir.join("config.toml"),
        format!(
            "worker_socket = \"{w}\"\nlabels = \"{l}\"\ndeadline_ms = 5000\n\n[media]\nrtsp_bind = \"127.0.0.1:0\"\nfmp4_ws_bind = \"127.0.0.1:0\"\nhls_bind = \"127.0.0.1:0\"\n\n[access]\nroles = {{ admin = [] }}\n\n[[cameras]]\nname = \"front\"\nenabled = true\nwidth = 640\nheight = 480\nfps = 5\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n\n[[cameras]]\nname = \"yard\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\n",
            w = dir.join("worker.sock").display(),
            l = dir.join("labels.txt").display(),
        ),
    )
    .unwrap();
    let ffmpeg = dir.join("fake-ffmpeg");
    fs::write(&ffmpeg, "#!/bin/sh\nexec sleep 5\n").unwrap();
    fs::set_permissions(&ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();
}

async fn seed_auth(dir: &Path) {
    let auth = dir.join("auth");
    fs::create_dir_all(&auth).expect("auth dir");
    Store::open(&auth)
        .expect("store opens")
        .create(&User {
            name: "admin".to_owned(),
            password: hash::mint(PASSWORD).await.expect("mint"),
            role: "admin".to_owned(),
            session_generation: 0,
        })
        .expect("seed admin");
}

async fn wait_for_socket(socket: &Path, child: &mut Child) {
    for _ in 0..600 {
        if UnixStream::connect(socket).await.is_ok() {
            return;
        }
        assert!(
            child.try_wait().expect("status readable").is_none(),
            "the nvr exited before binding {}",
            socket.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the nvr never bound its API socket");
}

#[tokio::test]
async fn merged_binary_serves_login_and_cameras_from_the_toml() {
    let dir = temp_dir("serves");
    write_files(&dir);
    seed_auth(&dir).await;
    let _stub = ProcessGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_stub-worker"))
            .arg(dir.join("worker.sock"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the stub worker starts"),
    ));
    let child = Command::new(env!("CARGO_BIN_EXE_corvette-nvr"))
        .env("CORVETTE_API_SOCKET", dir.join("api.sock"))
        .env("CORVETTE_AUTH_IDENTITY", "cookie")
        .env("CORVETTE_AUTH_DIR", dir.join("auth"))
        .env("CORVETTE_API_DB_PATH", dir.join("absent.db"))
        .env_remove(corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR)
        .env_remove("CORVETTE_DETECTION_SOCKET")
        .env_remove("CORVETTE_IPC_SOCKET")
        .args([
            "--config",
            &dir.join("config.toml").display().to_string(),
            "--socket",
            &dir.join("service.sock").display().to_string(),
            "--ipc-socket",
            &dir.join("ipc").join("ipc.sock").display().to_string(),
            "--ffmpeg",
            &dir.join("fake-ffmpeg").display().to_string(),
            "--restream-address",
            "127.0.0.1:8554",
            "--stop-timeout-ms",
            "2000",
            "--dial-only",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the nvr starts");
    let mut nvr = ProcessGuard(Some(child));
    let api = dir.join("api.sock");
    wait_for_socket(&api, nvr.0.as_mut().expect("child held")).await;

    let ok = login(&api, "admin", PASSWORD).await;
    let (status, headers, _) = http_parts(&ok);
    assert!(status.contains("200 OK"), "login: {status}");
    let token = cookie_token(&headers);

    let cameras = exchange(
        &api,
        format!(
            "GET /corvette/api/v1/cameras HTTP/1.0\r\nCookie: corvette_session={token}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await;
    let (status, _, body) = http_parts(&cameras);
    assert!(status.contains("200 OK"), "cameras: {status}");
    let list: corvette_api::CameraList = serde_json::from_slice(&body).expect("camera list body");
    let entries: Vec<(String, bool)> = list
        .cameras
        .iter()
        .map(|entry| (entry.name.clone(), entry.enabled))
        .collect();
    assert_eq!(
        entries,
        vec![("front".to_owned(), true), ("yard".to_owned(), false)],
        "camera names and boot values come from the TOML"
    );
    let session = exchange(
        &api,
        format!(
            "GET /corvette/api/v1/auth/session HTTP/1.0\r\nCookie: corvette_session={token}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await;
    assert!(String::from_utf8_lossy(&session).contains("\"admin\""));
    drop(nvr);
    fs::remove_dir_all(&dir).expect("cleanup");
}
