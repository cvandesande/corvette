//! Committed review transitions become the review's stored picture, then the snapshot and the event that name it, in that order, from one thread.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::detect_service::FrameRing;
use crate::mqtt::discovery::escape;
use crate::mqtt::service::{StateUpdate, snapshot_fits};
use crate::review_picture::{Mark, draw_marks, encode_jpeg, shrink_jpeg};
use corvette_media_bridge::review_transitions::{ReviewChange, ReviewReceiver, ReviewTransition};
use tokio::sync::mpsc;

const RECV_TICK: Duration = Duration::from_millis(500);
const FRAME_TOLERANCE_MS: i64 = 2000;
const FAILURE_LOG_INTERVAL_MS: i64 = 30_000;
const SHRINK_DIVISORS: [u32; 3] = [2, 4, 8];

/// Everything one publisher run reads: the storage root, each camera's alert labels and frame rings, the web link root, and the MQTT packet bounds, the last two consulted only while an update sender is present.
#[derive(Debug)]
pub struct PublisherSettings {
    pub root: PathBuf,
    pub alert_labels: HashMap<String, Vec<String>>,
    pub rings: HashMap<String, Arc<FrameRing>>,
    pub public_url: Option<String>,
    pub prefix: String,
    pub max_snapshot_bytes: usize,
}

/// What the best-frame step will need about the picture an open review already has.
#[derive(Debug)]
pub struct StoredPicture {
    pub camera: String,
    pub start_ms: i64,
    pub id: i64,
    pub frame_time_ms: i64,
    pub marks: Vec<(String, f64)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublisherCounters {
    pub picture_failed: u64,
    pub snapshot_too_large: u64,
    pub updates_dropped: u64,
}

#[derive(Debug, Default)]
struct Counters {
    picture_failed: AtomicU64,
    snapshot_too_large: AtomicU64,
    updates_dropped: AtomicU64,
    last_failure_log_ms: AtomicI64,
}

impl Counters {
    fn note_picture_failed(&self) {
        let count = self.picture_failed.fetch_add(1, Ordering::Relaxed) + 1;
        let now_ms = epoch_ms();
        let last_log_ms = self.last_failure_log_ms.load(Ordering::Relaxed);
        // Whichever racer wins the swap owns this interval's line, so the flood logs once, not per failure.
        if now_ms - last_log_ms >= FAILURE_LOG_INTERVAL_MS
            && self
                .last_failure_log_ms
                .compare_exchange(last_log_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            eprintln!("corvette-nvr: review picture failed ({count} so far)");
        }
    }
}

fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// The running publisher: one thread that ends when `stop` is set or the transition sender is dropped.
#[derive(Debug)]
pub struct ReviewPublisher {
    stop: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    counters: Arc<Counters>,
}

impl ReviewPublisher {
    #[must_use]
    pub fn counters(&self) -> PublisherCounters {
        PublisherCounters {
            picture_failed: self.counters.picture_failed.load(Ordering::Relaxed),
            snapshot_too_large: self.counters.snapshot_too_large.load(Ordering::Relaxed),
            updates_dropped: self.counters.updates_dropped.load(Ordering::Relaxed),
        }
    }

    /// Signals the worker and joins it: back within one receive tick of the transition it last processed.
    pub async fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let joined = tokio::task::spawn_blocking(move || self.worker.join()).await;
        // Ok(Err) means the worker panicked; a failed spawn means the runtime is already leaving with the process.
        if matches!(joined, Ok(Err(_))) {
            eprintln!("corvette-nvr: the review publisher thread panicked");
        }
    }
}

/// Publishes each transition from `receiver`: a new review first writes its picture from the ring, then the snapshot and the event go to `updates`, which a deployment without MQTT leaves empty.
///
/// The one worker thread writes the file and drives every render child synchronously through `runtime`; it ends when the handle is stopped or the transition sender is dropped.
#[must_use]
pub fn spawn(
    receiver: ReviewReceiver,
    updates: Option<mpsc::Sender<StateUpdate>>,
    settings: PublisherSettings,
) -> ReviewPublisher {
    let counters = Arc::new(Counters::default());
    let stop = Arc::new(AtomicBool::new(false));
    let worker_counters = Arc::clone(&counters);
    let worker_stop = Arc::clone(&stop);
    let runtime = tokio::runtime::Handle::current();
    let worker = std::thread::spawn(move || {
        publish_loop(
            &receiver,
            updates.as_ref(),
            &settings,
            &runtime,
            &worker_counters,
            &worker_stop,
        );
    });
    ReviewPublisher {
        stop,
        worker,
        counters,
    }
}

fn publish_loop(
    receiver: &ReviewReceiver,
    updates: Option<&mpsc::Sender<StateUpdate>>,
    settings: &PublisherSettings,
    runtime: &tokio::runtime::Handle,
    counters: &Counters,
    stop: &AtomicBool,
) {
    let mut last_severity: HashMap<i64, String> = HashMap::new();
    let mut stored: HashMap<i64, StoredPicture> = HashMap::new();
    let mut ctx = Context {
        last_severity: &mut last_severity,
        stored: &mut stored,
        updates,
        settings,
        runtime,
        counters,
    };
    while !stop.load(Ordering::Relaxed) {
        match receiver.queue().recv_timeout(RECV_TICK) {
            Ok(review) => handle_review(&review, &mut ctx),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

struct Context<'a> {
    last_severity: &'a mut HashMap<i64, String>,
    stored: &'a mut HashMap<i64, StoredPicture>,
    updates: Option<&'a mpsc::Sender<StateUpdate>>,
    settings: &'a PublisherSettings,
    runtime: &'a tokio::runtime::Handle,
    counters: &'a Counters,
}

fn handle_review(review: &ReviewTransition, ctx: &mut Context<'_>) {
    let raised_to_alert = matches!(review.kind, ReviewChange::Update)
        && review.severity == "alert"
        && ctx
            .last_severity
            .get(&review.id)
            .is_none_or(|previous| *previous != "alert");
    match review.kind {
        ReviewChange::New | ReviewChange::Update => {
            ctx.last_severity.insert(review.id, review.severity.clone());
        }
        ReviewChange::End => {
            ctx.last_severity.remove(&review.id);
            ctx.stored.remove(&review.id);
        }
    }
    match review.kind {
        ReviewChange::New => {
            if let Some(jpeg) = open_picture(review, ctx)
                && let Some(updates) = ctx.updates
            {
                publish_snapshot(review, jpeg, ctx, updates);
            }
        }
        ReviewChange::Update if raised_to_alert => {
            if let Some(updates) = ctx.updates {
                republish_stored(review, ctx, updates);
            }
        }
        ReviewChange::Update | ReviewChange::End => {}
    }
    if let Some(updates) = ctx.updates {
        let payload = event_json(review, ctx.settings.public_url.as_deref());
        let event = StateUpdate::Event {
            camera: review.camera.clone(),
            payload,
        };
        send_update(updates, event, ctx.counters);
    }
}

/// Writes the review's picture from the ring frame nearest the opening instant; the bytes come back only when the file landed.
fn open_picture(review: &ReviewTransition, ctx: &mut Context<'_>) -> Option<Vec<u8>> {
    let frame = ctx
        .settings
        .rings
        .get(&review.camera)?
        .nearest(review.start_ms, FRAME_TOLERANCE_MS)?;
    let marks: Vec<Mark<'_>> = frame
        .objects
        .iter()
        .map(|object| Mark {
            label: &object.label,
            score: object.score,
            edges: object.edges,
        })
        .collect();
    let mut pixels = (*frame.data).clone();
    draw_marks(&mut pixels, frame.width, frame.height, &marks);
    let Ok(jpeg) = ctx
        .runtime
        .block_on(encode_jpeg(&pixels, frame.width, frame.height))
    else {
        ctx.counters.note_picture_failed();
        return None;
    };
    let written = corvette_media_bridge::review_picture::write(
        &ctx.settings.root,
        &review.camera,
        review.start_ms,
        review.id,
        &jpeg,
    );
    if written.is_err() {
        ctx.counters.note_picture_failed();
        return None;
    }
    let remembered = marks
        .iter()
        .map(|mark| (mark.label.to_owned(), mark.score))
        .collect();
    ctx.stored.insert(
        review.id,
        StoredPicture {
            camera: review.camera.clone(),
            start_ms: review.start_ms,
            id: review.id,
            frame_time_ms: frame.time_ms,
            marks: remembered,
        },
    );
    Some(jpeg)
}

/// Publishes the written picture as the camera's snapshot, shrinking by each divisor in turn when the whole packet would not fit; giving up sends no snapshot.
fn publish_snapshot(
    review: &ReviewTransition,
    jpeg: Vec<u8>,
    ctx: &Context<'_>,
    updates: &mpsc::Sender<StateUpdate>,
) {
    let fits = |payload_len: usize| {
        snapshot_fits(
            &ctx.settings.prefix,
            &review.camera,
            payload_len,
            ctx.settings.max_snapshot_bytes,
        )
    };
    if fits(jpeg.len()) {
        let snapshot = StateUpdate::Snapshot {
            camera: review.camera.clone(),
            jpeg,
        };
        send_update(updates, snapshot, ctx.counters);
        return;
    }
    for divisor in SHRINK_DIVISORS {
        let Ok(shrunk) = ctx.runtime.block_on(shrink_jpeg(&jpeg, divisor)) else {
            break;
        };
        if fits(shrunk.len()) {
            let snapshot = StateUpdate::Snapshot {
                camera: review.camera.clone(),
                jpeg: shrunk,
            };
            send_update(updates, snapshot, ctx.counters);
            return;
        }
    }
    ctx.counters
        .snapshot_too_large
        .fetch_add(1, Ordering::Relaxed);
}

fn republish_stored(
    review: &ReviewTransition,
    ctx: &Context<'_>,
    updates: &mpsc::Sender<StateUpdate>,
) {
    let stored = corvette_media_bridge::review_picture::read(
        &ctx.settings.root,
        &review.camera,
        review.start_ms,
        review.id,
    );
    match stored {
        Ok(Some(jpeg)) => {
            let snapshot = StateUpdate::Snapshot {
                camera: review.camera.clone(),
                jpeg,
            };
            send_update(updates, snapshot, ctx.counters);
        }
        // Expired or never written: the event below still names the review.
        Ok(None) => {}
        Err(_) => ctx.counters.note_picture_failed(),
    }
}

fn send_update(updates: &mpsc::Sender<StateUpdate>, update: StateUpdate, counters: &Counters) {
    if updates.try_send(update).is_err() {
        counters.updates_dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// Builds the event payload by hand: `event_type` is the severity, `type` the change, `start` and `end` in seconds like the events route states them, and `url`, last, the review's absolute link when `public_url` is given.
#[must_use]
pub fn event_json(review: &ReviewTransition, public_url: Option<&str>) -> Vec<u8> {
    let kind = match review.kind {
        ReviewChange::New => "new",
        ReviewChange::Update => "update",
        ReviewChange::End => "end",
    };
    let end = review
        .end_ms
        .map_or_else(|| "null".to_owned(), seconds_number);
    let labels = quoted_list(&review.labels);
    let zones = quoted_list(&review.zones);
    let url = public_url.map_or_else(String::new, |base| {
        let link = format!("{base}/recordings?event={}", review.id);
        format!(",\"url\":\"{}\"", escape(&link))
    });
    format!(
        "{{\"event_type\":\"{event_type}\",\"type\":\"{kind}\",\"id\":{id},\"camera\":\"{camera}\",\"start\":{start},\"end\":{end},\"labels\":[{labels}],\"zones\":[{zones}]{url}}}",
        event_type = escape(&review.severity),
        id = review.id,
        camera = escape(&review.camera),
        start = seconds_number(review.start_ms),
    )
    .into_bytes()
}

fn quoted_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| format!("\"{}\"", escape(value)))
        .collect::<Vec<_>>()
        .join(",")
}

/// The events route's millisecond-to-seconds conversion, in the shortest JSON form that value serializes to.
fn seconds_number(millis: i64) -> String {
    let whole = millis.div_euclid(1000);
    let frac = millis.rem_euclid(1000);
    if frac == 0 {
        return format!("{whole}.0");
    }
    format!("{whole}.{}", format!("{frac:03}").trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::event_json;
    use corvette_media_bridge::review_transitions::{ReviewChange, ReviewTransition};

    fn review(kind: ReviewChange, severity: &str, end_ms: Option<i64>) -> ReviewTransition {
        ReviewTransition {
            kind,
            id: 7,
            camera: "front".to_owned(),
            severity: severity.to_owned(),
            start_ms: 1500,
            end_ms,
            labels: vec!["person".to_owned()],
            zones: vec!["yard".to_owned()],
        }
    }

    fn json(review: &ReviewTransition) -> String {
        String::from_utf8(event_json(review, None)).expect("built from strings")
    }

    #[test]
    fn an_open_review_states_end_null_and_seconds_in_three_places() {
        assert_eq!(
            json(&review(ReviewChange::New, "detection", None)),
            "{\"event_type\":\"detection\",\"type\":\"new\",\"id\":7,\"camera\":\"front\",\"start\":1.5,\"end\":null,\"labels\":[\"person\"],\"zones\":[\"yard\"]}"
        );
    }

    #[test]
    fn a_closed_review_states_end_as_a_seconds_number() {
        assert_eq!(
            json(&review(ReviewChange::End, "alert", Some(2500))),
            "{\"event_type\":\"alert\",\"type\":\"end\",\"id\":7,\"camera\":\"front\",\"start\":1.5,\"end\":2.5,\"labels\":[\"person\"],\"zones\":[\"yard\"]}"
        );
    }

    #[test]
    fn seconds_keep_the_events_route_shape_at_a_whole_and_a_small_end() {
        assert!(json(&review(ReviewChange::End, "alert", Some(2000))).contains("\"end\":2.0"));
        assert!(json(&review(ReviewChange::End, "alert", Some(1005))).contains("\"end\":1.005"));
    }

    #[test]
    fn a_label_escapes_quotes_backslash_unicode_and_a_control_character() {
        let mut review = review(ReviewChange::Update, "detection", None);
        review.labels = vec![
            "he said \"hi\"".to_owned(),
            "back\\slash".to_owned(),
            "café".to_owned(),
            "bell\u{7}".to_owned(),
        ];
        review.zones.clear();
        assert_eq!(
            json(&review),
            "{\"event_type\":\"detection\",\"type\":\"update\",\"id\":7,\"camera\":\"front\",\"start\":1.5,\"end\":null,\"labels\":[\"he said \\\"hi\\\"\",\"back\\\\slash\",\"café\",\"bell\\u0007\"],\"zones\":[]}"
        );
    }

    #[test]
    fn the_camera_name_is_escaped_too() {
        let mut review = review(ReviewChange::New, "alert", None);
        review.camera = "say\"it".to_owned();
        assert!(json(&review).contains("\"camera\":\"say\\\"it\""));
    }

    #[test]
    fn a_public_url_appends_the_link_as_the_last_member() {
        let payload = json_with_url(
            &review(ReviewChange::New, "alert", None),
            "https://view.example",
        );
        assert_eq!(
            payload,
            "{\"event_type\":\"alert\",\"type\":\"new\",\"id\":7,\"camera\":\"front\",\"start\":1.5,\"end\":null,\"labels\":[\"person\"],\"zones\":[\"yard\"],\"url\":\"https://view.example/recordings?event=7\"}"
        );
    }

    #[test]
    fn the_link_is_escaped_like_the_other_strings() {
        let payload = json_with_url(&review(ReviewChange::New, "alert", None), "http://a\\\"b");
        assert!(
            payload.ends_with("\"url\":\"http://a\\\\\\\"b/recordings?event=7\"}"),
            "{payload}"
        );
    }

    fn json_with_url(review: &ReviewTransition, public_url: &str) -> String {
        String::from_utf8(event_json(review, Some(public_url))).expect("built from strings")
    }
}
