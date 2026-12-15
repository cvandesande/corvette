use super::*;
use crate::mqtt::client::Settings;
use crate::mqtt::fake_broker::FakeBroker;
use crate::mqtt::packet::{self, Packet, Publish, QoS};
use std::sync::Mutex;
use tokio::time::{Duration, sleep, timeout};

fn silent_still_log(_: &str) {}

fn camera(name: &str, enabled: bool) -> CameraInfo {
    CameraInfo {
        name: name.to_string(),
        display_name: name.to_string(),
        enabled,
        alert_labels: Vec::new(),
    }
}

#[derive(Debug)]
struct MockControl {
    calls: Mutex<Vec<(String, bool, String)>>,
    outcome: Mutex<Result<bool, ControlError>>,
}

impl MockControl {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            outcome: Mutex::new(Ok(true)),
        }
    }

    fn set_outcome(&self, outcome: Result<bool, ControlError>) {
        *self.outcome.lock().expect("outcome") = outcome;
    }

    fn calls(&self) -> Vec<(String, bool, String)> {
        self.calls.lock().expect("calls").clone()
    }
}

impl CameraControl for MockControl {
    fn set_enabled(&self, camera: &str, enabled: bool, user: &str) -> Result<bool, ControlError> {
        self.calls
            .lock()
            .expect("calls")
            .push((camera.to_string(), enabled, user.to_string()));
        self.outcome.lock().expect("outcome").clone()
    }
}

fn settings_for(broker: &FakeBroker, cameras: Vec<CameraInfo>, commands: bool) -> ServiceSettings {
    ServiceSettings {
        prefix: "corvette".to_string(),
        discovery_prefix: "homeassistant".to_string(),
        client_id: "corvette".to_string(),
        commands,
        stats_interval: Duration::from_hours(1),
        max_snapshot_bytes: 1_048_576,
        event_qos: 0,
        still_interval: Duration::ZERO,
        stills: None,
        broker: Settings {
            broker_addr: broker.addr(),
            ..Default::default()
        },
        cameras,
    }
}

/// One camera on `front`, commands off unless asked; the update sender stays
/// alive in the return value.
fn start(
    broker: &FakeBroker,
    cameras: Vec<CameraInfo>,
    commands: bool,
) -> (ServiceHandle, Arc<MockControl>, mpsc::Sender<StateUpdate>) {
    let (tx, rx) = mpsc::channel(16);
    let control = Arc::new(MockControl::new());
    let handle = Service::start(settings_for(broker, cameras, commands), control.clone(), rx);
    (handle, control, tx)
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..4000 {
        if done() {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("condition {what} never became true");
}

fn publishes_on(broker: &FakeBroker, topic: &str) -> Vec<Publish> {
    broker
        .record()
        .publishes
        .into_iter()
        .filter(|publish| publish.topic == topic)
        .collect()
}

fn fresh_republishes(broker: &FakeBroker) -> usize {
    broker
        .record()
        .publishes
        .iter()
        .filter(|publish| !publish.dup && publish.topic != "corvette/stats")
        .count()
}

async fn await_fresh(broker: &FakeBroker, notes: &mut mpsc::UnboundedReceiver<()>, target: usize) {
    while fresh_republishes(broker) < target {
        notes.recv().await.expect("birth token");
    }
}

fn configs(broker: &FakeBroker) -> Vec<(String, String)> {
    broker
        .record()
        .publishes
        .iter()
        .filter(|publish| publish.topic.starts_with("homeassistant/"))
        .filter(|publish| !publish.payload.is_empty())
        .map(|publish| {
            (
                publish.topic.clone(),
                String::from_utf8(publish.payload.clone()).expect("utf-8 payload"),
            )
        })
        .collect()
}

#[tokio::test]
async fn connect_carries_the_last_will_and_publishes_online_first() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let record = broker.record();
    let will = record.connects[0].last_will.clone().expect("last will");
    assert_eq!(will.topic, "corvette/available");
    assert_eq!(will.payload, b"offline");
    assert!(will.retain);
    assert_eq!(will.qos, QoS::AtLeastOnce);
    let first = &record.publishes[0];
    assert_eq!(first.topic, "corvette/available");
    assert_eq!(first.payload, b"online");
    assert!(first.retain);
    assert_eq!(first.qos, QoS::AtLeastOnce);
    handle.stop().await;
}

#[tokio::test]
async fn discovery_payloads_match_the_golden_strings_with_commands_on() {
    let broker = FakeBroker::start().expect("broker");
    let front = CameraInfo {
        name: "front_door".to_string(),
        display_name: "Front \"Hall\" Door".to_string(),
        enabled: true,
        alert_labels: Vec::new(),
    };
    let yard = CameraInfo {
        name: "yard".to_string(),
        display_name: "Yard".to_string(),
        enabled: false,
        alert_labels: Vec::new(),
    };
    let (handle, _control, _updates) = start(&broker, vec![front, yard], true);
    wait_until("discovery burst", || configs(&broker).len() >= 9).await;
    let golden: Vec<(&str, &str)> = vec![
        (
            "homeassistant/switch/front_door/enabled/config",
            r#"{"availability_topic":"corvette/available","command_topic":"corvette/front_door/enabled/set","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Corvette Front \"Hall\" Door"},"name":"Camera on","payload_off":"OFF","payload_on":"ON","state_off":"OFF","state_on":"ON","state_topic":"corvette/front_door/enabled/state","unique_id":"corvette:front_door:enabled"}"#,
        ),
        (
            "homeassistant/binary_sensor/front_door/occupancy/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Corvette Front \"Hall\" Door"},"device_class":"occupancy","state_topic":"corvette/front_door/occupancy","unique_id":"corvette:front_door:occupancy"}"#,
        ),
        (
            "homeassistant/event/front_door/event/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Corvette Front \"Hall\" Door"},"event_types":["alert","detection"],"name":"Event","state_topic":"corvette/front_door/event","unique_id":"corvette:front_door:event"}"#,
        ),
        (
            "homeassistant/image/front_door/snapshot/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Corvette Front \"Hall\" Door"},"image_topic":"corvette/front_door/snapshot","name":"Snapshot","unique_id":"corvette:front_door:snapshot"}"#,
        ),
        (
            "homeassistant/switch/yard/enabled/config",
            r#"{"availability_topic":"corvette/available","command_topic":"corvette/yard/enabled/set","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Corvette Yard"},"name":"Camera on","payload_off":"OFF","payload_on":"ON","state_off":"OFF","state_on":"ON","state_topic":"corvette/yard/enabled/state","unique_id":"corvette:yard:enabled"}"#,
        ),
        (
            "homeassistant/binary_sensor/yard/occupancy/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Corvette Yard"},"device_class":"occupancy","state_topic":"corvette/yard/occupancy","unique_id":"corvette:yard:occupancy"}"#,
        ),
        (
            "homeassistant/event/yard/event/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Corvette Yard"},"event_types":["alert","detection"],"name":"Event","state_topic":"corvette/yard/event","unique_id":"corvette:yard:event"}"#,
        ),
        (
            "homeassistant/image/yard/snapshot/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Corvette Yard"},"image_topic":"corvette/yard/snapshot","name":"Snapshot","unique_id":"corvette:yard:snapshot"}"#,
        ),
        (
            "homeassistant/sensor/corvette/dropped/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["corvette"],"manufacturer":"Corvette","name":"Corvette NVR"},"entity_category":"diagnostic","name":"Dropped messages","state_class":"total_increasing","state_topic":"corvette/stats","unique_id":"corvette:nvr:dropped","value_template":"{{ value_json.dropped }}"}"#,
        ),
    ];
    let published = configs(&broker);
    assert_eq!(published.len(), 9);
    for (topic, payload) in golden {
        let found = published
            .iter()
            .find(|(published_topic, _)| published_topic == topic);
        let Some((_, published_payload)) = found else {
            panic!("config {topic} was never published");
        };
        assert_eq!(published_payload, payload, "config {topic}");
    }
    handle.stop().await;
}

#[tokio::test]
async fn discovery_switch_omits_the_command_topic_when_commands_are_off() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("discovery burst", || configs(&broker).len() >= 5).await;
    let published = configs(&broker);
    let switch = published
        .iter()
        .find(|(topic, _)| topic == "homeassistant/switch/front/enabled/config")
        .expect("switch config");
    assert_eq!(
        switch.1,
        r#"{"availability_topic":"corvette/available","device":{"identifiers":["front"],"manufacturer":"Corvette","name":"Corvette front"},"name":"Camera on","payload_off":"OFF","payload_on":"ON","state_off":"OFF","state_on":"ON","state_topic":"corvette/front/enabled/state","unique_id":"corvette:front:enabled"}"#
    );
    handle.stop().await;
}

#[tokio::test]
async fn the_nvr_sensor_config_publishes_retained_with_exact_bytes_on_every_connect() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let sensor_topic = "homeassistant/sensor/corvette/dropped/config";
    let golden = r#"{"availability_topic":"corvette/available","device":{"identifiers":["corvette"],"manufacturer":"Corvette","name":"Corvette NVR"},"entity_category":"diagnostic","name":"Dropped messages","state_class":"total_increasing","state_topic":"corvette/stats","unique_id":"corvette:nvr:dropped","value_template":"{{ value_json.dropped }}"}"#;
    let at_birth = publishes_on(&broker, sensor_topic);
    assert_eq!(at_birth.len(), 1);
    assert!(at_birth[0].retain);
    assert_eq!(at_birth[0].qos, QoS::AtLeastOnce);
    assert_eq!(
        String::from_utf8(at_birth[0].payload.clone()).expect("utf-8 payload"),
        golden
    );
    // The next publish the broker sees ends the connection, forcing a reconnect.
    broker.set_close_after_publish(true);
    updates
        .send(StateUpdate::Occupancy {
            camera: "front".to_string(),
            occupied: true,
        })
        .await
        .expect("occupancy accepted");
    wait_until("second connect", || broker.record().connects.len() >= 2).await;
    broker.set_close_after_publish(false);
    wait_until("sensor republish", || {
        publishes_on(&broker, sensor_topic).len() >= 2
    })
    .await;
    let republished = publishes_on(&broker, sensor_topic);
    assert_eq!(republished[1].payload, golden.as_bytes());
    assert!(republished[1].retain);
    assert_eq!(republished[1].qos, QoS::AtLeastOnce);
    handle.stop().await;
}

#[tokio::test]
async fn the_nvr_sensor_config_is_published_with_no_cameras() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, Vec::new(), false);
    wait_until("sensor config", || {
        !publishes_on(&broker, "homeassistant/sensor/corvette/dropped/config").is_empty()
    })
    .await;
    let configs = publishes_on(&broker, "homeassistant/sensor/corvette/dropped/config");
    assert_eq!(configs.len(), 1);
    assert!(configs[0].retain);
    assert_eq!(configs[0].qos, QoS::AtLeastOnce);
    handle.stop().await;
}

#[tokio::test]
async fn every_config_carries_a_unique_id_and_a_device() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, vec![camera("front", true)], true);
    wait_until("discovery burst", || configs(&broker).len() >= 5).await;
    for (topic, payload) in configs(&broker) {
        assert!(
            payload.contains("\"unique_id\""),
            "{topic} has no unique_id"
        );
        assert!(payload.contains("\"device\""), "{topic} has no device");
    }
    handle.stop().await;
}

#[tokio::test]
async fn nothing_published_leaks_the_broker_credentials() {
    let broker = FakeBroker::start().expect("broker");
    let (tx, rx) = mpsc::channel(16);
    let control = Arc::new(MockControl::new());
    let mut settings = settings_for(&broker, vec![camera("front", true)], true);
    settings.broker.username = Some("canary-user".to_string());
    settings.broker.password = Some("canary-password".to_string());
    let handle = Service::start(settings, control, rx);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    for publish in broker.record().publishes {
        assert!(
            !String::from_utf8_lossy(&publish.payload).contains("canary"),
            "payload leaked credentials"
        );
        assert!(
            !publish.topic.contains("canary"),
            "topic leaked credentials"
        );
    }
    drop(tx);
    handle.stop().await;
}

#[tokio::test]
async fn state_topics_publish_on_connect_and_on_every_update() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let enabled = publishes_on(&broker, "corvette/front/enabled/state");
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled[0].payload, b"ON");
    assert!(enabled[0].retain);
    let occupancy = publishes_on(&broker, "corvette/front/occupancy");
    assert_eq!(occupancy.len(), 1);
    assert_eq!(occupancy[0].payload, b"OFF");
    assert!(occupancy[0].retain);
    updates
        .send(StateUpdate::Occupancy {
            camera: "front".to_string(),
            occupied: true,
        })
        .await
        .expect("occupancy accepted");
    wait_until("occupancy republish", || {
        publishes_on(&broker, "corvette/front/occupancy").len() >= 2
    })
    .await;
    let occupancy = publishes_on(&broker, "corvette/front/occupancy");
    assert_eq!(occupancy[1].payload, b"ON");
    updates
        .send(StateUpdate::Enabled {
            camera: "front".to_string(),
            enabled: false,
        })
        .await
        .expect("enabled accepted");
    wait_until("enabled republish", || {
        publishes_on(&broker, "corvette/front/enabled/state").len() >= 2
    })
    .await;
    let enabled = publishes_on(&broker, "corvette/front/enabled/state");
    assert_eq!(enabled[1].payload, b"OFF");
    handle.stop().await;
}

#[tokio::test]
async fn an_update_for_an_unknown_camera_is_counted_and_ignored() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let before = broker.record().publishes.len();
    updates
        .send(StateUpdate::Enabled {
            camera: "ghost".to_string(),
            enabled: false,
        })
        .await
        .expect("ghost accepted");
    wait_until("unknown-camera counter", || {
        handle.counters().unknown_updates == 1
    })
    .await;
    assert_eq!(broker.record().publishes.len(), before);
    handle.stop().await;
}

#[tokio::test]
async fn event_and_snapshot_updates_for_an_unknown_camera_are_counted_and_dropped() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let before = broker.record().publishes.len();
    updates
        .send(StateUpdate::Event {
            camera: "ghost".to_string(),
            payload: b"{\"event_type\":\"alert\"}".to_vec(),
        })
        .await
        .expect("event accepted");
    updates
        .send(StateUpdate::Snapshot {
            camera: "ghost".to_string(),
            jpeg: vec![0xFF, 0xD8, 0x01],
        })
        .await
        .expect("snapshot accepted");
    wait_until("unknown-camera counter", || {
        handle.counters().unknown_updates == 2
    })
    .await;
    assert_eq!(broker.record().publishes.len(), before);
    handle.stop().await;
}

#[tokio::test]
async fn an_event_publishes_at_qos_0_by_default_not_retained_with_the_exact_bytes() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let payload = br#"{"event_type":"alert","type":"new","id":"7","camera":"front"}"#;
    updates
        .send(StateUpdate::Event {
            camera: "front".to_string(),
            payload: payload.to_vec(),
        })
        .await
        .expect("event accepted");
    wait_until("event publish", || {
        !publishes_on(&broker, "corvette/front/event").is_empty()
    })
    .await;
    let events = publishes_on(&broker, "corvette/front/event");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload, payload);
    assert!(!events[0].retain);
    assert_eq!(events[0].qos, QoS::AtMostOnce);
    handle.stop().await;
}

#[tokio::test]
async fn an_event_publishes_at_qos_1_when_the_table_sets_event_qos_1() {
    let broker = FakeBroker::start().expect("broker");
    let mut settings = settings_for(&broker, vec![camera("front", true)], false);
    settings.event_qos = 1;
    let (tx, rx) = mpsc::channel(16);
    let control = Arc::new(MockControl::new());
    let handle = Service::start(settings, control, rx);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    tx.send(StateUpdate::Event {
        camera: "front".to_string(),
        payload: b"{\"event_type\":\"alert\"}".to_vec(),
    })
    .await
    .expect("event accepted");
    wait_until("event publish", || {
        !publishes_on(&broker, "corvette/front/event").is_empty()
    })
    .await;
    let events = publishes_on(&broker, "corvette/front/event");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].qos, QoS::AtLeastOnce);
    assert!(!events[0].retain);
    drop(tx);
    handle.stop().await;
}

#[tokio::test]
async fn a_snapshot_publishes_at_qos_0_retained_with_the_exact_bytes() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xE0, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00];
    updates
        .send(StateUpdate::Snapshot {
            camera: "front".to_string(),
            jpeg: jpeg.clone(),
        })
        .await
        .expect("snapshot accepted");
    wait_until("snapshot publish", || {
        !publishes_on(&broker, "corvette/front/snapshot").is_empty()
    })
    .await;
    let snapshots = publishes_on(&broker, "corvette/front/snapshot");
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].payload, jpeg);
    assert!(snapshots[0].retain);
    assert_eq!(snapshots[0].qos, QoS::AtMostOnce);
    handle.stop().await;
}

#[tokio::test]
async fn an_oversize_snapshot_is_skipped_and_counted() {
    let broker = FakeBroker::start().expect("broker");
    let mut settings = settings_for(&broker, vec![camera("front", true)], false);
    settings.max_snapshot_bytes = 8;
    let (tx, rx) = mpsc::channel(16);
    let control = Arc::new(MockControl::new());
    let handle = Service::start(settings, control, rx);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    tx.send(StateUpdate::Snapshot {
        camera: "front".to_string(),
        jpeg: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x01, 0x02, 0x03],
    })
    .await
    .expect("snapshot accepted");
    wait_until("skipped-snapshot counter", || {
        handle.counters().skipped_snapshots == 1
    })
    .await;
    assert!(publishes_on(&broker, "corvette/front/snapshot").is_empty());
    drop(tx);
    handle.stop().await;
}

async fn send_picture(updates: &mpsc::Sender<StateUpdate>, camera: &str, len: usize) {
    let mut jpeg = vec![0u8; len];
    jpeg[..2].copy_from_slice(&JPEG_START);
    updates
        .send(StateUpdate::Snapshot {
            camera: camera.to_string(),
            jpeg,
        })
        .await
        .expect("picture accepted");
}

#[tokio::test]
async fn a_picture_at_the_packet_bound_under_the_key_publishes_and_one_byte_more_is_skipped() {
    let broker = FakeBroker::start().expect("broker");
    let mut settings = settings_for(&broker, vec![camera("front", true)], false);
    settings.max_snapshot_bytes = 200;
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start(settings, Arc::new(MockControl::new()), rx);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    // Overhead here: header 1 + remaining length 2 + topic length field 2 + topic 23.
    let topic = "corvette/front/snapshot";
    let boundary = 200 - (topic.len() + 5);
    assert!(topic.len() + 2 + boundary > 127 && topic.len() + 2 + boundary < 16_384);
    send_picture(&tx, "front", boundary).await;
    wait_until("publish", || !publishes_on(&broker, topic).is_empty()).await;
    send_picture(&tx, "front", boundary + 1).await;
    wait_until("skip", || handle.counters().skipped_snapshots == 1).await;
    drop(tx);
    handle.stop().await;
}

#[tokio::test]
async fn the_one_mebibyte_ceiling_governs_a_snapshot_key_above_it() {
    let broker = FakeBroker::start().expect("broker");
    let mut settings = settings_for(&broker, vec![camera("front", true)], false);
    settings.max_snapshot_bytes = 16_777_216;
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start(settings, Arc::new(MockControl::new()), rx);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    // Ceiling here: header 1 + remaining length 3 + topic length field 2 + topic 23.
    let topic = "corvette/front/snapshot";
    let boundary = 1_048_576 - (topic.len() + 6);
    send_picture(&tx, "front", boundary + 1).await;
    wait_until("skip", || handle.counters().skipped_snapshots == 1).await;
    drop(tx);
    handle.stop().await;
}

#[tokio::test]
async fn a_long_prefix_and_camera_shift_the_packet_bound_by_their_length() {
    let broker = FakeBroker::start().expect("broker");
    let prefix = "corvette/site/west/annex";
    let long = "long_camera_name_01";
    let mut settings = settings_for(&broker, vec![camera(long, true)], false);
    settings.prefix = prefix.to_string();
    settings.max_snapshot_bytes = 400;
    let (tx, rx) = mpsc::channel(16);
    let handle = Service::start(settings, Arc::new(MockControl::new()), rx);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let topic = format!("{prefix}/{long}/snapshot");
    assert_eq!(topic.len(), 53);
    let boundary = 400 - (topic.len() + 5);
    assert_eq!(boundary, 342);
    let short = "corvette/front/snapshot";
    assert_eq!(400 - (short.len() + 5) - boundary, topic.len() - 23);
    send_picture(&tx, long, boundary).await;
    wait_until("publish", || !publishes_on(&broker, &topic).is_empty()).await;
    send_picture(&tx, long, boundary + 1).await;
    wait_until("skip", || handle.counters().skipped_snapshots == 1).await;
    assert_eq!(publishes_on(&broker, &topic).len(), 1);
    drop(tx);
    handle.stop().await;
}

#[test]
fn the_packet_length_function_matches_the_encoder_at_remaining_length_boundaries() {
    let topic = "corvette/front/snapshot";
    // Remaining length = 2 + topic + payload: the varint width switches at 128 and 16_384.
    for payload_len in [102usize, 103, 16_358, 16_359] {
        let wire = packet::encode(&Packet::Publish(Publish {
            topic: topic.to_string(),
            payload: vec![0xFF; payload_len],
            qos: QoS::AtMostOnce,
            retain: true,
            dup: false,
            packet_id: None,
        }))
        .expect("packet encodes");
        let expected = snapshot_packet_len("corvette", "front", payload_len);
        assert_eq!(wire.len(), expected);
    }
}

#[tokio::test]
async fn a_non_jpeg_payload_is_skipped_and_counted_as_invalid() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    updates
        .send(StateUpdate::Snapshot {
            camera: "front".to_string(),
            jpeg: vec![0x89, 0x50, 0x4E, 0x47],
        })
        .await
        .expect("snapshot accepted");
    wait_until("invalid-snapshot counter", || {
        handle.counters().invalid_snapshots == 1
    })
    .await;
    assert!(publishes_on(&broker, "corvette/front/snapshot").is_empty());
    handle.stop().await;
}

#[tokio::test]
async fn switching_a_camera_off_clears_its_snapshot_with_an_empty_retained_payload() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    updates
        .send(StateUpdate::Snapshot {
            camera: "front".to_string(),
            jpeg: vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x43],
        })
        .await
        .expect("snapshot accepted");
    wait_until("snapshot publish", || {
        !publishes_on(&broker, "corvette/front/snapshot").is_empty()
    })
    .await;
    updates
        .send(StateUpdate::Enabled {
            camera: "front".to_string(),
            enabled: false,
        })
        .await
        .expect("enabled accepted");
    wait_until("snapshot clear", || {
        publishes_on(&broker, "corvette/front/snapshot").len() >= 2
    })
    .await;
    let snapshots = publishes_on(&broker, "corvette/front/snapshot");
    assert!(snapshots[1].payload.is_empty());
    assert!(snapshots[1].retain);
    assert_eq!(snapshots[1].qos, QoS::AtMostOnce);
    handle.stop().await;
}

#[tokio::test]
async fn a_reconnect_republishes_the_last_snapshot_retained() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let jpeg: Vec<u8> = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46];
    updates
        .send(StateUpdate::Snapshot {
            camera: "front".to_string(),
            jpeg: jpeg.clone(),
        })
        .await
        .expect("snapshot accepted");
    wait_until("snapshot publish", || {
        !publishes_on(&broker, "corvette/front/snapshot").is_empty()
    })
    .await;
    // The next publish the broker sees ends the connection, forcing a reconnect.
    broker.set_close_after_publish(true);
    updates
        .send(StateUpdate::Occupancy {
            camera: "front".to_string(),
            occupied: true,
        })
        .await
        .expect("occupancy accepted");
    wait_until("second connect", || broker.record().connects.len() >= 2).await;
    broker.set_close_after_publish(false);
    wait_until("snapshot republish", || {
        publishes_on(&broker, "corvette/front/snapshot").len() >= 2
    })
    .await;
    let snapshots = publishes_on(&broker, "corvette/front/snapshot");
    assert_eq!(snapshots[1].payload, jpeg);
    assert!(snapshots[1].retain);
    handle.stop().await;
}

#[tokio::test]
async fn a_second_snapshot_replaces_the_first_in_the_replay_copy() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    let first: Vec<u8> = vec![0xFF, 0xD8, 0x01];
    let second: Vec<u8> = vec![0xFF, 0xD8, 0x02];
    updates
        .send(StateUpdate::Snapshot {
            camera: "front".to_string(),
            jpeg: first,
        })
        .await
        .expect("first snapshot accepted");
    wait_until("first snapshot", || {
        !publishes_on(&broker, "corvette/front/snapshot").is_empty()
    })
    .await;
    updates
        .send(StateUpdate::Snapshot {
            camera: "front".to_string(),
            jpeg: second.clone(),
        })
        .await
        .expect("second snapshot accepted");
    wait_until("second snapshot", || {
        publishes_on(&broker, "corvette/front/snapshot").len() >= 2
    })
    .await;
    // End the connection so the next connect replays whatever the copy holds.
    broker.set_close_after_publish(true);
    updates
        .send(StateUpdate::Occupancy {
            camera: "front".to_string(),
            occupied: true,
        })
        .await
        .expect("occupancy accepted");
    wait_until("second connect", || broker.record().connects.len() >= 2).await;
    broker.set_close_after_publish(false);
    wait_until("snapshot replay", || {
        publishes_on(&broker, "corvette/front/snapshot").len() >= 3
    })
    .await;
    sleep(Duration::from_millis(200)).await;
    let snapshots = publishes_on(&broker, "corvette/front/snapshot");
    assert_eq!(
        snapshots.len(),
        3,
        "the replay holds one picture per camera"
    );
    assert_eq!(snapshots[2].payload, second);
    handle.stop().await;
}

#[tokio::test]
async fn a_camera_that_starts_disabled_clears_its_snapshot_topic_at_first_connect() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, vec![camera("front", false)], false);
    wait_until("startup snapshot clear", || {
        !publishes_on(&broker, "corvette/front/snapshot").is_empty()
    })
    .await;
    let snapshots = publishes_on(&broker, "corvette/front/snapshot");
    assert_eq!(snapshots.len(), 1);
    assert!(snapshots[0].payload.is_empty());
    assert!(snapshots[0].retain);
    assert_eq!(snapshots[0].qos, QoS::AtMostOnce);
    handle.stop().await;
}

#[tokio::test]
async fn a_camera_that_starts_enabled_publishes_nothing_on_its_snapshot_topic() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    // The run task publishes one item at a time, so an occupancy publish
    // landing after the birth proves the whole birth set has been handled.
    updates
        .send(StateUpdate::Occupancy {
            camera: "front".to_string(),
            occupied: true,
        })
        .await
        .expect("occupancy accepted");
    wait_until("occupancy republish", || {
        publishes_on(&broker, "corvette/front/occupancy").len() >= 2
    })
    .await;
    assert!(publishes_on(&broker, "corvette/front/snapshot").is_empty());
    handle.stop().await;
}

#[tokio::test]
async fn an_inbound_command_reaches_the_control_as_the_mqtt_user() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, control, _updates) = start(&broker, vec![camera("front", true)], true);
    wait_until("set-topic subscription", || {
        broker.record().subscribes.iter().any(|subscribe| {
            subscribe
                .topics
                .iter()
                .any(|topic| topic.topic == "corvette/front/enabled/set")
        })
    })
    .await;
    let subscribed: Vec<String> = broker
        .record()
        .subscribes
        .iter()
        .flat_map(|subscribe| subscribe.topics.iter().map(|topic| topic.topic.clone()))
        .collect();
    assert!(subscribed.contains(&"homeassistant/status".to_string()));
    assert!(
        subscribed
            .iter()
            .all(|topic| !topic.contains('#') && !topic.contains('+')),
        "wildcard subscription: {subscribed:?}"
    );
    broker.inject_publish("corvette/front/enabled/set", b"ON", QoS::AtLeastOnce, false);
    wait_until("control call", || !control.calls().is_empty()).await;
    assert_eq!(
        control.calls(),
        vec![("front".to_string(), true, "mqtt".to_string())]
    );
    handle.stop().await;
}

#[tokio::test]
async fn a_retained_command_is_ignored_and_counted() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, control, _updates) = start(&broker, vec![camera("front", true)], true);
    wait_until("set-topic subscription", || {
        broker.record().subscribes.iter().any(|subscribe| {
            subscribe
                .topics
                .iter()
                .any(|topic| topic.topic == "corvette/front/enabled/set")
        })
    })
    .await;
    broker.inject_publish("corvette/front/enabled/set", b"ON", QoS::AtLeastOnce, true);
    wait_until("retained-command counter", || {
        handle.counters().ignored_retained == 1
    })
    .await;
    assert!(control.calls().is_empty());
    handle.stop().await;
}

#[tokio::test]
async fn a_mismatched_command_payload_is_ignored_and_counted() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, control, _updates) = start(&broker, vec![camera("front", true)], true);
    wait_until("set-topic subscription", || {
        broker.record().subscribes.iter().any(|subscribe| {
            subscribe
                .topics
                .iter()
                .any(|topic| topic.topic == "corvette/front/enabled/set")
        })
    })
    .await;
    broker.inject_publish("corvette/front/enabled/set", b"on", QoS::AtMostOnce, false);
    wait_until("payload counter", || handle.counters().ignored_payload == 1).await;
    assert!(control.calls().is_empty());
    handle.stop().await;
}

#[tokio::test]
async fn commands_off_never_subscribes_the_set_topics() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, control, _updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("status subscription", || {
        !broker.record().subscribes.is_empty()
    })
    .await;
    let subscribed: Vec<String> = broker
        .record()
        .subscribes
        .iter()
        .flat_map(|subscribe| subscribe.topics.iter().map(|topic| topic.topic.clone()))
        .collect();
    assert_eq!(subscribed, vec!["homeassistant/status".to_string()]);
    broker.inject_publish("corvette/front/enabled/set", b"ON", QoS::AtMostOnce, false);
    sleep(Duration::from_millis(200)).await;
    assert!(control.calls().is_empty());
    assert_eq!(handle.counters(), ServiceCounters::default());
    handle.stop().await;
}

#[tokio::test]
async fn a_failed_control_call_republishes_the_current_state() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, control, _updates) = start(&broker, vec![camera("front", false)], true);
    control.set_outcome(Err(ControlError {
        reason: "camera offline".to_string(),
    }));
    wait_until("set-topic subscription", || {
        broker.record().subscribes.iter().any(|subscribe| {
            subscribe
                .topics
                .iter()
                .any(|topic| topic.topic == "corvette/front/enabled/set")
        })
    })
    .await;
    broker.inject_publish("corvette/front/enabled/set", b"ON", QoS::AtMostOnce, false);
    wait_until("failed-control counter", || {
        handle.counters().failed_controls == 1
    })
    .await;
    wait_until("state republish", || {
        publishes_on(&broker, "corvette/front/enabled/state").len() >= 2
    })
    .await;
    let enabled = publishes_on(&broker, "corvette/front/enabled/state");
    assert_eq!(enabled[1].payload, b"OFF");
    assert!(enabled[1].retain);
    handle.stop().await;
}

fn command_lines(captured: &[corvette_log::Triple], camera: &str) -> Vec<String> {
    let start = format!("{camera}: switch command");
    captured
        .iter()
        .filter(|(_, component, sentence)| {
            *component == corvette_log::Component::Mqtt && sentence.starts_with(&start)
        })
        .map(|(_, _, sentence)| sentence.clone())
        .collect()
}

fn command_line_count(captured: &[corvette_log::Triple], sentence: &str) -> usize {
    captured
        .iter()
        .filter(|(level, component, seen)| {
            *level == corvette_log::Level::Warn
                && *component == corvette_log::Component::Mqtt
                && *seen == sentence
        })
        .count()
}

async fn wait_for_set_subscription(broker: &FakeBroker, camera: &str) {
    let topic = format!("corvette/{camera}/enabled/set");
    wait_until("set-topic subscription", || {
        broker.record().subscribes.iter().any(|subscribe| {
            subscribe
                .topics
                .iter()
                .any(|subscribed| subscribed.topic == topic)
        })
    })
    .await;
}

#[tokio::test]
async fn an_applied_switch_command_logs_one_info_line() {
    let broker = FakeBroker::start().expect("broker");
    let ((), captured) = crate::startup::captured_while(async {
        let (handle, control, _updates) = start(&broker, vec![camera("appliedcam", false)], true);
        wait_for_set_subscription(&broker, "appliedcam").await;
        broker.inject_publish(
            "corvette/appliedcam/enabled/set",
            b"ON",
            QoS::AtLeastOnce,
            false,
        );
        wait_until("control call", || !control.calls().is_empty()).await;
        let lines = command_lines(&corvette_log::captured(), "appliedcam");
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert_eq!(lines, ["appliedcam: switch command on applied".to_string()]);
        handle.stop().await;
    })
    .await;
    let applied: Vec<&corvette_log::Triple> = captured
        .iter()
        .filter(|(_, _, sentence)| sentence == "appliedcam: switch command on applied")
        .collect();
    assert_eq!(
        applied.len(),
        1,
        "the applied line appears once: {captured:?}"
    );
    assert_eq!(applied[0].0, corvette_log::Level::Info);
    assert_eq!(applied[0].1, corvette_log::Component::Mqtt);
}

#[tokio::test]
async fn an_unchanged_switch_command_still_logs_once() {
    let broker = FakeBroker::start().expect("broker");
    let ((), captured) = crate::startup::captured_while(async {
        let (handle, control, _updates) = start(&broker, vec![camera("samecam", true)], true);
        wait_for_set_subscription(&broker, "samecam").await;
        broker.inject_publish(
            "corvette/samecam/enabled/set",
            b"ON",
            QoS::AtLeastOnce,
            false,
        );
        wait_until("control call", || !control.calls().is_empty()).await;
        sleep(Duration::from_millis(200)).await;
        let lines = command_lines(&corvette_log::captured(), "samecam");
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert_eq!(
            lines,
            ["samecam: switch command on unchanged".to_string()],
            "an unchanged command logs once"
        );
        handle.stop().await;
    })
    .await;
    assert_eq!(command_lines(&captured, "samecam").len(), 1);
}

#[tokio::test]
async fn a_refused_switch_command_logs_the_refusal_as_warn() {
    let broker = FakeBroker::start().expect("broker");
    let ((), captured) = crate::startup::captured_while(async {
        let (handle, control, _updates) = start(&broker, vec![camera("refusedcam", false)], true);
        control.set_outcome(Ok(false));
        wait_for_set_subscription(&broker, "refusedcam").await;
        broker.inject_publish(
            "corvette/refusedcam/enabled/set",
            b"ON",
            QoS::AtLeastOnce,
            false,
        );
        wait_until("failed-control counter", || {
            handle.counters().failed_controls == 1
        })
        .await;
        let lines = command_lines(&corvette_log::captured(), "refusedcam");
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert_eq!(
            lines,
            [
                "refusedcam: switch command on applied".to_string(),
                "refusedcam: switch command failed: the camera switch refused".to_string(),
            ]
        );
        handle.stop().await;
    })
    .await;
    assert_eq!(
        command_line_count(
            &captured,
            "refusedcam: switch command failed: the camera switch refused"
        ),
        1,
        "the refusal is one warn line: {captured:?}"
    );
}

#[tokio::test]
async fn a_failed_switch_command_logs_the_failure_reason() {
    let broker = FakeBroker::start().expect("broker");
    let ((), captured) = crate::startup::captured_while(async {
        let (handle, control, _updates) = start(&broker, vec![camera("failedcam", false)], true);
        control.set_outcome(Err(ControlError {
            reason: "the camera is off".to_string(),
        }));
        wait_for_set_subscription(&broker, "failedcam").await;
        broker.inject_publish(
            "corvette/failedcam/enabled/set",
            b"OFF",
            QoS::AtLeastOnce,
            false,
        );
        wait_until("failed-control counter", || {
            handle.counters().failed_controls == 1
        })
        .await;
        let lines = command_lines(&corvette_log::captured(), "failedcam");
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert_eq!(
            lines,
            [
                "failedcam: switch command off unchanged".to_string(),
                "failedcam: switch command failed: the camera is off".to_string(),
            ]
        );
        handle.stop().await;
    })
    .await;
    assert_eq!(
        command_line_count(
            &captured,
            "failedcam: switch command failed: the camera is off"
        ),
        1,
        "the failure is one warn line: {captured:?}"
    );
}

#[tokio::test]
async fn an_unrecognised_payload_logs_a_warn_with_a_short_quoted_token() {
    let broker = FakeBroker::start().expect("broker");
    let ((), captured) = crate::startup::captured_while(async {
        let (handle, control, _updates) = start(&broker, vec![camera("tokencam", true)], true);
        wait_for_set_subscription(&broker, "tokencam").await;
        broker.inject_publish(
            "corvette/tokencam/enabled/set",
            b"on",
            QoS::AtMostOnce,
            false,
        );
        wait_until("first payload counter", || {
            handle.counters().ignored_payload == 1
        })
        .await;
        broker.inject_publish(
            "corvette/tokencam/enabled/set",
            b"on_and_then_some_more",
            QoS::AtMostOnce,
            false,
        );
        wait_until("second payload counter", || {
            handle.counters().ignored_payload == 2
        })
        .await;
        let lines = command_lines(&corvette_log::captured(), "tokencam");
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert_eq!(
            lines,
            [
                "tokencam: switch command refused: payload not ON or OFF, got \"on\"".to_string(),
                "tokencam: switch command refused: payload not ON or OFF, got \"on_and_then_some\""
                    .to_string(),
            ],
            "the token is quoted and at most 16 characters"
        );
        assert!(control.calls().is_empty());
        handle.stop().await;
    })
    .await;
    assert_eq!(
        command_line_count(
            &captured,
            "tokencam: switch command refused: payload not ON or OFF, got \"on_and_then_some\""
        ),
        1,
        "the unrecognised payload is one warn line: {captured:?}"
    );
}

#[tokio::test]
async fn a_retained_command_and_a_state_publish_log_nothing() {
    let broker = FakeBroker::start().expect("broker");
    let ((), captured) = crate::startup::captured_while(async {
        let (handle, control, updates) = start(&broker, vec![camera("quietcam", true)], true);
        wait_for_set_subscription(&broker, "quietcam").await;
        broker.inject_publish(
            "corvette/quietcam/enabled/set",
            b"ON",
            QoS::AtLeastOnce,
            true,
        );
        wait_until("retained-command counter", || {
            handle.counters().ignored_retained == 1
        })
        .await;
        updates
            .send(StateUpdate::Enabled {
                camera: "quietcam".to_string(),
                enabled: false,
            })
            .await
            .expect("state update accepted");
        wait_until("state republish", || {
            publishes_on(&broker, "corvette/quietcam/enabled/state").len() >= 2
        })
        .await;
        broker.inject_publish(
            "corvette/quietcam/enabled/set",
            b"ON",
            QoS::AtLeastOnce,
            false,
        );
        wait_until("control call", || !control.calls().is_empty()).await;
        let lines = command_lines(&corvette_log::captured(), "quietcam");
        assert_eq!(
            lines,
            ["quietcam: switch command on applied".to_string()],
            "the one real command is the only line; replays and state publishes log nothing"
        );
        handle.stop().await;
    })
    .await;
    assert_eq!(command_lines(&captured, "quietcam").len(), 1);
}

#[tokio::test]
async fn three_onlines_in_one_second_republish_once_and_a_later_online_republishes_again() {
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let (tx, rx) = mpsc::channel(16);
    let control = Arc::new(MockControl::new());
    let mut settings = settings_for(&broker, vec![camera("front", false)], false);
    settings.broker.keepalive_secs = 0;
    settings.stats_interval = Duration::from_hours(10);
    let handle = Service::start_with_seed(settings, control, rx, || 10, silent_still_log);
    // A paused runtime only moves the clock on explicit advances or an armed
    // timer; token waits carry no timer so loopback bytes keep flowing.
    await_fresh(&broker, &mut notes, 11).await;
    for _ in 0..3 {
        broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    }
    tokio::time::advance(Duration::from_millis(31)).await;
    await_fresh(&broker, &mut notes, 22).await;
    assert_eq!(fresh_republishes(&broker), 22);
    broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    // The next online inside the 30 s window is deferred to its end, so its
    // republish only lands once the clock passes it.
    tokio::time::advance(Duration::from_secs(61)).await;
    await_fresh(&broker, &mut notes, 33).await;
    assert_eq!(fresh_republishes(&broker), 33);
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn stop_publishes_offline_and_returns_within_two_seconds() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 8).await;
    timeout(Duration::from_secs(2), handle.stop())
        .await
        .expect("stop did not return within 2s");
    // The broker records asynchronously; wait for the offline publish to land.
    wait_until("offline availability publish", || {
        broker.record().publishes.iter().any(|publish| {
            publish.topic == "corvette/available" && publish.payload == b"offline" && publish.retain
        })
    })
    .await;
}

#[tokio::test]
async fn the_stats_payload_matches_the_golden_bytes() {
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let (tx, rx) = mpsc::channel(16);
    let control = Arc::new(MockControl::new());
    let mut settings = settings_for(&broker, vec![camera("front", false)], false);
    settings.broker.keepalive_secs = 0;
    settings.stats_interval = Duration::from_hours(10);
    let handle = Service::start_with_seed(settings, control, rx, || 10, silent_still_log);
    await_fresh(&broker, &mut notes, 11).await;
    tokio::time::advance(Duration::from_hours(10)).await;
    wait_until("stats publish", || {
        !publishes_on(&broker, "corvette/stats").is_empty()
    })
    .await;
    let stats = publishes_on(&broker, "corvette/stats");
    assert_eq!(
        String::from_utf8(stats[0].payload.clone()).expect("utf-8 stats"),
        "{\"published\":11,\"dropped\":0,\"skipped_snapshots\":0,\"invalid_snapshots\":0,\"dropped_events\":0}"
    );
    assert!(stats[0].retain);
    handle.stop().await;
    drop(tx);
}

/// Gates only its first call so a flood queues behind one slow control call.
#[derive(Debug)]
struct GateControl {
    calls: std::sync::atomic::AtomicUsize,
    entered: Mutex<std::sync::mpsc::Sender<()>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl CameraControl for GateControl {
    fn set_enabled(
        &self,
        _camera: &str,
        _enabled: bool,
        _user: &str,
    ) -> Result<bool, ControlError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let _entered = self.entered.lock().expect("entered").send(());
            let _wait = self.release.lock().expect("release").recv();
        }
        Ok(true)
    }
}

#[derive(Debug)]
struct PanickingControl;

impl CameraControl for PanickingControl {
    fn set_enabled(
        &self,
        _camera: &str,
        _enabled: bool,
        _user: &str,
    ) -> Result<bool, ControlError> {
        panic!("control stub exploded");
    }
}

#[tokio::test]
async fn a_command_flood_stops_at_the_queue_bound_and_counts_the_drops() {
    let broker = FakeBroker::start().expect("broker");
    let (tx, rx) = mpsc::channel(16);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let gate = Arc::new(GateControl {
        calls: std::sync::atomic::AtomicUsize::new(0),
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });
    let handle = Service::start(
        settings_for(&broker, vec![camera("front", true)], true),
        gate.clone(),
        rx,
    );
    wait_until("set-topic subscription", || {
        broker.record().subscribes.iter().any(|subscribe| {
            subscribe
                .topics
                .iter()
                .any(|topic| topic.topic == "corvette/front/enabled/set")
        })
    })
    .await;
    for _ in 0..200 {
        broker.inject_publish("corvette/front/enabled/set", b"ON", QoS::AtMostOnce, false);
    }
    wait_until("control gate entered", || entered_rx.try_recv().is_ok()).await;
    let accepted = 1 + CONTROL_QUEUE;
    wait_until("flood counted", || {
        handle.counters().dropped_commands == 200 - accepted as u64
    })
    .await;
    release_tx.send(()).expect("release");
    wait_until("queue drained", || {
        gate.calls.load(std::sync::atomic::Ordering::SeqCst) == accepted
    })
    .await;
    sleep(Duration::from_millis(200)).await;
    assert_eq!(
        gate.calls.load(std::sync::atomic::Ordering::SeqCst),
        accepted,
        "more control calls than the queue bound ran"
    );
    drop(tx);
    handle.stop().await;
}

#[tokio::test]
async fn a_panicking_control_counts_as_a_failed_control_and_republishes() {
    let broker = FakeBroker::start().expect("broker");
    let (tx, rx) = mpsc::channel(16);
    let settings = settings_for(&broker, vec![camera("front", false)], true);
    let handle = Service::start(settings, Arc::new(PanickingControl), rx);
    wait_until("set-topic subscription", || {
        broker.record().subscribes.iter().any(|subscribe| {
            subscribe
                .topics
                .iter()
                .any(|topic| topic.topic == "corvette/front/enabled/set")
        })
    })
    .await;
    broker.inject_publish("corvette/front/enabled/set", b"ON", QoS::AtMostOnce, false);
    wait_until("failed-control counter", || {
        handle.counters().failed_controls == 1
    })
    .await;
    wait_until("state republish", || {
        publishes_on(&broker, "corvette/front/enabled/state").len() >= 2
    })
    .await;
    let enabled = publishes_on(&broker, "corvette/front/enabled/state");
    assert_eq!(enabled[1].payload, b"OFF");
    drop(tx);
    handle.stop().await;
}

#[tokio::test]
async fn a_birth_inside_the_cooldown_window_waits_for_the_window_end() {
    tokio::time::pause();
    let broker = FakeBroker::start().expect("broker");
    let mut notes = broker.publish_notes();
    let (tx, rx) = mpsc::channel(16);
    let mut settings = settings_for(&broker, vec![camera("front", false)], false);
    settings.stats_interval = Duration::ZERO;
    settings.broker.keepalive_secs = 0;
    let handle = Service::start_with_seed(
        settings,
        Arc::new(MockControl::new()),
        rx,
        || 0,
        silent_still_log,
    );
    await_fresh(&broker, &mut notes, 11).await;
    broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    tokio::time::advance(Duration::from_millis(5)).await;
    await_fresh(&broker, &mut notes, 22).await;
    let birth_at = Instant::now();
    broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    // The deferred birth arms one timer at the window end; a parked paused clock
    // jumps to it and no earlier, so the next fresh burst carries that clock.
    await_fresh(&broker, &mut notes, 23).await;
    assert!(
        birth_at.elapsed() >= Duration::from_secs(29),
        "an in-window birth must wait for the window end, landed after {:?}",
        birth_at.elapsed()
    );
    await_fresh(&broker, &mut notes, 33).await;
    assert_eq!(fresh_republishes(&broker), 33);
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn stats_interval_zero_disables_stats_without_panicking() {
    let broker = FakeBroker::start().expect("broker");
    let (tx, rx) = mpsc::channel(16);
    let mut settings = settings_for(&broker, vec![camera("front", true)], false);
    settings.stats_interval = Duration::ZERO;
    let handle = Service::start(settings, Arc::new(MockControl::new()), rx);
    timeout(
        Duration::from_secs(3),
        wait_until("birth burst", || broker.record().publishes.len() >= 8),
    )
    .await
    .expect("the run task died: stats interval zero must not panic");
    sleep(Duration::from_millis(300)).await;
    assert!(publishes_on(&broker, "corvette/stats").is_empty());
    drop(tx);
    handle.stop().await;
}

fn built_config_payload(configs: &[discovery::Config], topic: &str) -> String {
    let found = configs
        .iter()
        .find(|config| config.topic == topic)
        .unwrap_or_else(|| panic!("no config built for {topic}"));
    String::from_utf8(found.payload.clone()).expect("utf-8 payload")
}

#[test]
fn a_quoted_display_name_escapes_into_the_camera_device_name() {
    let front = CameraInfo {
        name: "front_door".to_string(),
        display_name: "Front \"Hall\" Door".to_string(),
        enabled: true,
        alert_labels: Vec::new(),
    };
    let built = discovery::configs(
        "corvette",
        "homeassistant",
        "corvette",
        false,
        &[front],
        true,
    );
    let payload = built_config_payload(&built, "homeassistant/switch/front_door/enabled/config");
    assert!(
        payload.contains(r#""name":"Corvette Front \"Hall\" Door""#),
        "the device name must carry the escaped display name: {payload}"
    );
}

#[test]
fn the_still_image_and_the_switch_each_name_themselves() {
    let built = discovery::configs(
        "corvette",
        "homeassistant",
        "corvette",
        false,
        &[camera("front", true)],
        true,
    );
    let still = built_config_payload(&built, "homeassistant/image/front/still/config");
    assert!(
        still.contains(r#""name":"Still""#),
        "the image entity must name itself Still: {still}"
    );
    let switch = built_config_payload(&built, "homeassistant/switch/front/enabled/config");
    assert!(
        switch.contains(r#""name":"Camera on""#),
        "the switch entity must name itself Camera on: {switch}"
    );
}

#[test]
fn no_discovery_config_is_a_camera_entity_with_or_without_stills() {
    for stills in [false, true] {
        let built = discovery::configs(
            "corvette",
            "homeassistant",
            "corvette",
            false,
            &[camera("front", true)],
            stills,
        );
        let camera_topics: Vec<&str> = built
            .iter()
            .map(|config| config.topic.as_str())
            .filter(|topic| topic.starts_with("homeassistant/camera/"))
            .collect();
        assert!(
            camera_topics.is_empty(),
            "no config publishes a camera entity, stills {stills}: {camera_topics:?}"
        );
    }
}

#[test]
fn the_still_image_config_names_the_still_data_topic_and_unique_id() {
    let built = discovery::configs(
        "corvette",
        "homeassistant",
        "corvette",
        false,
        &[camera("front", true)],
        true,
    );
    let still = built_config_payload(&built, "homeassistant/image/front/still/config");
    assert!(
        still.contains(r#""image_topic":"corvette/front/still""#),
        "the image config carries the still data topic: {still}"
    );
    assert!(
        still.contains(r#""unique_id":"corvette:front:still""#),
        "the image config keeps the still unique id: {still}"
    );
}
