use std::future::Future;
use tokio::task::JoinHandle;

/// Spawns `make_worker()` as a task, respawning it on panic or return; dropping the returned guard stops both.
pub fn spawn_supervised_with<F, Fut>(name: String, make_worker: F) -> Supervised
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let supervisor = tokio::spawn(async move {
        loop {
            let worker = tokio::spawn(make_worker());
            let _stop_worker = WorkerAbort(worker.abort_handle());
            match worker.await {
                Err(join_error) if join_error.is_cancelled() => return,
                Err(join_error) => log_event(&name, "panic", &join_error),
                Ok(()) => log_event(
                    &name,
                    "panic",
                    "worker returned without panicking; restarting anyway",
                ),
            }
        }
    });
    Supervised { supervisor }
}

struct WorkerAbort(tokio::task::AbortHandle);

impl Drop for WorkerAbort {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Relaxed, flips once: boot dials and accepted on-switches share `dial_camera`, only phase separates them.
static CAMERA_JOINS_AFTER_STARTUP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn note_startup_done() {
    CAMERA_JOINS_AFTER_STARTUP.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn camera_joined_after_startup() -> bool {
    CAMERA_JOINS_AFTER_STARTUP.load(std::sync::atomic::Ordering::Relaxed)
}

/// How the family table of one event word says to write its line.
enum Word {
    StepBeginFoldedIntoEnd,
    Sentence(corvette_log::Level, corvette_log::Component, String),
    /// A fault that repeats while a feed misbehaves: the first occurrence warns, the window closes counted.
    WindowedFault {
        component: corvette_log::Component,
        key: String,
        sentence: String,
        window: fn() -> &'static std::sync::Mutex<corvette_log::RateWindow>,
    },
}

fn classify(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Word {
    use corvette_log::Component;
    if let Some(word) = storage_and_gate_words(unit, event, detail) {
        return word;
    }
    if let Some(word) = scrub_words(unit, event, detail) {
        return word;
    }
    if let Some(word) = recorder_words(unit, event, detail) {
        return word;
    }
    if let Some(word) = review_words(unit, event, detail) {
        return word;
    }
    if let Some(word) = events_words(event, detail) {
        return word;
    }
    if let Some(word) = switch_words(unit, event, detail) {
        return word;
    }
    if let Some(word) = serve_words(unit, event, detail) {
        return word;
    }
    if let Some(word) = shutdown_words(unit, event, detail) {
        return word;
    }
    match event {
        "camera-started" => Word::Sentence(
            if camera_joined_after_startup() {
                corvette_log::Level::Info
            } else {
                corvette_log::Level::Debug
            },
            Component::Cameras,
            format!("{unit}: {event} {detail}"),
        ),
        "recovery-begin" | "index-open-begin" | "expiry-begin" | "staging-sweep-begin" => {
            Word::StepBeginFoldedIntoEnd
        }
        "recovery-end" | "recovery-progress" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Recorder,
            format!("{event} {detail}"),
        ),
        "index-open-end" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Index,
            format!("{event} {detail}"),
        ),
        "expiry-end" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Storage,
            format!("{event} {detail}"),
        ),
        "staging-sweep-end" | "staging-sweep-progress" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Staging,
            format!("{event} {detail}"),
        ),
        // A word no family tabled is a call-site bug; it still has to show up in the log.
        _ => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Nvr,
            format!("{unit}: {event} {detail}"),
        ),
    }
}

fn storage_and_gate_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "expiry-would-delete"
        | "expiry-pruned"
        | "expiry-picture-failed"
        | "expiry-step-failed"
        | "pressure-step-failed"
        | "pressure-would-delete" => Word::Sentence(
            corvette_log::Level::Debug,
            Component::Storage,
            format!("{unit}: {event} {detail}"),
        ),
        "expiry-refused" | "expiry-alert" | "pressure-alert" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Storage,
            format!("{unit}: {event} {detail}"),
        ),
        "expiry-pass-failed" | "pressure-pass-failed" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Storage,
            format!("{event} {detail}"),
        ),
        "pressure-free-unreadable" => Word::Sentence(
            corvette_log::Level::Error,
            Component::Storage,
            format!("{event} {detail}"),
        ),
        "pressure-free-readable" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Storage,
            event.to_owned(),
        ),
        "gate-leftover" | "gate-leftover-present" | "gate-leftover-unreadable" => Word::Sentence(
            corvette_log::Level::Debug,
            Component::Staging,
            format!("{unit}: {event} {detail}"),
        ),
        "gate-leftover-failed" => Word::Sentence(
            corvette_log::Level::Error,
            Component::Staging,
            format!("{unit}: {event} {detail}"),
        ),
        "gate-part-removed" | "gate-cap-move" => Word::Sentence(
            corvette_log::Level::Debug,
            Component::Gate,
            format!("{unit}: {event} {detail}"),
        ),
        "gate-query-failed"
        | "gate-drop-failed"
        | "gate-part-failed"
        | "gate-staging-unreadable" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Gate,
            format!("{unit}: {event} {detail}"),
        ),
        "gate-move-failed" => Word::Sentence(
            corvette_log::Level::Error,
            Component::Gate,
            format!("{unit}: {event} {detail}"),
        ),
        "gate-staging-readable" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Gate,
            format!("{unit}: {event}"),
        ),
        "gate-swap" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Gate,
            format!("{event} {detail}"),
        ),
        _ => return None,
    };
    Some(word)
}

fn scrub_words(_unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "picture-sweep" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Scrub,
            format!("{event} {detail}"),
        ),
        _ => return None,
    };
    Some(word)
}

fn recorder_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "record-write-failed" => Word::Sentence(
            corvette_log::Level::Error,
            Component::Recorder,
            format!("{unit}: {event} {detail}"),
        ),
        "record-lagged"
        | "record-discontinuity"
        | "record-index-queue-full"
        | "record-camera-unknown" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Recorder,
            format!("{unit}: {event} {detail}"),
        ),
        "record-watchdog" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Recorder,
            format!("{unit}: {event}"),
        ),
        "record-resumed" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Recorder,
            format!("{unit}: {event}"),
        ),
        "cutoff-close" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Recorder,
            format!("{unit}: {event} {detail}"),
        ),
        _ => return None,
    };
    Some(word)
}

/// The review pipeline's words, both under the recorder that owns the review stream.
fn review_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "transitions-dropped" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Recorder,
            format!("{event} {detail}"),
        ),
        "reviews-off" => Word::Sentence(
            corvette_log::Level::Error,
            Component::Recorder,
            format!("{unit}: {event} {detail}"),
        ),
        _ => return None,
    };
    Some(word)
}

/// The events consumer's words: its unit is the fixed word `events`, so the sentence carries no prefix.
fn events_words(event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "track-events-line" | "track-events-time" | "track-events-box" | "track-events-zones"
        | "events-chunk" => Word::WindowedFault {
            component: Component::Events,
            key: event.to_owned(),
            sentence: format!("{event} {detail}"),
            window: event_faults,
        },
        "track-events-queue"
        | "track-events-read"
        | "events-read"
        | "events-request"
        | "events-head"
        | "events-eof"
        | "track-events-disconnected"
        | "events-disconnected"
        | "track-events-socket-unbacked" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Events,
            format!("{event} {detail}"),
        ),
        "track-events-dial" | "events-dial" => Word::Sentence(
            corvette_log::Level::Debug,
            Component::Events,
            format!("{event} {detail}"),
        ),
        "recovery" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Recorder,
            format!("{event} {detail}"),
        ),
        _ => return None,
    };
    Some(word)
}

/// The switch words: a switch that does not land is the camera's own running state.
fn switch_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "switch-unknown-camera" | "switch-off-settle-timeout" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Cameras,
            format!("{unit}: {event} {detail}"),
        ),
        _ => return None,
    };
    Some(word)
}

/// The serving sockets' words: a client leaving is routine detail, a faulty connection is counted.
fn serve_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "hls-segment-disconnect"
        | "fmp4-repackage-disconnect"
        | "fmp4-ws-viewer-disconnect"
        | "restream-feed-disconnect" => Word::Sentence(
            corvette_log::Level::Debug,
            Component::Serve,
            format!("{unit}: {event} {detail}"),
        ),
        "fmp4-ws-unknown-camera"
        | "hls-segment-unknown-camera"
        | "restream-feed-unknown-camera" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Serve,
            format!("{unit}: {event} {detail}"),
        ),
        "accept-error"
        | "request-read-error"
        | "response-write-error"
        | "connection-timeout"
        | "handshake-error" => Word::WindowedFault {
            component: Component::Serve,
            key: event.to_owned(),
            sentence: format!("{unit}: {event} {detail}"),
            window: serve_faults,
        },
        _ => return None,
    };
    Some(word)
}

/// The bridge's stop drain and worker supervision speak for the process itself.
fn shutdown_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "settle-lost" | "runtime-still-shared" | "consumer-join" | "writer-join" | "stop-join" => {
            Word::Sentence(
                corvette_log::Level::Warn,
                Component::Nvr,
                format!("{event} {detail}"),
            )
        }
        "panic" => Word::Sentence(
            corvette_log::Level::Error,
            Component::Nvr,
            format!("{unit}: {event} {detail}"),
        ),
        "writer-panic" | "writer-panic-exit" => Word::Sentence(
            corvette_log::Level::Error,
            Component::Nvr,
            format!("{event} {detail}"),
        ),
        _ => return None,
    };
    Some(word)
}

/// The one shared events-fault window: no camera is in scope at these sites, so the key is the component alone.
static EVENT_FAULTS: std::sync::OnceLock<std::sync::Mutex<corvette_log::RateWindow>> =
    std::sync::OnceLock::new();

pub(crate) fn event_faults() -> &'static std::sync::Mutex<corvette_log::RateWindow> {
    EVENT_FAULTS.get_or_init(std::sync::Mutex::default)
}

/// The one shared serving-fault window, keyed by component alone for the same reason.
static SERVE_FAULTS: std::sync::OnceLock<std::sync::Mutex<corvette_log::RateWindow>> =
    std::sync::OnceLock::new();

fn serve_faults() -> &'static std::sync::Mutex<corvette_log::RateWindow> {
    SERVE_FAULTS.get_or_init(std::sync::Mutex::default)
}

fn entry_point(level: corvette_log::Level) -> fn(corvette_log::Component, String) {
    match level {
        corvette_log::Level::Error => corvette_log::error,
        corvette_log::Level::Warn => corvette_log::warn,
        corvette_log::Level::Info => corvette_log::info,
        corvette_log::Level::Debug => corvette_log::debug,
        corvette_log::Level::Trace => corvette_log::trace,
    }
}

/// One structured log line in the one-line grammar, routed by the word's family table.
pub fn log_event(unit: &str, event: &str, detail: impl std::fmt::Display) {
    match classify(unit, event, &detail) {
        Word::StepBeginFoldedIntoEnd => {}
        Word::Sentence(level, component, sentence) => entry_point(level)(component, sentence),
        Word::WindowedFault {
            component,
            key,
            sentence,
            window,
        } => {
            let now = corvette_log::now_epoch_seconds();
            let first = window()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(now, component, None, &key)
                == corvette_log::Occurrence::First;
            if first {
                corvette_log::warn(component, sentence);
            }
        }
    }
}

#[cfg(test)]
static CAPTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Runs `work` with the crate capture installed and returns its outcome with the triples captured meanwhile.
#[cfg(test)]
pub(crate) fn captured_during<T>(work: impl FnOnce() -> T) -> (T, Vec<corvette_log::Triple>) {
    let guard = CAPTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    corvette_log::install_capture();
    let outcome = work();
    let triples = corvette_log::captured();
    drop(guard);
    (outcome, triples)
}

#[derive(Debug)]
pub struct Supervised {
    supervisor: JoinHandle<()>,
}

impl Supervised {
    /// True only after the guard was dropped: a live supervisor respawns its worker forever.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.supervisor.is_finished()
    }

    /// Aborts the supervisor and waits until its task has ended; on return the supervisor's own values are dropped and its worker is abort-triggered, the worker future's values released one runtime poll later.
    pub(crate) async fn stop_and_join(mut self) {
        self.supervisor.abort();
        let outcome =
            std::future::poll_fn(|context| std::pin::Pin::new(&mut self.supervisor).poll(context))
                .await;
        if let Err(join_error) = outcome
            && !join_error.is_cancelled()
        {
            log_event("supervise", "stop-join", &join_error);
        }
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        self.supervisor.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::time::Duration;

    async fn instrumented_worker(ticks: Arc<AtomicU32>, panic_after: Arc<AtomicUsize>) {
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let remaining = panic_after.load(Ordering::SeqCst);
            if remaining == 1 {
                panic_after.store(0, Ordering::SeqCst);
                panic!(
                    "deliberately injected panic for corvette-media-bridge's own supervision test"
                );
            } else if remaining > 1 {
                panic_after.store(remaining.saturating_sub(1), Ordering::SeqCst);
            }
            ticks.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn a_panicking_supervised_worker_recovers_without_affecting_a_sibling() {
        let panicking_ticks = Arc::new(AtomicU32::new(0));
        let panic_after = Arc::new(AtomicUsize::new(20));
        let _panicking = spawn_supervised_with("panicking".to_string(), {
            let panicking_ticks = Arc::clone(&panicking_ticks);
            let panic_after = Arc::clone(&panic_after);
            move || instrumented_worker(Arc::clone(&panicking_ticks), Arc::clone(&panic_after))
        });

        let healthy_ticks = Arc::new(AtomicU32::new(0));
        let _healthy = spawn_supervised_with("healthy".to_string(), {
            let healthy_ticks = Arc::clone(&healthy_ticks);
            move || instrumented_worker(Arc::clone(&healthy_ticks), Arc::new(AtomicUsize::new(0)))
        });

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
    }

    #[tokio::test]
    async fn dropping_the_supervised_guard_cancels_a_worker_parked_forever() {
        struct Parked(Arc<AtomicBool>);
        impl Drop for Parked {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let entered = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let (entered_worker, released_worker) = (Arc::clone(&entered), Arc::clone(&released));
        let supervised = spawn_supervised_with("parking".to_string(), move || {
            let entered = Arc::clone(&entered_worker);
            let guard = Parked(Arc::clone(&released_worker));
            async move {
                entered.store(true, Ordering::SeqCst);
                std::future::pending::<()>().await;
                drop(guard);
            }
        });
        for _ in 0..250 {
            if entered.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            entered.load(Ordering::SeqCst),
            "the worker never reached its park"
        );
        drop(supervised);
        for _ in 0..250 {
            if released.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            released.load(Ordering::SeqCst),
            "the parked worker's guard never dropped: the worker outlived its supervisor"
        );
    }

    /// Closes every open serving-fault window as the clock would 61 s later, so a burst's summary line arrives inside the test.
    fn close_serve_faults_at(now: u64) {
        serve_faults()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .close_expired(now);
    }

    #[test]
    fn a_camera_client_leaving_its_serving_roles_logs_debug_under_serve() {
        corvette_log::set_level(corvette_log::Component::Serve, corvette_log::Level::Debug);
        let ((), captured) = captured_during(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for three disconnect paths");
            runtime.block_on(async {
                let mut hls_store = crate::hls::MultiCameraHlsStore::default();
                hls_store.register("cam");
                let (hls_tx, hls_rx) = tokio::sync::broadcast::channel(1);
                drop(hls_tx);
                crate::hls::run_hls_segment(
                    "cam".to_string(),
                    hls_rx,
                    std::sync::Arc::new(hls_store),
                )
                .await;

                let (fmp4_store, mut fmp4_cameras) =
                    crate::ws_repackager::MultiCameraFmp4Store::new(["cam"]);
                let (fmp4_tx, fmp4_rx) = tokio::sync::broadcast::channel(1);
                drop(fmp4_tx);
                crate::ws_repackager::run_fmp4_repackage(fmp4_cameras.remove(0), fmp4_rx).await;
                let _ = fmp4_store;

                let mut provider = crate::restream_provider::MultiCameraProvider::default();
                provider.register("cam");
                let (feed_tx, feed_rx) = tokio::sync::broadcast::channel(1);
                drop(feed_tx);
                crate::restream_provider::run_restream_feed(
                    "cam".to_string(),
                    feed_rx,
                    std::sync::Arc::new(provider),
                )
                .await;

                log_event("attic", "fmp4-ws-viewer-disconnect", "viewer closed");
                log_event(
                    "attic",
                    "hls-segment-unknown-camera",
                    "closing: no such camera is registered",
                );
                log_event(
                    "attic",
                    "restream-feed-unknown-camera",
                    "closing: no such camera is registered",
                );
            });
        });
        corvette_log::set_level(corvette_log::Component::Serve, corvette_log::Level::Info);
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the checks below would be vacuous"
        );
        for want in [
            "cam: hls-segment-disconnect camera client dropped",
            "cam: fmp4-repackage-disconnect camera client dropped",
            "cam: restream-feed-disconnect camera client dropped",
            "attic: fmp4-ws-viewer-disconnect viewer closed",
        ] {
            assert!(
                captured.contains(&(
                    corvette_log::Level::Debug,
                    corvette_log::Component::Serve,
                    want.to_string(),
                )),
                "no debug serve triple for {want}: {captured:?}"
            );
        }
        for want in [
            "attic: hls-segment-unknown-camera closing: no such camera is registered",
            "attic: restream-feed-unknown-camera closing: no such camera is registered",
        ] {
            assert!(
                captured.contains(&(
                    corvette_log::Level::Warn,
                    corvette_log::Component::Serve,
                    want.to_string(),
                )),
                "no warn serve triple for {want}: {captured:?}"
            );
        }
    }

    #[test]
    fn a_serving_fault_burst_warns_once_then_closes_with_one_count() {
        let ((), captured) = captured_during(|| {
            close_serve_faults_at(corvette_log::now_epoch_seconds() + 61);
            for _ in 0..412 {
                log_event("hls-listener", "accept-error", "no free file descriptors");
            }
            close_serve_faults_at(corvette_log::now_epoch_seconds() + 61);
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let immediate = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Warn
                    && *component == corvette_log::Component::Serve
                    && sentence.starts_with("hls-listener: accept-error")
                    && !sentence.contains("lines rejected")
            })
            .count();
        assert_eq!(
            immediate, 1,
            "the first faulty connection warns at once and the rest stay quiet: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Serve,
                "accept-error 412 lines rejected in 60 s".to_string(),
            )),
            "the closed window counts the burst without naming a camera: {captured:?}"
        );
    }

    #[test]
    fn stop_drain_and_supervision_words_land_under_the_process() {
        let ((), captured) = captured_during(|| {
            log_event(
                "record",
                "settle-lost",
                "record role ended without finalizing",
            );
            log_event("events", "consumer-join", "join error");
            log_event(
                "index",
                "runtime-still-shared",
                "a task still holds the recording runtime; writer join skipped",
            );
            log_event("index", "writer-panic", "index writer thread panicked");
            log_event(
                "index",
                "writer-panic-exit",
                "index writer panicked; exiting",
            );
            log_event("index", "writer-join", "join error");
            log_event("supervise", "stop-join", "join error");
            log_event("front/record", "panic", "boom");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the checks below would be vacuous"
        );
        for (level, sentence) in [
            (
                corvette_log::Level::Warn,
                "settle-lost record role ended without finalizing",
            ),
            (corvette_log::Level::Warn, "consumer-join join error"),
            (
                corvette_log::Level::Warn,
                "runtime-still-shared a task still holds the recording runtime; writer join skipped",
            ),
            (
                corvette_log::Level::Error,
                "writer-panic index writer thread panicked",
            ),
            (
                corvette_log::Level::Error,
                "writer-panic-exit index writer panicked; exiting",
            ),
            (corvette_log::Level::Warn, "writer-join join error"),
            (corvette_log::Level::Warn, "stop-join join error"),
            (corvette_log::Level::Error, "front/record: panic boom"),
        ] {
            assert!(
                captured.contains(&(level, corvette_log::Component::Nvr, sentence.to_string())),
                "no nvr {level:?} triple for: {sentence}: {captured:?}"
            );
        }
    }
}
