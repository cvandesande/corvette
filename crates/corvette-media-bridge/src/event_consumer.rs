//! Persists the detection service's track lifecycle and motion tick lines into the recording index, read either as raw lines from the track-events socket or as chunk-framed lines from the events route over HTTP, dialed from an environment-named socket path and kept alive across disconnects with backoff.

use crate::coverage::Coverage;
use crate::index::{EventWrite, IndexSenders, IndexWrite, ReviewActivity, Submission};
use crate::record_config::Review;
use crate::supervise::log_event;
use corvette_detect_proto::{
    AliveLine, AliveState, LINE_VERSION, LineError, TrackFrame, TrackInfo, decode_alive_line,
    decode_track_line, track_line_sequence,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

pub const TRACK_EVENTS_SOCKET_ENV_VAR: &str = "CORVETTE_TRACK_EVENTS_SOCKET";
pub const EVENTS_SOCKET_ENV_VAR: &str = "CORVETTE_EVENTS_SOCKET";
pub const EVENT_ROW_REFRESH_MS: i64 = 5_000;
pub const EVENT_SWEEP_INTERVAL: Duration = Duration::from_secs(15);
pub const EVENT_RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
const EVENT_LINE_MAX_BYTES: usize = 16_384;
/// Centre travel that counts as activity, the same bound as the tracker's first-motion rule in `track_events.rs`, measured from the position at the last counted activity.
const REVIEW_COUNTED_TRAVEL: f64 = 0.04;
const EVENT_READ_CHUNK: usize = 4_096;
const EVENTS_REQUEST: &[u8] = b"GET /corvette/api/v1/events HTTP/1.1\r\n\r\n";
const EVENT_HEAD_MAX_BYTES: usize = 8_192;

/// Which wire a consumer instance reads: the legacy track-events socket or the events route over HTTP.
#[derive(Clone, Copy, Debug)]
pub enum Transport {
    TrackEvents,
    EventsHttp,
}

fn millis(seconds: f64) -> i64 {
    // The bound keeps the millisecond count inside i64; callers pass finite times.
    let bounded = seconds.clamp(0.0, 4_000_000_000.0);
    i64::try_from(Duration::from_secs_f64(bounded).as_millis()).unwrap_or(i64::MAX)
}

fn opens_event(review: &Review, label: &str) -> bool {
    review
        .detection_labels
        .as_ref()
        .is_none_or(|labels| labels.iter().any(|candidate| *candidate == label))
}

/// Encodes a line's payload field, logging and answering `None` when the encode fails.
fn json_or_log<T: serde::Serialize>(value: &T, key: &str, reason: &str) -> Option<String> {
    serde_json::to_string(value).ok().or_else(|| {
        log_event("events", key, reason);
        None
    })
}

/// The line's box and zones JSON, or `None` with the failing field already logged.
fn line_payload(info: &TrackInfo) -> Option<(String, String)> {
    let box_json = json_or_log(
        &info.bounds,
        "track-events-box",
        "non-finite bounds; line skipped",
    )?;
    let zones_json = json_or_log(
        &info.zones,
        "track-events-zones",
        "zones did not encode; line skipped",
    )?;
    Some((box_json, zones_json))
}

const fn centre(bounds: [f64; 4]) -> [f64; 2] {
    [
        f64::midpoint(bounds[0], bounds[2]),
        f64::midpoint(bounds[1], bounds[3]),
    ]
}

fn travel(from: [f64; 2], to: [f64; 2]) -> f64 {
    (to[0] - from[0]).hypot(to[1] - from[1])
}

fn stationary_ms(review: &Review) -> i64 {
    i64::from(review.stationary_seconds).saturating_mul(1_000)
}

/// The counted position and clock after a refresh line: `None` when the line counts as nothing
/// (stationary past the window) or lands inside the refresh throttle. The counted state advances
/// only with movement past the threshold, so steady drift keeps reading from the last counted spot.
fn counted_state(
    previous: OpenTrack,
    centre: [f64; 2],
    last_motion_ts: i64,
    now_ms: i64,
    review: &Review,
) -> Option<([f64; 2], i64)> {
    let moved = travel(previous.last_counted_centre, centre) > REVIEW_COUNTED_TRAVEL;
    if !moved && last_motion_ts.saturating_sub(previous.last_counted_ts) > stationary_ms(review) {
        return None;
    }
    if now_ms.saturating_sub(previous.last_write_ms) < EVENT_ROW_REFRESH_MS {
        return None;
    }
    Some((
        if moved {
            centre
        } else {
            previous.last_counted_centre
        },
        if moved {
            last_motion_ts
        } else {
            previous.last_counted_ts
        },
    ))
}

#[derive(Clone, Copy, Debug)]
struct OpenTrack {
    start_ts: i64,
    last_write_ms: i64,
    is_alert: bool,
    last_counted_centre: [f64; 2],
    last_counted_ts: i64,
}

#[derive(Debug)]
pub struct EventWriter {
    review: HashMap<String, Review>,
    last_write: HashMap<(String, String), OpenTrack>,
}

impl EventWriter {
    #[must_use]
    pub fn new(review: HashMap<String, Review>) -> Self {
        Self {
            review,
            last_write: HashMap::new(),
        }
    }

    /// The event writes and the review activity this line causes at `now_ms` from the caller's clock; a line time ahead of that clock is used as that clock's time, and a line for an unseen or throttled track yields neither. The third member is true when a malformed line was skipped.
    pub fn apply(
        &mut self,
        frame: &TrackFrame,
        now_ms: i64,
    ) -> (Vec<EventWrite>, Option<ReviewActivity>, bool) {
        match frame {
            TrackFrame::Start(info) | TrackFrame::Update(info) => self.info(info, now_ms),
            TrackFrame::Motion { .. } => (Vec::new(), None, false),
            TrackFrame::End { camera, track_id } => {
                let open = self.last_write.remove(&(camera.clone(), track_id.clone()));
                let Some(open) = open else {
                    return (Vec::new(), None, false);
                };
                let fallback = Review::default();
                let review = self.review.get(camera).unwrap_or(&fallback);
                let counts = now_ms.saturating_sub(open.last_counted_ts) <= stationary_ms(review);
                let activity = counts.then(|| ReviewActivity {
                    camera: camera.clone(),
                    activity_ts: now_ms,
                    is_alert: open.is_alert,
                    cutoffs: review.cutoffs_ms(),
                });
                (
                    vec![EventWrite::Close {
                        camera: camera.clone(),
                        track_id: track_id.clone(),
                        start_ts: open.start_ts,
                        end_ts: now_ms,
                    }],
                    activity,
                    false,
                )
            }
        }
    }

    #[must_use]
    pub fn sweep(&self, now_ms: i64) -> IndexWrite {
        IndexWrite::Sweep {
            now_ms,
            reviews: self.review.clone(),
        }
    }

    fn info(
        &mut self,
        info: &TrackInfo,
        now_ms: i64,
    ) -> (Vec<EventWrite>, Option<ReviewActivity>, bool) {
        let fallback = Review::default();
        let review = self.review.get(&info.camera).unwrap_or(&fallback);
        let is_alert = review.alert_labels.contains(&info.label);
        if !opens_event(review, &info.label) {
            return (Vec::new(), None, false);
        }
        let Some(first_motion) = info.first_motion else {
            return (Vec::new(), None, false);
        };
        if !(first_motion.is_finite() && info.last_seen.is_finite()) {
            log_event(
                "events",
                "track-events-time",
                "non-finite time; line skipped",
            );
            return (Vec::new(), None, true);
        }
        let Some((box_json, zones_json)) = line_payload(info) else {
            return (Vec::new(), None, true);
        };
        let key = (info.camera.clone(), info.track_id.clone());
        let start_ts = millis(first_motion);
        let last_motion_ts = millis(info.last_seen).min(now_ms);
        let centre = centre(info.bounds);
        let cutoffs = review.cutoffs_ms();
        match self.last_write.get(&key).copied() {
            Some(previous) if previous.start_ts == start_ts => {
                let Some((counted_centre, counted_ts)) =
                    counted_state(previous, centre, last_motion_ts, now_ms, review)
                else {
                    return (Vec::new(), None, false);
                };
                self.last_write.insert(
                    key,
                    OpenTrack {
                        start_ts,
                        last_write_ms: now_ms,
                        is_alert,
                        last_counted_centre: counted_centre,
                        last_counted_ts: counted_ts,
                    },
                );
                (
                    vec![EventWrite::Refresh {
                        camera: info.camera.clone(),
                        track_id: info.track_id.clone(),
                        start_ts,
                        last_motion_ts,
                        box_json,
                        zones_json,
                    }],
                    Some(ReviewActivity {
                        camera: info.camera.clone(),
                        activity_ts: last_motion_ts,
                        is_alert,
                        cutoffs,
                    }),
                    false,
                )
            }
            Some(_) | None => {
                self.last_write.insert(
                    key,
                    OpenTrack {
                        start_ts,
                        last_write_ms: now_ms,
                        is_alert,
                        last_counted_centre: centre,
                        last_counted_ts: last_motion_ts,
                    },
                );
                (
                    vec![EventWrite::Open {
                        camera: info.camera.clone(),
                        track_id: info.track_id.clone(),
                        label: info.label.clone(),
                        start_ts,
                        first_motion_ts: start_ts,
                        last_motion_ts,
                        box_json,
                        zones_json,
                    }],
                    Some(ReviewActivity {
                        camera: info.camera.clone(),
                        activity_ts: last_motion_ts,
                        is_alert,
                        cutoffs,
                    }),
                    false,
                )
            }
        }
    }
}

const MILLIS_PER_SECOND: i64 = 1_000;

#[derive(Clone, Copy)]
enum Forwarded {
    Sent,
    Full,
    Disconnected,
}

impl Forwarded {
    const fn is_disconnected(self) -> bool {
        matches!(self, Self::Disconnected)
    }
}

/// Queues one write on its lane: opens and closes on the lane that never fills, everything else on the bounded lane whose turn-aways are counted as one drop episode per reporting window.
fn forward(senders: &IndexSenders, write: IndexWrite, now_ms: i64) -> Forwarded {
    match senders.submit(write, now_ms) {
        Submission::Sent => Forwarded::Sent,
        Submission::Full => Forwarded::Full,
        Submission::Disconnected => Forwarded::Disconnected,
    }
}

fn track_line_camera(frame: &TrackFrame) -> &str {
    match frame {
        TrackFrame::Start(info) | TrackFrame::Update(info) => &info.camera,
        TrackFrame::End { camera, .. } | TrackFrame::Motion { camera, .. } => camera,
    }
}

/// The consumer's per-camera feed state and the coverage shared with the index writer thread; one instance outlives every reconnect of one consumer.
#[derive(Debug)]
pub struct FeedHealth {
    coverage: Coverage,
    last_sequence: HashMap<String, u64>,
    last_alive: HashMap<String, (u64, u64)>,
}

impl FeedHealth {
    #[must_use]
    pub fn new(coverage: Coverage) -> Self {
        Self {
            coverage,
            last_sequence: HashMap::new(),
            last_alive: HashMap::new(),
        }
    }

    /// A new connection ends every seen camera's coverage: nothing proves the span since the last line.
    fn mark_all_lost(&self, now_ms: i64) {
        for camera in self.last_sequence.keys() {
            self.coverage.mark_lost(camera, now_ms);
        }
    }

    /// Any sequence other than the next number ends the camera's coverage at `now_ms`.
    fn note_sequence(&mut self, camera: &str, sequence: u64, now_ms: i64) {
        match self.last_sequence.get(camera) {
            Some(last) if sequence.saturating_sub(*last) == 1 => {}
            Some(_) => self.coverage.mark_lost(camera, now_ms),
            None => {}
        }
        self.last_sequence.insert(camera.to_owned(), sequence);
    }

    /// An `alive` that is `ok`, skips nothing and does not turn back queues its coverage advance; any other `alive` ends the camera's coverage at once. A queue-full drop only leaves coverage shorter.
    fn note_alive(
        &mut self,
        senders: &IndexSenders,
        alive: &AliveLine,
        now_ms: i64,
    ) -> Result<(), ()> {
        let previous = self.last_alive.insert(
            alive.camera.clone(),
            (alive.second, alive.processed_through),
        );
        let proven = alive.state == AliveState::Ok
            && alive.skipped_from_ms == 0
            && alive.skipped_to_ms == 0
            && previous.is_none_or(|(second, processed_through)| {
                alive.second >= second && alive.processed_through >= processed_through
            });
        if !proven {
            self.coverage.mark_lost(&alive.camera, now_ms);
            return Ok(());
        }
        let Ok(through_ms) = i64::try_from(alive.second.saturating_mul(1_000)) else {
            return Ok(());
        };
        match forward(
            senders,
            IndexWrite::CoverageAdvance {
                camera: alive.camera.clone(),
                through_ms,
            },
            now_ms,
        ) {
            Forwarded::Sent | Forwarded::Full => {}
            Forwarded::Disconnected => return Err(()),
        }
        Ok(())
    }
}

/// Forwards the index writes one decoded line causes: a motion tick becomes one write with its second clamped to the bridge clock's current second, a track line becomes its event writes and review activity. Opens and closes ride the lane that never fills; a dropped refresh or review line leaves the rows a following line repairs, while a dropped motion tick or a malformed skipped line ends the camera's coverage directly at `now_ms`.
fn forward_frame(
    senders: &IndexSenders,
    writer: &mut EventWriter,
    feed: &FeedHealth,
    frame: &TrackFrame,
    now_ms: i64,
) -> Result<(), ()> {
    if let TrackFrame::Motion { camera, second } = frame {
        let second = i64::try_from(*second)
            .unwrap_or(i64::MAX)
            .min(now_ms / MILLIS_PER_SECOND);
        return match forward(
            senders,
            IndexWrite::Motion {
                camera: camera.clone(),
                second,
            },
            now_ms,
        ) {
            Forwarded::Sent => Ok(()),
            Forwarded::Full => {
                feed.coverage.mark_lost(camera, now_ms);
                Ok(())
            }
            Forwarded::Disconnected => Err(()),
        };
    }
    let (line_writes, review_activity, line_skipped) = writer.apply(frame, now_ms);
    if line_skipped {
        feed.coverage.mark_lost(track_line_camera(frame), now_ms);
    }
    for event in line_writes {
        match forward(senders, IndexWrite::Event(event), now_ms) {
            Forwarded::Sent | Forwarded::Full => {}
            Forwarded::Disconnected => return Err(()),
        }
    }
    if let Some(activity) = review_activity {
        match forward(senders, IndexWrite::Review(activity), now_ms) {
            Forwarded::Sent | Forwarded::Full => {}
            Forwarded::Disconnected => return Err(()),
        }
    }
    Ok(())
}

/// Buffers stream bytes and yields whole lines without their newline; a partial line stays buffered until its newline or the connection ends.
struct LineSplitter {
    buffer: Vec<u8>,
}

impl LineSplitter {
    fn new() -> Self {
        Self {
            buffer: Vec::with_capacity(1024),
        }
    }

    fn take_lines(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(bytes);
        let mut lines = Vec::new();
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line = self.buffer.drain(..=position).collect::<Vec<u8>>();
            line.pop();
            lines.push(line);
        }
        lines
    }

    const fn exceeds_line_limit(&self) -> bool {
        self.buffer.len() > EVENT_LINE_MAX_BYTES
    }
}

/// The camera and sequence of a rejected line, readable from the framing every kind shares: camera first, per-camera sequence last. A line whose framing cannot be read, or whose camera holds an escape, attributes to no camera: the sequence gap check on that camera's next decodable line reports the loss instead.
fn camera_and_sequence(body: &[u8]) -> Option<(String, u64)> {
    let (head, rest) = body.split_first_chunk::<4>()?;
    let [version, first_tab, _kind, second_tab] = *head;
    if version != LINE_VERSION || first_tab != b'\t' || second_tab != b'\t' {
        return None;
    }
    let mut fields = rest.split(|byte| *byte == b'\t');
    let camera = fields.next()?;
    if camera.is_empty()
        || !camera
            .iter()
            .all(|byte| (0x20..=0x7e).contains(byte) && *byte != b'%')
    {
        return None;
    }
    let sequence = std::str::from_utf8(fields.next_back()?).ok()?;
    let sequence = sequence.parse().ok()?;
    Some((String::from_utf8(camera.to_vec()).ok()?, sequence))
}

/// Forwards each complete line through the splitter. A line that fails to decode is accounted by its framing before it is skipped, so a skipped kind does not read as a gap.
fn forward_lines(
    senders: &IndexSenders,
    writer: &mut EventWriter,
    feed: &mut FeedHealth,
    splitter: &mut LineSplitter,
    bytes: &[u8],
    clock: i64,
) -> Result<(), ()> {
    for line in splitter.take_lines(bytes) {
        let body = line.as_slice();
        match decode_track_line(body) {
            Ok(frame) => {
                if let Some(sequence) = track_line_sequence(body) {
                    feed.note_sequence(track_line_camera(&frame), sequence, clock);
                }
                forward_frame(senders, writer, feed, &frame, clock)?;
            }
            // An `alive` line reads as an unknown kind to the frame decoder; its kind byte is `a`.
            Err(LineError::Kind(b'a')) => match decode_alive_line(body) {
                Err(source) => log_event("events", "track-events-line", source),
                Ok(alive) => {
                    feed.note_sequence(&alive.camera, alive.sequence, clock);
                    feed.note_alive(senders, &alive, clock)?;
                }
            },
            Err(source) => {
                if let Some((camera, sequence)) = camera_and_sequence(body) {
                    feed.note_sequence(&camera, sequence, clock);
                }
                log_event("events", "track-events-line", source);
            }
        }
    }
    Ok(())
}

enum ChunkEvent {
    NeedMore,
    Payload(Vec<u8>),
    Terminating,
    Fault(&'static str),
}

/// Takes one complete chunk frame from `pending`: hex size line, payload untouched, CRLF terminator; extensions and over-cap sizes are faults.
fn take_chunk(pending: &mut Vec<u8>) -> ChunkEvent {
    let Some(terminator) = pending.windows(2).position(|window| window == b"\r\n") else {
        if pending.len() > EVENT_LINE_MAX_BYTES {
            return ChunkEvent::Fault("chunk size line");
        }
        return ChunkEvent::NeedMore;
    };
    let size = match parse_chunk_size(pending.split_at(terminator).0) {
        Ok(size) => size,
        Err(fault) => return ChunkEvent::Fault(fault),
    };
    if size == 0 {
        pending.clear();
        return ChunkEvent::Terminating;
    }
    if size > EVENT_LINE_MAX_BYTES {
        return ChunkEvent::Fault("chunk over the line limit");
    }
    let payload_start = terminator.saturating_add(2);
    let frame_end = payload_start.saturating_add(size).saturating_add(2);
    if pending.len() < frame_end {
        return ChunkEvent::NeedMore;
    }
    if !pending.split_at(frame_end).0.ends_with(b"\r\n") {
        return ChunkEvent::Fault("chunk terminator");
    }
    let mut payload: Vec<u8> = pending.drain(payload_start..frame_end).collect();
    payload.truncate(size);
    pending.drain(..payload_start);
    ChunkEvent::Payload(payload)
}

fn parse_chunk_size(size_line: &[u8]) -> Result<usize, &'static str> {
    if size_line.len() > EVENT_LINE_MAX_BYTES {
        return Err("chunk size line");
    }
    if size_line.contains(&b';') {
        return Err("chunk extension");
    }
    let text = std::str::from_utf8(size_line).map_err(|_| "chunk size")?;
    usize::from_str_radix(text, 16).map_err(|_| "chunk size")
}

/// Reads the response head, keeps any bytes the same read carried after it, and only passes a 200 chunked stream.
async fn read_events_head(stream: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>, &'static str> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; EVENT_READ_CHUNK];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let prefix = buffer.split_off(end.saturating_add(4));
            buffer.truncate(end);
            return if event_head_is_ok(&buffer) {
                Ok(prefix)
            } else {
                Err("head is not a 200 chunked stream")
            };
        }
        if buffer.len() > EVENT_HEAD_MAX_BYTES {
            return Err("head over the size limit");
        }
        match stream.read(&mut chunk).await {
            Ok(0) => return Err("closed before the head"),
            Ok(read) => buffer.extend_from_slice(chunk.split_at(read).0),
            Err(_) => return Err("read failed during the head"),
        }
    }
}

fn event_head_is_ok(head: &[u8]) -> bool {
    let mut lines = head
        .split(|byte| *byte == b'\r')
        .map(|line| line.strip_prefix(b"\n").unwrap_or(line));
    let status_ok = lines.next().is_some_and(|status| {
        let mut fields = status.split(|byte| *byte == b' ');
        fields
            .next()
            .is_some_and(|version| version.strip_prefix(b"HTTP/1.").is_some())
            && fields.next().is_some_and(|code| code == b"200")
    });
    let mut transfer_chunked = false;
    for line in lines {
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let (name, value) = line.split_at(colon);
        if name.eq_ignore_ascii_case(b"transfer-encoding")
            && value
                .strip_prefix(b":")
                .is_some_and(|value| value.trim_ascii().eq_ignore_ascii_case(b"chunked"))
        {
            transfer_chunked = true;
        }
    }
    status_ok && transfer_chunked
}

/// Reads newline-framed track lines from `stream`, forwarding their writes to `senders`, and emits the cutoff sweep every [`EVENT_SWEEP_INTERVAL`].
///
/// Ok ends on stream end, read failure or an over-long line (the caller redials); Err means the index writer is gone.
async fn pump(
    mut stream: UnixStream,
    senders: &IndexSenders,
    writer: &mut EventWriter,
    feed: &mut FeedHealth,
    clock: &(impl Fn() -> i64 + Send + Sync),
) -> Result<(), ()> {
    let mut splitter = LineSplitter::new();
    let mut chunk = [0u8; EVENT_READ_CHUNK];
    let mut ticker = tokio::time::interval(EVENT_SWEEP_INTERVAL);
    loop {
        tokio::select! {
            read = stream.read(&mut chunk) => {
                match read {
                    Ok(0) => return Ok(()),
                    Ok(size) => {
                        forward_lines(senders, writer, feed, &mut splitter, chunk.split_at(size).0, clock())?;
                        if splitter.exceeds_line_limit() {
                            log_event("events", "track-events-line", "line exceeds the size limit; redialing");
                            return Ok(());
                        }
                    }
                    Err(source) => {
                        log_event("events", "track-events-read", format_args!("{source}"));
                        return Ok(());
                    }
                }
            }
            _ = ticker.tick() => {
                let now_ms = clock();
                if forward(senders, writer.sweep(now_ms), now_ms).is_disconnected() {
                    return Err(());
                }
            }
        }
    }
}

/// The consumer task: dial the detection service's subscriber socket and persist track lines until the index writer is gone.
///
/// Logs `open_events` once as the restart recovery line (nothing is closed at startup), then dials `socket` forever with `backoff` between attempts, applying each decoded line's writes to `senders`; it requires that index writer and returns when it is gone.
pub async fn run(
    socket: PathBuf,
    senders: IndexSenders,
    mut writer: EventWriter,
    coverage: Coverage,
    open_events: i64,
    clock: impl Fn() -> i64 + Send + Sync,
    backoff: Duration,
) {
    log_event(
        "events",
        "recovery",
        format_args!("open-events={open_events}"),
    );
    let mut feed = FeedHealth::new(coverage);
    loop {
        match UnixStream::connect(&socket).await {
            Err(source) => log_event(
                "events",
                "track-events-dial",
                format_args!("path={} failed={source}", socket.display()),
            ),
            Ok(stream) => {
                log_event(
                    "events",
                    "track-events-dial",
                    format_args!("connected path={}", socket.display()),
                );
                feed.mark_all_lost(clock());
                if pump(stream, &senders, &mut writer, &mut feed, &clock)
                    .await
                    .is_err()
                {
                    return;
                }
                log_event(
                    "events",
                    "track-events-disconnected",
                    format_args!("path={}", socket.display()),
                );
            }
        }
        tokio::time::sleep(backoff).await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamOutcome {
    Ended,
    WriterGone,
}

/// Consumes every complete chunk frame in `pending`; `Some` ends the stream or reports the writer gone.
fn drain_chunks(
    pending: &mut Vec<u8>,
    splitter: &mut LineSplitter,
    senders: &IndexSenders,
    writer: &mut EventWriter,
    feed: &mut FeedHealth,
    clock: &(impl Fn() -> i64 + Send + Sync),
) -> Option<StreamOutcome> {
    loop {
        match take_chunk(pending) {
            ChunkEvent::NeedMore => return None,
            ChunkEvent::Payload(payload) => {
                if forward_lines(senders, writer, feed, splitter, &payload, clock()).is_err() {
                    return Some(StreamOutcome::WriterGone);
                }
                if splitter.exceeds_line_limit() {
                    log_event(
                        "events",
                        "track-events-line",
                        "line exceeds the size limit; redialing",
                    );
                    return Some(StreamOutcome::Ended);
                }
            }
            ChunkEvent::Terminating => return Some(StreamOutcome::Ended),
            ChunkEvent::Fault(reason) => {
                log_event("events", "events-chunk", reason);
                return Some(StreamOutcome::Ended);
            }
        }
    }
}

/// Reads one `GET /corvette/api/v1/events` stream: sends the request, validates the head, then feeds chunk payloads through the splitter with the sweep keeping time while the stream stalls.
///
/// The write half stays open for as long as the stream is wanted: no bytes are sent after the request and nothing is half-closed.
pub async fn pump_events_http(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    senders: &IndexSenders,
    writer: &mut EventWriter,
    feed: &mut FeedHealth,
    clock: &(impl Fn() -> i64 + Send + Sync),
) -> StreamOutcome {
    if let Err(source) = stream.write_all(EVENTS_REQUEST).await {
        log_event(
            "events",
            "events-request",
            format_args!("write failed: {source}"),
        );
        return StreamOutcome::Ended;
    }
    let mut pending = match read_events_head(&mut stream).await {
        Err(fault) => {
            log_event("events", "events-head", fault);
            return StreamOutcome::Ended;
        }
        Ok(prefix) => prefix,
    };
    let mut splitter = LineSplitter::new();
    let mut chunk = [0u8; EVENT_READ_CHUNK];
    let mut ticker = tokio::time::interval(EVENT_SWEEP_INTERVAL);
    if let Some(outcome) = drain_chunks(&mut pending, &mut splitter, senders, writer, feed, clock) {
        return outcome;
    }
    loop {
        tokio::select! {
            read = stream.read(&mut chunk) => {
                match read {
                    Ok(0) => {
                        log_event("events", "events-eof", "closed before the terminating zero chunk; redialing");
                        return StreamOutcome::Ended;
                    }
                    Ok(size) => {
                        pending.extend_from_slice(chunk.split_at(size).0);
                        if let Some(outcome) = drain_chunks(&mut pending, &mut splitter, senders, writer, feed, clock) {
                            return outcome;
                        }
                    }
                    Err(source) => {
                        log_event("events", "events-read", format_args!("{source}"));
                        return StreamOutcome::Ended;
                    }
                }
            }
            _ = ticker.tick() => {
                let now_ms = clock();
                if forward(senders, writer.sweep(now_ms), now_ms).is_disconnected() {
                    return StreamOutcome::WriterGone;
                }
            }
        }
    }
}

/// The HTTP consumer task: dials the ipc socket forever, requests the events stream and persists its lines; the open-track map in `writer` survives every redial and the backoff between streams is this loop's `backoff`, mirroring [`run`].
pub async fn run_http(
    socket: PathBuf,
    senders: IndexSenders,
    mut writer: EventWriter,
    coverage: Coverage,
    open_events: i64,
    clock: impl Fn() -> i64 + Send + Sync,
    backoff: Duration,
) {
    log_event(
        "events",
        "recovery",
        format_args!("open-events={open_events}"),
    );
    let mut feed = FeedHealth::new(coverage);
    loop {
        match UnixStream::connect(&socket).await {
            Err(source) => log_event(
                "events",
                "events-dial",
                format_args!("path={} failed={source}", socket.display()),
            ),
            Ok(stream) => {
                log_event(
                    "events",
                    "events-dial",
                    format_args!("connected path={}", socket.display()),
                );
                feed.mark_all_lost(clock());
                match pump_events_http(stream, &senders, &mut writer, &mut feed, &clock).await {
                    StreamOutcome::Ended => log_event(
                        "events",
                        "events-disconnected",
                        format_args!("path={}", socket.display()),
                    ),
                    StreamOutcome::WriterGone => return,
                }
            }
        }
        tokio::time::sleep(backoff).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Index, PIECE_CHANNEL_CAPACITY, apply_write};
    use corvette_detect_proto::{AliveLine, AliveState, encode_alive_line, encode_track_line};
    use corvette_log::{Component, Level};
    use std::sync::mpsc::{Receiver, TryRecvError, TrySendError};
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    const CLOCK_MS: i64 = 60_500;
    const BACKOFF: Duration = Duration::from_millis(5);

    /// One window serves the whole events family, so the tests that fault in it take turns.
    static FAULT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    /// Drops while the queue is full log episode lines into the process-wide capture, so these tests take turns.
    static QUEUE_DROPS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct Rig {
        socket: PathBuf,
        senders: IndexSenders,
        receiver: Receiver<IndexWrite>,
        guaranteed: Receiver<IndexWrite>,
        coverage: Coverage,
        index: Index,
    }

    fn review_all() -> HashMap<String, Review> {
        let mut map = HashMap::new();
        map.insert("front".to_owned(), Review::default());
        map
    }

    fn rig(name: &str) -> Rig {
        let root =
            std::env::temp_dir().join(format!("corvette-consumer-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).expect("temp root created");
        let index = Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
            .expect("index opens");
        let (droppable, receiver) = std::sync::mpsc::sync_channel(PIECE_CHANNEL_CAPACITY);
        let (guaranteed, guaranteed_rx) = std::sync::mpsc::channel();
        Rig {
            socket: root.join("feed.sock"),
            senders: IndexSenders::from_parts(droppable, guaranteed),
            receiver,
            guaranteed: guaranteed_rx,
            coverage: Coverage::new(),
            index,
        }
    }

    fn start_consumer(rig: &Rig) {
        tokio::spawn(run(
            rig.socket.clone(),
            rig.senders.clone(),
            EventWriter::new(review_all()),
            rig.coverage.clone(),
            0,
            || CLOCK_MS,
            BACKOFF,
        ));
    }

    fn alive_line(second: u64, sequence: u64) -> Vec<u8> {
        encode_alive_line(&AliveLine {
            camera: "front".to_owned(),
            sequence,
            second,
            produced_through: second,
            processed_through: second,
            processed_in_second: 5,
            skipped_from_ms: 0,
            skipped_to_ms: 0,
            state: AliveState::Ok,
        })
    }

    fn motion_line(sequence: u64) -> Vec<u8> {
        encode_track_line(
            &TrackFrame::Motion {
                camera: "front".to_owned(),
                second: 60,
            },
            sequence,
        )
    }

    fn start_line(sequence: u64) -> Vec<u8> {
        encode_track_line(
            &TrackFrame::Start(TrackInfo {
                camera: "front".to_owned(),
                track_id: "t1".to_owned(),
                label: "person".to_owned(),
                bounds: [0.0, 0.0, 1.0, 1.0],
                zones: Vec::new(),
                first_motion: Some(60_000.0),
                last_seen: 60_000.0,
            }),
            sequence,
        )
    }

    /// The next write the consumer queued: the guaranteed lane first, sweeps on the droppable lane skipped.
    fn take_write(rig: &Rig) -> Option<IndexWrite> {
        loop {
            match rig.guaranteed.try_recv() {
                Ok(write) => return Some(write),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => panic!("the writer channel is gone"),
            }
            match rig.receiver.try_recv() {
                Ok(IndexWrite::Sweep { .. }) => {}
                Ok(write) => return Some(write),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => panic!("the writer channel is gone"),
            }
        }
    }

    fn fill_queue(rig: &Rig) {
        let mut second = 0_i64;
        loop {
            match rig.senders.droppable.try_send(IndexWrite::Motion {
                camera: "other".to_owned(),
                second,
            }) {
                Ok(()) => second = second.saturating_add(1),
                Err(TrySendError::Full(_)) => break,
                Err(TrySendError::Disconnected(_)) => panic!("the writer channel is gone"),
            }
        }
    }

    fn drain_queue(rig: &Rig) {
        while rig.receiver.try_recv().is_ok() {}
        while rig.guaranteed.try_recv().is_ok() {}
    }

    macro_rules! wait_write {
        ($rig:expr) => {{
            let deadline = tokio::time::Instant::now()
                .checked_add(Duration::from_secs(4))
                .expect("deadline inside the clock range");
            loop {
                if let Some(write) = take_write(&$rig) {
                    break write;
                }
                if tokio::time::Instant::now() > deadline {
                    panic!("no queued write arrived");
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }};
    }

    macro_rules! cover_first_second {
        ($rig:expr, $listener:expr) => {{
            let (mut stream, _) = $listener.accept().await.expect("the consumer dials");
            stream
                .write_all(&alive_line(60, 1))
                .await
                .expect("alive line written");
            let write = wait_write!($rig);
            assert!(matches!(write, IndexWrite::CoverageAdvance { .. }));
            apply_write(&mut $rig.index, &$rig.coverage, write);
            stream
        }};
    }

    macro_rules! apply_until_advance {
        ($rig:expr, $want:expr) => {
            loop {
                let write = wait_write!($rig);
                let arrived = matches!(&write, IndexWrite::CoverageAdvance { through_ms, .. } if *through_ms == $want);
                apply_write(&mut $rig.index, &$rig.coverage, write);
                if arrived {
                    break;
                }
            }
        };
    }

    #[tokio::test]
    async fn a_sequence_gap_marks_the_span_uncovered_while_the_queue_is_full() {
        let _turn = QUEUE_DROPS.lock().await;
        let mut rig = rig("gap");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let mut stream = cover_first_second!(rig, listener);
        fill_queue(&rig);
        stream
            .write_all(&motion_line(5))
            .await
            .expect("gapped line written");
        stream
            .write_all(&alive_line(62, 6))
            .await
            .expect("alive line written");
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            !rig.coverage.is_covered("front", 60_000, 62_000),
            "the span is uncovered with the queue full"
        );
        drain_queue(&rig);
        stream
            .write_all(&alive_line(62, 7))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 62_000);
        assert!(
            !rig.coverage.is_covered("front", 60_000, 62_000),
            "the loss was applied directly, so the next advance opens after the gap instead of bridging it"
        );
    }

    #[tokio::test]
    async fn an_unknown_kind_line_between_two_alive_lines_keeps_the_camera_covered() {
        let _turn = FAULT_TESTS.lock().await;
        let mut rig = rig("unknown-kind");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let mut stream = cover_first_second!(rig, listener);
        stream
            .write_all(b"1\tb\tfront\tunseen\t2\n")
            .await
            .expect("unknown kind line written");
        stream
            .write_all(&alive_line(61, 3))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 61_000);
        assert!(
            rig.coverage.is_covered("front", 60_000, 61_000),
            "the skipped line's sequence was recorded, so the camera is not lost"
        );
    }

    #[tokio::test]
    async fn a_sequence_gap_on_an_empty_queue_marks_the_span_across_it_uncovered() {
        let mut rig = rig("emptygap");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let mut stream = cover_first_second!(rig, listener);
        stream
            .write_all(&alive_line(61, 2))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 61_000);
        assert!(rig.coverage.is_covered("front", 60_000, 61_000));
        // The gapped line lands in the queue: with room left the sequence gap
        // is the only thing here that can end the coverage.
        stream
            .write_all(&motion_line(5))
            .await
            .expect("gapped motion line written");
        let motion = wait_write!(rig);
        assert!(matches!(motion, IndexWrite::Motion { .. }));
        stream
            .write_all(&alive_line(62, 6))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 62_000);
        assert!(
            !rig.coverage.is_covered("front", 60_000, 62_000),
            "the sequence gap alone ends the span across it"
        );
        assert!(
            rig.coverage.is_covered("front", 60_000, CLOCK_MS),
            "the span before the gap stays covered"
        );
        stream
            .write_all(&alive_line(63, 7))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 63_000);
        assert!(
            rig.coverage.is_covered("front", 62_000, 63_000),
            "the span after the gap is covered"
        );
    }

    #[tokio::test]
    async fn an_alive_advance_waits_in_the_queue_behind_a_queued_review_open() {
        let mut rig = rig("order");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let mut stream = cover_first_second!(rig, listener);
        stream
            .write_all(&start_line(2))
            .await
            .expect("start line written");
        stream
            .write_all(&alive_line(61, 3))
            .await
            .expect("alive line written");
        let open = wait_write!(rig);
        assert!(matches!(open, IndexWrite::Event(EventWrite::Open { .. })));
        let review = wait_write!(rig);
        assert!(matches!(review, IndexWrite::Review { .. }));
        apply_write(&mut rig.index, &rig.coverage, open);
        apply_write(&mut rig.index, &rig.coverage, review);
        let advance = wait_write!(rig);
        assert!(
            matches!(advance, IndexWrite::CoverageAdvance { .. }),
            "the advance still waits behind the review write on the droppable lane"
        );
        assert!(
            !rig.coverage.is_covered("front", 60_000, 61_000),
            "coverage stays behind until the writer applies the queued advance"
        );
        apply_write(&mut rig.index, &rig.coverage, advance);
        assert!(rig.coverage.is_covered("front", 60_000, 61_000));
    }

    #[tokio::test]
    async fn a_reconnect_marks_the_seen_cameras_lost() {
        let mut rig = rig("reconnect");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let stream = cover_first_second!(rig, listener);
        drop(stream);
        let (mut stream, _) = listener.accept().await.expect("the consumer redials");
        stream
            .write_all(&alive_line(61, 2))
            .await
            .expect("alive line written");
        let advance = wait_write!(rig);
        apply_write(&mut rig.index, &rig.coverage, advance);
        assert!(
            !rig.coverage.is_covered("front", 60_000, 61_000),
            "the reconnect ended the interval at once"
        );
    }

    #[tokio::test]
    async fn a_dropped_advance_leaves_coverage_open_and_marks_no_loss() {
        let _turn = QUEUE_DROPS.lock().await;
        let mut rig = rig("dropadvance");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let mut stream = cover_first_second!(rig, listener);
        fill_queue(&rig);
        stream
            .write_all(&alive_line(61, 2))
            .await
            .expect("alive line written");
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            !rig.coverage.is_covered("front", 60_000, 61_000),
            "the dropped advance did not advance coverage"
        );
        drain_queue(&rig);
        stream
            .write_all(&alive_line(62, 3))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 62_000);
        assert!(
            rig.coverage.is_covered("front", 60_000, 62_000),
            "the queue-full drop left the interval open across it"
        );
    }

    #[tokio::test]
    async fn a_dropped_review_line_leaves_nothing_lost_and_the_open_still_arrives() {
        let _turn = QUEUE_DROPS.lock().await;
        let mut rig = rig("droppable");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let mut stream = cover_first_second!(rig, listener);
        fill_queue(&rig);
        stream
            .write_all(&start_line(2))
            .await
            .expect("start line written");
        stream
            .write_all(&alive_line(61, 3))
            .await
            .expect("alive line written");
        tokio::time::sleep(Duration::from_millis(5)).await;
        let open = wait_write!(rig);
        assert!(
            matches!(open, IndexWrite::Event(EventWrite::Open { .. })),
            "the open crossed the full droppable lane on the guaranteed lane"
        );
        apply_write(&mut rig.index, &rig.coverage, open);
        drain_queue(&rig);
        stream
            .write_all(&alive_line(62, 4))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 62_000);
        assert!(
            rig.coverage.is_covered("front", 60_000, 62_000),
            "the dropped review line and advance left nothing to mark; the following advance bridges the window"
        );
    }

    #[tokio::test]
    async fn a_dropped_motion_tick_marks_the_camera_lost() {
        let _turn = QUEUE_DROPS.lock().await;
        let mut rig = rig("dropmotion");
        let listener = UnixListener::bind(&rig.socket).expect("listener binds");
        start_consumer(&rig);
        let mut stream = cover_first_second!(rig, listener);
        fill_queue(&rig);
        stream
            .write_all(&motion_line(2))
            .await
            .expect("motion line written");
        tokio::time::sleep(Duration::from_millis(5)).await;
        drain_queue(&rig);
        stream
            .write_all(&alive_line(61, 3))
            .await
            .expect("alive line written");
        apply_until_advance!(rig, 61_000);
        assert!(
            !rig.coverage.is_covered("front", 60_000, 61_000),
            "a dropped motion second is not repaired by the following advance"
        );
    }

    #[tokio::test]
    async fn a_damaged_line_burst_warns_once_then_closes_with_one_count() {
        let _turn = FAULT_TESTS.lock().await;
        let rig = rig("fault-burst");
        let mut writer = EventWriter::new(review_all());
        let mut feed = FeedHealth::new(rig.coverage.clone());
        let mut splitter = LineSplitter::new();
        let damaged = b"1\tb\tfront\tunseen\t2\n";
        let ((), captured) = crate::supervise::captured_during(|| {
            close_faults_at(corvette_log::now_epoch_seconds() + 61);
            for _ in 0..412 {
                forward_lines(
                    &rig.senders,
                    &mut writer,
                    &mut feed,
                    &mut splitter,
                    damaged,
                    CLOCK_MS,
                )
                .expect("the index sender is live");
            }
            close_faults_at(corvette_log::now_epoch_seconds() + 61);
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let immediate = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == Level::Warn
                    && *component == Component::Events
                    && sentence.starts_with("track-events-line")
                    && !sentence.contains("lines rejected")
            })
            .count();
        assert_eq!(
            immediate, 1,
            "the first damaged line warns at once and the rest stay quiet: {captured:?}"
        );
        let summary = (
            Level::Warn,
            Component::Events,
            "track-events-line 412 lines rejected in 60 s".to_string(),
        );
        assert!(
            captured.contains(&summary),
            "the closed window counts the burst with no camera prefix: {captured:?}"
        );
    }

    fn bookend_open() -> IndexWrite {
        IndexWrite::Event(EventWrite::Open {
            camera: "front".to_owned(),
            track_id: "t".to_owned(),
            label: "person".to_owned(),
            start_ts: 60_000,
            first_motion_ts: 60_000,
            last_motion_ts: 60_500,
            box_json: "[]".to_owned(),
            zones_json: "[]".to_owned(),
        })
    }

    fn bookend_close() -> IndexWrite {
        IndexWrite::Event(EventWrite::Close {
            camera: "front".to_owned(),
            track_id: "t".to_owned(),
            start_ts: 60_000,
            end_ts: 61_000,
        })
    }

    fn motion_tick() -> IndexWrite {
        IndexWrite::Motion {
            camera: "front".to_owned(),
            second: 60,
        }
    }

    #[tokio::test]
    async fn opens_and_closes_cross_a_full_queue_and_drops_log_one_line_per_window() {
        let _turn = FAULT_TESTS.lock().await;
        let _drops_turn = QUEUE_DROPS.lock().await;
        let (droppable, droppable_rx) =
            std::sync::mpsc::sync_channel::<IndexWrite>(PIECE_CHANNEL_CAPACITY);
        let (guaranteed, guaranteed_rx) = std::sync::mpsc::channel();
        let senders = IndexSenders::from_parts(droppable, guaranteed);
        let mut filler = 0_i64;
        while senders
            .droppable
            .try_send(IndexWrite::Motion {
                camera: "other".to_owned(),
                second: filler,
            })
            .is_ok()
        {
            filler += 1;
        }
        let base_ms: i64 = 1_700_000_000_000;
        let ((), captured) = crate::supervise::captured_during(|| {
            for _ in 0..5_000 {
                assert!(
                    matches!(forward(&senders, bookend_open(), base_ms), Forwarded::Sent),
                    "an open is never turned away"
                );
                assert!(
                    matches!(forward(&senders, bookend_close(), base_ms), Forwarded::Sent),
                    "a close is never turned away"
                );
            }
            for _ in 0..1_000 {
                assert!(
                    matches!(forward(&senders, motion_tick(), base_ms), Forwarded::Full),
                    "the filled lane turns every motion tick away"
                );
            }
            assert!(
                matches!(
                    forward(
                        &senders,
                        motion_tick(),
                        base_ms + crate::index::DROP_LINE_INTERVAL_MS + 1
                    ),
                    Forwarded::Full
                ),
                "the next window's first drop is also a drop"
            );
        });
        let mut crossed = 0;
        while let Ok(write) = guaranteed_rx.try_recv() {
            assert!(
                matches!(
                    write,
                    IndexWrite::Event(EventWrite::Open { .. } | EventWrite::Close { .. })
                ),
                "only opens and closes ride the guaranteed lane"
            );
            crossed += 1;
        }
        assert_eq!(
            crossed, 10_000,
            "every open and close queued while the droppable lane was full"
        );
        let mut queued = 0;
        while droppable_rx.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(
            queued, PIECE_CHANNEL_CAPACITY,
            "the droppable lane holds exactly its capacity"
        );
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let lines: Vec<&String> = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == Level::Warn
                    && *component == Component::Events
                    && sentence.starts_with("track-events-queue")
            })
            .map(|(_, _, sentence)| sentence)
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "one line opens the episode and the next window reopens it: {captured:?}"
        );
        assert!(
            lines[0].contains("1 write dropped: motion"),
            "the first drop logs at once: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("1000 writes dropped: motion"),
            "the reopened window carries the count since the last line: {}",
            lines[1]
        );
    }

    /// Closes every open events-fault window as the clock would 61 s later, so a burst's summary line arrives inside the test.
    fn close_faults_at(now: u64) {
        crate::supervise::event_faults()
            .lock()
            .expect("the fault window is never poisoned")
            .close_expired(now);
    }

    #[test]
    fn a_sequence_number_after_the_highest_is_a_gap_not_a_wrap() {
        let coverage = Coverage::new();
        coverage.advance("front", 60_000);
        let mut feed = FeedHealth::new(coverage.clone());
        feed.note_sequence("front", u64::MAX, 60_000);
        feed.note_sequence("front", 0, 61_000);
        coverage.advance("front", 62_000);
        assert!(
            !coverage.is_covered("front", 60_000, 62_000),
            "a sequence that restarts after the highest number ends the span instead of reading as the next number"
        );
    }

    #[test]
    fn a_chunk_with_a_lying_size_line_is_refused() {
        for case in [
            b"not-hex\r\nx".as_slice(),
            b"ff\xff\r\nx",
            b"4001\r\nx",
            b"2;ext\r\nx",
        ] {
            let mut pending = case.to_vec();
            assert!(
                matches!(take_chunk(&mut pending), ChunkEvent::Fault(_)),
                "the size line was accepted: {case:?}"
            );
        }
    }

    #[test]
    fn a_truncated_chunk_waits_and_a_misframed_terminator_is_refused() {
        let mut truncated = b"3\r\nab".to_vec();
        assert!(matches!(take_chunk(&mut truncated), ChunkEvent::NeedMore));
        let mut bad_tail = b"3\r\nabcd\r".to_vec();
        assert!(matches!(take_chunk(&mut bad_tail), ChunkEvent::Fault(_)));
        let mut complete = b"3\r\nabc\r\nrest".to_vec();
        assert!(
            matches!(take_chunk(&mut complete), ChunkEvent::Payload(payload) if payload == b"abc"),
            "the complete frame yields exactly its payload"
        );
        assert_eq!(complete, b"rest");
    }

    #[test]
    fn a_rejected_line_attributes_only_from_readable_framing() {
        assert!(camera_and_sequence(b"2").is_none());
        assert!(camera_and_sequence(b"1\tfront").is_none());
        assert_eq!(
            camera_and_sequence(b"1\ta\tfront\t7"),
            Some(("front".to_owned(), 7))
        );
    }

    #[test]
    fn only_a_200_chunked_head_passes_the_events_head_check() {
        assert!(event_head_is_ok(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked"
        ));
        assert!(!event_head_is_ok(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip"
        ));
        assert!(!event_head_is_ok(
            b"HTTP/1.1 302 Found\r\nTransfer-Encoding: chunked"
        ));
    }
}
