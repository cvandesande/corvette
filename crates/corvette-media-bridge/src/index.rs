//! The recording index: the sole `SQLite` writer, the per-camera sequence counter, and the range queries playback asks.

use crate::coverage::Coverage;
use crate::record_config::{MAX_PIECE_SPAN_MS, Review};
use crate::review_transitions::{self, ReviewChange, ReviewSink, ReviewTransition};
use crate::reviews;
use crate::reviews::ReviewCutoffs;
use crate::supervise::log_event;
use corvette_log::Component;
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub const PIECE_CHANNEL_CAPACITY: usize = 64;

const SCHEMA_VERSION: &str = "2";
const MIGRATABLE_SCHEMA_VERSION: &str = "1";

pub const ALERT_EVENT_CUTOFF_MS: i64 = 40_000;
pub const DETECTION_EVENT_CUTOFF_MS: i64 = 30_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pieces (
    camera TEXT NOT NULL,
    seq INTEGER NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    duration_s REAL NOT NULL,
    path TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    codec TEXT NOT NULL,
    upload_state TEXT NOT NULL DEFAULT 'local',
    PRIMARY KEY (camera, seq)
);
CREATE INDEX IF NOT EXISTS pieces_camera_start ON pieces(camera, start_ts);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    camera TEXT NOT NULL,
    track_id TEXT NOT NULL,
    label TEXT NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER,
    last_motion_ts INTEGER NOT NULL,
    first_motion INTEGER,
    box_json TEXT NOT NULL,
    zones_json TEXT NOT NULL,
    UNIQUE(camera, track_id, start_ts)
);
CREATE TABLE IF NOT EXISTS reviews (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    camera TEXT NOT NULL,
    severity TEXT NOT NULL CHECK (severity IN ('alert', 'detection')),
    start_ts INTEGER NOT NULL,
    end_ts INTEGER,
    last_activity_ts INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS reviews_camera_end ON reviews(camera, end_ts);
CREATE TABLE IF NOT EXISTS motion (
    camera TEXT NOT NULL,
    second INTEGER NOT NULL,
    UNIQUE(camera, second)
);
";

/// Pieces that touch one review class: `?1` camera, `?2` severity, `?3` the longest a piece can run, `?4` the class floor or `NULL` for no floor. Open rows always touch, closed rows touch while their `end_ts` sits at or after the floor.
pub const REVIEW_CLASS_SQL: &str = "
SELECT DISTINCT p.seq
FROM reviews r
JOIN pieces p
  ON p.camera = r.camera
 AND p.start_ts > r.start_ts - ?3
 AND p.start_ts < COALESCE(r.end_ts, r.last_activity_ts)
 AND p.end_ts > r.start_ts
WHERE r.camera = ?1
  AND r.severity = ?2
  AND (?4 IS NULL OR r.end_ts IS NULL OR r.end_ts >= ?4)
ORDER BY p.seq
";

/// Pieces whose half-open span covers a motion second: `?1` camera. The piece bounds become second-range bounds on the `UNIQUE(camera, second)` key: a row covers `second * 1000` up to the next second, so a second touches the piece when `second * 1000` lies inside the span.
pub const MOTION_CLASS_SQL: &str = "
SELECT p.seq
FROM pieces p
WHERE p.camera = ?1
  AND EXISTS (
    SELECT 1 FROM motion m
    WHERE m.camera = p.camera
      AND m.second >= p.start_ts / 1000
      AND m.second <= (p.end_ts - 1) / 1000)
ORDER BY p.seq
";

/// Overlap probe against review rows for one staged piece: `from_ms`/`to_ms` is the piece span with its end extended by the lead-in, `now_ms` is where an open item ends, `alerts_only` counts only alert severity.
#[derive(Debug)]
pub struct ReviewOverlap<'a> {
    pub camera: &'a str,
    pub from_ms: i64,
    pub to_ms: i64,
    pub now_ms: i64,
    pub alerts_only: bool,
}

#[derive(Debug, Clone)]
pub struct PieceRow {
    pub camera: String,
    pub seq: u64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub duration_s: f64,
    pub path: String,
    pub size_bytes: u64,
    pub codec: String,
}

/// One event row write, applied on the index writer's channel by the singleton writer task.
#[derive(Debug, Clone)]
pub enum EventWrite {
    Open {
        camera: String,
        track_id: String,
        label: String,
        start_ts: i64,
        first_motion_ts: i64,
        last_motion_ts: i64,
        box_json: String,
        zones_json: String,
    },
    Refresh {
        camera: String,
        track_id: String,
        start_ts: i64,
        last_motion_ts: i64,
        box_json: String,
        zones_json: String,
    },
    Close {
        camera: String,
        track_id: String,
        start_ts: i64,
        end_ts: i64,
    },
}

#[derive(Debug, Clone)]
pub struct ReviewActivity {
    pub camera: String,
    pub activity_ts: i64,
    pub is_alert: bool,
    pub cutoffs: ReviewCutoffs,
}

#[derive(Debug)]
pub enum IndexWrite {
    Piece(PieceRow),
    Event(EventWrite),
    Review(ReviewActivity),
    Motion {
        camera: String,
        second: i64,
    },
    Sweep {
        now_ms: i64,
        reviews: HashMap<String, Review>,
    },
    /// An accepted switch off: this camera's open reviews close at their rule instants now, whether or not the cutoff has passed.
    CloseCameraReviews {
        camera: String,
        cutoffs: ReviewCutoffs,
    },
    /// What one `alive` line proved: detection covered this camera's frames through `through_ms` on the frame-time clock.
    CoverageAdvance {
        camera: String,
        through_ms: i64,
    },
}

pub(crate) const DROP_LINE_INTERVAL_MS: i64 = 60_000;

/// A droppable kind the write queue turns away, one bit each, named in plain words in the drop line.
#[derive(Clone, Copy)]
enum DroppedKind {
    Refresh,
    Review,
    Motion,
    Coverage,
    Sweep,
}

const DROPPED_KINDS: [DroppedKind; 5] = [
    DroppedKind::Refresh,
    DroppedKind::Review,
    DroppedKind::Motion,
    DroppedKind::Coverage,
    DroppedKind::Sweep,
];

impl DroppedKind {
    /// The kind counted for a turned-away write; lane-guaranteed writes and recorder pieces count nowhere here.
    const fn of(write: &IndexWrite) -> Option<Self> {
        match write {
            IndexWrite::Event(EventWrite::Refresh { .. }) => Some(Self::Refresh),
            IndexWrite::Review(_) => Some(Self::Review),
            IndexWrite::Motion { .. } => Some(Self::Motion),
            IndexWrite::CoverageAdvance { .. } => Some(Self::Coverage),
            IndexWrite::Sweep { .. } => Some(Self::Sweep),
            IndexWrite::Piece(_)
            | IndexWrite::Event(EventWrite::Open { .. } | EventWrite::Close { .. })
            | IndexWrite::CloseCameraReviews { .. } => None,
        }
    }

    const fn bit(self) -> u64 {
        match self {
            Self::Refresh => 1,
            Self::Review => 2,
            Self::Motion => 4,
            Self::Coverage => 8,
            Self::Sweep => 16,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Refresh => "refresh",
            Self::Review => "review",
            Self::Motion => "motion",
            Self::Coverage => "coverage",
            Self::Sweep => "sweep",
        }
    }
}

/// Counts droppable writes the full queue turned away and spends one warn line per episode: the drop that opens the reporting window logs at once, later drops count quietly, and the first drop after the window logs the count and kinds since the last line.
#[derive(Debug)]
pub(crate) struct DropEpisode {
    pending: AtomicU64,
    kinds: AtomicU64,
    last_line_ms: AtomicI64,
}

impl DropEpisode {
    const fn new() -> Self {
        Self {
            pending: AtomicU64::new(0),
            kinds: AtomicU64::new(0),
            last_line_ms: AtomicI64::new(i64::MIN),
        }
    }

    /// Adds one turned-away write at `now_ms`; the write that opens or reopens the window emits the line.
    fn note_drop(&self, write: &IndexWrite, now_ms: i64) {
        self.pending.fetch_add(1, Ordering::Relaxed);
        if let Some(kind) = DroppedKind::of(write) {
            self.kinds.fetch_or(kind.bit(), Ordering::Relaxed);
        }
        let last_line_ms = self.last_line_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last_line_ms) < DROP_LINE_INTERVAL_MS
            || self
                .last_line_ms
                .compare_exchange(last_line_ms, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        let count = self.pending.swap(0, Ordering::Relaxed);
        let kinds = self.kinds.swap(0, Ordering::Relaxed);
        let mut names = String::new();
        for kind in DROPPED_KINDS {
            if kinds & kind.bit() != 0 {
                if !names.is_empty() {
                    names.push_str(", ");
                }
                names.push_str(kind.name());
            }
        }
        let noun = if count == 1 { "write" } else { "writes" };
        log_event(
            "events",
            "track-events-queue",
            format!("index queue full; {count} {noun} dropped: {names}"),
        );
    }
}

/// Both lanes into the one index writer thread. Event opens and closes ride a lane that is never full and never discards, so every window gets its bookend; everything the following lines repair rides a bounded lane that discards under pressure.
#[derive(Clone, Debug)]
pub struct IndexSenders {
    /// Refreshes, review activity, motion ticks, coverage advances and sweeps: a turn-away is counted in the drop episode.
    pub droppable: std::sync::mpsc::SyncSender<IndexWrite>,
    /// Opens, closes and switch-off review closes: never blocks and never discards.
    pub guaranteed: std::sync::mpsc::Sender<IndexWrite>,
    episode: Arc<DropEpisode>,
}

/// What came back from handing one write to the writer lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submission {
    Sent,
    Full,
    Disconnected,
}

impl IndexSenders {
    /// Assembles a handle from the two lane halves; a writer loop reading both with [`next_batch`] applies what arrives on them.
    #[must_use]
    pub fn from_parts(
        droppable: std::sync::mpsc::SyncSender<IndexWrite>,
        guaranteed: std::sync::mpsc::Sender<IndexWrite>,
    ) -> Self {
        Self {
            droppable,
            guaranteed,
            episode: Arc::new(DropEpisode::new()),
        }
    }

    const fn is_guaranteed(write: &IndexWrite) -> bool {
        matches!(
            write,
            IndexWrite::Event(EventWrite::Open { .. } | EventWrite::Close { .. })
                | IndexWrite::CloseCameraReviews { .. }
        )
    }

    const fn is_open(write: &IndexWrite) -> bool {
        matches!(write, IndexWrite::Event(EventWrite::Open { .. }))
    }

    /// Queues one write, blocking while the droppable lane is full.
    ///
    /// # Errors
    /// Returns [`Submission::Disconnected`] when the writer thread is gone.
    pub fn send(&self, write: IndexWrite) -> Result<(), Submission> {
        if Self::is_guaranteed(&write) {
            self.guaranteed.send(write)
        } else {
            self.droppable.send(write)
        }
        .map_err(|_| Submission::Disconnected)
    }

    /// Queues one write without blocking. A droppable write the full lane turns away is counted into the drop episode at `now_ms`; the guaranteed lane discards nothing.
    pub(crate) fn submit(&self, write: IndexWrite, now_ms: i64) -> Submission {
        if Self::is_guaranteed(&write) {
            return if self.guaranteed.send(write).is_ok() {
                Submission::Sent
            } else {
                Submission::Disconnected
            };
        }
        match self.droppable.try_send(write) {
            Ok(()) => Submission::Sent,
            Err(std::sync::mpsc::TrySendError::Full(write)) => {
                self.episode.note_drop(&write, now_ms);
                Submission::Full
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Submission::Disconnected,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub camera: String,
    pub track_id: String,
    pub label: String,
    pub start_ts: i64,
    pub end_ts: Option<i64>,
    pub last_motion_ts: i64,
    pub first_motion: Option<i64>,
}

#[derive(Debug)]
pub enum IndexError {
    Open {
        source: rusqlite::Error,
    },
    Setup {
        operation: &'static str,
        source: rusqlite::Error,
    },
    Pragma {
        operation: &'static str,
    },
    Version {
        found: String,
    },
    UnknownCamera {
        camera: String,
    },
    MetaValue {
        key: String,
    },
    Query {
        operation: &'static str,
        camera: String,
        source: rusqlite::Error,
    },
    OutOfRange {
        operation: &'static str,
        camera: String,
    },
    MissingRow {
        camera: String,
        seq: u64,
    },
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open { source } => write!(f, "opening the recording index failed: {source}"),
            Self::Setup { operation, source } => {
                write!(f, "recording index setup {operation} failed: {source}")
            }
            Self::Pragma { operation } => {
                write!(f, "recording index {operation} did not take effect")
            }
            Self::Version { found } => write!(
                f,
                "recording index schema_version is {found}, expected the version this build writes"
            ),
            Self::UnknownCamera { camera } => {
                write!(f, "next_seq camera {camera} is not known to the index")
            }
            Self::MetaValue { key } => {
                write!(f, "recording index meta key {key} does not hold an integer")
            }
            Self::Query {
                operation,
                camera,
                source,
            } => write!(f, "{operation} camera {camera} failed: {source}"),
            Self::OutOfRange { operation, camera } => write!(
                f,
                "{operation} camera {camera} carries a value outside the SQLite integer range"
            ),
            Self::MissingRow { camera, seq } => write!(
                f,
                "remove: the recording index holds no piece row for camera {camera} seq {seq}"
            ),
        }
    }
}

impl std::error::Error for IndexError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open { source } | Self::Setup { source, .. } | Self::Query { source, .. } => {
                Some(source)
            }
            Self::Version { .. }
            | Self::UnknownCamera { .. }
            | Self::MetaValue { .. }
            | Self::Pragma { .. }
            | Self::OutOfRange { .. }
            | Self::MissingRow { .. } => None,
        }
    }
}

fn query(operation: &'static str, camera: &str, source: rusqlite::Error) -> IndexError {
    IndexError::Query {
        operation,
        camera: camera.to_owned(),
        source,
    }
}

const fn setup(operation: &'static str, source: rusqlite::Error) -> IndexError {
    IndexError::Setup { operation, source }
}

fn sql_int(operation: &'static str, camera: &str, value: u64) -> Result<i64, IndexError> {
    i64::try_from(value).map_err(|_| IndexError::OutOfRange {
        operation,
        camera: camera.to_owned(),
    })
}

fn int_column(
    row: &Row<'_>,
    index: usize,
    operation: &'static str,
    camera: &str,
) -> Result<u64, IndexError> {
    let raw = row
        .get::<_, i64>(index)
        .map_err(|source| query(operation, camera, source))?;
    u64::try_from(raw).map_err(|_| IndexError::OutOfRange {
        operation,
        camera: camera.to_owned(),
    })
}

fn insert_review(
    conn: &Connection,
    camera: &str,
    severity: &str,
    at_ms: i64,
) -> Result<i64, IndexError> {
    conn.execute(
        "INSERT INTO reviews (camera, severity, start_ts, last_activity_ts) VALUES (?1, ?2, ?3, ?3)",
        params![camera, severity, at_ms],
    )
    .map_err(|source| query("review open", camera, source))?;
    Ok(conn.last_insert_rowid())
}

fn piece_seconds_key(camera: &str) -> String {
    format!("piece_seconds:{camera}")
}

fn last_seq_key(camera: &str) -> String {
    format!("last_seq:{camera}")
}

fn read_meta(
    conn: &Connection,
    key: &str,
    operation: &'static str,
) -> Result<Option<String>, IndexError> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(|source| setup(operation, source))
}

fn upsert_meta(
    conn: &Connection,
    key: &str,
    value: &str,
    operation: &'static str,
) -> Result<(), IndexError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(|source| setup(operation, source))?;
    Ok(())
}

fn parse_meta_u64(stored: Option<String>, key: &str) -> Result<u64, IndexError> {
    stored.map_or_else(
        || Ok(0),
        |text| {
            text.parse::<u64>().map_err(|_| IndexError::MetaValue {
                key: key.to_owned(),
            })
        },
    )
}

fn row_to_piece(
    row: &Row<'_>,
    operation: &'static str,
    camera: &str,
) -> Result<PieceRow, IndexError> {
    Ok(PieceRow {
        camera: row
            .get(0)
            .map_err(|source| query(operation, camera, source))?,
        seq: int_column(row, 1, operation, camera)?,
        start_ms: row
            .get(2)
            .map_err(|source| query(operation, camera, source))?,
        end_ms: row
            .get(3)
            .map_err(|source| query(operation, camera, source))?,
        duration_s: row
            .get(4)
            .map_err(|source| query(operation, camera, source))?,
        path: row
            .get(5)
            .map_err(|source| query(operation, camera, source))?,
        size_bytes: int_column(row, 6, operation, camera)?,
        codec: row
            .get(7)
            .map_err(|source| query(operation, camera, source))?,
    })
}

/// Hands out piece sequence numbers from the counter the [`Index`] writer keeps, so other threads share one source of truth.
#[derive(Clone, Debug)]
pub struct SeqAllocator {
    last_seq: Arc<Mutex<HashMap<String, u64>>>,
}

impl SeqAllocator {
    /// # Errors
    pub fn next(&self, camera: &str) -> Result<u64, IndexError> {
        let mut last_seq = self.last_seq.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(last) = last_seq.get_mut(camera) else {
            return Err(IndexError::UnknownCamera {
                camera: camera.to_owned(),
            });
        };
        let seq = last.checked_add(1).ok_or_else(|| IndexError::OutOfRange {
            operation: "next_seq",
            camera: camera.to_owned(),
        })?;
        *last = seq;
        drop(last_seq);
        Ok(seq)
    }

    pub fn raise_to(&self, camera: &str, seq: u64) {
        let mut last_seq = self.last_seq.lock().unwrap_or_else(PoisonError::into_inner);
        let last = last_seq.entry(camera.to_owned()).or_insert(0);
        *last = (*last).max(seq);
        drop(last_seq);
    }
}

/// The `(labels, zones, window end)` an open review last handed to the sink; an Update is sent when severity upgrades or any part differs.
#[derive(Clone, PartialEq, Eq)]
struct ReviewWindowSummary {
    labels: Vec<String>,
    zones: Vec<String>,
    window_end: i64,
}

pub struct Index {
    conn: Connection,
    last_seq: Arc<Mutex<HashMap<String, u64>>>,
    review_sink: Option<ReviewSink>,
    // Last summary handed to the sink per open review id, so a refresh that changes nothing sends nothing.
    review_window_labels: HashMap<i64, ReviewWindowSummary>,
    // Some only while a batch transaction is open: transitions wait here until the batch commits.
    pending_transitions: Option<Vec<ReviewTransition>>,
    #[cfg(test)]
    // Transaction endings this index issued: one per committed batch, one per applied write on the per-write fallback.
    commit_count: std::cell::Cell<u32>,
    #[cfg(test)]
    fail_next_commit: std::cell::Cell<bool>,
}

impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Index")
            .field("last_seq", &self.last_seq)
            .finish_non_exhaustive()
    }
}

impl Index {
    /// Opens the file, sets the pragmas every connection carries and verifies them, and creates any table the schema batch lacks.
    fn open_storage(path: &Path) -> Result<Connection, IndexError> {
        let conn = Connection::open(path).map_err(|source| IndexError::Open { source })?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
            .map_err(|source| setup("pragmas", source))?;
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(|source| setup("journal mode", source))?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(IndexError::Pragma {
                operation: "journal mode",
            });
        }
        let synchronous: i64 = conn
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .map_err(|source| setup("synchronous", source))?;
        if synchronous != 2 {
            return Err(IndexError::Pragma {
                operation: "synchronous",
            });
        }
        conn.execute_batch(SCHEMA)
            .map_err(|source| setup("schema", source))?;
        Ok(conn)
    }

    /// Opens the writer connection: [`Self::open_storage`] plus the version gate, the piece-seconds rows and the sequence seeding.
    ///
    /// # Errors
    /// Returns an error when the file cannot be opened or set up, a WAL or synchronous setting did not take effect, or its recorded schema version is neither this build's version nor the version that upgrades to it.
    pub fn open(path: &Path, cameras: &[(String, u32)]) -> Result<Self, IndexError> {
        let conn = Self::open_storage(path)?;
        let stored_version = read_meta(&conn, "schema_version", "schema version")?;
        match stored_version.as_deref() {
            Some(SCHEMA_VERSION) => {}
            Some(MIGRATABLE_SCHEMA_VERSION) => {
                // The new tables are additive, so the schema batch above already created whatever the stored version lacked.
                upsert_meta(&conn, "schema_version", SCHEMA_VERSION, "schema version")?;
            }
            Some(found) => {
                return Err(IndexError::Version {
                    found: found.to_owned(),
                });
            }
            None => upsert_meta(&conn, "schema_version", SCHEMA_VERSION, "schema version")?,
        }

        for (camera, piece_seconds) in cameras {
            upsert_meta(
                &conn,
                &piece_seconds_key(camera),
                &piece_seconds.to_string(),
                "piece seconds",
            )?;
        }

        let mut last_seq = HashMap::new();
        for (camera, _) in cameras {
            let key = last_seq_key(camera);
            let stored = read_meta(&conn, &key, "last seq")?;
            let value = parse_meta_u64(stored, &key)?;
            let committed: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM pieces WHERE camera = ?1",
                    params![camera],
                    |row| row.get(0),
                )
                .map_err(|source| setup("last seq", source))?;
            // A number allocated past the newest row lives only in a stored meta value an older build wrote; one past both must never be reused.
            last_seq.insert(
                camera.clone(),
                value.max(u64::try_from(committed).unwrap_or(0)),
            );
        }
        Ok(Self::from_connection(conn, last_seq))
    }

    fn from_connection(conn: Connection, last_seq: HashMap<String, u64>) -> Self {
        Self {
            conn,
            last_seq: Arc::new(Mutex::new(last_seq)),
            review_sink: None,
            review_window_labels: HashMap::new(),
            pending_transitions: None,
            #[cfg(test)]
            commit_count: std::cell::Cell::new(0),
            #[cfg(test)]
            fail_next_commit: std::cell::Cell::new(false),
        }
    }

    /// Opens a companion connection to a database whose writer connection [`Self::open`] already holds: the same pragmas and schema batch, but no version gate, no meta writes and no sequence seeding.
    ///
    /// # Errors
    /// Returns an error when the file cannot be opened or the WAL or synchronous setting did not take effect.
    pub fn open_secondary(path: &Path) -> Result<Self, IndexError> {
        let conn = Self::open_storage(path)?;
        Ok(Self::from_connection(conn, HashMap::new()))
    }

    /// Gives this index a sink for review-row transitions; with no sink the writer's behaviour is unchanged.
    pub fn attach_review_sink(&mut self, sink: ReviewSink) {
        self.review_sink = Some(sink);
    }

    /// Ends the open batch transaction; a test can arm the next end to fail with the transaction still open, as storage can reject a commit.
    fn end_batch_transaction(&self) -> Result<(), rusqlite::Error> {
        #[cfg(test)]
        if self.fail_next_commit.take() {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                Some("injected commit failure".to_owned()),
            ));
        }
        self.conn.execute_batch("COMMIT")
    }

    fn review_overlaps(
        &self,
        camera: &str,
        start_ms: i64,
        end_ms: Option<i64>,
    ) -> (Vec<String>, Vec<String>) {
        let window_end = end_ms.unwrap_or(start_ms);
        review_transitions::window_overlaps(&self.conn, camera, start_ms, window_end)
            .unwrap_or_else(|| {
                if let Some(sink) = &self.review_sink {
                    sink.note_enrichment_failure();
                }
                (Vec::new(), Vec::new())
            })
    }

    /// Delivers one transition to the sink now, or holds it while a batch transaction is open so a message never names a row a reader cannot find yet.
    fn deliver_transition(&mut self, transition: ReviewTransition) {
        if let Some(pending) = &mut self.pending_transitions {
            pending.push(transition);
            return;
        }
        if let Some(sink) = &self.review_sink {
            sink.try_emit(transition);
        }
    }

    fn emit_review_new(&mut self, id: i64, camera: &str, severity: &str, start_ms: i64) {
        if self.review_sink.is_none() {
            return;
        }
        let (labels, zones) = self.review_overlaps(camera, start_ms, None);
        self.review_window_labels.insert(
            id,
            ReviewWindowSummary {
                labels: labels.clone(),
                zones: zones.clone(),
                window_end: start_ms,
            },
        );
        self.deliver_transition(ReviewTransition {
            kind: ReviewChange::New,
            id,
            camera: camera.to_owned(),
            severity: severity.to_owned(),
            start_ms,
            end_ms: None,
            labels,
            zones,
        });
    }

    fn emit_review_update(
        &mut self,
        id: i64,
        camera: &str,
        current_severity: &str,
        start_ms: i64,
        window_end: i64,
        upgraded: bool,
    ) {
        if self.review_sink.is_none() {
            return;
        }
        let (labels, zones) = self.review_overlaps(camera, start_ms, Some(window_end));
        let summary = ReviewWindowSummary {
            labels: labels.clone(),
            zones: zones.clone(),
            window_end,
        };
        if !upgraded
            && self
                .review_window_labels
                .get(&id)
                .is_some_and(|sent| *sent == summary)
        {
            return;
        }
        self.review_window_labels.insert(id, summary);
        let severity = if upgraded {
            reviews::SEVERITY_ALERT
        } else {
            current_severity
        };
        self.deliver_transition(ReviewTransition {
            kind: ReviewChange::Update,
            id,
            camera: camera.to_owned(),
            severity: severity.to_owned(),
            start_ms,
            end_ms: None,
            labels,
            zones,
        });
    }

    fn emit_review_end(
        &mut self,
        id: i64,
        camera: &str,
        severity: &str,
        start_ms: i64,
        end_ms: i64,
    ) {
        if self.review_sink.is_none() {
            return;
        }
        let (labels, zones) = self.review_overlaps(camera, start_ms, Some(end_ms));
        self.review_window_labels.remove(&id);
        self.deliver_transition(ReviewTransition {
            kind: ReviewChange::End,
            id,
            camera: camera.to_owned(),
            severity: severity.to_owned(),
            start_ms,
            end_ms: Some(end_ms),
            labels,
            zones,
        });
    }

    /// # Errors
    pub fn next_seq(&mut self, camera: &str) -> Result<u64, IndexError> {
        self.allocator().next(camera)
    }

    /// Returns a handle that allocates the same per-camera sequence numbers as [`Self::next_seq`].
    #[must_use]
    pub fn allocator(&self) -> SeqAllocator {
        SeqAllocator {
            last_seq: Arc::clone(&self.last_seq),
        }
    }

    /// # Errors
    pub fn insert(&mut self, row: &PieceRow) -> Result<(), IndexError> {
        let seq_sql = sql_int("insert", &row.camera, row.seq)?;
        let size_sql = sql_int("insert", &row.camera, row.size_bytes)?;
        let tx = self
            .conn
            .savepoint()
            .map_err(|source| query("insert", &row.camera, source))?;
        tx.execute(
            "INSERT INTO pieces (camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                row.camera,
                seq_sql,
                row.start_ms,
                row.end_ms,
                row.duration_s,
                row.path,
                size_sql,
                row.codec
            ],
        )
        .map_err(|source| query("insert", &row.camera, source))?;

        tx.commit()
            .map_err(|source| query("insert", &row.camera, source))?;

        let mut memory = self.last_seq.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = memory.entry(row.camera.clone()).or_insert(0);
        *entry = (*entry).max(row.seq);
        drop(memory);
        Ok(())
    }

    /// # Errors
    /// Returns an error when the row is not present or cannot be deleted.
    pub fn remove(&mut self, camera: &str, seq: u64) -> Result<(), IndexError> {
        let seq_sql = sql_int("remove", camera, seq)?;
        let tx = self
            .conn
            .transaction()
            .map_err(|source| query("remove", camera, source))?;
        let deleted = tx
            .execute(
                "DELETE FROM pieces WHERE camera = ?1 AND seq = ?2",
                params![camera, seq_sql],
            )
            .map_err(|source| query("remove", camera, source))?;
        if deleted == 0 {
            return Err(IndexError::MissingRow {
                camera: camera.to_owned(),
                seq,
            });
        }
        tx.commit()
            .map_err(|source| query("remove", camera, source))?;
        Ok(())
    }

    /// # Errors
    pub fn all_pieces(&self) -> Result<Vec<PieceRow>, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec
                 FROM pieces
                 ORDER BY camera, seq",
            )
            .map_err(|source| query("all pieces", "", source))?;
        let mut rows = statement
            .query([])
            .map_err(|source| query("all pieces", "", source))?;
        let mut pieces = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|source| query("all pieces", "", source))?
        {
            pieces.push(row_to_piece(row, "all pieces", "")?);
        }
        Ok(pieces)
    }

    /// # Errors
    pub fn overlapping(
        &self,
        camera: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<PieceRow>, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec
                 FROM pieces
                 WHERE camera = ?1 AND end_ts > ?2 AND start_ts < ?3
                 ORDER BY start_ts",
            )
            .map_err(|source| query("overlapping", camera, source))?;
        let mut rows = statement
            .query(params![camera, from_ms, to_ms])
            .map_err(|source| query("overlapping", camera, source))?;
        let mut pieces = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|source| query("overlapping", camera, source))?
        {
            pieces.push(row_to_piece(row, "overlapping", camera)?);
        }
        Ok(pieces)
    }

    /// Piece sequences that touch one review class at `floor_ms`: open rows plus closed rows ending at or after the floor, `None` meaning every closed row touches.
    /// # Errors
    pub fn review_class_seqs(
        &self,
        camera: &str,
        severity: &str,
        floor_ms: Option<i64>,
    ) -> Result<Vec<u64>, IndexError> {
        let span = i64::from(MAX_PIECE_SPAN_MS);
        self.seqs(
            camera,
            "review class",
            REVIEW_CLASS_SQL,
            &[&camera, &severity, &span, &floor_ms],
        )
    }

    /// Piece sequences whose span covers at least one motion second of the camera.
    /// # Errors
    pub fn motion_class_seqs(&self, camera: &str) -> Result<Vec<u64>, IndexError> {
        self.seqs(camera, "motion class", MOTION_CLASS_SQL, &[&camera])
    }

    /// One ascending sequence list from one query, `bind` matching the statement's parameters in order.
    fn seqs(
        &self,
        camera: &str,
        label: &'static str,
        sql: &str,
        bind: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<u64>, IndexError> {
        let mut statement = self
            .conn
            .prepare(sql)
            .map_err(|source| query(label, camera, source))?;
        let mut rows = statement
            .query(bind)
            .map_err(|source| query(label, camera, source))?;
        let mut seqs = Vec::new();
        while let Some(row) = rows.next().map_err(|source| query(label, camera, source))? {
            seqs.push(int_column(row, 0, label, camera)?);
        }
        Ok(seqs)
    }

    /// Whether any review of the probe's camera reaches the span: the review's start must sit at or before `to_ms` (the piece end plus lead-in, so a review reaching back by the lead-in counts), an open review ends at `now_ms` and a closed one at its end.
    /// # Errors
    pub fn has_review_overlap(&self, probe: &ReviewOverlap<'_>) -> Result<bool, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT 1 FROM reviews
                 WHERE camera = ?1 AND start_ts <= ?2 AND COALESCE(end_ts, ?3) >= ?4
                   AND (?5 = 0 OR severity = 'alert')
                 LIMIT 1",
            )
            .map_err(|source| query("review overlap", probe.camera, source))?;
        statement
            .exists(params![
                probe.camera,
                probe.to_ms,
                probe.now_ms,
                probe.from_ms,
                probe.alerts_only
            ])
            .map_err(|source| query("review overlap", probe.camera, source))
    }

    /// Whether a motion second of the camera falls inside the span; each row covers the whole second from `second * 1000`.
    /// # Errors
    pub fn has_motion_overlap(
        &self,
        camera: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<bool, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT 1 FROM motion
                 WHERE camera = ?1 AND second * 1000 < ?2 AND second * 1000 + 1000 > ?3
                 LIMIT 1",
            )
            .map_err(|source| query("motion overlap", camera, source))?;
        statement
            .exists(params![camera, to_ms, from_ms])
            .map_err(|source| query("motion overlap", camera, source))
    }

    /// Deletes closed rows whose class window has passed in one transaction; the counts are `[events, reviews, motion, pictures]`.
    ///
    /// `unlink_pictures` receives `(id, start_ts)` of the reviews the same predicates delete, with the open transaction, before those rows go; it returns the picture count.
    ///
    /// A motion row ages from `second * 1000` at the motion window, a closed review from `end_ts` at its severity's own window, and an event row from `end_ts` at the longer of the two review windows with `0` in either meaning never; an open review never ages.
    pub(crate) fn prune_rows(
        &mut self,
        camera: &str,
        now_ms: i64,
        class_days: ClassDays,
        unlink_pictures: impl FnOnce(&rusqlite::Transaction, &[(i64, i64)]) -> usize,
    ) -> Result<[usize; 4], IndexError> {
        let tx = self
            .conn
            .transaction()
            .map_err(|source| query("prune", camera, source))?;
        let review_classes: [(&str, Option<i64>); 2] = [
            (
                "detection",
                crate::expiry::cutoff_ms(now_ms, Some(class_days.detection_days)),
            ),
            (
                "alert",
                crate::expiry::cutoff_ms(now_ms, Some(class_days.alert_days)),
            ),
        ];
        let mut doomed: Vec<(i64, i64)> = Vec::new();
        for (severity, floor_ms) in review_classes {
            let Some(floor_ms) = floor_ms else { continue };
            let mut statement = tx
                .prepare(
                    "SELECT id, start_ts FROM reviews
                     WHERE camera = ?1 AND severity = ?2 AND end_ts IS NOT NULL AND ?3 > end_ts",
                )
                .map_err(|source| query("prune picture list", camera, source))?;
            let found = statement
                .query_map(params![camera, severity, floor_ms], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .map_err(|source| query("prune picture list", camera, source))?;
            doomed.extend(
                found
                    .collect::<Result<Vec<(i64, i64)>, _>>()
                    .map_err(|source| query("prune picture list", camera, source))?,
            );
        }
        let mut counts = [0usize; 4];
        counts[3] = unlink_pictures(&tx, &doomed);
        let event_floor = if class_days.detection_days == 0 || class_days.alert_days == 0 {
            None
        } else {
            crate::expiry::cutoff_ms(
                now_ms,
                Some(class_days.detection_days.max(class_days.alert_days)),
            )
        };
        counts[0] = match event_floor {
            Some(floor_ms) => tx
                .execute(
                    "DELETE FROM events WHERE camera = ?1 AND end_ts IS NOT NULL AND ?2 > end_ts",
                    params![camera, floor_ms],
                )
                .map_err(|source| query("prune", camera, source))?,
            None => 0,
        };
        counts[1] = review_classes
            .into_iter()
            .filter_map(|(severity, floor_ms)| Some((severity, floor_ms?)))
            .map(|(severity, floor_ms)| {
                tx.execute(
                    "DELETE FROM reviews WHERE camera = ?1 AND severity = ?2 AND end_ts IS NOT NULL AND ?3 > end_ts",
                    params![camera, severity, floor_ms],
                )
                .map_err(|source| query("prune", camera, source))
            })
            .sum::<Result<usize, IndexError>>()?;
        counts[2] = match crate::expiry::cutoff_ms(now_ms, Some(class_days.motion_days)) {
            Some(floor_ms) => tx
                .execute(
                    "DELETE FROM motion WHERE camera = ?1 AND ?2 > second * 1000",
                    params![camera, floor_ms],
                )
                .map_err(|source| query("prune", camera, source))?,
            None => 0,
        };
        tx.commit()
            .map_err(|source| query("prune", camera, source))?;
        Ok(counts)
    }

    /// # Errors
    pub fn coverage(
        &self,
        camera: &str,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<(i64, i64)>, IndexError> {
        let pieces = self.overlapping(camera, from_ms, to_ms)?;
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for piece in pieces {
            match ranges.last_mut() {
                Some((_, end)) if piece.start_ms <= *end => *end = (*end).max(piece.end_ms),
                _ => ranges.push((piece.start_ms, piece.end_ms)),
            }
        }
        Ok(ranges)
    }

    fn insert_motion(&self, camera: &str, second: i64) -> Result<(), IndexError> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO motion (camera, second) VALUES (?1, ?2)",
                params![camera, second],
            )
            .map(|_| ())
            .map_err(|source| query("motion tick", camera, source))
    }

    /// Applies one event row write; a refresh or close for a row that is missing or already closed changes nothing.
    ///
    /// # Errors
    pub fn apply_event_write(&mut self, write: &EventWrite) -> Result<(), IndexError> {
        let outcome = match write {
            EventWrite::Open {
                camera,
                track_id,
                label,
                start_ts,
                first_motion_ts,
                last_motion_ts,
                box_json,
                zones_json,
            } => self.conn.execute(
                "INSERT INTO events (camera, track_id, label, start_ts, first_motion, last_motion_ts, box_json, zones_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(camera, track_id, start_ts) DO NOTHING",
                params![
                    camera,
                    track_id,
                    label,
                    start_ts,
                    first_motion_ts,
                    last_motion_ts,
                    box_json,
                    zones_json
                ],
            ),
            EventWrite::Refresh {
                camera,
                track_id,
                start_ts,
                last_motion_ts,
                box_json,
                zones_json,
            } => self.conn.execute(
                "UPDATE events SET last_motion_ts = MAX(last_motion_ts, ?4), box_json = ?5, zones_json = ?6
                 WHERE camera = ?1 AND track_id = ?2 AND start_ts = ?3 AND end_ts IS NULL",
                params![camera, track_id, start_ts, last_motion_ts, box_json, zones_json],
            ),
            EventWrite::Close {
                camera,
                track_id,
                start_ts,
                end_ts,
            } => self.conn.execute(
                "UPDATE events SET end_ts = ?4 WHERE camera = ?1 AND track_id = ?2 AND start_ts = ?3 AND end_ts IS NULL",
                params![camera, track_id, start_ts, end_ts],
            ),
        };
        outcome.map_err(|source| query("event write", "", source))?;
        Ok(())
    }

    /// Closes open events whose last motion is older than the camera's configured cutoff for the row's severity, and returns how many closed.
    ///
    /// # Errors
    pub fn close_stale_events(
        &mut self,
        now_ms: i64,
        reviews: &HashMap<String, Review>,
    ) -> Result<usize, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT camera, track_id, start_ts, label, last_motion_ts FROM events WHERE end_ts IS NULL",
            )
            .map_err(|source| query("sweep select", "", source))?;
        let mut rows = statement
            .query([])
            .map_err(|source| query("sweep select", "", source))?;
        let mut closing = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|source| query("sweep select", "", source))?
        {
            let camera: String = row
                .get(0)
                .map_err(|source| query("sweep select", "", source))?;
            let track_id: String = row
                .get(1)
                .map_err(|source| query("sweep select", "", source))?;
            let start_ts: i64 = row
                .get(2)
                .map_err(|source| query("sweep select", "", source))?;
            let label: String = row
                .get(3)
                .map_err(|source| query("sweep select", "", source))?;
            let last_motion_ts: i64 = row
                .get(4)
                .map_err(|source| query("sweep select", "", source))?;
            let is_alert = reviews
                .get(&camera)
                .is_some_and(|config| config.alert_labels.contains(&label));
            let cutoff = reviews
                .get(&camera)
                .map_or(ReviewCutoffs::DEFAULT, Review::cutoffs_ms)
                .for_severity(reviews::severity_for(is_alert));
            if now_ms.saturating_sub(last_motion_ts) > cutoff {
                closing.push((
                    camera,
                    track_id,
                    start_ts,
                    last_motion_ts.saturating_add(cutoff),
                ));
            }
        }
        let mut closed = 0usize;
        for (camera, track_id, start_ts, end_ts) in closing {
            self.conn
                .execute(
                    "UPDATE events SET end_ts = ?4 WHERE camera = ?1 AND track_id = ?2 AND start_ts = ?3 AND end_ts IS NULL",
                    params![camera, track_id, start_ts, end_ts],
                )
                .map_err(|source| query("sweep close", &camera, source))?;
            closed = closed.saturating_add(1);
        }
        Ok(closed)
    }

    /// Applies one event activity to the camera's review aggregation: extend the open item, upgrade and extend, close it and open a new one, or open the first item.
    ///
    /// # Errors
    pub fn apply_review_activity(&mut self, activity: &ReviewActivity) -> Result<(), IndexError> {
        let open = self
            .conn
            .query_row(
                "SELECT id, severity, last_activity_ts, start_ts FROM reviews WHERE camera = ?1 AND end_ts IS NULL",
                params![activity.camera],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?, row.get::<_, i64>(3)?)),
            )
            .optional()
            .map_err(|source| query("review lookup", &activity.camera, source))?;
        let severity = reviews::severity_for(activity.is_alert);
        match open {
            None => {
                let id =
                    insert_review(&self.conn, &activity.camera, severity, activity.activity_ts)?;
                self.emit_review_new(id, &activity.camera, severity, activity.activity_ts);
                Ok(())
            }
            Some((id, item_severity, last_activity_ts, start_ts)) => {
                let open_item = reviews::OpenReview {
                    id,
                    severity: item_severity,
                    last_activity_ts,
                };
                match reviews::on_open(
                    &open_item,
                    activity.activity_ts,
                    activity.is_alert,
                    activity.cutoffs,
                ) {
                    reviews::AggregationAction::Extend { upgrade_to_alert } => {
                        let statement = if upgrade_to_alert {
                            "UPDATE reviews SET severity = 'alert', last_activity_ts = MAX(last_activity_ts, ?2) WHERE id = ?1 AND end_ts IS NULL"
                        } else {
                            "UPDATE reviews SET last_activity_ts = MAX(last_activity_ts, ?2) WHERE id = ?1 AND end_ts IS NULL"
                        };
                        self.conn
                            .execute(statement, params![id, activity.activity_ts])
                            .map_err(|source| query("review extend", &activity.camera, source))?;
                        self.emit_review_update(
                            id,
                            &activity.camera,
                            &open_item.severity,
                            start_ts,
                            activity.activity_ts,
                            upgrade_to_alert,
                        );
                        Ok(())
                    }
                    reviews::AggregationAction::CloseThenOpen { closed_end_ts } => {
                        let tx = self
                            .conn
                            .savepoint()
                            .map_err(|source| query("review split", &activity.camera, source))?;
                        tx.execute(
                            "UPDATE reviews SET end_ts = ?2 WHERE id = ?1 AND end_ts IS NULL",
                            params![id, closed_end_ts],
                        )
                        .map_err(|source| query("review split", &activity.camera, source))?;
                        let new_id =
                            insert_review(&tx, &activity.camera, severity, activity.activity_ts)?;
                        tx.commit()
                            .map_err(|source| query("review split", &activity.camera, source))?;
                        self.emit_review_end(
                            id,
                            &activity.camera,
                            &open_item.severity,
                            start_ts,
                            closed_end_ts,
                        );
                        self.emit_review_new(
                            new_id,
                            &activity.camera,
                            severity,
                            activity.activity_ts,
                        );
                        Ok(())
                    }
                }
            }
        }
    }

    /// Closes open review items whose configured severity cutoff has strictly passed before `now_ms`, each at its own rule instant, and returns how many closed.
    ///
    /// # Errors
    pub fn close_stale_reviews(
        &mut self,
        now_ms: i64,
        reviews: &HashMap<String, Review>,
    ) -> Result<usize, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT id, severity, last_activity_ts, camera, start_ts FROM reviews WHERE end_ts IS NULL",
            )
            .map_err(|source| query("review sweep select", "", source))?;
        let mut rows = statement
            .query([])
            .map_err(|source| query("review sweep select", "", source))?;
        let mut closing = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|source| query("review sweep select", "", source))?
        {
            let id: i64 = row
                .get(0)
                .map_err(|source| query("review sweep select", "", source))?;
            let severity: String = row
                .get(1)
                .map_err(|source| query("review sweep select", "", source))?;
            let last_activity_ts: i64 = row
                .get(2)
                .map_err(|source| query("review sweep select", "", source))?;
            let camera: String = row
                .get(3)
                .map_err(|source| query("review sweep select", "", source))?;
            let start_ts: i64 = row
                .get(4)
                .map_err(|source| query("review sweep select", "", source))?;
            let cutoffs = reviews
                .get(&camera)
                .map_or(ReviewCutoffs::DEFAULT, Review::cutoffs_ms);
            let open_item = reviews::OpenReview {
                id,
                severity,
                last_activity_ts,
            };
            if let Some(end_ts) = reviews::sweep_close_ts(&open_item, now_ms, cutoffs) {
                closing.push((id, open_item.severity, camera, start_ts, end_ts));
            }
        }
        drop(rows);
        drop(statement);
        let mut closed = 0usize;
        for (id, severity, camera, start_ts, end_ts) in closing {
            let changed = self
                .conn
                .execute(
                    "UPDATE reviews SET end_ts = ?2 WHERE id = ?1 AND end_ts IS NULL",
                    params![id, end_ts],
                )
                .map_err(|source| query("review sweep close", "", source))?;
            closed = closed.saturating_add(changed);
            self.emit_review_end(id, &camera, &severity, start_ts, end_ts);
        }
        Ok(closed)
    }

    /// Closes every open review of one camera at its last activity plus its severity's cutoff regardless of whether that instant has passed, and returns how many closed.
    ///
    /// # Errors
    pub fn close_camera_reviews(
        &mut self,
        camera: &str,
        cutoffs: ReviewCutoffs,
    ) -> Result<usize, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT id, severity, last_activity_ts, start_ts FROM reviews WHERE camera = ?1 AND end_ts IS NULL",
            )
            .map_err(|source| query("review off select", camera, source))?;
        let rows = statement
            .query_map(params![camera], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(|source| query("review off select", camera, source))?;
        let mut closing = Vec::new();
        for row in rows {
            let (id, severity, last_activity_ts, start_ts) =
                row.map_err(|source| query("review off select", camera, source))?;
            let end_ts = last_activity_ts.saturating_add(cutoffs.for_severity(&severity));
            closing.push((id, severity, end_ts, start_ts));
        }
        drop(statement);
        let mut closed = 0usize;
        for (id, severity, end_ts, start_ts) in closing {
            let changed = self
                .conn
                .execute(
                    "UPDATE reviews SET end_ts = ?2 WHERE id = ?1 AND end_ts IS NULL",
                    params![id, end_ts],
                )
                .map_err(|source| query("review off close", camera, source))?;
            closed = closed.saturating_add(changed);
            self.emit_review_end(id, camera, &severity, start_ts, end_ts);
        }
        Ok(closed)
    }

    /// The count of events still open, the restart recovery number.
    ///
    /// # Errors
    pub fn open_event_count(&self) -> Result<i64, IndexError> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE end_ts IS NULL",
                [],
                |row| row.get(0),
            )
            .map_err(|source| query("open events", "", source))
    }

    /// The events of `camera`, oldest row first.
    ///
    /// # Errors
    pub fn events(&self, camera: &str) -> Result<Vec<EventRow>, IndexError> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT camera, track_id, label, start_ts, end_ts, last_motion_ts, first_motion
                 FROM events WHERE camera = ?1 ORDER BY id",
            )
            .map_err(|source| query("events", camera, source))?;
        let mut rows = statement
            .query(params![camera])
            .map_err(|source| query("events", camera, source))?;
        let mut events = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|source| query("events", camera, source))?
        {
            events.push(EventRow {
                camera: row
                    .get(0)
                    .map_err(|source| query("events", camera, source))?,
                track_id: row
                    .get(1)
                    .map_err(|source| query("events", camera, source))?,
                label: row
                    .get(2)
                    .map_err(|source| query("events", camera, source))?,
                start_ts: row
                    .get(3)
                    .map_err(|source| query("events", camera, source))?,
                end_ts: row
                    .get(4)
                    .map_err(|source| query("events", camera, source))?,
                last_motion_ts: row
                    .get(5)
                    .map_err(|source| query("events", camera, source))?,
                first_motion: row
                    .get(6)
                    .map_err(|source| query("events", camera, source))?,
            });
        }
        Ok(events)
    }
}

/// A failed write ends the writing camera's coverage at the write's own time. Returns whether the write reached the database.
pub(crate) fn apply_write(index: &mut Index, coverage: &Coverage, write: IndexWrite) -> bool {
    match write {
        IndexWrite::Piece(row) => {
            if index.insert(&row).is_err() {
                corvette_log::error(
                    Component::Index,
                    format_args!("index insert failed camera={} seq={}", row.camera, row.seq),
                );
                coverage.mark_lost(&row.camera, row.end_ms);
                return false;
            }
        }
        IndexWrite::Event(event) => {
            if let Err(source) = index.apply_event_write(&event) {
                corvette_log::error(
                    Component::Index,
                    format_args!("event write failed: {source}"),
                );
                match &event {
                    EventWrite::Open {
                        camera, start_ts, ..
                    } => coverage.mark_lost(camera, *start_ts),
                    EventWrite::Refresh {
                        camera,
                        last_motion_ts,
                        ..
                    } => coverage.mark_lost(camera, *last_motion_ts),
                    EventWrite::Close { camera, end_ts, .. } => coverage.mark_lost(camera, *end_ts),
                }
                return false;
            }
        }
        IndexWrite::Review(activity) => {
            if let Err(source) = index.apply_review_activity(&activity) {
                corvette_log::error(
                    Component::Index,
                    format_args!("review write failed: {source}"),
                );
                coverage.mark_lost(&activity.camera, activity.activity_ts);
                return false;
            }
        }
        IndexWrite::Motion { camera, second } => {
            if let Err(source) = index.insert_motion(&camera, second) {
                corvette_log::error(
                    Component::Index,
                    format_args!("motion tick failed: {source}"),
                );
                coverage.mark_lost(&camera, second.saturating_mul(1000));
                return false;
            }
        }
        IndexWrite::CoverageAdvance { camera, through_ms } => coverage.advance(&camera, through_ms),
        IndexWrite::Sweep { now_ms, reviews } => {
            match index.close_stale_events(now_ms, &reviews) {
                Err(source) => {
                    corvette_log::error(
                        Component::Index,
                        format_args!("event cutoff sweep failed: {source}"),
                    );
                }
                Ok(0) => {}
                Ok(closed) => log_event("events", "cutoff-close", format_args!("closed={closed}")),
            }
            match index.close_stale_reviews(now_ms, &reviews) {
                Err(source) => {
                    corvette_log::error(
                        Component::Index,
                        format_args!("review cutoff sweep failed: {source}"),
                    );
                }
                Ok(0) => {}
                Ok(closed) => log_event("reviews", "cutoff-close", format_args!("closed={closed}")),
            }
        }
        IndexWrite::CloseCameraReviews { camera, cutoffs } => {
            match index.close_camera_reviews(&camera, cutoffs) {
                Err(source) => {
                    corvette_log::error(
                        Component::Index,
                        format_args!("review off close failed: {source}"),
                    );
                }
                Ok(0) => {}
                Ok(closed) => log_event(&camera, "cutoff-close", format_args!("closed={closed}")),
            }
        }
    }
    true
}

/// Everything waiting on both lanes as one batch: queued opens first, then the received write and the rest of the droppable queue in order, then the closes, so each write sees the rows the earlier lines created.
pub(crate) fn next_batch(
    first: Option<IndexWrite>,
    droppable: &std::sync::mpsc::Receiver<IndexWrite>,
    guaranteed: &std::sync::mpsc::Receiver<IndexWrite>,
) -> Vec<IndexWrite> {
    let mut batch = Vec::with_capacity(PIECE_CHANNEL_CAPACITY + 1);
    let mut closes = Vec::new();
    for write in guaranteed.try_iter() {
        if IndexSenders::is_open(&write) {
            batch.push(write);
        } else {
            closes.push(write);
        }
    }
    if let Some(write) = first {
        batch.push(write);
    }
    batch.extend(droppable.try_iter().take(PIECE_CHANNEL_CAPACITY));
    batch.extend(closes);
    batch
}

/// Applies the writes in one `BEGIN IMMEDIATE` transaction so a burst costs one fsync. Each write runs in its own savepoint: a write that fails reverts alone, its transition messages go with it, and the others commit. A batch whose transaction cannot open applies each write on its own. A batch whose commit fails rolls its transaction back and is lost as a unit, and the in-memory state it had updated is restored to what the committed index holds.
pub(crate) fn apply_batch(index: &mut Index, coverage: &Coverage, writes: Vec<IndexWrite>) {
    if writes.is_empty() {
        return;
    }
    if let Err(source) = index.conn.execute_batch("BEGIN IMMEDIATE") {
        corvette_log::error(
            Component::Index,
            format!("index batch could not begin: {source}; applying writes one at a time"),
        );
        for write in writes {
            if apply_write(index, coverage, write) {
                #[cfg(test)]
                index
                    .commit_count
                    .set(index.commit_count.get().saturating_add(1));
            }
        }
        return;
    }
    index.pending_transitions = Some(Vec::new());
    let labels_before = index.review_window_labels.clone();
    let seq_before = index
        .last_seq
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for (number, write) in writes.into_iter().enumerate() {
        let savepoint = format!("write_{number}");
        let mark = index.pending_transitions.as_ref().map_or(0, Vec::len);
        let reverted = |index: &mut Index| {
            if let Some(pending) = &mut index.pending_transitions {
                pending.truncate(mark);
            }
        };
        if index
            .conn
            .execute_batch(&format!("SAVEPOINT {savepoint}"))
            .is_err()
        {
            if !apply_write(index, coverage, write) {
                reverted(index);
            }
            continue;
        }
        if apply_write(index, coverage, write) {
            if let Err(source) = index.conn.execute_batch(&format!("RELEASE {savepoint}")) {
                corvette_log::error(
                    Component::Index,
                    format!("index write {number} could not release: {source}"),
                );
            }
        } else {
            if let Err(source) = index
                .conn
                .execute_batch(&format!("ROLLBACK TO {savepoint}; RELEASE {savepoint}"))
            {
                corvette_log::error(
                    Component::Index,
                    format!("index write {number} could not revert: {source}"),
                );
            }
            reverted(index);
        }
    }
    let pending = index.pending_transitions.take().unwrap_or_default();
    match index.end_batch_transaction() {
        Ok(()) => {
            #[cfg(test)]
            index
                .commit_count
                .set(index.commit_count.get().saturating_add(1));
            if let Some(sink) = &index.review_sink {
                for transition in pending {
                    sink.try_emit(transition);
                }
            }
        }
        Err(source) => {
            corvette_log::error(
                Component::Index,
                format!("index batch commit failed: {source}; its writes are not in the index"),
            );
            if let Err(source) = index.conn.execute_batch("ROLLBACK") {
                corvette_log::error(
                    Component::Index,
                    format!("index batch rollback failed: {source}"),
                );
            }
            index.review_window_labels = labels_before;
            *index
                .last_seq
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = seq_before;
        }
    }
}

/// Hands the index to a writer thread fed by the returned [`IndexSenders`]; it returns the index once the senders are dropped and both lanes drain. The thread owns the only application of `coverage` advances and marks `coverage` lost whenever a write fails.
pub fn spawn_writer(
    index: Index,
    capacity: usize,
    coverage: Coverage,
) -> (IndexSenders, std::thread::JoinHandle<Index>) {
    let (droppable, droppable_rx) = std::sync::mpsc::sync_channel(capacity);
    let (guaranteed, guaranteed_rx) = std::sync::mpsc::channel();
    let senders = IndexSenders::from_parts(droppable, guaranteed);
    let handle = std::thread::spawn(move || {
        let mut index = index;
        while let Ok(first) = droppable_rx.recv() {
            let batch = next_batch(Some(first), &droppable_rx, &guaranteed_rx);
            apply_batch(&mut index, &coverage, batch);
        }
        apply_batch(
            &mut index,
            &coverage,
            next_batch(None, &droppable_rx, &guaranteed_rx),
        );
        index
    });
    (senders, handle)
}

pub const EXPIRY_PASS_INTERVAL_MS: i64 = 3_600_000;

pub type FreeSpaceReader = Box<dyn Fn(&Path) -> std::io::Result<u64> + Send>;

/// One camera's three class retention windows in days; a `0` window keeps its class forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassDays {
    pub motion_days: u32,
    pub detection_days: u32,
    pub alert_days: u32,
}

impl ClassDays {
    #[must_use]
    pub const fn interim_video_days(&self) -> u32 {
        next_smallest_window(
            next_smallest_window(
                next_smallest_window(0, self.motion_days),
                self.detection_days,
            ),
            self.alert_days,
        )
    }
}

const fn next_smallest_window(smallest: u32, window: u32) -> u32 {
    if window != 0 && (smallest == 0 || window < smallest) {
        window
    } else {
        smallest
    }
}

/// Storage root, per-camera class-days windows, dry-run switch, injected clock and injected free-space reader for the hourly expiry pass and the pressure pass.
pub struct ExpiryWiring {
    pub root: PathBuf,
    pub class_days: HashMap<String, ClassDays>,
    pub enforce: bool,
    pub clock: Box<dyn Fn() -> i64 + Send>,
    pub recording_cameras: usize,
    pub free_space: FreeSpaceReader,
}

impl std::fmt::Debug for ExpiryWiring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExpiryWiring")
            .field("root", &self.root)
            .field("class_days", &self.class_days)
            .field("enforce", &self.enforce)
            .field("clock", &"injected")
            .field("recording_cameras", &self.recording_cameras)
            .field("free_space", &"injected")
            .finish()
    }
}

/// Spawns the index thread pair through `gate_pass::spawn_writer_with_gating` with `gate: None`; `wiring.clock` is the passes' only clock read.
/// # Errors
pub fn spawn_writer_with_expiry(
    index: Index,
    maintenance: Index,
    capacity: usize,
    wiring: ExpiryWiring,
    coverage: Coverage,
) -> Result<(IndexSenders, crate::gate_pass::IndexThreads), std::io::Error> {
    crate::gate_pass::spawn_writer_with_gating(
        index,
        maintenance,
        capacity,
        wiring,
        coverage,
        None,
        crate::gate_pass::WriterDeath::exit_process(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: i64 = 86_400_000;
    const NOW_MS: i64 = 1_790_000_000_000;

    #[test]
    fn a_repeated_motion_tick_writes_the_row_once() {
        let root =
            std::env::temp_dir().join(format!("corvette-index-motion-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp root created");
        let index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
            .expect("index opens");
        index
            .insert_motion("front", 1_780_000_000)
            .expect("the first tick lands");
        index
            .insert_motion("front", 1_780_000_000)
            .expect("the repeated tick stays inert");
        let rows: i64 = index
            .conn
            .query_row("SELECT COUNT(*) FROM motion", [], |row| row.get(0))
            .expect("motion readable");
        assert_eq!(rows, 1, "the (camera, second) key dedupes the tick");
    }

    #[test]
    fn a_failed_piece_write_ends_the_cameras_coverage() {
        let root =
            std::env::temp_dir().join(format!("corvette-index-coverage-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp root created");
        let mut index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
            .expect("index opens");
        let coverage = Coverage::new();
        coverage.advance("front", 1_780_000_001_000);
        coverage.advance("front", 1_780_000_002_000);
        let row = PieceRow {
            camera: "front".to_owned(),
            seq: 9,
            start_ms: 1_780_000_001_000,
            end_ms: 1_780_000_002_000,
            duration_s: 1.0,
            path: "recordings/front/x.mp4".to_owned(),
            size_bytes: 1,
            codec: "h264".to_owned(),
        };
        apply_write(&mut index, &coverage, IndexWrite::Piece(row.clone()));
        apply_write(&mut index, &coverage, IndexWrite::Piece(row));
        coverage.advance("front", 1_780_000_003_000);
        assert!(
            !coverage.is_covered("front", 1_780_000_001_000, 1_780_000_003_000),
            "the rejected row ends the interval, so the next advance opens a new one"
        );
    }

    #[test]
    fn a_rejected_index_write_logs_its_failure_as_one_error_line() {
        let root =
            std::env::temp_dir().join(format!("corvette-index-write-error-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp root created");
        let mut index = Index::open(&root.join("index.sqlite"), &[("errcam".to_owned(), 4u32)])
            .expect("index opens");
        let coverage = Coverage::new();
        let row = PieceRow {
            camera: "errcam".to_owned(),
            seq: u64::MAX,
            start_ms: 1_780_000_001_000,
            end_ms: 1_780_000_002_000,
            duration_s: 1.0,
            path: "recordings/errcam/x.mp4".to_owned(),
            size_bytes: 1,
            codec: "h264".to_owned(),
        };
        let ((), triples) = crate::supervise::captured_during(|| {
            apply_write(&mut index, &coverage, IndexWrite::Piece(row));
        });
        assert!(
            !triples.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let failure = (
            corvette_log::Level::Error,
            Component::Index,
            "index insert failed camera=errcam seq=18446744073709551615".to_string(),
        );
        assert_eq!(
            triples.iter().filter(|triple| *triple == &failure).count(),
            1,
            "the rejected row logs exactly one error line: {triples:?}"
        );
        assert!(
            !coverage.is_covered("errcam", 1_780_000_001_000, 1_780_000_002_000),
            "the same write still ends the coverage"
        );
    }

    fn rs_files(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("source directory readable") {
            let path = entry.expect("source entry readable").path();
            if path.is_dir() {
                rs_files(&path, found);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }

    fn sources_insert_rows(file_name: &str, text: &str) -> bool {
        const WRITERS: [&str; 3] = ["index.rs", "recovery.rs", "staging_move.rs"];
        !WRITERS.contains(&file_name) && text.contains("index.insert(")
    }

    fn sources_call_move(file_name: &str, text: &str) -> bool {
        const MOVERS: [&str; 2] = ["staging_move.rs", "gate_pass.rs"];
        // The scan reads this very file, so the call shape is assembled to keep its literal out of index.rs.
        !MOVERS.contains(&file_name) && text.contains(concat!("move_staged_piece", "("))
    }

    #[test]
    fn only_the_writer_paths_insert_piece_rows() {
        let mut files = Vec::new();
        rs_files(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src")
                .as_ref(),
            &mut files,
        );
        for path in &files {
            let name = path.file_name().expect("a file name").to_string_lossy();
            let text = std::fs::read_to_string(path).expect("source file readable");
            assert!(
                !sources_insert_rows(&name, &text),
                "{name} inserts piece rows outside the writer paths"
            );
            assert!(
                !sources_call_move(&name, &text),
                "{name} moves staged pieces outside the writer paths"
            );
        }
        assert!(
            files
                .iter()
                .any(|path| path.file_name().is_some_and(|n| n == "recovery.rs")
                    && std::fs::read_to_string(path)
                        .expect("recovery source readable")
                        .contains("index.insert(")),
            "the rule must be able to see a real caller to police it"
        );
        assert!(
            files
                .iter()
                .any(|path| path.file_name().is_some_and(|n| n == "gate_pass.rs")
                    && std::fs::read_to_string(path)
                        .expect("gate_pass source readable")
                        .contains(concat!("move_staged_piece", "("))),
            "the move rule must be able to see a real caller to police it"
        );
    }

    #[test]
    fn the_insert_rule_flags_a_planted_caller() {
        assert!(sources_insert_rows(
            "smuggler.rs",
            "fn sneak(index: &mut Index) { index.insert(&row); }"
        ));
        assert!(!sources_insert_rows(
            "reader.rs",
            "fn peek(index: &Index) -> u64 { index.piece_count() }"
        ));
        assert!(!sources_insert_rows(
            "recovery.rs",
            "fn reindex(index: &mut Index) { index.insert(&row); }"
        ));
    }

    #[test]
    fn the_move_rule_flags_a_planted_caller() {
        let call = concat!("staging_move::move_staged_piece", "(&a, &b, index);");
        assert!(sources_call_move(
            "index.rs",
            &format!("fn sneak(index: &mut Index) {{ {call} }}")
        ));
        assert!(!sources_call_move(
            "gate_pass.rs",
            &format!("fn pass(index: &mut Index) {{ {call} }}")
        ));
        assert!(!sources_call_move(
            "reader.rs",
            "fn peek(index: &Index) -> u64 { index.piece_count() }"
        ));
    }

    #[test]
    fn prune_rows_calls_the_closure_while_the_doomed_rows_are_still_present() {
        let root =
            std::env::temp_dir().join(format!("corvette-index-prune-order-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).expect("temp root created");
        let mut index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
            .expect("index opens");
        index
            .conn
            .execute(
                "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
                 VALUES ('front', 'detection', 1000, 2000, 2000)",
                [],
            )
            .expect("closed review row");
        let saw_rows_present = std::cell::Cell::new(None);
        let counts = index
            .prune_rows(
                "front",
                100 * DAY_MS,
                ClassDays {
                    motion_days: 1,
                    detection_days: 1,
                    alert_days: 1,
                },
                |tx, doomed| {
                    let present = doomed.iter().all(|(id, _)| {
                        tx.prepare("SELECT 1 FROM reviews WHERE id = ?1")
                            .is_ok_and(|mut statement| statement.exists([*id]).unwrap_or(false))
                    });
                    saw_rows_present.set(Some(doomed.len() == 1 && present));
                    0
                },
            )
            .expect("prune runs");
        assert_eq!(counts, [0, 1, 0, 0], "the closed row past the floor left");
        assert_eq!(
            saw_rows_present.get(),
            Some(true),
            "the unlink point runs before the row delete"
        );
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_batch_costs_one_commit_and_a_rejected_write_reverts_alone() {
        let (root, mut index) = temp_index("batch");
        let coverage = Coverage::new();
        let observer =
            rusqlite::Connection::open(root.join("index.sqlite")).expect("observer opens");
        let data_version = |observer: &rusqlite::Connection| -> i64 {
            observer
                .query_row("PRAGMA data_version", [], |row| row.get(0))
                .expect("data version readable")
        };
        apply_batch(
            &mut index,
            &coverage,
            vec![IndexWrite::Motion {
                camera: "front".to_owned(),
                second: NOW_MS / 1000,
            }],
        );
        let before = data_version(&observer);
        let commits_before = index.commit_count.get();
        apply_batch(
            &mut index,
            &coverage,
            vec![
                IndexWrite::Motion {
                    camera: "front".to_owned(),
                    second: NOW_MS / 1000 + 1,
                },
                IndexWrite::Piece(piece("front", 3, NOW_MS, NOW_MS + 4_000)),
                IndexWrite::Piece(piece("front", 3, NOW_MS, NOW_MS + 4_000)),
                IndexWrite::Piece(piece("front", 4, NOW_MS + 4_000, NOW_MS + 8_000)),
            ],
        );
        assert_eq!(
            data_version(&observer) - before,
            1,
            "the batch of four writes cost one commit"
        );
        assert_eq!(
            index.commit_count.get() - commits_before,
            1,
            "one transaction ended the burst, and the rejected write did not end one of its own"
        );
        let pieces: i64 = index
            .conn
            .query_row(
                "SELECT COUNT(*) FROM pieces WHERE camera = 'front' AND seq IN (3, 4)",
                [],
                |row| row.get(0),
            )
            .expect("pieces readable");
        assert_eq!(
            pieces, 2,
            "the neighbours of the rejected piece committed and the rejected row is absent"
        );
        let motions: i64 = index
            .conn
            .query_row(
                "SELECT COUNT(*) FROM motion WHERE camera = 'front'",
                [],
                |row| row.get(0),
            )
            .expect("motion readable");
        assert_eq!(motions, 2, "the motion writes on either side committed");
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    fn memory_seq(index: &Index) -> u64 {
        index
            .last_seq
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get("front")
            .copied()
            .unwrap_or(0)
    }

    fn committed_seqs(observer: &rusqlite::Connection) -> Vec<u64> {
        observer
            .query_row(
                "SELECT group_concat(seq) FROM pieces WHERE camera = 'front'",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .expect("pieces readable")
            .map_or_else(Vec::new, |joined| {
                joined
                    .split(',')
                    .map(|seq| seq.parse().expect("numeric seq"))
                    .collect()
            })
    }

    #[test]
    fn a_failed_batch_commit_leaves_the_connection_clean_and_memory_accurate() {
        let (root, mut index) = temp_index("commit-failure");
        let coverage = Coverage::new();
        let observer =
            rusqlite::Connection::open(root.join("index.sqlite")).expect("observer opens");
        let (sink, receiver) = review_transitions::review_channel();
        index.attach_review_sink(sink);
        let review = |activity_ts| {
            IndexWrite::Review(ReviewActivity {
                camera: "front".to_owned(),
                activity_ts,
                is_alert: false,
                cutoffs: ReviewCutoffs::DEFAULT,
            })
        };
        apply_batch(&mut index, &coverage, vec![review(NOW_MS)]);
        assert_eq!(
            receiver.queue().try_iter().count(),
            1,
            "the committed open reached the sink"
        );
        index.fail_next_commit.set(true);
        apply_batch(
            &mut index,
            &coverage,
            vec![
                IndexWrite::Piece(piece("front", 100, NOW_MS, NOW_MS + 4_000)),
                review(NOW_MS + 5_000),
            ],
        );
        assert_eq!(
            committed_seqs(&observer),
            Vec::<u64>::new(),
            "the lost batch stays invisible to a second connection"
        );
        assert_eq!(
            memory_seq(&index),
            0,
            "the lost batch left no sequence in memory; reissuing its writes from memory must succeed"
        );
        assert_eq!(
            receiver.queue().try_iter().count(),
            0,
            "the discarded batch emits no transition"
        );
        apply_batch(
            &mut index,
            &coverage,
            vec![
                IndexWrite::Piece(piece("front", 7, NOW_MS + 5_000, NOW_MS + 9_000)),
                review(NOW_MS + 5_000),
            ],
        );
        assert_eq!(
            committed_seqs(&observer),
            vec![7],
            "the next batch commits on the same connection"
        );
        assert!(
            receiver
                .queue()
                .try_iter()
                .any(|item| matches!(item.kind, ReviewChange::Update)),
            "the retried update re-emits instead of being skipped as already sent"
        );
        assert_eq!(
            memory_seq(&index),
            7,
            "memory holds the newest committed sequence"
        );
        index
            .remove("front", 7)
            .expect("a later delete opens its transaction cleanly");
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_reopened_database_never_reuses_a_stored_sequence_number() {
        let (root, index) = temp_index("seq-meta");
        index
            .conn
            .execute(
                "INSERT INTO meta (key, value) VALUES ('last_seq:front', '40')",
                [],
            )
            .expect("stored meta written");
        drop(index);
        let mut reopened = Index::open(
            &root.join("index.sqlite"),
            &[("front".to_owned(), 4u32), ("back".to_owned(), 4u32)],
        )
        .expect("index reopens");
        assert_eq!(
            reopened.next_seq("front").expect("seq allocated"),
            41,
            "the stored number is never handed out again even with no rows above it"
        );
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn the_allocator_continues_after_the_highest_committed_sequence() {
        let (root, mut index) = temp_index("seq-max");
        index
            .insert(&piece("front", 7, NOW_MS, NOW_MS + 4_000))
            .expect("piece committed");
        drop(index);
        let mut reopened = Index::open(
            &root.join("index.sqlite"),
            &[("front".to_owned(), 4u32), ("back".to_owned(), 4u32)],
        )
        .expect("index reopens");
        assert_eq!(
            reopened.next_seq("front").expect("seq allocated"),
            8,
            "allocation continues after the highest committed row with no stored meta"
        );
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    fn temp_index(name: &str) -> (std::path::PathBuf, Index) {
        let root =
            std::env::temp_dir().join(format!("corvette-index-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).expect("temp root created");
        let index = Index::open(
            &root.join("index.sqlite"),
            &[("front".to_owned(), 4u32), ("back".to_owned(), 4u32)],
        )
        .expect("index opens");
        (root, index)
    }

    fn piece(camera: &str, seq: u64, start_ms: i64, end_ms: i64) -> PieceRow {
        PieceRow {
            camera: camera.to_owned(),
            seq,
            start_ms,
            end_ms,
            duration_s: 1.0,
            path: format!("recordings/{camera}/x-{seq}.mp4"),
            size_bytes: 1,
            codec: "h264".to_owned(),
        }
    }

    fn seed_closed_review(index: &Index, severity: &str, start_ms: i64, end_ms: i64) {
        index
            .conn
            .execute(
                "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
                 VALUES ('front', ?1, ?2, ?3, ?3)",
                params![severity, start_ms, end_ms],
            )
            .expect("closed review row");
    }

    fn seed_open_review(index: &Index, severity: &str, start_ms: i64, last_activity_ms: i64) {
        index
            .conn
            .execute(
                "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts)
                 VALUES ('front', ?1, ?2, NULL, ?3)",
                params![severity, start_ms, last_activity_ms],
            )
            .expect("open review row");
    }

    fn seed_closed_event(index: &Index, end_ms: i64) {
        index
            .conn
            .execute(
                "INSERT INTO events (camera, track_id, label, start_ts, end_ts, last_motion_ts, box_json, zones_json)
                 VALUES ('front', ?1, 'car', ?2, ?3, ?2, '[]', '[]')",
                params![end_ms.to_string(), end_ms.saturating_sub(60_000), end_ms],
            )
            .expect("closed event row");
    }

    #[test]
    fn close_stale_events_closes_a_row_with_the_extreme_timestamp() {
        let (root, mut index) = temp_index("stale-extremes");
        index
            .conn
            .execute(
                "INSERT INTO events (camera, track_id, label, start_ts, first_motion, last_motion_ts, box_json, zones_json)
                 VALUES ('front', 'extreme', 'car', ?1, ?1, ?1, '[]', '[]')",
                params![i64::MIN],
            )
            .expect("event row with the extreme timestamp");
        let closed = index
            .close_stale_events(NOW_MS, &HashMap::new())
            .expect("stale sweep runs");
        assert_eq!(closed, 1, "the saturated gap reads as past the cutoff");
        let events = index.events("front").expect("events read");
        assert_eq!(events.len(), 1);
        assert!(events[0].end_ts.is_some(), "the extreme row is closed");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn next_seq_at_the_counter_ceiling_is_an_error() {
        let (root, mut index) = temp_index("seq-ceiling");
        index.allocator().raise_to("front", u64::MAX);
        assert!(
            matches!(index.next_seq("front"), Err(IndexError::OutOfRange { .. })),
            "the ceiling answers with the range error, never a wrapped count"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn close_camera_reviews_closes_a_row_at_the_extreme_activity_instant() {
        let (root, mut index) = temp_index("review-off-extreme");
        seed_open_review(&index, "alert", NOW_MS - 60_000, i64::MAX - 10);
        let closed = index
            .close_camera_reviews("front", ReviewCutoffs::DEFAULT)
            .expect("review-off close runs");
        assert_eq!(closed, 1, "the saturated end stays a valid instant");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn review_class_membership_flags_exactly_the_touching_pieces() {
        let (root, mut index) = temp_index("review-membership");
        let alert = NOW_MS - 10 * DAY_MS;
        let detection = NOW_MS - 5 * DAY_MS;
        let open_start = NOW_MS - 2 * DAY_MS;
        let open_end = NOW_MS - DAY_MS;
        seed_closed_review(&index, "alert", alert, alert + 600_000);
        seed_closed_review(&index, "detection", detection, detection + 60_000);
        seed_open_review(&index, "alert", open_start, open_end);
        index
            .insert(&piece("front", 1, alert - 1000, alert + 1000))
            .expect("piece inside the alert");
        index
            .insert(&piece("front", 2, detection + 10_000, detection + 40_000))
            .expect("piece inside the detection");
        index
            .insert(&piece("front", 3, open_start + 10_000, open_start + 80_000))
            .expect("piece inside the open review");
        index
            .insert(&piece("front", 4, alert - 5_000, alert))
            .expect("piece ending at the alert start");
        index
            .insert(&piece("front", 5, alert + 600_000, alert + 660_000))
            .expect("piece starting at the alert end");
        index
            .insert(&piece(
                "front",
                6,
                alert - i64::from(MAX_PIECE_SPAN_MS) + 1,
                alert + 1,
            ))
            .expect("piece of the longest allowed span overlapping the alert start");
        index
            .insert(&piece("front", 7, open_end + 1_000, open_end + 61_000))
            .expect("piece past the open review's last activity");
        let alerts = index
            .review_class_seqs("front", "alert", Some(NOW_MS - 30 * DAY_MS))
            .expect("alert set reads");
        assert_eq!(
            alerts,
            vec![1, 3, 6],
            "the closed alert, the open row counted through last_activity, and the longest-span overlap"
        );
        let detections = index
            .review_class_seqs("front", "detection", Some(NOW_MS - 30 * DAY_MS))
            .expect("detection set reads");
        assert_eq!(detections, vec![2], "each severity flags its own pieces");
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_review_closed_before_the_class_floor_keeps_nothing_it_overlaps() {
        let (root, mut index) = temp_index("review-floor");
        let aged_end = NOW_MS - 400 * DAY_MS;
        let boundary_end = NOW_MS - 30 * DAY_MS;
        seed_closed_review(&index, "alert", aged_end - 60_000, aged_end);
        seed_closed_review(&index, "alert", boundary_end - 60_000, boundary_end);
        index
            .insert(&piece("front", 1, aged_end - 30_000, aged_end + 30_000))
            .expect("piece on the aged row");
        index
            .insert(&piece(
                "front",
                2,
                boundary_end - 30_000,
                boundary_end + 30_000,
            ))
            .expect("piece on the boundary row");
        let kept = index
            .review_class_seqs("front", "alert", Some(boundary_end))
            .expect("floored set reads");
        assert_eq!(
            kept,
            vec![2],
            "a row ending exactly at the floor still touches its piece"
        );
        let all = index
            .review_class_seqs("front", "alert", None)
            .expect("unfloored set reads");
        assert_eq!(all, vec![1, 2], "without a floor every closed row counts");
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn motion_class_membership_covers_a_second_exactly() {
        let (root, mut index) = temp_index("motion-membership");
        let second = 1_780_000_000i64;
        index.insert_motion("front", second).expect("motion row");
        index
            .insert_motion("front", second + 10)
            .expect("motion row");
        index
            .insert_motion("back", second)
            .expect("other camera motion row");
        index
            .insert(&piece("front", 1, second * 1000 - 500, second * 1000 + 500))
            .expect("piece across the second's start");
        index
            .insert(&piece(
                "front",
                2,
                (second + 10) * 1000,
                (second + 10) * 1000 + 1000,
            ))
            .expect("piece covering a whole second");
        index
            .insert(&piece(
                "front",
                3,
                (second + 1) * 1000,
                (second + 1) * 1000 + 1000,
            ))
            .expect("piece starting when the first second ends");
        index
            .insert(&piece("back", 1, second * 1000, second * 1000 + 1000))
            .expect("other camera piece");
        let flagged = index.motion_class_seqs("front").expect("motion set reads");
        assert_eq!(
            flagged,
            vec![1, 2],
            "a second touching the half-open span counts, one ending at its start does not"
        );
        let back = index.motion_class_seqs("back").expect("other set reads");
        assert_eq!(back, vec![1], "each camera reads its own seconds");
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn each_row_table_ages_at_its_own_class_window() {
        let (root, mut index) = temp_index("prune-classes");
        seed_closed_review(
            &index,
            "detection",
            NOW_MS - 31 * DAY_MS - 60_000,
            NOW_MS - 31 * DAY_MS,
        );
        seed_closed_review(
            &index,
            "detection",
            NOW_MS - 29 * DAY_MS - 60_000,
            NOW_MS - 29 * DAY_MS,
        );
        seed_closed_review(
            &index,
            "detection",
            NOW_MS - 30 * DAY_MS - 60_000,
            NOW_MS - 30 * DAY_MS,
        );
        seed_closed_review(
            &index,
            "alert",
            NOW_MS - 45 * DAY_MS - 60_000,
            NOW_MS - 45 * DAY_MS,
        );
        seed_open_review(
            &index,
            "alert",
            NOW_MS - 400 * DAY_MS,
            NOW_MS - 400 * DAY_MS,
        );
        seed_closed_event(&index, NOW_MS - 61 * DAY_MS);
        seed_closed_event(&index, NOW_MS - 45 * DAY_MS);
        index
            .insert_motion("front", (NOW_MS - 2 * DAY_MS) / 1000)
            .expect("aged motion row");
        index
            .insert_motion("front", (NOW_MS - DAY_MS) / 1000)
            .expect("boundary motion row");
        let counts = index
            .prune_rows(
                "front",
                NOW_MS,
                ClassDays {
                    motion_days: 1,
                    detection_days: 30,
                    alert_days: 60,
                },
                |_tx, _doomed| 0,
            )
            .expect("prune runs");
        assert_eq!(counts, [1, 1, 1, 0], "one doomed row per table");
        let mut statement = index
            .conn
            .prepare("SELECT severity, end_ts FROM reviews ORDER BY id")
            .expect("select prepares");
        let kept = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
            })
            .expect("query runs")
            .collect::<Result<Vec<(String, Option<i64>)>, _>>()
            .expect("rows read");
        assert_eq!(
            kept,
            vec![
                ("detection".to_owned(), Some(NOW_MS - 29 * DAY_MS)),
                ("detection".to_owned(), Some(NOW_MS - 30 * DAY_MS)),
                ("alert".to_owned(), Some(NOW_MS - 45 * DAY_MS)),
                ("alert".to_owned(), None),
            ],
            "the detection row ends at the detection window, the older alert row lives at the alert window, a boundary row stays, the open row never ages"
        );
        let events_left: i64 = index
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .expect("event count reads");
        assert_eq!(
            events_left, 1,
            "the event row at the longer review window stays, the one past it left"
        );
        let motion_left: i64 = index
            .conn
            .query_row("SELECT COUNT(*) FROM motion", [], |row| row.get(0))
            .expect("motion count reads");
        assert_eq!(motion_left, 1, "the motion row past the motion window left");
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }

    #[test]
    fn a_zero_window_never_prunes_and_a_zero_review_window_keeps_event_rows() {
        let (root, mut index) = temp_index("prune-zero");
        seed_closed_review(
            &index,
            "detection",
            NOW_MS - 400 * DAY_MS - 60_000,
            NOW_MS - 400 * DAY_MS,
        );
        seed_closed_review(
            &index,
            "alert",
            NOW_MS - 400 * DAY_MS - 60_000,
            NOW_MS - 400 * DAY_MS,
        );
        seed_closed_event(&index, NOW_MS - 400 * DAY_MS);
        index
            .insert_motion("front", (NOW_MS - 400 * DAY_MS) / 1000)
            .expect("motion row");
        let never = index
            .prune_rows(
                "front",
                NOW_MS,
                ClassDays {
                    motion_days: 0,
                    detection_days: 0,
                    alert_days: 0,
                },
                |_tx, _doomed| 0,
            )
            .expect("zero pass runs");
        assert_eq!(never, [0, 0, 0, 0], "every zero window keeps everything");
        let mixed = index
            .prune_rows(
                "front",
                NOW_MS,
                ClassDays {
                    motion_days: 0,
                    detection_days: 0,
                    alert_days: 30,
                },
                |_tx, _doomed| 0,
            )
            .expect("mixed pass runs");
        assert_eq!(
            mixed,
            [0, 1, 0, 0],
            "the alert row goes at the alert window while the zero detection window keeps its row and, being zero, keeps every event row forever"
        );
        std::fs::remove_dir_all(&root).expect("temp root removed");
    }
}
