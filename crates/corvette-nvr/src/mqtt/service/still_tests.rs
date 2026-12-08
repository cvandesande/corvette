//! The periodic still against the fake broker: publishing, stagger, skips, streak lines and its discovery config.
//! Capture paths that run the stub decoder use real time: the paused clock races the child past its deadline.

use super::*;
use crate::api_server::window_still::{DECODE_DEADLINE, PictureBytes};
use crate::mqtt::fake_broker::FakeBroker;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

struct Quiet;

impl CameraControl for Quiet {
    fn set_enabled(
        &self,
        _camera: &str,
        _enabled: bool,
        _user: &str,
    ) -> Result<bool, ControlError> {
        Ok(true)
    }
}

fn camera(name: &str, enabled: bool) -> CameraInfo {
    CameraInfo {
        name: name.to_owned(),
        display_name: name.to_owned(),
        enabled,
    }
}

const SEGMENT: &[u8] = b"fixture window segment";

/// The shell that prints a JPEG marker head after draining stdin.
const PRINT_JPEG: &str = "cat >/dev/null\nprintf '\\377\\330\\377\\340\\000\\020JFIF'";

fn stub_decoder() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "corvette-mqtt-still-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos())
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("stub directory");
    let path = dir.join("stub.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{PRINT_JPEG}\n")).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    path
}

fn stills(deliver: Arc<AtomicBool>) -> Arc<WindowStills> {
    let bytes: PictureBytes =
        Arc::new(move |_| deliver.load(Ordering::Relaxed).then(|| SEGMENT.to_vec()));
    Arc::new(WindowStills::new(
        &stub_decoder(),
        Duration::from_secs(5),
        DECODE_DEADLINE,
        HashMap::new(),
        bytes,
    ))
}

fn settings_for(
    broker: &FakeBroker,
    cameras: Vec<CameraInfo>,
    still_interval: Duration,
    stills: Option<Arc<WindowStills>>,
) -> ServiceSettings {
    ServiceSettings {
        prefix: "corvette".to_owned(),
        discovery_prefix: "homeassistant".to_owned(),
        client_id: "corvette".to_owned(),
        commands: false,
        stats_interval: Duration::from_hours(1),
        max_snapshot_bytes: 1_048_576,
        event_qos: 0,
        still_interval,
        stills,
        broker: crate::mqtt::client::Settings {
            broker_addr: broker.addr(),
            keepalive_secs: 0,
            ..Default::default()
        },
        cameras,
    }
}

const WAIT: Duration = Duration::from_secs(20);

async fn await_publishes(
    broker: &FakeBroker,
    notes: &mut mpsc::UnboundedReceiver<()>,
    topic: &str,
    target: usize,
) {
    let count = |broker: &FakeBroker| {
        broker
            .record()
            .publishes
            .iter()
            .filter(|publish| publish.topic == topic)
            .count()
    };
    while count(broker) < target {
        notes.recv().await.expect("publish note");
    }
}

fn still_count(broker: &FakeBroker, camera: &str) -> usize {
    let topic = format!("corvette/{camera}/still");
    broker
        .record()
        .publishes
        .iter()
        .filter(|publish| publish.topic == topic)
        .count()
}

async fn wait_for_lines(lines: &Mutex<Vec<String>>, target: usize) {
    while lines.lock().expect("lines").len() < target {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_still_publishes_retained_jpeg_on_every_interval() {
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(true));
    let settings = settings_for(
        &broker,
        vec![camera("front", true)],
        Duration::from_millis(200),
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, log_still_line);
    let publishes = async {
        await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
        await_publishes(&broker, &mut notes, "corvette/front/still", 2).await;
    };
    tokio::time::timeout(WAIT, publishes)
        .await
        .expect("one still per interval reaches the broker");
    handle.stop().await;
    drop(tx);
    let captured = broker
        .record()
        .publishes
        .iter()
        .filter(|publish| publish.topic == "corvette/front/still")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(captured.len(), 2, "the loop repeats on the interval");
    assert!(
        captured[0].retain,
        "a late subscriber must find the picture"
    );
    assert_eq!(captured[0].qos, QoS::AtMostOnce);
    assert!(
        captured[0].payload.starts_with(&[0xFF, 0xD8, 0xFF]),
        "the payload is raw JPEG bytes"
    );
}

#[tokio::test]
async fn interval_zero_publishes_no_still_and_no_camera_config() {
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(true));
    let settings = settings_for(
        &broker,
        vec![camera("front", true)],
        Duration::ZERO,
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, log_still_line);
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
    tokio::time::advance(Duration::from_mins(1)).await;
    assert!(
        broker
            .record()
            .publishes
            .iter()
            .any(|publish| publish.topic == "corvette/front/enabled/state"),
        "the state topics still work with the still loop off"
    );
    assert_eq!(
        still_count(&broker, "front"),
        0,
        "a zero interval publishes no still"
    );
    let camera_configs = broker
        .record()
        .publishes
        .iter()
        .filter(|publish| publish.topic.starts_with("homeassistant/camera/"))
        .count();
    assert_eq!(
        camera_configs, 0,
        "a zero interval publishes no camera entity"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn a_failing_capture_publishes_nothing_and_its_streak_logs_once_each_way() {
    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record(line: &str) {
        LINES.lock().expect("lines").push(line.to_owned());
    }
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(false));
    let settings = settings_for(
        &broker,
        vec![camera("front", true)],
        Duration::from_secs(10),
        Some(stills(Arc::clone(&deliver))),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, record);
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
    tokio::time::advance(Duration::from_secs(25)).await;
    let lines = LINES.lock().expect("lines").clone();
    assert_eq!(lines.len(), 1, "a streak of failures logs once: {lines:?}");
    assert!(lines[0].contains("front"), "the line names the camera");
    assert_eq!(
        still_count(&broker, "front"),
        0,
        "a failed capture publishes nothing"
    );
    deliver.store(true, Ordering::Relaxed);
    tokio::time::resume();
    let recovery = async {
        await_publishes(&broker, &mut notes, "corvette/front/still", 1).await;
        wait_for_lines(&LINES, 2).await;
    };
    tokio::time::timeout(WAIT, recovery)
        .await
        .expect("the recovered capture publishes and logs");
    let lines = LINES.lock().expect("lines").clone();
    assert_eq!(lines.len(), 2, "the streak end logs once: {lines:?}");
    assert!(
        lines[1].contains("recovered after"),
        "the end line counts the streak: {lines:?}"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn a_switched_off_camera_is_skipped_and_publishes_once_toggled_on() {
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(true));
    let settings = settings_for(
        &broker,
        vec![camera("front", false)],
        Duration::from_secs(10),
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, log_still_line);
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
    tokio::time::advance(Duration::from_secs(15)).await;
    assert_eq!(
        still_count(&broker, "front"),
        0,
        "an off camera captures nothing"
    );
    tx.send(StateUpdate::Enabled {
        camera: "front".to_owned(),
        enabled: true,
    })
    .await
    .expect("the service listens");
    tokio::time::resume();
    tokio::time::timeout(
        WAIT,
        await_publishes(&broker, &mut notes, "corvette/front/still", 1),
    )
    .await
    .expect("the toggled-on camera publishes its still");
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn cameras_are_staggered_across_the_interval() {
    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record(line: &str) {
        LINES.lock().expect("lines").push(line.to_owned());
    }
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(false));
    let settings = settings_for(
        &broker,
        vec![camera("front", true), camera("yard", true)],
        Duration::from_secs(10),
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, record);
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
    tokio::time::advance(Duration::from_secs(2)).await;
    let lines = LINES.lock().expect("lines").clone();
    assert_eq!(
        lines.len(),
        1,
        "only the first camera is due yet: {lines:?}"
    );
    assert!(
        lines[0].contains("front"),
        "the first line is front's: {lines:?}"
    );
    tokio::time::advance(Duration::from_secs(5)).await;
    let lines = LINES.lock().expect("lines").clone();
    assert_eq!(
        lines.len(),
        2,
        "the second camera comes due later in the interval: {lines:?}"
    );
    assert!(
        lines[1].contains("yard"),
        "the second line is yard's: {lines:?}"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn the_camera_discovery_config_carries_the_still_topic_and_unique_id() {
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(false));
    let settings = settings_for(
        &broker,
        vec![camera("front", true)],
        Duration::from_secs(10),
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, log_still_line);
    await_publishes(
        &broker,
        &mut notes,
        "homeassistant/camera/front/still/config",
        1,
    )
    .await;
    let record = broker.record();
    let config = record
        .publishes
        .iter()
        .find(|publish| publish.topic == "homeassistant/camera/front/still/config")
        .expect("the camera config");
    assert!(config.retain, "discovery configs are retained");
    assert_eq!(
        String::from_utf8(config.payload.clone()).expect("utf-8 payload"),
        "{\"availability_topic\":\"corvette/available\",\"device\":{\"identifiers\":[\"front\"],\"manufacturer\":\"Corvette\",\"name\":\"Corvette front\"},\"name\":null,\"topic\":\"corvette/front/still\",\"unique_id\":\"corvette:front:still\"}"
    );
    handle.stop().await;
    drop(tx);
}
