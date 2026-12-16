//! The MQTT service in the live process against the fake broker: birth and discovery, a set topic reaching the toggle, the `[mqtt.tls]` refusal, and an unreachable broker.
//! Every child is held by a Drop guard that kills and waits, so nothing outlives the test.

use corvette_nvr::mqtt::fake_broker::FakeBroker;
use corvette_nvr::mqtt::fake_broker::Record;
use corvette_nvr::mqtt::packet::QoS;
use corvette_nvr::mqtt::service::{CameraControl, ControlError};
use rustix::process::{Pid, Signal, kill_process};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_corvette-nvr");
const READY_BUDGET: Duration = Duration::from_secs(10);
const CONNECT_BUDGET: Duration = Duration::from_secs(6);
const GRACE: Duration = Duration::from_millis(500);
const PREFIX: &str = "cvtest";
const ON: &[u8] = b"ON";
const OFF: &[u8] = b"OFF";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("corvette-nvr-mqtt-{tag}-{}", std::process::id()));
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

fn mqtt_tail(host: &str, port: u16) -> String {
    format!(
        "\n[mqtt]\nenabled = true\nhost = \"{host}\"\nport = {port}\nprefix = \"{PREFIX}\"\ncommands = true\n"
    )
}

fn write_mqtt_config(dir: &Path, mqtt_tail: &str) {
    fs::write(dir.join("labels.txt"), "0 person\n").unwrap();
    fs::write(
        dir.join("config.toml"),
        format!(
            "worker_socket = \"{w}\"\nlabels = \"{l}\"\ndeadline_ms = 5000\n\n[media]\nrtsp_bind = \"127.0.0.1:0\"\nfmp4_ws_bind = \"127.0.0.1:0\"\nhls_bind = \"127.0.0.1:0\"\n\n[[cameras]]\nname = \"front\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\n{mqtt_tail}",
            w = dir.join("worker.sock").display(),
            l = dir.join("labels.txt").display(),
        ),
    )
    .unwrap();
}

struct ProcessGuard {
    child: Option<Child>,
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

fn base_args(dir: &Path) -> Vec<String> {
    let ffmpeg = executable(dir, "fake-ffmpeg", "#!/bin/sh\nexec sleep 5\n");
    vec![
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
        "--stop-timeout-ms".to_owned(),
        "2000".to_owned(),
        "--dial-only".to_owned(),
    ]
}

struct Harness {
    dir: PathBuf,
    child: ProcessGuard,
    _stub: ProcessGuard,
}

impl Harness {
    fn start(tag: &str, mqtt_tail: &str) -> Self {
        let dir = temp_dir(tag);
        write_mqtt_config(&dir, mqtt_tail);
        let stub = ProcessGuard {
            child: Some(
                Command::new(env!("CARGO_BIN_EXE_stub-worker"))
                    .arg(dir.join("worker.sock"))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("the stub worker starts"),
            ),
        };
        let child = ProcessGuard {
            child: Some(
                Command::new(BIN)
                    .env(
                        corvette_nvr::api_server::SOCKET_PATH_ENV,
                        dir.join("api.sock"),
                    )
                    .env_remove(corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR)
                    .env_remove("CORVETTE_DETECTION_SOCKET")
                    .env_remove("CORVETTE_IPC_SOCKET")
                    .env(
                        corvette_nvr::api_server::recordings::INDEX_PATH_ENV,
                        dir.join("index.sqlite"),
                    )
                    .args(base_args(&dir))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("the nvr starts"),
            ),
        };
        let mut harness = Self {
            dir,
            child,
            _stub: stub,
        };
        harness.wait_file(&harness.dir.join("api.sock"));
        harness
    }

    fn wait_file(&mut self, path: &Path) {
        let end = Instant::now() + READY_BUDGET;
        let child = self.child.child.as_mut().expect("the child is held");
        while !path.exists() {
            assert!(
                Instant::now() < end,
                "timed out waiting for {}",
                path.display()
            );
            assert!(
                child.try_wait().expect("status readable").is_none(),
                "the nvr exited while waiting for {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn is_running(&mut self) -> bool {
        self.child
            .child
            .as_mut()
            .expect("the child is held")
            .try_wait()
            .expect("status readable")
            .is_none()
    }

    fn send_stop(&self) {
        let child = self.child.child.as_ref().expect("the child is held");
        let pid =
            Pid::from_raw(child.id().cast_signed()).expect("a spawned child has a nonzero pid");
        kill_process(pid, Signal::TERM).expect("sending the stop signal");
    }

    fn wait_exit(&mut self, budget: Duration) -> ExitStatus {
        let started = Instant::now();
        let child = self.child.child.as_mut().expect("the child is held");
        loop {
            if let Some(status) = child.try_wait().expect("status readable") {
                return status;
            }
            assert!(started.elapsed() < budget, "the nvr is still running");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn api_get(&self) -> String {
        let mut stream = UnixStream::connect(self.dir.join("api.sock")).expect("the api accepts");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream
            .write_all(b"GET / HTTP/1.0\r\nHost: test\r\nConnection: close\r\n\r\n")
            .expect("the request goes out");
        let mut text = String::new();
        stream.read_to_string(&mut text).expect("the reply reads");
        text
    }
}

fn broker_host_port(broker: &FakeBroker) -> (String, u16) {
    let addr = broker.addr();
    let (host, port) = addr
        .rsplit_once(':')
        .expect("the broker address carries a port");
    (host.to_owned(), port.parse().expect("the port is a number"))
}

fn state_publishes(record: &Record) -> usize {
    let topic = format!("{PREFIX}/front/enabled/state");
    record.publishes.iter().filter(|p| p.topic == topic).count()
}

fn last_state(record: &Record) -> Vec<u8> {
    let topic = format!("{PREFIX}/front/enabled/state");
    record
        .publishes
        .iter()
        .rfind(|p| p.topic == topic)
        .map(|p| p.payload.clone())
        .unwrap_or_default()
}

fn post_enabled(ipc: &Path, camera: &str, enabled: bool) {
    let body = format!("{{\"enabled\":{enabled}}}");
    let request = format!(
        "POST /corvette/api/v1/cameras/{camera}/enabled HTTP/1.1\r\nRemote-User: admin\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = UnixStream::connect(ipc).expect("the ipc accepts");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    stream
        .write_all(request.as_bytes())
        .expect("the request goes out");
    let mut answer = String::new();
    stream
        .read_to_string(&mut answer)
        .expect("the answer reads");
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
}

async fn poll<F: Fn() -> bool>(budget: Duration, condition: F) {
    let end = tokio::time::Instant::now() + budget;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < end,
            "the condition never held"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_enabled_mqtt_publishes_availability_and_a_discovery_config_per_camera() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let (host, port) = broker_host_port(&broker);
    let mut harness = Harness::start("birth", &mqtt_tail(&host, port));
    let available = format!("{PREFIX}/available");
    poll(CONNECT_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .any(|p| p.topic == available && p.payload == b"online" && p.retain)
    })
    .await;
    let record = broker.record();
    let configs = record
        .publishes
        .iter()
        .filter(|p| p.topic.ends_with("/config") && p.retain)
        .map(|p| p.topic.clone())
        .collect::<Vec<_>>();
    for component in ["switch", "binary_sensor", "event", "image"] {
        assert!(
            configs
                .iter()
                .any(|t| t.contains(&format!("homeassistant/{component}/"))),
            "no {component} discovery config in {configs:?}"
        );
    }
    assert!(harness.is_running(), "the process served the birth");
    let dir = harness.dir.clone();
    harness.send_stop();
    let status = harness.wait_exit(Duration::from_secs(6));
    assert!(
        status.success(),
        "the drain after the birth exits zero: {status}"
    );
    let offline = broker
        .record()
        .publishes
        .iter()
        .any(|p| p.topic == available && p.payload == b"offline" && p.retain);
    assert!(offline, "the drain published offline availability");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn mqtt_toggles_leave_the_retained_state_at_the_new_value() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let (host, port) = broker_host_port(&broker);
    let mut harness = Harness::start("set", &mqtt_tail(&host, port));
    let set_topic = format!("{PREFIX}/front/enabled/set");
    poll(CONNECT_BUDGET, || {
        broker
            .record()
            .subscribes
            .iter()
            .any(|s| s.topics.iter().any(|t| t.topic == set_topic))
    })
    .await;
    poll(CONNECT_BUDGET, || last_state(&broker.record()) == OFF).await;
    broker.inject_publish(&set_topic, b"ON", QoS::AtLeastOnce, false);
    poll(CONNECT_BUDGET, || last_state(&broker.record()) == ON).await;
    let settled = state_publishes(&broker.record());
    broker.inject_publish(&set_topic, b"OFF", QoS::AtLeastOnce, false);
    poll(CONNECT_BUDGET, || last_state(&broker.record()) == OFF).await;
    tokio::time::sleep(GRACE).await;
    assert_eq!(
        state_publishes(&broker.record()),
        settled + 1,
        "an applied off publishes the new state once, no failure republish follows"
    );
    assert!(
        harness.is_running(),
        "the process served through the commands"
    );
    harness.send_stop();
    let status = harness.wait_exit(Duration::from_secs(6));
    assert!(
        status.success(),
        "the drain after the toggles exits zero: {status}"
    );
    let _ = fs::remove_dir_all(&harness.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_route_toggle_republishes_the_retained_state() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let (host, port) = broker_host_port(&broker);
    let mut harness = Harness::start("http-toggle", &mqtt_tail(&host, port));
    harness.wait_file(&harness.dir.join("ipc").join("ipc.sock"));
    poll(CONNECT_BUDGET, || last_state(&broker.record()) == OFF).await;
    post_enabled(&harness.dir.join("ipc").join("ipc.sock"), "front", true);
    poll(CONNECT_BUDGET, || last_state(&broker.record()) == ON).await;
    harness.send_stop();
    let status = harness.wait_exit(Duration::from_secs(6));
    assert!(
        status.success(),
        "the drain after the route toggle exits zero: {status}"
    );
    let _ = fs::remove_dir_all(&harness.dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_off_neither_counts_a_failed_control_nor_republishes_state() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let (host, port) = broker_host_port(&broker);
    let file = corvette_nvr::detect::Config::from_toml(
        &format!(
            "worker_socket = \"/tmp/w.sock\"\nlabels = \"/tmp/l.txt\"\ndeadline_ms = 5000\n\n[[cameras]]\nname = \"front\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\n{}",
            mqtt_tail(&host, port)
        ),
    )
    .expect("the camera file parses");
    let mut settings = corvette_nvr::mqtt_source::settings(&file, &|_| None)
        .expect("buildable")
        .expect("enabled");
    settings.cameras[0].enabled = true;
    let control = Arc::new(FakeControl::default());
    let (_updates_tx, updates_rx) = tokio::sync::mpsc::channel(8);
    let service = corvette_nvr::mqtt::service::Service::start(
        settings,
        Arc::clone(&control) as Arc<dyn CameraControl>,
        updates_rx,
    );
    let set_topic = format!("{PREFIX}/front/enabled/set");
    poll(CONNECT_BUDGET, || {
        broker
            .record()
            .subscribes
            .iter()
            .any(|s| s.topics.iter().any(|t| t.topic == set_topic))
    })
    .await;
    poll(CONNECT_BUDGET, || last_state(&broker.record()) == ON).await;
    let before = state_publishes(&broker.record());
    broker.inject_publish(&set_topic, b"OFF", QoS::AtLeastOnce, false);
    poll(CONNECT_BUDGET, || {
        !control.calls.lock().expect("no poisoning").is_empty()
    })
    .await;
    tokio::time::sleep(GRACE).await;
    assert_eq!(service.counters().failed_controls, 0);
    assert_eq!(
        state_publishes(&broker.record()),
        before,
        "an accepted off sends no state publish"
    );
    service.stop().await;
}

#[test]
fn an_mqtt_tls_table_refuses_naming_the_key_and_never_a_value() {
    let dir = temp_dir("tls");
    write_mqtt_config(
        &dir,
        "\n[mqtt]\nenabled = true\nhost = \"127.0.0.1\"\nport = 1883\n[mqtt.tls]\nca_file = \"/canary/ca.pem\"\n",
    );
    let mut child = Command::new(BIN)
        .env(
            corvette_nvr::api_server::SOCKET_PATH_ENV,
            dir.join("api.sock"),
        )
        .env_remove(corvette_media_bridge::record_config::CAMERA_TOML_PATH_ENV_VAR)
        .env_remove("CORVETTE_DETECTION_SOCKET")
        .env_remove("CORVETTE_IPC_SOCKET")
        .args(base_args(&dir))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the nvr runs");
    let mut stderr = child.stderr.take().expect("stderr is piped");
    let mut guard = ProcessGuard { child: Some(child) };
    let started = Instant::now();
    let status = loop {
        let held = guard.child.as_mut().expect("the child is held");
        if let Some(status) = held.try_wait().expect("status readable") {
            break status;
        }
        assert!(
            started.elapsed() < READY_BUDGET,
            "a [mqtt.tls] table must refuse startup, not serve"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success(), "a [mqtt.tls] table refuses startup");
    let mut shown = String::new();
    stderr
        .read_to_string(&mut shown)
        .expect("the refusal reads");
    assert!(shown.contains("[mqtt.tls]"), "{shown}");
    assert!(
        !shown.contains("canary"),
        "the refusal quotes no value: {shown}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_broker_leaves_the_api_serving_and_the_drain_bounded() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = closed.local_addr().expect("the port").port();
    drop(closed);
    let mut harness = Harness::start("unreachable", &mqtt_tail("127.0.0.1", port));
    assert!(
        harness.api_get().starts_with("HTTP/1."),
        "the api answers while the broker is unreachable"
    );
    assert!(
        harness.is_running(),
        "the retrying client left the process serving"
    );
    harness.send_stop();
    let status = harness.wait_exit(Duration::from_secs(8));
    assert!(
        status.success(),
        "the drain finished with the broker still unreachable: {status}"
    );
    let _ = fs::remove_dir_all(&harness.dir);
}

#[derive(Debug, Default)]
struct FakeControl {
    calls: Mutex<Vec<(String, bool, String)>>,
}

impl CameraControl for FakeControl {
    fn set_enabled(&self, camera: &str, enabled: bool, user: &str) -> Result<bool, ControlError> {
        self.calls.lock().expect("no poisoning").push((
            camera.to_owned(),
            enabled,
            user.to_owned(),
        ));
        Ok(true)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_production_service_calls_the_control_as_user_mqtt() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let (host, port) = broker_host_port(&broker);
    let file = corvette_nvr::detect::Config::from_toml(
        &format!(
            "worker_socket = \"/tmp/w.sock\"\nlabels = \"/tmp/l.txt\"\ndeadline_ms = 5000\n\n[[cameras]]\nname = \"front\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\n{}",
            mqtt_tail(&host, port)
        ),
    )
    .expect("the camera file parses");
    let settings = corvette_nvr::mqtt_source::settings(&file, &|_| None)
        .expect("buildable")
        .expect("enabled");
    let control = Arc::new(FakeControl::default());
    let (_updates_tx, updates_rx) = tokio::sync::mpsc::channel(8);
    let service = corvette_nvr::mqtt::service::Service::start(
        settings,
        Arc::clone(&control) as Arc<dyn CameraControl>,
        updates_rx,
    );
    let set_topic = format!("{PREFIX}/front/enabled/set");
    poll(CONNECT_BUDGET, || {
        broker
            .record()
            .subscribes
            .iter()
            .any(|s| s.topics.iter().any(|t| t.topic == set_topic))
    })
    .await;
    broker.inject_publish(&set_topic, b"OFF", QoS::AtLeastOnce, false);
    poll(CONNECT_BUDGET, || {
        !control.calls.lock().expect("no poisoning").is_empty()
    })
    .await;
    let calls = control.calls.lock().expect("no poisoning").clone();
    assert_eq!(calls, vec![("front".to_owned(), false, "mqtt".to_owned())]);
    service.stop().await;
}
