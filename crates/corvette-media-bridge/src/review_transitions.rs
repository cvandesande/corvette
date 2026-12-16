//! Committed review-row changes leave the index writer here: one `ReviewTransition` per change on a bounded channel the writer never blocks on.

use crate::supervise::log_event;
use rusqlite::{Connection, params};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{SystemTime, UNIX_EPOCH};

pub const REVIEW_SINK_CAPACITY: usize = 256;
const DROP_LOG_INTERVAL_MS: i64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewChange {
    New,
    Update,
    End,
}

/// One committed change to one review row; `labels` and `zones` name the events overlapping the row's window and are empty when that read failed.
#[derive(Debug, Clone)]
pub struct ReviewTransition {
    pub kind: ReviewChange,
    pub id: i64,
    pub camera: String,
    pub severity: String,
    pub start_ms: i64,
    pub end_ms: Option<i64>,
    pub labels: Vec<String>,
    pub zones: Vec<String>,
}

#[derive(Debug, Default)]
struct SinkCounters {
    dropped: AtomicU64,
    enrichment_failed: AtomicU64,
    last_drop_log_ms: AtomicI64,
}

#[derive(Debug, Clone)]
pub struct ReviewSink {
    sender: SyncSender<ReviewTransition>,
    counters: Arc<SinkCounters>,
}

#[derive(Debug)]
pub struct ReviewReceiver {
    receiver: std::sync::mpsc::Receiver<ReviewTransition>,
}

#[must_use]
pub fn review_channel() -> (ReviewSink, ReviewReceiver) {
    let (sender, receiver) = std::sync::mpsc::sync_channel(REVIEW_SINK_CAPACITY);
    (
        ReviewSink {
            sender,
            counters: Arc::new(SinkCounters::default()),
        },
        ReviewReceiver { receiver },
    )
}

fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

impl ReviewSink {
    /// Hands one committed transition over without waiting: a full or disconnected channel counts the transition as dropped and logs at most one line per interval.
    pub fn try_emit(&self, transition: ReviewTransition) {
        if let Err(_lost) = self.sender.try_send(transition) {
            let dropped = self
                .counters
                .dropped
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            let now_ms = epoch_ms();
            let last_log_ms = self.counters.last_drop_log_ms.load(Ordering::Relaxed);
            // Whichever racer wins the swap owns this interval's line, so the flood logs once, not per drop.
            if now_ms.saturating_sub(last_log_ms) >= DROP_LOG_INTERVAL_MS
                && self
                    .counters
                    .last_drop_log_ms
                    .compare_exchange(last_log_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                log_event(
                    "reviews",
                    "transitions-dropped",
                    format_args!("dropped={dropped}"),
                );
            }
        }
    }

    #[must_use]
    pub fn dropped_count(&self) -> u64 {
        self.counters.dropped.load(Ordering::Relaxed)
    }

    pub(crate) fn note_enrichment_failure(&self) {
        self.counters
            .enrichment_failed
            .fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn enrichment_failure_count(&self) -> u64 {
        self.counters.enrichment_failed.load(Ordering::Relaxed)
    }
}

impl ReviewReceiver {
    #[must_use]
    pub const fn queue(&self) -> &std::sync::mpsc::Receiver<ReviewTransition> {
        &self.receiver
    }
}

pub(crate) fn window_overlaps(
    conn: &Connection,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
) -> Option<(Vec<String>, Vec<String>)> {
    let mut statement = conn
        .prepare(
            "SELECT label, zones_json FROM events \
             WHERE camera = ?1 AND start_ts < ?3 \
             AND MAX(COALESCE(end_ts, last_motion_ts), start_ts + 1) > ?2 \
             ORDER BY start_ts, id",
        )
        .ok()?;
    let mut rows = statement.query(params![camera, start_ms, end_ms]).ok()?;
    let mut labels: Vec<String> = Vec::new();
    let mut zones: Vec<String> = Vec::new();
    while let Some(row) = rows.next().ok()? {
        let label: String = row.get(0).ok()?;
        let zones_json: String = row.get(1).ok()?;
        let row_zones: Vec<String> = serde_json::from_str(&zones_json).ok()?;
        if !labels.contains(&label) {
            labels.push(label);
        }
        for zone in row_zones {
            if !zones.contains(&zone) {
                zones.push(zone);
            }
        }
    }
    Some((labels, zones))
}
