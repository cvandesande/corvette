//! Review transitions publish a retained snapshot before the event that names it, against the fake broker and a stub HTTP backing.
//! Every thread and listener is held by a guard so nothing outlives the test.

use corvette_media_bridge::review_transitions::{ReviewChange, ReviewTransition, review_channel};
use corvette_nvr::mqtt::fake_broker::{FakeBroker, Record};
use corvette_nvr::mqtt::service::{CameraControl, ControlError, ServiceSettings, StateUpdate};
use corvette_nvr::review_publisher;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
const PREFIX: &str = "cvtest";
const EVENT_TOPIC: &str = "cvtest/front/event";
const SNAPSHOT_TOPIC: &str = "cvtest/front/snapshot";
const CONNECT_BUDGET: Duration = Duration::from_secs(6);
const ARRIVE_BUDGET: Duration = Duration::from_secs(8);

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

enum StubMode {
    Jpeg(Vec<u8>),
    Hold(Duration),
    Delayed { body: Vec<u8>, delay: Duration },
}

struct StubBacking {
    addr: String,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StubBacking {
    fn jpeg(body: Vec<u8>) -> Self {
        Self::start(StubMode::Jpeg(body))
    }

    fn hold(hold: Duration) -> Self {
        Self::start(StubMode::Hold(hold))
    }

    /// Answers with the JPEG only after `delay`, long enough to run past the 2 s fetch bound.
    fn delayed(body: Vec<u8>, delay: Duration) -> Self {
        Self::start(StubMode::Delayed { body, delay })
    }

    /// A port with no listener: connecting to it is refused.
    fn refused() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let addr = listener.local_addr().expect("the port").to_string();
        drop(listener);
        addr
    }

    fn start(mode: StubMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the stub binds");
        listener
            .set_nonblocking(true)
            .expect("the stub polls without blocking");
        let addr = listener.local_addr().expect("the stub port").to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _peer)) => {
                        let mut request = [0u8; 1024];
                        let _request_read = stream.read(&mut request);
                        match &mode {
                            StubMode::Jpeg(body) => {
                                let header = format!(
                                    "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
                                    body.len()
                                );
                                let _response_written = stream
                                    .write_all(header.as_bytes())
                                    .and_then(|()| stream.write_all(body));
                            }
                            StubMode::Hold(hold) => std::thread::sleep(*hold),
                            StubMode::Delayed { body, delay } => {
                                std::thread::sleep(*delay);
                                let header = format!(
                                    "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
                                    body.len()
                                );
                                let _response_written = stream
                                    .write_all(header.as_bytes())
                                    .and_then(|()| stream.write_all(body));
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_other) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for StubBacking {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.thread.take() {
            let _joined = worker.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_broker_gets_the_retained_snapshot_before_the_event_that_names_it() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let backing = StubBacking::jpeg(JPEG.to_vec());
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(receiver, updates_tx.clone(), &backing.addr);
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
async fn only_a_new_or_a_raise_to_alert_fetches_a_snapshot() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let backing = StubBacking::jpeg(JPEG.to_vec());
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(receiver, updates_tx.clone(), &backing.addr);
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
        "an update that does not raise to alert fetches nothing"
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
        "the raise fetched, and its event follows the snapshot: {raised:?}"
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
        "only the raise to alert fetched: {seen:?}"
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
async fn a_refusing_backing_still_publishes_the_event_and_counts_the_failure() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let backing_addr = StubBacking::refused();
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(receiver, updates_tx.clone(), &backing_addr);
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
    assert_eq!(seen.len(), 1, "no snapshot without a backing: {seen:?}");
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_request_while_one_is_in_flight_is_skipped_and_counted() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let backing = StubBacking::delayed(JPEG.to_vec(), Duration::from_millis(2500));
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(receiver, updates_tx.clone(), &backing.addr);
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
        "the held fetch delivered nothing yet: {held:?}"
    );
    poll(ARRIVE_BUDGET, || publisher.counters().fetch_failed == 1).await;
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_oversize_snapshot_is_skipped_by_the_service_and_the_event_still_arrives() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let backing = StubBacking::jpeg(JPEG.to_vec());
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 4).await;
    let publisher = review_publisher::spawn(receiver, updates_tx.clone(), &backing.addr);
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
async fn an_empty_backing_skips_snapshots_and_counts_once() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(receiver, updates_tx.clone(), "");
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
    assert_eq!(publisher.counters().backing_unset, 1);
    publisher.stop().await;
    service.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_joins_the_publisher_within_one_tick_while_transitions_keep_arriving() {
    let broker = FakeBroker::start().expect("the fake broker binds");
    let backing = StubBacking::hold(Duration::from_secs(3));
    let (sink, receiver) = review_channel();
    let (updates_tx, service) = start_service(&broker, 1 << 20).await;
    let publisher = review_publisher::spawn(receiver, updates_tx.clone(), &backing.addr);
    let emitter = std::thread::spawn(move || {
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
    let backing = StubBacking::jpeg(JPEG.to_vec());
    let (sink, receiver) = review_channel();
    let (updates_tx, dropped_rx) = mpsc::channel(1);
    drop(dropped_rx);
    let publisher = review_publisher::spawn(receiver, updates_tx, &backing.addr);
    sink.try_emit(transition(ReviewChange::End, 1, "alert", 1000, None));
    poll(ARRIVE_BUDGET, || publisher.counters().updates_dropped == 1).await;
    sink.try_emit(transition(ReviewChange::End, 2, "alert", 1100, None));
    poll(ARRIVE_BUDGET, || publisher.counters().updates_dropped == 2).await;
    publisher.stop().await;
}
