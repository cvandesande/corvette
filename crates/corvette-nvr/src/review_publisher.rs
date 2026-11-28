//! Committed review transitions become MQTT event messages, with one backing snapshot fetched ahead of each event that raised them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use corvette_api_server::still::DEFAULT_HEIGHT;
use corvette_media_bridge::review_transitions::{ReviewChange, ReviewReceiver, ReviewTransition};
use corvette_mqtt::discovery::escape;
use corvette_mqtt::service::StateUpdate;
use tokio::sync::mpsc;

const RECV_TICK: Duration = Duration::from_millis(500);
const FETCH_TIMEOUT: Duration = Duration::from_secs(2);
const FAILURE_LOG_INTERVAL_MS: i64 = 30_000;

/// What a finished snapshot fetch reports back to the publisher thread, which alone touches the update queue; both arms carry the event.
enum Done {
    Failed {
        camera: String,
        payload: Vec<u8>,
    },
    Ready {
        camera: String,
        jpeg: Vec<u8>,
        payload: Vec<u8>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PublisherCounters {
    pub fetch_failed: u64,
    pub in_flight_skipped: u64,
    pub updates_dropped: u64,
    pub backing_unset: u64,
}

#[derive(Debug, Default)]
struct Counters {
    fetch_failed: AtomicU64,
    in_flight_skipped: AtomicU64,
    updates_dropped: AtomicU64,
    backing_unset: AtomicU64,
    last_failure_log_ms: AtomicI64,
}

impl Counters {
    fn note_fetch_failed(&self) {
        let count = self.fetch_failed.fetch_add(1, Ordering::Relaxed) + 1;
        let now_ms = epoch_ms();
        let last_log_ms = self.last_failure_log_ms.load(Ordering::Relaxed);
        // Whichever racer wins the swap owns this interval's line, so the flood logs once, not per failure.
        if now_ms - last_log_ms >= FAILURE_LOG_INTERVAL_MS
            && self
                .last_failure_log_ms
                .compare_exchange(last_log_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            eprintln!("corvette-nvr: mqtt snapshot fetch failed ({count} so far)");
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
            fetch_failed: self.counters.fetch_failed.load(Ordering::Relaxed),
            in_flight_skipped: self.counters.in_flight_skipped.load(Ordering::Relaxed),
            updates_dropped: self.counters.updates_dropped.load(Ordering::Relaxed),
            backing_unset: self.counters.backing_unset.load(Ordering::Relaxed),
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

/// Publishes each transition from `receiver` as an event update, fetching one snapshot first when the review is new or an update raised it to alert.
///
/// A `backing_addr` too small to fetch from leaves snapshots skipped and counted once; fetches run one per camera at a time.
#[must_use]
pub fn spawn(
    receiver: ReviewReceiver,
    updates: mpsc::Sender<StateUpdate>,
    backing_addr: &str,
) -> ReviewPublisher {
    let counters = Arc::new(Counters::default());
    let stop = Arc::new(AtomicBool::new(false));
    let worker_counters = Arc::clone(&counters);
    let worker_stop = Arc::clone(&stop);
    let backing = backing_addr.to_owned();
    let runtime = tokio::runtime::Handle::current();
    let worker = std::thread::spawn(move || {
        publish_loop(
            &receiver,
            &updates,
            &backing,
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
    updates: &mpsc::Sender<StateUpdate>,
    backing: &str,
    runtime: &tokio::runtime::Handle,
    counters: &Counters,
    stop: &AtomicBool,
) {
    let mut last_severity: HashMap<i64, String> = HashMap::new();
    let mut in_flight: HashSet<String> = HashSet::new();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Done>();
    while !stop.load(Ordering::Relaxed) {
        while let Ok(done) = done_rx.try_recv() {
            match done {
                Done::Failed { camera, payload } => {
                    in_flight.remove(&camera);
                    counters.note_fetch_failed();
                    let event = StateUpdate::Event { camera, payload };
                    send_update(updates, event, counters);
                }
                Done::Ready {
                    camera,
                    jpeg,
                    payload,
                } => {
                    in_flight.remove(&camera);
                    let snapshot = StateUpdate::Snapshot {
                        camera: camera.clone(),
                        jpeg,
                    };
                    send_update(updates, snapshot, counters);
                    let event = StateUpdate::Event { camera, payload };
                    send_update(updates, event, counters);
                }
            }
        }
        match receiver.queue().recv_timeout(RECV_TICK) {
            Ok(review) => handle_review(
                &review,
                &mut ReviewEffects {
                    last_severity: &mut last_severity,
                    in_flight: &mut in_flight,
                    done_tx: &done_tx,
                    updates,
                    backing,
                    runtime,
                    counters,
                },
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

struct ReviewEffects<'a> {
    last_severity: &'a mut HashMap<i64, String>,
    in_flight: &'a mut HashSet<String>,
    done_tx: &'a std::sync::mpsc::Sender<Done>,
    updates: &'a mpsc::Sender<StateUpdate>,
    backing: &'a str,
    runtime: &'a tokio::runtime::Handle,
    counters: &'a Counters,
}

fn handle_review(review: &ReviewTransition, effects: &mut ReviewEffects<'_>) {
    let raised_to_alert = matches!(review.kind, ReviewChange::Update)
        && review.severity == "alert"
        && effects
            .last_severity
            .get(&review.id)
            .is_none_or(|previous| *previous != "alert");
    match review.kind {
        ReviewChange::New | ReviewChange::Update => {
            effects
                .last_severity
                .insert(review.id, review.severity.clone());
        }
        ReviewChange::End => {
            effects.last_severity.remove(&review.id);
        }
    }
    let snapshot_first = matches!(review.kind, ReviewChange::New) || raised_to_alert;
    let payload = event_json(review);
    let event = || StateUpdate::Event {
        camera: review.camera.clone(),
        payload: payload.clone(),
    };
    if !snapshot_first {
        send_update(effects.updates, event(), effects.counters);
        return;
    }
    if effects.backing.is_empty() {
        effects
            .counters
            .backing_unset
            .fetch_max(1, Ordering::Relaxed);
        send_update(effects.updates, event(), effects.counters);
        return;
    }
    if !effects.in_flight.insert(review.camera.clone()) {
        effects
            .counters
            .in_flight_skipped
            .fetch_add(1, Ordering::Relaxed);
        send_update(effects.updates, event(), effects.counters);
        return;
    }
    // The snapshot must reach the broker before the event naming it, so the loop emits both when the fetch reports back.
    let camera = review.camera.clone();
    let addr = effects.backing.to_owned();
    let done = effects.done_tx.clone();
    let fetch_runtime = effects.runtime.clone();
    effects.runtime.spawn_blocking(move || {
        let picture = fetch_runtime.block_on(tokio::time::timeout(
            FETCH_TIMEOUT,
            corvette_api_server::still::fetch_still(&addr, &camera, DEFAULT_HEIGHT),
        ));
        let reported = match picture {
            Ok(Ok(jpeg)) => Done::Ready {
                camera,
                jpeg,
                payload,
            },
            Ok(Err(_)) | Err(_) => Done::Failed { camera, payload },
        };
        let _done_noted = done.send(reported);
    });
}

fn send_update(updates: &mpsc::Sender<StateUpdate>, update: StateUpdate, counters: &Counters) {
    if updates.try_send(update).is_err() {
        counters.updates_dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// Builds the event payload by hand: `event_type` is the severity, `type` the change, `start` and `end` in seconds like the events route states them.
#[must_use]
pub fn event_json(review: &ReviewTransition) -> Vec<u8> {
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
    format!(
        "{{\"event_type\":\"{event_type}\",\"type\":\"{kind}\",\"id\":{id},\"camera\":\"{camera}\",\"start\":{start},\"end\":{end},\"labels\":[{labels}],\"zones\":[{zones}]}}",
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
        String::from_utf8(event_json(review)).expect("built from strings")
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
}
