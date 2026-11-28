use super::*;
use crate::client::Settings;
use crate::fake_broker::FakeBroker;
use crate::packet::{Publish, QoS};
use std::sync::Mutex;
use tokio::time::{Duration, sleep, timeout};

fn camera(name: &str, enabled: bool) -> CameraInfo {
    CameraInfo {
        name: name.to_string(),
        display_name: name.to_string(),
        enabled,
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
    wait_until("birth burst", || broker.record().publishes.len() >= 7).await;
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
    };
    let yard = CameraInfo {
        name: "yard".to_string(),
        display_name: "Yard".to_string(),
        enabled: false,
    };
    let (handle, _control, _updates) = start(&broker, vec![front, yard], true);
    wait_until("discovery burst", || configs(&broker).len() >= 8).await;
    let golden: Vec<(&str, &str)> = vec![
        (
            "homeassistant/switch/front_door/enabled/config",
            r#"{"availability_topic":"corvette/available","command_topic":"corvette/front_door/enabled/set","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Front \"Hall\" Door"},"payload_off":"OFF","payload_on":"ON","state_off":"OFF","state_on":"ON","state_topic":"corvette/front_door/enabled/state","unique_id":"corvette:front_door:enabled"}"#,
        ),
        (
            "homeassistant/binary_sensor/front_door/occupancy/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Front \"Hall\" Door"},"device_class":"occupancy","state_topic":"corvette/front_door/occupancy","unique_id":"corvette:front_door:occupancy"}"#,
        ),
        (
            "homeassistant/event/front_door/event/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Front \"Hall\" Door"},"event_types":["alert","detection"],"state_topic":"corvette/front_door/event","unique_id":"corvette:front_door:event"}"#,
        ),
        (
            "homeassistant/image/front_door/snapshot/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["front_door"],"manufacturer":"Corvette","name":"Front \"Hall\" Door"},"image_topic":"corvette/front_door/snapshot","unique_id":"corvette:front_door:snapshot"}"#,
        ),
        (
            "homeassistant/switch/yard/enabled/config",
            r#"{"availability_topic":"corvette/available","command_topic":"corvette/yard/enabled/set","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Yard"},"payload_off":"OFF","payload_on":"ON","state_off":"OFF","state_on":"ON","state_topic":"corvette/yard/enabled/state","unique_id":"corvette:yard:enabled"}"#,
        ),
        (
            "homeassistant/binary_sensor/yard/occupancy/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Yard"},"device_class":"occupancy","state_topic":"corvette/yard/occupancy","unique_id":"corvette:yard:occupancy"}"#,
        ),
        (
            "homeassistant/event/yard/event/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Yard"},"event_types":["alert","detection"],"state_topic":"corvette/yard/event","unique_id":"corvette:yard:event"}"#,
        ),
        (
            "homeassistant/image/yard/snapshot/config",
            r#"{"availability_topic":"corvette/available","device":{"identifiers":["yard"],"manufacturer":"Corvette","name":"Yard"},"image_topic":"corvette/yard/snapshot","unique_id":"corvette:yard:snapshot"}"#,
        ),
    ];
    let published = configs(&broker);
    assert_eq!(published.len(), 8);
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
    wait_until("discovery burst", || configs(&broker).len() >= 4).await;
    let published = configs(&broker);
    let switch = published
        .iter()
        .find(|(topic, _)| topic == "homeassistant/switch/front/enabled/config")
        .expect("switch config");
    assert_eq!(
        switch.1,
        r#"{"availability_topic":"corvette/available","device":{"identifiers":["front"],"manufacturer":"Corvette","name":"front"},"payload_off":"OFF","payload_on":"ON","state_off":"OFF","state_on":"ON","state_topic":"corvette/front/enabled/state","unique_id":"corvette:front:enabled"}"#
    );
    handle.stop().await;
}

#[tokio::test]
async fn every_config_carries_a_unique_id_and_a_device() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, vec![camera("front", true)], true);
    wait_until("discovery burst", || configs(&broker).len() >= 4).await;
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
    wait_until("birth burst", || broker.record().publishes.len() >= 7).await;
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
    wait_until("birth burst", || broker.record().publishes.len() >= 7).await;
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
    wait_until("birth burst", || broker.record().publishes.len() >= 7).await;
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
    let handle = Service::start_with_seed(settings, control, rx, || 10);
    // A paused runtime only moves the clock on explicit advances or an armed
    // timer; token waits carry no timer so loopback bytes keep flowing.
    await_fresh(&broker, &mut notes, 7).await;
    for _ in 0..3 {
        broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    }
    tokio::time::advance(Duration::from_millis(31)).await;
    await_fresh(&broker, &mut notes, 14).await;
    assert_eq!(fresh_republishes(&broker), 14);
    broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    // The next online inside the 30 s window is deferred to its end, so its
    // republish only lands once the clock passes it.
    tokio::time::advance(Duration::from_secs(61)).await;
    await_fresh(&broker, &mut notes, 21).await;
    assert_eq!(fresh_republishes(&broker), 21);
    handle.stop().await;
    drop(tx);
}

#[tokio::test]
async fn stop_publishes_offline_and_returns_within_two_seconds() {
    let broker = FakeBroker::start().expect("broker");
    let (handle, _control, _updates) = start(&broker, vec![camera("front", true)], false);
    wait_until("birth burst", || broker.record().publishes.len() >= 7).await;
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
async fn stats_publish_carries_the_published_and_dropped_counts() {
    let broker = FakeBroker::start().expect("broker");
    let mut settings = settings_for(&broker, vec![camera("front", true)], false);
    settings.stats_interval = Duration::from_millis(100);
    let (tx, rx) = mpsc::channel(16);
    let control = Arc::new(MockControl::new());
    let handle = Service::start(settings, control, rx);
    wait_until("stats publish", || {
        !publishes_on(&broker, "corvette/stats").is_empty()
    })
    .await;
    let stats = publishes_on(&broker, "corvette/stats");
    let payload = String::from_utf8(stats[0].payload.clone()).expect("utf-8 stats");
    assert!(
        payload.starts_with("{\"published\":"),
        "stats payload: {payload}"
    );
    assert!(payload.contains("\"dropped\":"), "stats payload: {payload}");
    assert!(stats[0].retain);
    drop(tx);
    handle.stop().await;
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
    let handle = Service::start_with_seed(settings, Arc::new(MockControl::new()), rx, || 0);
    await_fresh(&broker, &mut notes, 7).await;
    broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    tokio::time::advance(Duration::from_millis(5)).await;
    await_fresh(&broker, &mut notes, 14).await;
    let birth_at = Instant::now();
    broker.inject_publish("homeassistant/status", b"online", QoS::AtMostOnce, false);
    // The deferred birth arms one timer at the window end; a parked paused clock
    // jumps to it and no earlier, so the next fresh burst carries that clock.
    await_fresh(&broker, &mut notes, 15).await;
    assert!(
        birth_at.elapsed() >= Duration::from_secs(29),
        "an in-window birth must wait for the window end, landed after {:?}",
        birth_at.elapsed()
    );
    await_fresh(&broker, &mut notes, 21).await;
    assert_eq!(fresh_republishes(&broker), 21);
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
        wait_until("birth burst", || broker.record().publishes.len() >= 7),
    )
    .await
    .expect("the run task died: stats interval zero must not panic");
    sleep(Duration::from_millis(300)).await;
    assert!(publishes_on(&broker, "corvette/stats").is_empty());
    drop(tx);
    handle.stop().await;
}
