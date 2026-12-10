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

/// Which feed one event word takes while the crate's families migrate to the one-line grammar.
enum Word {
    OldLine,
    StepBeginFoldedIntoEnd,
    Sentence(corvette_log::Level, corvette_log::Component, String),
    /// A fault that repeats while a feed misbehaves: the first occurrence warns, the window closes counted.
    WindowedFault {
        component: corvette_log::Component,
        key: String,
        sentence: String,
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
        "recovery-begin"
        | "index-open-begin"
        | "expiry-begin"
        | "staging-sweep-begin"
        | "scrub-scan-begin" => Word::StepBeginFoldedIntoEnd,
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
        "scrub-scan-end" | "scrub-scan-progress" => Word::Sentence(
            corvette_log::Level::Info,
            Component::Scrub,
            format!("{event} {detail}"),
        ),
        _ => Word::OldLine,
    }
}

fn storage_and_gate_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "expiry-held"
        | "expiry-would-delete"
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

fn scrub_words(unit: &str, event: &str, detail: &dyn std::fmt::Display) -> Option<Word> {
    use corvette_log::Component;
    let word = match event {
        "scrub-picture-timeout"
        | "scrub-queue-refused"
        | "scrub-failed"
        | "scrub-count-mismatch"
        | "scrub-expiry-failed"
        | "scrub-refused"
        | "scrub-tree-shape"
        | "scrub-tally-failed"
        | "scrub-pressure-failed"
        | "scrub-backfill-skip" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Scrub,
            format!("{unit}: {event} {detail}"),
        ),
        "scrub-backfill" | "scrub-sweep" | "picture-sweep" => Word::Sentence(
            corvette_log::Level::Warn,
            Component::Scrub,
            format!("{event} {detail}"),
        ),
        "scrub-expired" | "scrub-pressure" => Word::Sentence(
            corvette_log::Level::Debug,
            Component::Scrub,
            format!("{unit}: {event} {detail}"),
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

/// The one shared events-fault window: no camera is in scope at these sites, so the key is the component alone.
static EVENT_FAULTS: std::sync::OnceLock<std::sync::Mutex<corvette_log::RateWindow>> =
    std::sync::OnceLock::new();

pub(crate) fn event_faults() -> &'static std::sync::Mutex<corvette_log::RateWindow> {
    EVENT_FAULTS.get_or_init(std::sync::Mutex::default)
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

/// One structured log line: a word its family has assigned emits the one-line grammar, and every
/// word that is not keeps its exact old line until its family assigns it.
pub fn log_event(unit: &str, event: &str, detail: impl std::fmt::Display) {
    let old_line =
        format!("corvette-media-bridge unit=\"{unit}\" event={event} detail=\"{detail}\"");
    match classify(unit, event, &detail) {
        Word::StepBeginFoldedIntoEnd => {}
        Word::Sentence(level, component, sentence) => {
            entry_point(level)(component, sentence);
            #[cfg(test)]
            mirror_old_line(&old_line);
        }
        Word::OldLine => {
            eprintln!("{old_line}");
            #[cfg(test)]
            mirror_old_line(&old_line);
        }
        Word::WindowedFault {
            component,
            key,
            sentence,
        } => {
            let now = corvette_log::now_epoch_seconds();
            let first = event_faults()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(now, component, None, &key)
                == corvette_log::Occurrence::First;
            if first {
                corvette_log::warn(component, sentence);
            }
            #[cfg(test)]
            mirror_old_line(&old_line);
        }
    }
}

#[cfg(test)]
fn mirror_old_line(old_line: &str) {
    TEST_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(old_line.to_string());
}

#[cfg(test)]
pub(crate) static TEST_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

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

#[cfg(test)]
pub(crate) fn captured_logs() -> Vec<String> {
    TEST_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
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
                panic_after.store(remaining - 1, Ordering::SeqCst);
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
}
