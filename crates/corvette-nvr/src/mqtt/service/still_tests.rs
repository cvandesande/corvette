//! The periodic still against the fake broker: publishing, stagger, skips, streak lines and its discovery config.
//! Capture paths that run the stub decoder use real time: the paused clock races the child past its deadline.

use super::*;
use crate::api_server::window_still::{DECODE_DEADLINE, PictureBytes};
use crate::mqtt::fake_broker::FakeBroker;
use corvette_log::{Component, Level};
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

fn silent_still_log(_: &str) {}

fn camera(name: &str, enabled: bool) -> CameraInfo {
    CameraInfo {
        name: name.to_owned(),
        display_name: name.to_owned(),
        enabled,
        alert_labels: Vec::new(),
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
    let _cleaned = std::fs::remove_dir_all(&dir);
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

fn still_publishes(broker: &FakeBroker, camera: &str) -> Vec<crate::mqtt::packet::Publish> {
    let topic = format!("corvette/{camera}/still");
    broker
        .record()
        .publishes
        .into_iter()
        .filter(|publish| publish.topic == topic)
        .collect()
}

fn snapshot_publishes(broker: &FakeBroker, camera: &str) -> Vec<crate::mqtt::packet::Publish> {
    let topic = format!("corvette/{camera}/snapshot");
    broker
        .record()
        .publishes
        .into_iter()
        .filter(|publish| publish.topic == topic)
        .collect()
}

/// The stub decoder that marks itself started and holds its picture open
/// until a file the test removes disappears.
fn held_stub_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "corvette-mqtt-held-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("held stub directory");
    let lossy = dir.to_string_lossy().replace(' ', "\\ ");
    let script = format!(
        "#!/bin/sh\ncat >/dev/null\ntouch {lossy}/started\n\
         while [ -e {lossy}/hold ]; do sleep 0.05; done\n\
         printf '\\377\\330\\377\\340\\000\\020JFIF'\n"
    );
    let path = dir.join("stub.sh");
    std::fs::write(&path, script).expect("write held stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    std::fs::write(dir.join("hold"), "").expect("hold flag");
    dir
}

/// A zero fresh window: every call re-runs the held stub, never the cache.
fn held_stills(program: &std::path::Path) -> Arc<WindowStills> {
    let bytes: PictureBytes = Arc::new(|_| Some(SEGMENT.to_vec()));
    Arc::new(WindowStills::new(
        program,
        Duration::ZERO,
        DECODE_DEADLINE,
        HashMap::new(),
        bytes,
    ))
}

async fn wait_for_file(path: &std::path::Path, what: &str) {
    let began = Instant::now();
    while !path.exists() {
        assert!(began.elapsed() < WAIT, "condition {what} never became true");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn streak_sentences(captured: &[corvette_log::Triple], prefix: &str) -> Vec<String> {
    captured
        .iter()
        .filter(|(_, component, sentence)| {
            *component == Component::Mqtt && sentence.starts_with(prefix)
        })
        .map(|(_, _, sentence)| sentence.clone())
        .collect()
}

async fn wait_for_streak_lines(target: usize) {
    while streak_sentences(
        &corvette_log::captured(),
        "the still capture for camera front",
    )
    .len()
        < target
    {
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
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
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
async fn interval_zero_publishes_no_still_and_no_still_config() {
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
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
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
    let still_configs = broker
        .record()
        .publishes
        .iter()
        .filter(|publish| publish.topic == "homeassistant/image/front/still/config")
        .count();
    assert_eq!(
        still_configs, 0,
        "a zero interval publishes no still image config"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn a_failing_capture_publishes_nothing_and_its_streak_logs_once_each_way() {
    let ((), captured) = crate::startup::captured_while(async {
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
        let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, log_still_line);
        await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
        tokio::time::advance(Duration::from_secs(25)).await;
        // The advance only moves the clock; the streak line lands once the clock runs.
        tokio::time::resume();
        tokio::time::timeout(WAIT, wait_for_streak_lines(1))
            .await
            .expect("the failing capture logs its streak line");
        let lines = corvette_log::captured();
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let failing = streak_sentences(&lines, "the still capture for camera front is failing");
        assert_eq!(
            failing.len(),
            1,
            "a streak of failures logs once: {failing:?}"
        );
        assert!(failing[0].contains("front"), "the line names the camera");
        assert_eq!(
            still_count(&broker, "front"),
            0,
            "a failed capture publishes nothing"
        );
        deliver.store(true, Ordering::Relaxed);
        let recovery = async {
            await_publishes(&broker, &mut notes, "corvette/front/still", 1).await;
            wait_for_streak_lines(2).await;
        };
        tokio::time::timeout(WAIT, recovery)
            .await
            .expect("the recovered capture publishes and logs");
        handle.stop().await;
        drop(tx);
    })
    .await;
    assert!(
        !captured.is_empty(),
        "capture caught nothing; the assertions below would be vacuous"
    );
    let failing = streak_sentences(&captured, "the still capture for camera front is failing");
    assert_eq!(
        failing.len(),
        1,
        "the failure streak logs one line: {failing:?}"
    );
    assert!(
        captured
            .iter()
            .any(|(level, component, sentence)| *level == Level::Warn
                && *component == Component::Mqtt
                && sentence.starts_with("the still capture for camera front is failing")),
        "the failure line is a warn under mqtt"
    );
    let recovered = streak_sentences(
        &captured,
        "the still capture for camera front recovered after",
    );
    assert_eq!(
        recovered.len(),
        1,
        "the streak end logs once: {recovered:?}"
    );
    assert!(recovered[0].contains("recovered after"), "{recovered:?}");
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
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
    tokio::time::advance(Duration::from_secs(15)).await;
    let clears = still_publishes(&broker, "front");
    assert_eq!(
        clears.len(),
        1,
        "the connect clear is the only still publish while the camera stays off"
    );
    assert!(
        clears[0].payload.is_empty(),
        "the loop captures nothing while off"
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
        await_publishes(&broker, &mut notes, "corvette/front/still", 2),
    )
    .await
    .expect("the toggled-on camera publishes its still");
    let publishes = still_publishes(&broker, "front");
    assert_eq!(publishes.len(), 2, "the clear is not followed by a picture");
    assert!(
        publishes[1].payload.starts_with(&[0xFF, 0xD8, 0xFF]),
        "the toggled-on capture publishes the picture"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn cameras_are_staggered_across_the_interval() {
    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record(line: &str) {
        LINES.lock().expect("lines").push(line.to_owned());
    }
    async fn wait_lines(target: usize) {
        let began = Instant::now();
        while LINES.lock().expect("lines").len() < target {
            assert!(began.elapsed() < WAIT, "the staged lines never arrived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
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
    let began = Instant::now();
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, record);
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
    tokio::time::timeout(WAIT, wait_lines(1))
        .await
        .expect("the first camera never logged");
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
    let front_at = began.elapsed();
    assert!(
        front_at <= Duration::from_secs(2),
        "the first camera is due within the first two seconds: {front_at:?}"
    );
    tokio::time::timeout(WAIT, wait_lines(2))
        .await
        .expect("the second camera never logged");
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
    let yard_at = began.elapsed();
    assert!(
        yard_at > Duration::from_secs(2) && yard_at <= Duration::from_secs(7),
        "the second camera is due after the first two seconds and within seven: {yard_at:?}"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn the_still_discovery_config_carries_the_still_topic_and_unique_id() {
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
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
    await_publishes(
        &broker,
        &mut notes,
        "homeassistant/image/front/still/config",
        1,
    )
    .await;
    let record = broker.record();
    let config = record
        .publishes
        .iter()
        .find(|publish| publish.topic == "homeassistant/image/front/still/config")
        .expect("the still image config");
    assert!(config.retain, "discovery configs are retained");
    assert_eq!(
        String::from_utf8(config.payload.clone()).expect("utf-8 payload"),
        "{\"availability_topic\":\"corvette/available\",\"device\":{\"identifiers\":[\"front\"],\"manufacturer\":\"Corvette\",\"name\":\"Corvette front\"},\"image_topic\":\"corvette/front/still\",\"name\":\"Still\",\"unique_id\":\"corvette:front:still\"}"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn each_connect_clears_the_previous_camera_still_config_with_stills_on_and_off() {
    tokio::time::pause();
    for interval in [Duration::from_secs(10), Duration::ZERO] {
        let broker = FakeBroker::start().expect("broker");
        let mut notes = broker.publish_notes();
        let deliver = Arc::new(AtomicBool::new(true));
        let settings = settings_for(
            &broker,
            vec![camera("front", true), camera("yard", true)],
            interval,
            Some(stills(Arc::clone(&deliver))),
        );
        let (tx, rx) = mpsc::channel(16);
        let handle =
            Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
        await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
        for name in ["front", "yard"] {
            let topic = format!("homeassistant/camera/{name}/still/config");
            let cleared = broker
                .record()
                .publishes
                .iter()
                .filter(|publish| publish.topic == topic)
                .filter(|publish| {
                    publish.payload.is_empty() && publish.retain && publish.qos == QoS::AtLeastOnce
                })
                .count();
            assert!(
                cleared >= 1,
                "the connect cleared {topic} with a retained empty payload: {topic} seen {cleared}"
            );
        }
        handle.stop().await;
        drop(tx);
    }
}

#[tokio::test]
async fn switching_off_clears_the_still_topic_alongside_the_snapshot() {
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(true));
    let settings = settings_for(
        &broker,
        vec![camera("front", true)],
        Duration::from_secs(10),
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
    tokio::time::timeout(
        WAIT,
        await_publishes(&broker, &mut notes, "corvette/front/still", 1),
    )
    .await
    .expect("the first picture reaches the broker");
    tx.send(StateUpdate::Snapshot {
        camera: "front".to_owned(),
        jpeg: vec![0xFF, 0xD8, 0xFF, 0xDB],
    })
    .await
    .expect("snapshot accepted");
    await_publishes(&broker, &mut notes, "corvette/front/snapshot", 1).await;
    tx.send(StateUpdate::Enabled {
        camera: "front".to_owned(),
        enabled: false,
    })
    .await
    .expect("enabled accepted");
    let clears = async {
        await_publishes(&broker, &mut notes, "corvette/front/snapshot", 2).await;
        await_publishes(&broker, &mut notes, "corvette/front/still", 2).await;
    };
    tokio::time::timeout(WAIT, clears)
        .await
        .expect("the off clears both picture topics");
    for publishes in [
        snapshot_publishes(&broker, "front"),
        still_publishes(&broker, "front"),
    ] {
        assert_eq!(publishes.len(), 2, "the picture stands before the clear");
        assert!(
            publishes[1].payload.is_empty(),
            "the clear carries no bytes"
        );
        assert!(
            publishes[1].retain,
            "the clear replaces the retained picture"
        );
        assert_eq!(publishes[1].qos, QoS::AtMostOnce);
    }
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn a_camera_that_starts_off_clears_both_picture_topics_at_connect() {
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
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
    let connect_clears = async {
        await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
        await_publishes(&broker, &mut notes, "corvette/front/snapshot", 1).await;
        await_publishes(&broker, &mut notes, "corvette/front/still", 1).await;
    };
    tokio::time::timeout(WAIT, connect_clears)
        .await
        .expect("connect clears both topics for a starts-off camera");
    for publishes in [
        snapshot_publishes(&broker, "front"),
        still_publishes(&broker, "front"),
    ] {
        assert_eq!(publishes.len(), 1, "one clear per topic at connect");
        assert!(publishes[0].payload.is_empty());
        assert!(publishes[0].retain);
        assert_eq!(publishes[0].qos, QoS::AtMostOnce);
    }
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn a_capture_that_reports_after_the_off_publishes_nothing() {
    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record(line: &str) {
        LINES.lock().expect("lines").push(line.to_owned());
    }
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let dir = held_stub_dir();
    let settings = settings_for(
        &broker,
        vec![camera("front", true)],
        Duration::from_secs(1),
        Some(held_stills(&dir.join("stub.sh"))),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, record);
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
    wait_for_file(&dir.join("started"), "the held capture is in flight").await;
    tx.send(StateUpdate::Enabled {
        camera: "front".to_owned(),
        enabled: false,
    })
    .await
    .expect("enabled accepted");
    await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 2).await;
    await_publishes(&broker, &mut notes, "corvette/front/still", 1).await;
    std::fs::remove_file(dir.join("hold")).expect("release the capture");
    let silence = tokio::time::timeout(
        Duration::from_secs(3),
        await_publishes(&broker, &mut notes, "corvette/front/still", 2),
    )
    .await;
    assert!(
        silence.is_err(),
        "a capture that finished while off must leave the cleared topic empty"
    );
    assert!(
        LINES.lock().expect("lines").is_empty(),
        "a picture dropped for privacy is not a failure and logs nothing"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn toggling_on_lets_the_next_cycle_publish_the_picture_again() {
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(true));
    let settings = settings_for(
        &broker,
        vec![camera("front", true)],
        Duration::from_millis(500),
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
    tokio::time::timeout(
        WAIT,
        await_publishes(&broker, &mut notes, "corvette/front/still", 1),
    )
    .await
    .expect("the first picture reaches the broker");
    tx.send(StateUpdate::Enabled {
        camera: "front".to_owned(),
        enabled: false,
    })
    .await
    .expect("enabled accepted");
    await_publishes(&broker, &mut notes, "corvette/front/still", 2).await;
    tx.send(StateUpdate::Enabled {
        camera: "front".to_owned(),
        enabled: true,
    })
    .await
    .expect("enabled accepted");
    tokio::time::timeout(
        WAIT,
        await_publishes(&broker, &mut notes, "corvette/front/still", 3),
    )
    .await
    .expect("the loop resumes after the on");
    let publishes = still_publishes(&broker, "front");
    assert!(publishes[0].payload.starts_with(&[0xFF, 0xD8, 0xFF]));
    assert!(
        publishes[1].payload.is_empty(),
        "the off published the clear"
    );
    assert!(
        publishes[2].payload.starts_with(&[0xFF, 0xD8, 0xFF]),
        "a later capture republishes the picture"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn a_second_off_clears_the_same_camera_only_and_repeats_harmlessly() {
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let deliver = Arc::new(AtomicBool::new(true));
    let settings = settings_for(
        &broker,
        vec![camera("front", true), camera("yard", true)],
        Duration::from_secs(10),
        Some(stills(deliver)),
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
    tokio::time::timeout(
        WAIT,
        await_publishes(&broker, &mut notes, "corvette/yard/still", 1),
    )
    .await
    .expect("both cameras publish their first still");
    for _ in 0..2 {
        tx.send(StateUpdate::Enabled {
            camera: "front".to_owned(),
            enabled: false,
        })
        .await
        .expect("enabled accepted");
    }
    tokio::time::timeout(
        WAIT,
        await_publishes(&broker, &mut notes, "corvette/front/still", 3),
    )
    .await
    .expect("the second off clears again");
    let front = still_publishes(&broker, "front");
    assert_eq!(front.len(), 3, "one picture and two empty payloads");
    assert!(front[1].payload.is_empty() && front[2].payload.is_empty());
    assert!(front[1].retain && front[2].retain);
    assert_eq!(
        still_count(&broker, "yard"),
        1,
        "front's off leaves yard's still topic alone"
    );
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn privacy_clears_the_still_topic_even_with_stills_unconfigured() {
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let settings = settings_for(
        &broker,
        vec![camera("front", false), camera("yard", true)],
        Duration::ZERO,
        None,
    );
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start_with_seed(settings, Arc::new(Quiet), rx, || 10, silent_still_log);
    let connect_clear = async {
        await_publishes(&broker, &mut notes, "corvette/front/enabled/state", 1).await;
        await_publishes(&broker, &mut notes, "corvette/front/still", 1).await;
    };
    tokio::time::timeout(WAIT, connect_clear)
        .await
        .expect("a camera that starts off clears its still topic at connect even with stills off");
    tx.send(StateUpdate::Enabled {
        camera: "yard".to_owned(),
        enabled: false,
    })
    .await
    .expect("enabled accepted");
    tokio::time::timeout(
        WAIT,
        await_publishes(&broker, &mut notes, "corvette/yard/still", 1),
    )
    .await
    .expect("an accepted off clears the still topic even with stills off");
    for publishes in [
        still_publishes(&broker, "front"),
        still_publishes(&broker, "yard"),
    ] {
        assert_eq!(publishes.len(), 1, "the clear arrives once per camera");
        assert!(
            publishes[0].payload.is_empty(),
            "the clear carries no bytes"
        );
        assert!(
            publishes[0].retain,
            "the clear replaces any retained picture from an earlier run"
        );
        assert_eq!(publishes[0].qos, QoS::AtMostOnce);
    }
    handle.stop().await;
    drop(tx);
}
