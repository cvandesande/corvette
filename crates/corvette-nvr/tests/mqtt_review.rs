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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// One ring frame with a single drawn object whose box shifts with time, so every frame renders a
/// visually distinct picture and a replace is observable as a file change.
fn frame_at(time_ms: i64, label: &str, score: f64) -> RingFrame {
    let off = i32::try_from(time_ms % 8).unwrap_or(0).abs();
    RingFrame {
        time_ms,
        width: WIDTH,
        height: HEIGHT,
        data: Arc::new(vec![16_u8; FRAME_BYTES]),
        objects: vec![RingObject {
            label: label.to_owned(),
            score,
            edges: [2 + off, 2, 50 + off, 34],
        }],
    }
}

fn ring_of(frames: Vec<RingFrame>) -> Arc<FrameRing> {
    let ring = Arc::new(FrameRing::new());
    for frame in frames {
        ring.push(frame);
    }
    ring
}

/// Settings whose camera carries the given alert labels, so the alert scoring rule can be exercised.
fn settings_with_alerts(
    root: PathBuf,
    rings: HashMap<String, Arc<FrameRing>>,
    max_snapshot_bytes: usize,
    alert_labels: &[&str],
) -> review_publisher::PublisherSettings {
    let mut labels = HashMap::new();
    if !alert_labels.is_empty() {
        labels.insert(
            CAMERA.to_owned(),
            alert_labels
                .iter()
                .map(|label| (*label).to_owned())
                .collect(),
        );
    }
    review_publisher::PublisherSettings {
        root,
        alert_labels: labels,
        rings,
        public_url: None,
        prefix: PREFIX.to_owned(),
        max_snapshot_bytes,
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
async fn a_plain_update_enqueues_nothing_and_a_raise_republishes_the_stored_picture() {
    let dir = unique_dir("raise");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(16);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring_with(&[1500])), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 9, "detection", 1500, None));
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Snapshot { .. }
        ),
        "the open queues its snapshot"
    );
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Event { .. }
        ),
        "the open queues its event"
    );
    // A plain update with no better frame owns no event; the raise that follows is the marker that
    // the plain update was processed without queueing anything first.
    sink.try_emit(transition(ReviewChange::Update, 9, "detection", 1500, None));
    sink.try_emit(transition(ReviewChange::Update, 9, "alert", 1500, None));
    let republished = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = republished else {
        panic!("a plain update queues nothing, so the raise's snapshot is next: {republished:?}");
    };
    let stored = std::fs::read(picture_path(&dir, CAMERA, 1500, 9)).expect("stored picture");
    assert_eq!(jpeg, stored, "the raise republishes the stored bytes");
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Event { .. }
        ),
        "the raise's event follows"
    );
    assert!(
        updates_rx.is_empty(),
        "a plain update and a raise queue exactly one snapshot and one event"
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
async fn a_raise_republishes_an_oversized_stored_picture_shrunk_to_fit() {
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
    let max_snapshot_bytes = snapshot_packet_len(PREFIX, CAMERA, full.len()) - 1;
    let dir = unique_dir("raise-shrink");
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
    sink.try_emit(transition(ReviewChange::New, 9, "detection", 1500, None));
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Snapshot { .. }
        ),
        "the open queues its snapshot"
    );
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Event { .. }
        ),
        "the open queues its event"
    );
    let stored = std::fs::read(picture_path(&dir, CAMERA, 1500, 9)).expect("stored picture");
    assert_eq!(stored, full, "the stored picture is the full encode");
    assert!(
        snapshot_packet_len(PREFIX, CAMERA, stored.len()) > max_snapshot_bytes,
        "the premise needs a stored picture that does not fit"
    );
    sink.try_emit(transition(ReviewChange::Update, 9, "alert", 1500, None));
    let republished = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = republished else {
        panic!("the raise republishes: {republished:?}");
    };
    assert!(
        jpeg.len() < stored.len(),
        "the raise publishes a downscaled copy, {} bytes against {}",
        jpeg.len(),
        stored.len()
    );
    assert!(
        snapshot_packet_len(PREFIX, CAMERA, jpeg.len()) <= max_snapshot_bytes,
        "the published packet fits the bound"
    );
    assert_eq!(publisher.counters().snapshot_too_large, 0);
    assert_eq!(
        std::fs::read(picture_path(&dir, CAMERA, 1500, 9)).expect("picture after"),
        stored,
        "the stored file is unchanged by the shrink"
    );
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Event { .. }
        ),
        "the raise's event follows"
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

#[tokio::test(flavor = "multi_thread")]
async fn a_higher_frame_replaces_the_picture_and_republishes_without_an_event() {
    let dir = unique_dir("higher-replace");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(8);
    let ring = ring_of(vec![frame_at(1500, "person", 0.4)]);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring.clone()), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 1500, None));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Snapshot { .. }
    ));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    let picture = picture_path(&dir, CAMERA, 1500, 7);
    let opened = std::fs::read(&picture).expect("the open picture");
    // A newer, strictly higher frame replaces the picture and republishes the snapshot with no event.
    ring.push(frame_at(1600, "person", 0.6));
    sink.try_emit(transition(ReviewChange::Update, 7, "detection", 1500, None));
    let replaced = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = replaced else {
        panic!("a replace republishes the snapshot: {replaced:?}");
    };
    let written = std::fs::read(&picture).expect("the replaced picture");
    assert_eq!(
        jpeg, written,
        "the republished snapshot carries exactly the new bytes"
    );
    assert_ne!(written, opened, "the picture changed from the open frame");
    assert!(updates_rx.is_empty(), "a replace-only pick queues no event");
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raise_replaces_with_an_alert_frame_below_the_stored_score() {
    let dir = unique_dir("raise-lower");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(8);
    let ring = ring_of(vec![frame_at(1500, "car", 0.9)]);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings_with_alerts(dir.clone(), rings_of(ring.clone()), 1 << 20, &["person"]),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 1500, None));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Snapshot { .. }
    ));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    // An alert frame scoring below the stored car frame replaces it once raised, because the stored
    // score is recomputed by the alert rule first.
    ring.push(frame_at(1600, "person", 0.5));
    sink.try_emit(transition(ReviewChange::Update, 7, "alert", 1500, None));
    let replaced = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = replaced else {
        panic!("the raise replaces with the alert frame: {replaced:?}");
    };
    assert_eq!(
        jpeg,
        std::fs::read(picture_path(&dir, CAMERA, 1500, 7)).expect("picture"),
        "the raise stores and publishes the alert frame"
    );
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raise_ignores_a_higher_newer_frame_without_an_alert_label() {
    let dir = unique_dir("raise-nonalert");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(8);
    let ring = ring_of(vec![frame_at(1500, "car", 0.3)]);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings_with_alerts(dir.clone(), rings_of(ring.clone()), 1 << 20, &["person"]),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 1500, None));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Snapshot { .. }
    ));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    let stored = std::fs::read(picture_path(&dir, CAMERA, 1500, 7)).expect("open picture");
    // A newer car frame scores far above the stored one, but after the raise only alert-labelled
    // frames qualify, so the raise republishes the stored bytes and leaves the file alone.
    ring.push(frame_at(1600, "car", 0.9));
    sink.try_emit(transition(ReviewChange::Update, 7, "alert", 1500, None));
    let raise = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = raise else {
        panic!("the raise republishes: {raise:?}");
    };
    assert_eq!(
        jpeg, stored,
        "an unscorable frame never replaces after a raise"
    );
    assert_eq!(
        std::fs::read(picture_path(&dir, CAMERA, 1500, 7)).expect("picture"),
        stored,
        "the picture is unchanged"
    );
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn after_an_end_a_later_frame_changes_nothing() {
    let dir = unique_dir("after-end");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(8);
    let ring = ring_of(vec![frame_at(1500, "person", 0.4)]);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring.clone()), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 1500, None));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Snapshot { .. }
    ));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    let closed_before = std::fs::read(picture_path(&dir, CAMERA, 1500, 7)).expect("open picture");
    sink.try_emit(transition(
        ReviewChange::End,
        7,
        "detection",
        1500,
        Some(2500),
    ));
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Event { .. }
        ),
        "the end queues its event"
    );
    // After the end the entry is gone, so a newer higher frame changes nothing. The sentinel new
    // review is the marker that the ended review queued nothing.
    ring.push(frame_at(3000, "person", 0.9));
    sink.try_emit(transition(ReviewChange::Update, 7, "detection", 1500, None));
    sink.try_emit(transition(ReviewChange::New, 8, "detection", 3000, None));
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Snapshot { .. }
        ),
        "the sentinel new is next, so the ended review queued nothing"
    );
    assert_eq!(
        std::fs::read(picture_path(&dir, CAMERA, 1500, 7)).expect("picture"),
        closed_before,
        "the ended review's picture is untouched"
    );
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn replaces_still_write_files_with_no_update_sender() {
    let dir = unique_dir("no-sender-replace");
    let (sink, receiver) = review_channel();
    let ring = ring_of(vec![frame_at(1500, "person", 0.4)]);
    let publisher = review_publisher::spawn(
        receiver,
        None,
        settings(dir.clone(), rings_of(ring.clone()), 1 << 20),
    );
    let picture = picture_path(&dir, CAMERA, 1500, 7);
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 1500, None));
    poll_until("the open picture is written", || picture.is_file()).await;
    let opened = std::fs::read(&picture).expect("open picture");
    ring.push(frame_at(1600, "person", 0.6));
    sink.try_emit(transition(ReviewChange::Update, 7, "detection", 1500, None));
    poll_until("the replace rewrites the picture", || {
        std::fs::read(&picture).is_ok_and(|bytes| bytes != opened)
    })
    .await;
    decodes_at_frame_size(&picture);
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_later_frame_writes_the_first_picture_after_an_empty_ring() {
    let dir = unique_dir("late-first");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(8);
    let ring = ring_of(vec![]);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring.clone()), 1 << 20),
    );
    let picture = picture_path(&dir, CAMERA, 1500, 7);
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 1500, None));
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Event { .. }
        ),
        "the empty ring still sends the new event"
    );
    assert!(!picture.exists(), "nothing written at open");
    // The first qualifying frame scores above negative infinity and writes the picture from then on.
    ring.push(frame_at(2000, "person", 0.5));
    sink.try_emit(transition(ReviewChange::Update, 7, "detection", 1500, None));
    let first = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = first else {
        panic!("the late frame writes the first picture: {first:?}");
    };
    assert_eq!(
        jpeg,
        std::fs::read(&picture).expect("the picture now exists")
    );
    decodes_at_frame_size(&picture);
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_raise_reuses_no_frame_already_considered() {
    let dir = unique_dir("considered");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(8);
    let ring = ring_of(vec![frame_at(1000, "car", 0.5)]);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings_with_alerts(dir.clone(), rings_of(ring.clone()), 1 << 20, &["person"]),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 1000, None));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Snapshot { .. }
    ));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    // The detection scan considers a lower alert frame (person 0.3) and a higher car frame, stores
    // the car frame, and so considers the person frame already looked at.
    ring.push(frame_at(1500, "person", 0.3));
    ring.push(frame_at(2000, "car", 0.8));
    sink.try_emit(transition(ReviewChange::Update, 7, "detection", 1000, None));
    assert!(
        matches!(
            next_update(&mut updates_rx).await,
            StateUpdate::Snapshot { .. }
        ),
        "the higher car frame replaces"
    );
    let stored = std::fs::read(picture_path(&dir, CAMERA, 1000, 7)).expect("car picture");
    // Raising scores the stored car frame as nothing, but the already-considered person frame is
    // older than the last look, so nothing newer replaces the car frame.
    sink.try_emit(transition(ReviewChange::Update, 7, "alert", 1000, None));
    let raise = next_update(&mut updates_rx).await;
    let StateUpdate::Snapshot { jpeg, .. } = raise else {
        panic!("the raise republishes: {raise:?}");
    };
    assert_eq!(
        jpeg, stored,
        "the already-considered person frame is not reused"
    );
    assert_eq!(
        std::fs::read(picture_path(&dir, CAMERA, 1000, 7)).expect("picture"),
        stored,
        "the picture stays the car frame"
    );
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    publisher.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_never_sees_a_partial_picture_during_many_replaces() {
    let dir = unique_dir("atomic-replace");
    let (sink, receiver) = review_channel();
    let (updates_tx, mut updates_rx) = mpsc::channel(8);
    let ring = ring_of(vec![frame_at(0, "person", 0.0)]);
    let publisher = review_publisher::spawn(
        receiver,
        Some(updates_tx),
        settings(dir.clone(), rings_of(ring.clone()), 1 << 20),
    );
    sink.try_emit(transition(ReviewChange::New, 7, "detection", 0, None));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Snapshot { .. }
    ));
    assert!(matches!(
        next_update(&mut updates_rx).await,
        StateUpdate::Event { .. }
    ));
    let picture = picture_path(&dir, CAMERA, 0, 7);
    let done = Arc::new(AtomicBool::new(false));
    let reader_done = Arc::clone(&done);
    let reader_picture = picture.clone();
    let reader = std::thread::spawn(move || {
        let mut whole = 0usize;
        while !reader_done.load(Ordering::Relaxed) {
            if let Ok(bytes) = std::fs::read(&reader_picture) {
                assert!(
                    bytes.starts_with(&[0xFF, 0xD8]) && bytes.ends_with(&[0xFF, 0xD9]),
                    "the reader caught a picture that is not one whole JPEG"
                );
                whole += 1;
            }
        }
        whole
    });
    // One strictly-higher frame per update drives a hundred atomic replaces, each republished as a
    // snapshot with no event, while the reader polls the file.
    for step in 1_u32..=100 {
        ring.push(frame_at(i64::from(step), "person", f64::from(step) / 100.0));
        sink.try_emit(transition(ReviewChange::Update, 7, "detection", 0, None));
        let replaced = next_update(&mut updates_rx).await;
        assert!(
            matches!(replaced, StateUpdate::Snapshot { .. }),
            "each replace republishes a snapshot: {replaced:?}"
        );
    }
    done.store(true, Ordering::Relaxed);
    let whole = reader.join().expect("the reader ends");
    assert!(whole > 0, "the reader observed whole pictures");
    publisher.stop().await;
}
