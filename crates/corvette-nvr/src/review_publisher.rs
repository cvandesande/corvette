//! Committed review transitions become the review's stored picture, then the snapshot and the event that name it, in that order, from one thread.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::detect::RingFrame;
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

#[derive(Debug)]
pub struct StoredPicture {
    pub camera: String,
    pub start_ms: i64,
    pub id: i64,
    pub frame_time_ms: i64,
    /// The stored frame's objects, so a raise can recompute the score under the alert rule.
    pub marks: Vec<(String, f64)>,
    /// The stored frame's scored detection; `NEG_INFINITY` when no object qualifies.
    pub score: f64,
    /// The newest frame time the replace scan has looked at, so later scans see only newer frames.
    pub considered_ms: i64,
    pub severity: String,
    pub alert_labels: Vec<String>,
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
            corvette_log::warn(
                corvette_log::Component::Recorder,
                format_args!("review picture failed ({count} so far)"),
            );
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
            corvette_log::error(
                corvette_log::Component::Nvr,
                "the review publisher thread panicked",
            );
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
            let opened = open_picture(review, ctx);
            let replaced = replace_picture(review, ctx);
            if let (Some(updates), Some(jpeg)) = (ctx.updates, replaced.or(opened)) {
                publish_snapshot(review, jpeg, ctx, updates);
            }
            send_event(review, ctx);
        }
        ReviewChange::Update if raised_to_alert => {
            recompute_for_alert(review, ctx);
            let replaced = replace_picture(review, ctx);
            if let Some(updates) = ctx.updates {
                match replaced {
                    Some(jpeg) => publish_snapshot(review, jpeg, ctx, updates),
                    None => republish_stored(review, ctx, updates),
                }
            }
            send_event(review, ctx);
        }
        ReviewChange::Update => {
            if let (Some(updates), Some(jpeg)) = (ctx.updates, replace_picture(review, ctx)) {
                publish_snapshot(review, jpeg, ctx, updates);
            }
        }
        ReviewChange::End => send_event(review, ctx),
    }
}

fn send_event(review: &ReviewTransition, ctx: &Context<'_>) {
    let Some(updates) = ctx.updates else {
        return;
    };
    let payload = event_json(review, ctx.settings.public_url.as_deref());
    let event = StateUpdate::Event {
        camera: review.camera.clone(),
        payload,
    };
    send_update(updates, event, ctx.counters);
}

/// Recomputes the stored score and severity under the alert rule, so a raise scores a stored non-alert frame as nothing.
fn recompute_for_alert(review: &ReviewTransition, ctx: &mut Context<'_>) {
    if let Some(stored) = ctx.stored.get_mut(&review.id) {
        let score = scored(
            stored
                .marks
                .iter()
                .map(|(label, score)| (label.as_str(), *score)),
            "alert",
            &stored.alert_labels,
        );
        stored.score = score.unwrap_or(f64::NEG_INFINITY);
        "alert".clone_into(&mut stored.severity);
    }
}

/// Writes the strictly-best candidate newer than the last look, advancing the last look to the newest frame examined even on no replace.
/// The bytes come back only when a frame replaced; after `End` the entry is gone, so a later frame changes nothing.
fn replace_picture(review: &ReviewTransition, ctx: &mut Context<'_>) -> Option<Vec<u8>> {
    let ring = ctx.settings.rings.get(&review.camera)?;
    let (camera, start_ms, id, stored_score, severity, alert_labels, considered_ms) = {
        let stored = ctx.stored.get(&review.id)?;
        (
            stored.camera.clone(),
            stored.start_ms,
            stored.id,
            stored.score,
            stored.severity.clone(),
            stored.alert_labels.clone(),
            stored.considered_ms,
        )
    };
    let candidates = ring.since(considered_ms);
    if let Some(newest) = candidates.iter().map(|frame| frame.time_ms).max() {
        ctx.stored.get_mut(&review.id)?.considered_ms = newest;
    }
    let (frame, score) = pick_better(
        &candidates,
        stored_score,
        &severity,
        &alert_labels,
        considered_ms,
    )?;
    let jpeg = render_picture(ctx, &camera, start_ms, id, frame)?;
    let stored = ctx.stored.get_mut(&review.id)?;
    stored.score = score;
    stored.marks = frame
        .objects
        .iter()
        .map(|object| (object.label.clone(), object.score))
        .collect();
    stored.frame_time_ms = frame.time_ms;
    Some(jpeg)
}

/// The highest object confidence the rule scores: alert labels only once the review is an alert; `None` when no object qualifies.
fn scored<'a>(
    objects: impl Iterator<Item = (&'a str, f64)>,
    severity: &str,
    alert_labels: &[String],
) -> Option<f64> {
    let alert_only = severity == "alert";
    let mut best: Option<f64> = None;
    for (label, score) in objects {
        if alert_only && !alert_labels.iter().any(|alert| alert == label) {
            continue;
        }
        best = Some(best.map_or(score, |held| held.max(score)));
    }
    best
}

/// The strictly-best candidate newer than `after_ms` that beats `stored_score`; an equal score never qualifies and the earliest frame wins ties.
fn pick_better<'a>(
    candidates: &'a [RingFrame],
    stored_score: f64,
    severity: &str,
    alert_labels: &[String],
    after_ms: i64,
) -> Option<(&'a RingFrame, f64)> {
    let mut best: Option<(&RingFrame, f64)> = None;
    for frame in candidates.iter().filter(|frame| frame.time_ms > after_ms) {
        let Some(score) = scored(
            frame
                .objects
                .iter()
                .map(|object| (object.label.as_str(), object.score)),
            severity,
            alert_labels,
        ) else {
            continue;
        };
        if score <= stored_score {
            continue;
        }
        let wins = match best {
            None => true,
            Some((current, current_score)) => match score.total_cmp(&current_score) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => frame.time_ms < current.time_ms,
                std::cmp::Ordering::Less => false,
            },
        };
        if wins {
            best = Some((frame, score));
        }
    }
    best
}

/// Writes the nearest frame's picture at open and remembers it; an empty ring still records the review at negative infinity so a later frame can write the first picture.
fn open_picture(review: &ReviewTransition, ctx: &mut Context<'_>) -> Option<Vec<u8>> {
    let ring = ctx.settings.rings.get(&review.camera)?;
    let alert_labels = ctx
        .settings
        .alert_labels
        .get(&review.camera)
        .cloned()
        .unwrap_or_default();
    let Some(frame) = ring.nearest(review.start_ms, FRAME_TOLERANCE_MS) else {
        ctx.stored.insert(
            review.id,
            StoredPicture {
                camera: review.camera.clone(),
                start_ms: review.start_ms,
                id: review.id,
                frame_time_ms: review.start_ms,
                marks: Vec::new(),
                score: f64::NEG_INFINITY,
                considered_ms: review.start_ms,
                severity: review.severity.clone(),
                alert_labels,
            },
        );
        return None;
    };
    let jpeg = render_picture(ctx, &review.camera, review.start_ms, review.id, &frame)?;
    let marks: Vec<(String, f64)> = frame
        .objects
        .iter()
        .map(|object| (object.label.clone(), object.score))
        .collect();
    let score = scored(
        frame
            .objects
            .iter()
            .map(|object| (object.label.as_str(), object.score)),
        &review.severity,
        &alert_labels,
    )
    .unwrap_or(f64::NEG_INFINITY);
    ctx.stored.insert(
        review.id,
        StoredPicture {
            camera: review.camera.clone(),
            start_ms: review.start_ms,
            id: review.id,
            frame_time_ms: frame.time_ms,
            marks,
            score,
            considered_ms: frame.time_ms,
            severity: review.severity.clone(),
            alert_labels,
        },
    );
    Some(jpeg)
}

/// Draws, encodes and stores atomically; a render or write failure is counted and yields no bytes.
fn render_picture(
    ctx: &Context<'_>,
    camera: &str,
    start_ms: i64,
    id: i64,
    frame: &RingFrame,
) -> Option<Vec<u8>> {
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
    if corvette_media_bridge::review_picture::write(&ctx.settings.root, camera, start_ms, id, &jpeg)
        .is_err()
    {
        ctx.counters.note_picture_failed();
        return None;
    }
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
        Ok(Some(jpeg)) => publish_snapshot(review, jpeg, ctx, updates),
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
        let link = format!("{base}/events?event={}", review.id);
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
    use super::{pick_better, scored};
    use crate::detect::{RingFrame, RingObject};
    use corvette_media_bridge::review_transitions::{ReviewChange, ReviewTransition};
    use std::sync::Arc;

    #[test]
    fn a_failed_review_picture_warns_under_the_recorder_then_holds_its_interval() {
        let counters = super::Counters::default();
        let ((), captured) = crate::startup::captured_during(|| {
            counters.note_picture_failed();
            counters.note_picture_failed();
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Recorder,
                "review picture failed (1 so far)".to_string(),
            )),
            "the first failure warns with its running count: {captured:?}"
        );
        let warned = captured
            .iter()
            .filter(|(_, component, _)| *component == corvette_log::Component::Recorder)
            .count();
        assert_eq!(
            warned, 1,
            "the existing interval guard keeps the second failure quiet"
        );
    }

    fn frame(time_ms: i64, objects: &[(&str, f64)]) -> RingFrame {
        RingFrame {
            time_ms,
            width: 16,
            height: 16,
            data: Arc::new(Vec::new()),
            objects: objects
                .iter()
                .map(|(label, score)| RingObject {
                    label: (*label).to_owned(),
                    score: *score,
                    edges: [0, 0, 1, 1],
                })
                .collect(),
        }
    }

    fn scored_of(items: &[(&str, f64)], severity: &str, alert_labels: &[&str]) -> Option<f64> {
        let alerts: Vec<String> = alert_labels
            .iter()
            .map(|label| (*label).to_owned())
            .collect();
        scored(
            items.iter().map(|(label, score)| (*label, *score)),
            severity,
            &alerts,
        )
    }

    #[test]
    fn a_detection_review_scores_the_highest_object_of_any_label() {
        assert_eq!(
            scored_of(&[("car", 0.5), ("person", 0.7)], "detection", &[]),
            Some(0.7)
        );
    }

    #[test]
    fn an_alert_review_ignores_a_higher_scoring_object_outside_its_labels() {
        assert_eq!(
            scored_of(&[("car", 0.9), ("person", 0.4)], "alert", &["person"]),
            Some(0.4)
        );
    }

    #[test]
    fn an_alert_review_without_an_alert_labelled_object_scores_nothing() {
        assert_eq!(scored_of(&[("car", 0.9)], "alert", &["person"]), None);
    }

    #[test]
    fn no_object_scores_nothing_under_either_rule() {
        assert_eq!(scored_of(&[], "detection", &[]), None);
        assert_eq!(scored_of(&[], "alert", &["person"]), None);
    }

    #[test]
    fn a_candidate_equal_to_the_stored_score_does_not_replace() {
        let candidates = vec![frame(100, &[("person", 0.5)])];
        assert!(
            pick_better(&candidates, 0.5, "detection", &[], 50).is_none(),
            "an equal score is not strictly higher"
        );
    }

    #[test]
    fn a_candidate_strictly_above_the_stored_score_replaces() {
        let candidates = vec![frame(100, &[("person", 0.6)])];
        let best = pick_better(&candidates, 0.5, "detection", &[], 50).expect("higher wins");
        assert_eq!((best.0.time_ms, best.1), (100, 0.6));
    }

    #[test]
    fn a_candidate_below_the_stored_score_does_not_replace() {
        let candidates = vec![frame(100, &[("person", 0.4)])];
        assert!(pick_better(&candidates, 0.5, "detection", &[], 50).is_none());
    }

    #[test]
    fn a_candidate_at_or_before_the_considered_time_is_ignored() {
        let candidates = vec![frame(100, &[("person", 0.9)])];
        assert!(pick_better(&candidates, 0.0, "detection", &[], 100).is_none());
        assert!(pick_better(&candidates, 0.0, "detection", &[], 50).is_some());
    }

    #[test]
    fn the_best_alert_candidate_beats_a_higher_non_alert_candidate() {
        let candidates = vec![frame(10, &[("car", 0.9)]), frame(20, &[("person", 0.4)])];
        let best = pick_better(&candidates, 0.0, "alert", &["person".to_owned()], 0)
            .expect("the alert-labelled frame wins");
        assert_eq!((best.0.time_ms, best.1), (20, 0.4));
    }

    #[test]
    fn the_earliest_frame_wins_a_tie_between_equal_scores() {
        let candidates = vec![frame(20, &[("person", 0.6)]), frame(10, &[("person", 0.6)])];
        let best = pick_better(&candidates, 0.5, "detection", &[], 0).expect("one wins");
        assert_eq!(best.0.time_ms, 10, "the earlier frame wins an equal score");
    }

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
        assert!(
            payload.ends_with("\"url\":\"https://view.example/events?event=7\"}"),
            "{payload}"
        );
        assert_eq!(
            payload,
            "{\"event_type\":\"alert\",\"type\":\"new\",\"id\":7,\"camera\":\"front\",\"start\":1.5,\"end\":null,\"labels\":[\"person\"],\"zones\":[\"yard\"],\"url\":\"https://view.example/events?event=7\"}"
        );
    }

    #[test]
    fn the_link_is_escaped_like_the_other_strings() {
        let payload = json_with_url(&review(ReviewChange::New, "alert", None), "http://a\\\"b");
        assert!(
            payload.ends_with("\"url\":\"http://a\\\\\\\"b/events?event=7\"}"),
            "{payload}"
        );
    }

    fn json_with_url(review: &ReviewTransition, public_url: &str) -> String {
        String::from_utf8(event_json(review, Some(public_url))).expect("built from strings")
    }
}
