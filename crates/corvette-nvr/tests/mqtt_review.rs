//! Review transitions publish a retained snapshot before the event that names it, against the fake
//! broker and a stub decoder over a fixture window. Every thread is held by a guard.

use corvette_media_bridge::review_transitions::{ReviewChange, ReviewTransition, review_channel};
use corvette_nvr::api_server::window_still::{DECODE_DEADLINE, PictureBytes, WindowStills};
use corvette_nvr::mqtt::fake_broker::{FakeBroker, Record};
use corvette_nvr::mqtt::service::{CameraControl, ControlError, ServiceSettings, StateUpdate};
use corvette_nvr::review_publisher;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
const WINDOW_BYTES: &[u8] = b"fixture window segment";
const PREFIX: &str = "cvtest";
const EVENT_TOPIC: &str = "cvtest/front/event";
const SNAPSHOT_TOPIC: &str = "cvtest/front/snapshot";
const CONNECT_BUDGET: Duration = Duration::from_secs(6);
const ARRIVE_BUDGET: Duration = Duration::from_secs(8);

/// The shell that prints exactly [`JPEG`] after draining stdin.
const PRINT_JPEG: &str = "cat >/dev/null\nprintf '\\377\\330\\377\\340\\000\\020JFIF'";

#[derive(Default)]
struct QuietControl;

impl CameraControl for QuietControl {
    fn set_enabled(
        &self,
        _camera: &str,
        _enabled: bool,
        _user: &str,
    ) -> Result<bool, ControlError> {
        Ok(true)
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "corvette-mqtt-review-{}-{tag}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("stub directory");
    dir
}

fn write_decoder(tag: &str, body: &str) -> PathBuf {
    let path = unique_dir(tag).join("stub.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    path
}

fn window_source(bytes: Option<Vec<u8>>) -> PictureBytes {
    Arc::new(move |_camera| bytes.clone())
}

fn stills(program: &Path, bytes: Option<Vec<u8>>) -> Arc<WindowStills> {
    Arc::new(WindowStills::new(
        program,
        Duration::from_secs(5),
        DECODE_DEADLINE,
        HashMap::new(),
        window_source(bytes),
    ))
}

async fn poll(budget: Duration, mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + budget;
    while !condition() {
        assert!(Instant::now() < end, "condition not met within {budget:?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn transition(
    kind: ReviewChange,
    id: i64,
    severity: &str,
    start_ms: i64,
    end_ms: Option<i64>,
) -> ReviewTransition {
    ReviewTransition {
        kind,
        id,
        camera: "front".to_owned(),
        severity: severity.to_owned(),
        start_ms,
        end_ms,
        labels: vec!["person".to_owned()],
        zones: vec!["yard".to_owned()],
    }
}

async fn start_service(
    broker: &FakeBroker,
    max_snapshot_bytes: usize,
) -> (
    mpsc::Sender<StateUpdate>,
    corvette_nvr::mqtt::service::ServiceHandle,
) {
    let settings = ServiceSettings {
        prefix: PREFIX.to_owned(),
        discovery_prefix: "homeassistant".to_owned(),
        client_id: "cvtest".to_owned(),
        commands: false,
        stats_interval: Duration::from_hours(1),
        max_snapshot_bytes,
        event_qos: 0,
        still_interval: Duration::ZERO,
        stills: None,
        broker: corvette_nvr::mqtt::client::Settings {
            broker_addr: broker.addr(),
            ..Default::default()
        },
        cameras: vec![corvette_nvr::mqtt::service::CameraInfo {
            name: "front".to_owned(),
            display_name: "Front".to_owned(),
            enabled: true,
        }],
    };
    let (updates_tx, updates_rx) = mpsc::channel(256);
    let service =
        corvette_nvr::mqtt::service::Service::start(settings, Arc::new(QuietControl), updates_rx);
    poll(CONNECT_BUDGET, || {
        broker
            .record()
            .subscribes
            .iter()
            .any(|s| s.topics.iter().any(|t| t.topic == "homeassistant/status"))
    })
    .await;
    (updates_tx, service)
}

fn camera_publishes(record: &Record) -> Vec<(String, Vec<u8>, bool)> {
    record
        .publishes
        .iter()
        .filter(|p| p.topic == EVENT_TOPIC || p.topic == SNAPSHOT_TOPIC)
        .map(|p| (p.topic.clone(), p.payload.clone(), p.retain))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_broker_gets_the_retained_snapshot_before_the_event_that_names_it() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let decoder = write_decoder("snapshot", PRINT_JPEG);
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(
        receiver,
        updates_tx.clone(),
        stills(&decoder, Some(WINDOW_BYTES.to_vec())),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "alert", 1500, None));
    let expected = b"{\"event_type\":\"alert\",\"type\":\"new\",\"id\":7,\"camera\":\"front\",\"start\":1.5,\"end\":null,\"labels\":[\"person\"],\"zones\":[\"yard\"]}";
    poll(ARRIVE_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .any(|p| p.topic == EVENT_TOPIC)
    })
    .await;
    let seen = camera_publishes(&broker.record());
    assert_eq!(
        seen,
        vec![
            (SNAPSHOT_TOPIC.to_owned(), JPEG.to_vec(), true),
            (EVENT_TOPIC.to_owned(), expected.to_vec(), false),
        ]
    );
    assert_eq!(publisher.counters().fetch_failed, 0);
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_new_or_a_raise_to_alert_captures_a_snapshot() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let decoder = write_decoder("raise", PRINT_JPEG);
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(
        receiver,
        updates_tx.clone(),
        stills(&decoder, Some(WINDOW_BYTES.to_vec())),
    );
    sink.try_emit(transition(ReviewChange::Update, 9, "detection", 1500, None));
    poll(ARRIVE_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .any(|p| p.topic == EVENT_TOPIC)
    })
    .await;
    assert!(
        camera_publishes(&broker.record())
            .iter()
            .all(|(topic, _, _)| topic == EVENT_TOPIC),
        "an update that does not raise to alert captures nothing"
    );
    sink.try_emit(transition(ReviewChange::Update, 9, "alert", 1500, None));
    poll(ARRIVE_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .any(|p| p.topic == SNAPSHOT_TOPIC)
    })
    .await;
    let raised = camera_publishes(&broker.record());
    assert_eq!(
        raised[1].0, SNAPSHOT_TOPIC,
        "the raise captured, and its event follows the snapshot: {raised:?}"
    );
    sink.try_emit(transition(ReviewChange::End, 9, "alert", 1500, Some(2500)));
    poll(ARRIVE_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .filter(|p| p.topic == EVENT_TOPIC)
            .count()
            == 3
    })
    .await;
    let seen = camera_publishes(&broker.record());
    assert_eq!(
        seen.iter()
            .filter(|(topic, _, _)| topic == SNAPSHOT_TOPIC)
            .count(),
        1,
        "only the raise to alert captured: {seen:?}"
    );
    let last_event = &seen
        .iter()
        .rfind(|(topic, _, _)| topic == EVENT_TOPIC)
        .expect("three events")
        .1;
    assert!(
        String::from_utf8_lossy(last_event).contains("\"end\":2.5"),
        "the end carries its close time: {:?}",
        String::from_utf8_lossy(last_event)
    );
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_window_without_a_segment_still_publishes_the_event_and_counts_the_failure() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(
        receiver,
        updates_tx.clone(),
        stills(Path::new("ffmpeg"), None),
    );
    sink.try_emit(transition(ReviewChange::New, 3, "alert", 1500, None));
    poll(ARRIVE_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .any(|p| p.topic == EVENT_TOPIC)
    })
    .await;
    poll(ARRIVE_BUDGET, || publisher.counters().fetch_failed == 1).await;
    let seen = camera_publishes(&broker.record());
    assert_eq!(seen.len(), 1, "no snapshot without a segment: {seen:?}");
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_capture_while_one_is_in_flight_is_skipped_and_counted() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let decoder = write_decoder("in-flight", "cat >/dev/null\nsleep 2.5");
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(
        receiver,
        updates_tx.clone(),
        stills(&decoder, Some(WINDOW_BYTES.to_vec())),
    );
    sink.try_emit(transition(ReviewChange::New, 1, "alert", 1000, None));
    sink.try_emit(transition(ReviewChange::New, 2, "alert", 1100, None));
    poll(ARRIVE_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .filter(|p| p.topic == EVENT_TOPIC)
            .count()
            == 2
    })
    .await;
    assert_eq!(publisher.counters().in_flight_skipped, 1);
    let held = camera_publishes(&broker.record());
    assert!(
        held.iter().all(|(topic, _, _)| topic == EVENT_TOPIC),
        "the held capture delivered nothing yet: {held:?}"
    );
    poll(ARRIVE_BUDGET, || publisher.counters().fetch_failed == 1).await;
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversize_snapshot_is_skipped_by_the_service_and_the_event_still_arrives() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let decoder = write_decoder("oversize", PRINT_JPEG);
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 4).await;
    let publisher = review_publisher::spawn(
        receiver,
        updates_tx.clone(),
        stills(&decoder, Some(WINDOW_BYTES.to_vec())),
    );
    sink.try_emit(transition(ReviewChange::New, 5, "alert", 1500, None));
    poll(ARRIVE_BUDGET, || {
        broker
            .record()
            .publishes
            .iter()
            .any(|p| p.topic == EVENT_TOPIC)
    })
    .await;
    assert_eq!(service.counters().skipped_snapshots, 1);
    let seen = camera_publishes(&broker.record());
    assert_eq!(seen.len(), 1, "only the event was published: {seen:?}");
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_joins_the_publisher_within_one_tick_while_transitions_keep_arriving() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let decoder = write_decoder("hold", "cat >/dev/null\nsleep 3\nprintf '\\377\\330\\377'");
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(
        receiver,
        updates_tx.clone(),
        stills(&decoder, Some(WINDOW_BYTES.to_vec())),
    );
    let emitter: JoinHandle<()> = std::thread::spawn(move || {
        for id in 0..500 {
            sink.try_emit(transition(ReviewChange::New, id, "alert", 1000, None));
        }
    });
    let started = Instant::now();
    publisher.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the join must land within one drain window"
    );
    emitter.join().expect("the emitter ends");
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_updates_channel_counts_drops_without_stalling_the_publisher() {
    let decoder = write_decoder("closed-updates", PRINT_JPEG);
    let (sink, receiver) = review_channel();
    let (updates_tx, dropped_rx) = mpsc::channel(1);
    drop(dropped_rx);
    let publisher = review_publisher::spawn(
        receiver,
        updates_tx,
        stills(&decoder, Some(WINDOW_BYTES.to_vec())),
    );
    sink.try_emit(transition(ReviewChange::End, 1, "alert", 1000, None));
    poll(ARRIVE_BUDGET, || publisher.counters().updates_dropped == 1).await;
    sink.try_emit(transition(ReviewChange::End, 2, "alert", 1100, None));
    poll(ARRIVE_BUDGET, || publisher.counters().updates_dropped == 2).await;
    publisher.stop().await;
}
