//! Per-camera supervised task: connect, depacketize, publish, reconnect with backoff.

use crate::client::CameraConfig;
use crate::depacketize::{
    DepacketizeError, Frame, H264Depacketizer, H265Depacketizer, SpropParameterSets,
};
use crate::session::{self, SessionError, TrackDescription};
use corvette_log::{Component, Occurrence, RateWindow, debug, error, info, trace, warn};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::task::{AbortHandle, JoinHandle};

/// SETUP negotiates channel 0 for RTP and channel 1 for RTCP; RTCP is not depacketized.
const VIDEO_RTP_CHANNEL: u8 = 0;

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// A session that lasted this long counts as recovered, so backoff restarts from the beginning.
const STABLE_CONNECTION_THRESHOLD: Duration = Duration::from_secs(10);

pub(super) fn spawn_supervised(
    config: CameraConfig,
    sender: broadcast::Sender<Frame>,
) -> (JoinHandle<()>, Arc<Mutex<Option<AbortHandle>>>) {
    let name = config.name.clone();
    spawn_supervised_with(name, move || run_camera(config.clone(), sender.clone()))
}

/// Respawn the worker on panic or return; ends only on cancellation (Client dropped).
fn spawn_supervised_with<F, Fut>(
    name: String,
    make_worker: F,
) -> (JoinHandle<()>, Arc<Mutex<Option<AbortHandle>>>)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let active_worker = Arc::new(Mutex::new(None));
    let supervisor = tokio::spawn({
        let active_worker = Arc::clone(&active_worker);
        async move {
            loop {
                let worker = tokio::spawn(make_worker());
                *active_worker.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(worker.abort_handle());

                match worker.await {
                    Err(join_error) if join_error.is_cancelled() => return,
                    Err(join_error) => log_event(&name, "panic", &join_error),
                    Ok(()) => log_event(
                        &name,
                        "task_returned",
                        "camera task returned without panicking; restarting anyway",
                    ),
                }
            }
        }
    });
    (supervisor, active_worker)
}

async fn run_camera(config: CameraConfig, sender: broadcast::Sender<Frame>) {
    let mut backoff = Backoff::new();
    let mut fault_window = RateWindow::default();
    let mut warned_this_gap = false;
    loop {
        let started = Instant::now();
        let attempt =
            run_camera_once(&config, &sender, &mut fault_window, &mut warned_this_gap).await;
        if let Err(err) = &attempt
            && !warned_this_gap
        {
            log_event(&config.name, "disconnect", err);
            warned_this_gap = true;
        }
        if started.elapsed() >= STABLE_CONNECTION_THRESHOLD {
            backoff.reset();
        }
        let delay = backoff.advance();
        log_event(
            &config.name,
            "reconnect",
            format_args!("attempt in {delay:?}"),
        );
        tokio::time::sleep(delay).await;
    }
}

async fn run_camera_once(
    config: &CameraConfig,
    sender: &broadcast::Sender<Frame>,
    fault_window: &mut RateWindow,
    warned_this_gap: &mut bool,
) -> Result<(), ClientError> {
    let addr = SocketAddr::new(config.host, config.port);
    let (track, mut playing) =
        session::connect(addr, &config.path, config.credentials.clone()).await?;
    let mut depacketizer = build_depacketizer(&track)?;
    log_event(
        &config.name,
        "connect",
        format_args!(
            "codec {}, clock rate {}",
            track.codec_name, track.clock_rate
        ),
    );
    *warned_this_gap = false;

    loop {
        let packet = playing.next_packet().await?;
        if packet.channel != VIDEO_RTP_CHANNEL {
            continue;
        }
        let now = corvette_log::now_epoch_seconds();
        for frame in depacketize_packet(
            &mut depacketizer,
            &config.name,
            &packet.payload,
            fault_window,
            now,
        ) {
            // No subscribers means the frame simply reaches no one; not this task's failure.
            sender.send(frame).ok();
        }
    }
}

/// Depacketize errors drop one packet rather than ending the session: delivering the
/// packet already proves the connection healthy, so only a `SessionError` ends the loop.
fn depacketize_packet(
    depacketizer: &mut Depacketizer,
    camera_name: &str,
    rtp_payload: &[u8],
    fault_window: &mut RateWindow,
    now: u64,
) -> Vec<Frame> {
    match depacketizer.depacketize(rtp_payload) {
        Ok(frames) => frames,
        Err(err) => {
            let sentence = format!("{camera_name}: depacketize rejected a packet: {err}");
            trace(Component::Rtsp, &sentence);
            let occurrence =
                fault_window.observe(now, Component::Rtsp, Some(camera_name), "depacketize");
            if occurrence == Occurrence::First {
                warn(Component::Rtsp, &sentence);
            }
            Vec::new()
        }
    }
}

#[derive(Debug)]
struct Backoff {
    next: Duration,
}

impl Backoff {
    const fn new() -> Self {
        Self {
            next: INITIAL_BACKOFF,
        }
    }

    fn advance(&mut self) -> Duration {
        let delay = self.next;
        self.next = self.next.saturating_mul(2).min(MAX_BACKOFF);
        delay
    }

    const fn reset(&mut self) {
        self.next = INITIAL_BACKOFF;
    }
}

#[derive(Debug)]
enum ClientError {
    Session(SessionError),
    Depacketize(DepacketizeError),
    UnsupportedCodec(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session(err) => write!(f, "{err}"),
            Self::Depacketize(err) => write!(f, "{err}"),
            Self::UnsupportedCodec(name) => {
                write!(f, "camera declared an unsupported video codec: {name}")
            }
        }
    }
}

impl std::error::Error for ClientError {}

impl From<SessionError> for ClientError {
    fn from(err: SessionError) -> Self {
        Self::Session(err)
    }
}

impl From<DepacketizeError> for ClientError {
    fn from(err: DepacketizeError) -> Self {
        Self::Depacketize(err)
    }
}

enum Depacketizer {
    H264(H264Depacketizer),
    H265(H265Depacketizer),
}

impl Depacketizer {
    fn depacketize(&mut self, rtp_payload: &[u8]) -> Result<Vec<Frame>, DepacketizeError> {
        match self {
            Self::H264(depacketizer) => depacketizer.depacketize(rtp_payload),
            Self::H265(depacketizer) => depacketizer.depacketize(rtp_payload),
        }
    }
}

fn build_depacketizer(track: &TrackDescription) -> Result<Depacketizer, ClientError> {
    match track.codec_name.as_str() {
        "H264" => {
            let sprop = fmtp_value(&track.format_params, "sprop-parameter-sets");
            Ok(Depacketizer::H264(H264Depacketizer::new(sprop)?))
        }
        "H265" => {
            let sprop = SpropParameterSets {
                vps: fmtp_value(&track.format_params, "sprop-vps"),
                sps: fmtp_value(&track.format_params, "sprop-sps"),
                pps: fmtp_value(&track.format_params, "sprop-pps"),
            };
            Ok(Depacketizer::H265(H265Depacketizer::new(sprop)?))
        }
        other => Err(ClientError::UnsupportedCodec(other.to_string())),
    }
}

/// Look up one `a=fmtp` parameter; a parameter the SDP never declared is an empty string.
fn fmtp_value<'a>(params: &'a [(String, Option<String>)], name: &str) -> &'a str {
    params
        .iter()
        .find(|(key, _)| key == name)
        .and_then(|(_, value)| value.as_deref())
        .unwrap_or("")
}

fn log_event(camera: &str, event: &str, detail: impl std::fmt::Display) {
    match event {
        "connect" => info(
            Component::Rtsp,
            format_args!("{camera}: connected {detail}"),
        ),
        "task_returned" => info(Component::Rtsp, format_args!("{camera}: {detail}")),
        "disconnect" => warn(
            Component::Rtsp,
            format_args!("{camera}: disconnect: {detail}"),
        ),
        "reconnect" => debug(
            Component::Rtsp,
            format_args!("{camera}: reconnect {detail}"),
        ),
        "panic" => error(
            Component::Rtsp,
            format_args!("{camera}: camera task panicked: {detail}"),
        ),
        other => warn(Component::Rtsp, format_args!("{camera}: {other}: {detail}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{Depacketizer, depacketize_packet, spawn_supervised_with};
    use crate::depacketize::H264Depacketizer;
    use corvette_log::{Component, Level, RateWindow};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::time::Duration;

    fn rtp_packet(timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x80, 0xE0, 0, 1];
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&[0, 0, 0, 0]); // SSRC
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn a_depacketize_error_is_dropped_and_processing_continues() {
        let mut depacketizer = Depacketizer::H264(H264Depacketizer::new("").expect("decodes"));
        let mut fault_window = RateWindow::default();
        let now = 1_000_000;
        // Consume the initial parameter-set emission so the frame counts below start clean.
        depacketize_packet(
            &mut depacketizer,
            "test-camera",
            &rtp_packet(1000, &[0x65, 0xAA]),
            &mut fault_window,
            now,
        );

        let first = depacketize_packet(
            &mut depacketizer,
            "test-camera",
            &rtp_packet(2000, &[0x65, 0xBB]),
            &mut fault_window,
            now,
        );
        assert_eq!(
            first.len(),
            1,
            "a valid single-NAL packet before the corruption still produces a frame"
        );

        // FU-A continuation (type 28) with neither start nor end bit: FragmentWithoutStart.
        let fu_indicator = 0x60 | 0x1C;
        let no_start_or_end_fu_header = 0x05;
        let corrupted = depacketize_packet(
            &mut depacketizer,
            "test-camera",
            &rtp_packet(3000, &[fu_indicator, no_start_or_end_fu_header, 0xCC]),
            &mut fault_window,
            now,
        );
        assert!(
            corrupted.is_empty(),
            "the corrupted packet is dropped, producing no frames -- and must not panic or propagate"
        );

        let second = depacketize_packet(
            &mut depacketizer,
            "test-camera",
            &rtp_packet(4000, &[0x65, 0xDD]),
            &mut fault_window,
            now,
        );
        assert_eq!(
            second.len(),
            1,
            "processing continues past the corrupted packet: a later valid frame is still produced"
        );
    }

    /// Damaged packets warn at the first; the closed rate window states the count once.
    #[test]
    fn a_damaged_packet_stream_warns_at_once_then_counts_camera_first() {
        corvette_log::install_capture();
        let mut depacketizer = Depacketizer::H264(H264Depacketizer::new("").expect("decodes"));
        let mut fault_window = RateWindow::default();
        let opened_at = 1_000_000;
        depacketize_packet(
            &mut depacketizer,
            "front",
            &rtp_packet(1000, &[0x65, 0xAA]),
            &mut fault_window,
            opened_at,
        );
        let damaged = rtp_packet(2000, &[0x60 | 0x1C, 0x05, 0xCC]);
        for _ in 0..412 {
            let frames = depacketize_packet(
                &mut depacketizer,
                "front",
                &damaged,
                &mut fault_window,
                opened_at,
            );
            assert!(frames.is_empty(), "a damaged packet yields no frames");
        }
        fault_window.close_expired(opened_at + 60);
        let lines = corvette_log::captured();
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let immediate = lines
            .iter()
            .filter(|(level, component, sentence)| {
                *level == Level::Warn
                    && *component == Component::Rtsp
                    && sentence.starts_with("front: depacketize rejected a packet")
            })
            .count();
        assert_eq!(
            immediate, 1,
            "the first fault warns at once and the rest stay quiet"
        );
        let summary = (
            Level::Warn,
            Component::Rtsp,
            "front: depacketize 412 lines rejected in 60 s".to_string(),
        );
        assert!(
            lines.contains(&summary),
            "the closed window counts once, camera first: {lines:?}"
        );
    }

    async fn instrumented_worker(ticks: Arc<AtomicU32>, panic_after: Arc<AtomicUsize>) {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let remaining = panic_after.load(Ordering::SeqCst);
            if remaining == 1 {
                panic_after.store(0, Ordering::SeqCst);
                panic!("deliberately injected panic for the isolation test");
            } else if remaining > 1 {
                panic_after.store(remaining.saturating_sub(1), Ordering::SeqCst);
            }
            ticks.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A panicking worker is restarted while a sibling worker keeps progressing (INV-2).
    #[tokio::test]
    async fn a_panicking_supervised_worker_recovers_without_affecting_a_sibling() {
        let panicking_ticks = Arc::new(AtomicU32::new(0));
        let panic_after = Arc::new(AtomicUsize::new(20));
        let (panicking_supervisor, _panicking_worker) =
            spawn_supervised_with("panicking".to_string(), {
                let panicking_ticks = Arc::clone(&panicking_ticks);
                let panic_after = Arc::clone(&panic_after);
                move || instrumented_worker(Arc::clone(&panicking_ticks), Arc::clone(&panic_after))
            });

        let healthy_ticks = Arc::new(AtomicU32::new(0));
        let (healthy_supervisor, _healthy_worker) = spawn_supervised_with("healthy".to_string(), {
            let healthy_ticks = Arc::clone(&healthy_ticks);
            move || instrumented_worker(Arc::clone(&healthy_ticks), Arc::new(AtomicUsize::new(0)))
        });

        // Covers the injected panic (~100 ms) and the supervisor's restart time.
        tokio::time::sleep(Duration::from_millis(400)).await;

        let panicking_after_recovery = panicking_ticks.load(Ordering::SeqCst);
        let healthy_after = healthy_ticks.load(Ordering::SeqCst);

        assert!(
            panicking_after_recovery > 20,
            "the panicking worker's own supervisor must restart it and let it resume ticking, got {panicking_after_recovery} ticks"
        );
        assert!(
            healthy_after > 20,
            "a sibling worker that never panicked must keep ticking throughout, got {healthy_after} ticks"
        );

        panicking_supervisor.abort();
        healthy_supervisor.abort();
    }
}
