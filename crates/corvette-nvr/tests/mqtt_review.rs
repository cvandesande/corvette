//! The review publisher writes a new review's picture, queues the snapshot from it and then the event, in that order, and keeps writing pictures with no update queue at all.
//! Tests drive the real publisher thread against a real review channel, frame ring, storage root and update queue, encoding through the real ffmpeg child.

use corvette_media_bridge::review_picture::picture_path;
use corvette_media_bridge::review_transitions::{ReviewChange, ReviewTransition, review_channel};
use corvette_nvr::detect::{FrameRing, RingFrame, RingObject};
use corvette_nvr::mqtt::service::{StateUpdate, snapshot_packet_len};
use corvette_nvr::review_picture::{Mark, draw_marks, encode_jpeg, shrink_jpeg};
use corvette_nvr::review_publisher;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const PREFIX: &str = "cvtest";
const CAMERA: &str = "front";
const WIDTH: u32 = 64;
const HEIGHT: u32 = 48;
const FRAME_BYTES: usize = 64 * 48 * 3 / 2;
const ARRIVE_BUDGET: Duration = Duration::from_secs(10);
const NEW_ALERT: &str = "{\"event_type\":\"alert\",\"type\":\"new\",\"id\":7,\"camera\":\"front\",\"start\":1.5,\"end\":null,\"labels\":[\"person\"],\"zones\":[\"yard\"]}";

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "corvette-mqtt-review-{}-{tag}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp storage root");
    dir
}

fn ring_frame(time_ms: i64) -> RingFrame {
    RingFrame {
        time_ms,
        width: WIDTH,
        height: HEIGHT,
        data: Arc::new(vec![16_u8; FRAME_BYTES]),
        objects: vec![RingObject {
            label: "person".to_owned(),
            score: 0.9,
            edges: [4, 4, 52, 36],
        }],
    }
}

fn ring_with(times: &[i64]) -> Arc<FrameRing> {
    let ring = Arc::new(FrameRing::new());
    for time_ms in times {
        ring.push(ring_frame(*time_ms));
    }
    ring
}

fn rings_of(ring: Arc<FrameRing>) -> HashMap<String, Arc<FrameRing>> {
    let mut rings = HashMap::new();
    rings.insert(CAMERA.to_owned(), ring);
    rings
}

fn settings(
    root: PathBuf,
    rings: HashMap<String, Arc<FrameRing>>,
    max_snapshot_bytes: usize,
) -> review_publisher::PublisherSettings {
    review_publisher::PublisherSettings {
        root,
        alert_labels: HashMap::new(),
        rings,
        public_url: None,
        prefix: PREFIX.to_owned(),
        max_snapshot_bytes,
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
        camera: CAMERA.to_owned(),
        severity: severity.to_owned(),
        start_ms,
        end_ms,
        labels: vec!["person".to_owned()],
        zones: vec!["yard".to_owned()],
    }
}

async fn next_update(receptions: &mut mpsc::Receiver<StateUpdate>) -> StateUpdate {
    tokio::time::timeout(ARRIVE_BUDGET, receptions.recv())
        .await
        .expect("an update arrives within the budget")
        .expect("the queue is open")
}

async fn poll_until(what: &str, mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + ARRIVE_BUDGET;
    while !condition() {
        assert!(Instant::now() < end, "{what} did not happen in time");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn decodes_at_frame_size(path: &Path) {
    let decoded = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg decodes the stored picture");
    assert!(
        decoded.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    assert_eq!(
        decoded.stdout.len(),
        FRAME_BYTES,
        "the picture decodes to a whole {WIDTH}x{HEIGHT} I420 frame"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_review_writes_its_picture_before_the_snapshot_arrives() {
    let dir = unique_dir("new-picture");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[1500])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "alert", 1500, None));
    let snapshot = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { camera, jpeg } = snapshot else {
        panic!("the snapshot must be the first update: {snapshot:?}");
    };
    assert_eq!(camera, CAMERA);
    let picture = picture_path(&dir, CAMERA, 1500, 7);
    let written = std::fs::read(&picture).expect("the file exists the moment the snapshot arrives");
    assert_eq!(written, jpeg);
    decodes_at_frame_size(&picture);
    let event = next_update(&mut updates_rx).await;
    let StateUpdate::Event { payload, .. } = event else {
        panic!("the event follows the snapshot: {event:?}");
    };
    assert_eq!(
        String::from_utf8(payload).expect("utf-8 payload"),
        NEW_ALERT
    );
    assert!(updates_rx.is_empty(), "one open review queues two updates");
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_review_with_an_empty_ring_publishes_the_event_and_writes_nothing() {
    let dir = unique_dir("no-frame");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "alert", 1500, None));
    let event = next_update(&mut updates_rx).await;
    let StateUpdate::Event { payload, .. } = event else {
        panic!("the event still goes without a frame: {event:?}");
    };
    assert_eq!(
        String::from_utf8(payload).expect("utf-8 payload"),
        NEW_ALERT
    );
    assert!(updates_rx.is_empty(), "no snapshot without a frame");
    assert!(
        !picture_path(&dir, CAMERA, 1500, 7).exists(),
        "no frame, no file"
    );
    assert_eq!(publisher.counters().picture_failed, 0);
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_picture_is_written_without_any_update_sender() {
    let dir = unique_dir("no-sender");
    let (sink, receiver) = review_channel();
    let publisher = review_publisher::spawn(
        receiver,
        None,
        settings(dir.clone(), rings_of(ring_with(&[1500])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "alert", 1500, None));
    let picture = picture_path(&dir, CAMERA, 1500, 7);
    poll_until("the picture is written", || picture.is_file()).await;
    decodes_at_frame_size(&picture);
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plain_update_sends_only_the_event_and_a_raise_republishes_the_stored_picture() {
    let dir = unique_dir("raise");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[1500])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 9, "detection", 1500, None));
    let open = next_update(&mut updates_rx).await;
    assert!(
        matches!(open, StateUpdate::Snapshot { .. }),
        "the open queues its snapshot: {open:?}"
    );
    let open_event = next_update(&mut updates_rx).await;
    assert!(
        matches!(open_event, StateUpdate::Event { .. }),
        "the open queues its event: {open_event:?}"
    );
    sink.try_emit(transition(ReviewChange::Update, 9, "detection", 1500, None));
    let plain = next_update(&mut updates_rx).await;
    let StateUpdate::Event { .. } = plain else {
        panic!("a plain update sends the event only: {plain:?}");
    };
    assert!(updates_rx.is_empty(), "a plain update queues nothing else");
    sink.try_emit(transition(ReviewChange::Update, 9, "alert", 1500, None));
    let republished = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = republished else {
        panic!("the raise republishes the stored picture: {republished:?}");
    };
    let stored = std::fs::read(picture_path(&dir, CAMERA, 1500, 9)).expect("stored picture");
    assert_eq!(
        jpeg, stored,
        "the republished snapshot carries the stored bytes"
    );
    let raise_event = next_update(&mut updates_rx).await;
    assert!(
        matches!(raise_event, StateUpdate::Event { .. }),
        "the raise's event follows: {raise_event:?}"
    );
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_end_frees_the_review_so_the_next_alert_update_republishes() {
    let dir = unique_dir("end-forgets");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[1500])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 9, "alert", 1500, None));
    let snapshot = next_update(&mut updates_rx).await;
    assert!(
        matches!(snapshot, StateUpdate::Snapshot { .. }),
        "the open queues its snapshot: {snapshot:?}"
    );
    let opened = next_update(&mut updates_rx).await;
    assert!(
        matches!(opened, StateUpdate::Event { .. }),
        "the open queues its event: {opened:?}"
    );
    sink.try_emit(transition(ReviewChange::End, 9, "alert", 1500, Some(2500)));
    let closed = next_update(&mut updates_rx).await;
    assert!(
        matches!(closed, StateUpdate::Event { .. }),
        "the end queues its event: {closed:?}"
    );
    sink.try_emit(transition(ReviewChange::Update, 9, "alert", 1500, None));
    let republished = next_update(&mut updates_rx).await;
    assert!(
        matches!(republished, StateUpdate::Snapshot { .. }),
        "the end freed the severity, so this update raises again: {republished:?}"
    );
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unfittable_picture_publishes_the_event_and_counts_without_a_snapshot() {
    let dir = unique_dir("unfittable");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[1500])), 4),
    );
    sink.try_emit(transition(ReviewChange::New, 5, "alert", 1500, None));
    let event = next_update(&mut updates_rx).await;
    let StateUpdate::Event { payload, .. } = event else {
        panic!("the event goes even with no publishable snapshot: {event:?}");
    };
    assert!(
        String::from_utf8_lossy(&payload).contains("\"id\":5"),
        "the event names its review"
    );
    assert!(
        updates_rx.is_empty(),
        "nothing fits 4 bytes, so no snapshot"
    );
    assert_eq!(publisher.counters().snapshot_too_large, 1);
    assert!(
        picture_path(&dir, CAMERA, 1500, 5).is_file(),
        "the file is written regardless of the packet bound"
    );
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picture_is_shrunk_until_its_packet_fits() {
    let mut pixels = vec![16_u8; FRAME_BYTES];
    draw_marks(
        &mut pixels,
        WIDTH,
        HEIGHT,
        &[Mark {
            label: "person",
            score: 0.9,
            edges: [4, 4, 52, 36],
        }],
    );
    let full = encode_jpeg(&pixels, WIDTH, HEIGHT).await.expect("encode");
    let half = shrink_jpeg(&full, 2).await.expect("shrink");
    assert!(half.len() < full.len(), "shrinking must help here");
    let max_snapshot_bytes = snapshot_packet_len(PREFIX, CAMERA, full.len()) - 1;
    let dir = unique_dir("shrink");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(
            dir.clone(),
            rings_of(ring_with(&[1500])),
            max_snapshot_bytes,
        ),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "alert", 1500, None));
    let snapshot = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = snapshot else {
        panic!("the shrunk picture fits, so the snapshot comes first: {snapshot:?}");
    };
    assert!(
        jpeg.len() < full.len(),
        "the snapshot is a shrunk copy, not the full picture"
    );
    let event = next_update(&mut updates_rx).await;
    assert!(
        matches!(event, StateUpdate::Event { .. }),
        "the event follows: {event:?}"
    );
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_update_queue_counts_drops_without_blocking_the_publisher() {
    let dir = unique_dir("full-queue");
    let (sink, receiver) = review_channel();
    let (updates_tx, _kept_full) = mpsc::channel(1);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 1, "detection", 1500, None));
    sink.try_emit(transition(ReviewChange::New, 2, "detection", 1600, None));
    sink.try_emit(transition(ReviewChange::New, 3, "detection", 1700, None));
    poll_until("the dropped sends are counted", || {
        publisher.counters().updates_dropped == 2
    })
    .await;
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_split_leaves_each_review_its_own_file() {
    let dir = unique_dir("split");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[1500, 9500])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "alert", 1500, None));
    sink.try_emit(transition(ReviewChange::End, 7, "alert", 1500, Some(2500)));
    sink.try_emit(transition(ReviewChange::New, 8, "alert", 9500, None));
    let mut event_count = 0;
    for _ in 0..5 {
        match next_update(&mut updates_rx).await {
            StateUpdate::Event { .. } => event_count += 1,
            StateUpdate::Snapshot { .. }
            | StateUpdate::Enabled { .. }
            | StateUpdate::Occupancy { .. } => {}
        }
    }
    assert_eq!(event_count, 3, "new, end and new queue their events");
    assert!(picture_path(&dir, CAMERA, 1500, 7).is_file());
    assert!(picture_path(&dir, CAMERA, 9500, 8).is_file());
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_joins_the_publisher_within_one_tick_while_transitions_keep_arriving() {
    let dir = unique_dir("stop");
    let (sink, receiver) = review_channel();
    let publisher = review_publisher::spawn(
        receiver,
        None,
        settings(dir, rings_of(ring_with(&[])), 1 << 20),
    );
    let emitter: std::thread::JoinHandle<()> = std::thread::spawn(move || {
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
}
