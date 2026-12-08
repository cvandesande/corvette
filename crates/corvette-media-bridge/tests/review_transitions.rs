//! Review transitions out of the writer: one message per committed change, never a block, and nothing for a refresh that changes no row value.

use corvette_media_bridge::coverage::Coverage;
use corvette_media_bridge::index::{
    self, DETECTION_EVENT_CUTOFF_MS, EventWrite, Index, IndexWrite, PIECE_CHANNEL_CAPACITY,
    ReviewActivity,
};
use corvette_media_bridge::review_transitions::{
    ReviewChange, ReviewReceiver, ReviewSink, ReviewTransition, review_channel,
};
use corvette_media_bridge::reviews::ReviewCutoffs;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, TryRecvError, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const T0: i64 = 1_780_000_000_000;

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "corvette-transitions-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("temp root created");
    root
}

fn rig(
    name: &str,
) -> (
    PathBuf,
    ReviewSink,
    ReviewReceiver,
    SyncSender<IndexWrite>,
    JoinHandle<Index>,
) {
    let root = temp_root(name);
    let mut index = Index::open(
        &root.join("index.sqlite"),
        &[("front".to_owned(), 4u32), ("back".to_owned(), 4u32)],
    )
    .expect("index opens");
    let (sink, receiver) = review_channel();
    index.attach_review_sink(sink.clone());
    let (sender, handle) = index::spawn_writer(index, PIECE_CHANNEL_CAPACITY, Coverage::new());
    (root, sink, receiver, sender, handle)
}

fn flush(sender: SyncSender<IndexWrite>, handle: JoinHandle<Index>) {
    drop(sender);
    handle.join().expect("writer thread returned the index");
}

fn activity(camera: &str, activity_ts: i64, is_alert: bool) -> IndexWrite {
    IndexWrite::Review(ReviewActivity {
        camera: camera.to_owned(),
        activity_ts,
        is_alert,
        cutoffs: ReviewCutoffs::DEFAULT,
    })
}

fn event_open(
    camera: &str,
    label: &str,
    zones: &[&str],
    start_ts: i64,
    last_motion_ts: i64,
) -> IndexWrite {
    let zones_json = format!(
        "[{}]",
        zones
            .iter()
            .map(|zone| format!("\"{zone}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    IndexWrite::Event(EventWrite::Open {
        camera: camera.to_owned(),
        track_id: format!("{label}-{start_ts}"),
        label: label.to_owned(),
        start_ts,
        first_motion_ts: start_ts,
        last_motion_ts,
        box_json: "[0,0,1,1]".to_owned(),
        zones_json,
    })
}

fn take(receiver: &ReviewReceiver, want: usize) -> Vec<ReviewTransition> {
    (0..want)
        .map(|_| {
            receiver
                .queue()
                .recv_timeout(Duration::from_secs(5))
                .expect("transition within the budget")
        })
        .collect()
}

fn assert_quiet(receiver: &ReviewReceiver) {
    assert!(
        matches!(receiver.queue().try_recv(), Err(TryRecvError::Empty)),
        "no further transition was queued"
    );
}

fn review_rows(root: &Path) -> Vec<(i64, String, String, i64, Option<i64>)> {
    let raw = rusqlite::Connection::open_with_flags(
        root.join("index.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("read-only reopen");
    let mut statement = raw
        .prepare("SELECT id, camera, severity, start_ts, end_ts FROM reviews ORDER BY id")
        .expect("reviews readable");
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .expect("reviews query");
    rows.collect::<Result<Vec<_>, _>>()
        .expect("every review row")
}

#[test]
fn a_new_review_sends_new_with_the_row_values() {
    let (_root, _sink, receiver, sender, handle) = rig("new");
    sender
        .send(activity("front", T0, true))
        .expect("write queued");
    flush(sender, handle);
    let got = take(&receiver, 1);
    assert_eq!(got[0].kind, ReviewChange::New);
    assert_eq!(got[0].id, 1);
    assert_eq!(got[0].camera, "front");
    assert_eq!(got[0].severity, "alert");
    assert_eq!(got[0].start_ms, T0);
    assert_eq!(got[0].end_ms, None);
    assert_quiet(&receiver);
}

#[test]
fn an_extend_with_new_labels_sends_update_once_and_a_quiet_refresh_sends_nothing() {
    let (_root, _sink, receiver, sender, handle) = rig("extend");
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(event_open("front", "person", &["yard"], T0 + 100, T0 + 200))
        .expect("queued");
    sender
        .send(activity("front", T0 + 1_000, false))
        .expect("queued");
    sender
        .send(activity("front", T0 + 1_000, false))
        .expect("queued");
    flush(sender, handle);
    let got = take(&receiver, 2);
    assert_eq!(got[0].kind, ReviewChange::New);
    assert_eq!(got[1].kind, ReviewChange::Update);
    assert_eq!(got[1].id, got[0].id, "the same open review was extended");
    assert_eq!(got[1].severity, "detection");
    assert_eq!(got[1].labels, vec!["person".to_owned()]);
    assert_eq!(got[1].zones, vec!["yard".to_owned()]);
    assert_quiet(&receiver);
}

#[test]
fn a_severity_upgrade_sends_update_with_alert() {
    let (_root, _sink, receiver, sender, handle) = rig("upgrade");
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(activity("front", T0 + 1_000, true))
        .expect("queued");
    flush(sender, handle);
    let got = take(&receiver, 2);
    assert_eq!(got[0].severity, "detection");
    assert_eq!(got[1].kind, ReviewChange::Update);
    assert_eq!(got[1].severity, "alert");
    assert_eq!(got[1].start_ms, T0);
    assert_quiet(&receiver);
}

#[test]
fn a_split_sends_end_then_new_and_the_new_row_is_committed_when_new_arrives() {
    let (root, _sink, receiver, sender, handle) = rig("split");
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(activity("front", T0 + DETECTION_EVENT_CUTOFF_MS + 1, false))
        .expect("queued");
    let first = take(&receiver, 2);
    assert_eq!(first[0].kind, ReviewChange::New);
    assert_eq!(first[1].kind, ReviewChange::End);
    assert_eq!(first[1].id, first[0].id);
    assert_eq!(
        first[1].end_ms,
        Some(T0 + DETECTION_EVENT_CUTOFF_MS),
        "the split closes the old row at the cutoff instant"
    );
    let second = receiver
        .queue()
        .recv_timeout(Duration::from_secs(5))
        .expect("the split's New arrives");
    assert_eq!(second.kind, ReviewChange::New);
    assert_eq!(second.start_ms, T0 + DETECTION_EVENT_CUTOFF_MS + 1);
    let rows = review_rows(&root);
    assert_eq!(
        rows.len(),
        2,
        "both split rows are committed when New arrives"
    );
    assert_eq!(rows[1].0, second.id);
    assert_eq!(
        rows[0].4, first[1].end_ms,
        "the End's close is already committed"
    );
    flush(sender, handle);
    assert_quiet(&receiver);
}

#[test]
fn a_sweep_close_sends_end_with_the_close_time() {
    let (_root, _sink, receiver, sender, handle) = rig("sweep");
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(IndexWrite::Sweep {
            now_ms: T0 + DETECTION_EVENT_CUTOFF_MS + 1,
            reviews: HashMap::new(),
        })
        .expect("queued");
    flush(sender, handle);
    let got = take(&receiver, 2);
    assert_eq!(got[1].kind, ReviewChange::End);
    assert_eq!(got[1].id, got[0].id);
    assert_eq!(
        got[1].end_ms,
        Some(T0 + DETECTION_EVENT_CUTOFF_MS),
        "the sweep closes at last activity plus the cutoff"
    );
    assert_quiet(&receiver);
}

#[test]
fn labels_and_zones_come_from_events_overlapping_the_window() {
    let (_root, _sink, receiver, sender, handle) = rig("labels");
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(event_open("front", "person", &["yard"], T0 + 100, T0 + 200))
        .expect("queued");
    sender
        .send(event_open(
            "front",
            "car",
            &["street"],
            T0 + DETECTION_EVENT_CUTOFF_MS + 100_000,
            T0 + DETECTION_EVENT_CUTOFF_MS + 100_100,
        ))
        .expect("queued");
    sender
        .send(activity("front", T0 + 500, false))
        .expect("queued");
    flush(sender, handle);
    let got = take(&receiver, 2);
    assert_eq!(got[1].kind, ReviewChange::Update);
    assert_eq!(got[1].labels, vec!["person".to_owned()]);
    assert_eq!(got[1].zones, vec!["yard".to_owned()]);
}

#[test]
fn an_end_only_extend_sends_exactly_one_update() {
    let (_root, _sink, receiver, sender, handle) = rig("end-only");
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(activity("front", T0 + 1_000, false))
        .expect("queued");
    sender
        .send(activity("front", T0 + 1_000, false))
        .expect("queued");
    flush(sender, handle);
    let got = take(&receiver, 2);
    assert_eq!(got[0].kind, ReviewChange::New);
    assert_eq!(
        got[1].kind,
        ReviewChange::Update,
        "a moved end changes the review even with equal labels"
    );
    assert_eq!(got[1].id, got[0].id);
    assert_quiet(&receiver);
}

#[test]
fn a_zone_only_change_sends_exactly_one_update() {
    let (_root, _sink, receiver, sender, handle) = rig("zone-only");
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(event_open("front", "person", &["yard"], T0 + 100, T0 + 200))
        .expect("queued");
    sender
        .send(activity("front", T0 + 1_000, false))
        .expect("queued");
    sender
        .send(IndexWrite::Event(EventWrite::Refresh {
            camera: "front".to_owned(),
            track_id: format!("person-{}", T0 + 100),
            start_ts: T0 + 100,
            last_motion_ts: T0 + 200,
            box_json: "[0,0,1,1]".to_owned(),
            zones_json: "[\"garage\"]".to_owned(),
        }))
        .expect("queued");
    sender
        .send(activity("front", T0 + 1_000, false))
        .expect("queued");
    flush(sender, handle);
    let got = take(&receiver, 3);
    assert_eq!(got[1].kind, ReviewChange::Update);
    assert_eq!(
        got[2].kind,
        ReviewChange::Update,
        "a moved zone changes the review even with equal labels"
    );
    assert_eq!(
        got[2].labels,
        vec!["person".to_owned()],
        "the labels did not move"
    );
    assert_eq!(got[2].zones, vec!["garage".to_owned()]);
    assert_quiet(&receiver);
}

#[test]
fn a_full_channel_drops_counts_and_the_writer_keeps_committing() {
    let root = temp_root("full");
    let cameras: Vec<(String, u32)> = (0..300).map(|n| (format!("cam{n:03}"), 4u32)).collect();
    let mut index = Index::open(&root.join("index.sqlite"), &cameras).expect("index opens");
    let (sink, receiver) = review_channel();
    index.attach_review_sink(sink.clone());
    let (sender, handle) = index::spawn_writer(index, PIECE_CHANNEL_CAPACITY, Coverage::new());
    for camera in &cameras {
        let mut item = activity(&camera.0, T0, false);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match sender.try_send(item) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                    item = returned;
                }
                Err(error) => {
                    panic!("queued within the 2s bound, so a blocking send reddens here: {error:?}")
                }
            }
        }
    }
    drop(sender);
    // Bounded wait for the commits to land, so a blocking sink send reddens below instead of hanging the suite.
    let commit_deadline = Instant::now() + Duration::from_secs(4);
    while review_rows(&root).len() != cameras.len() && Instant::now() < commit_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut queued = 0usize;
    while receiver
        .queue()
        .recv_timeout(Duration::from_millis(100))
        .is_ok()
    {
        queued += 1;
    }
    assert_eq!(queued, 256, "the bounded channel kept exactly its capacity");
    assert_eq!(sink.dropped_count(), 44, "every lost transition is counted");
    assert_eq!(
        sink.enrichment_failure_count(),
        0,
        "no label read failed on the way"
    );
    assert_eq!(
        review_rows(&root).len(),
        300,
        "every review row was still written"
    );
    handle.join().expect("writer thread returned the index");
}

#[test]
fn no_sink_means_no_transitions_and_unchanged_rows() {
    let root = temp_root("none");
    let index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
        .expect("index opens");
    let (sender, handle) = index::spawn_writer(index, PIECE_CHANNEL_CAPACITY, Coverage::new());
    sender.send(activity("front", T0, false)).expect("queued");
    sender
        .send(activity("front", T0 + DETECTION_EVENT_CUTOFF_MS + 1, true))
        .expect("queued");
    flush(sender, handle);
    let rows = review_rows(&root);
    assert_eq!(rows.len(), 2, "the split still committed without a sink");
}
