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

#[cfg(test)]
pub(crate) static TEST_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// One structured log line on stderr; this workspace has no logging framework to add.
pub fn log_event(unit: &str, event: &str, detail: impl std::fmt::Display) {
    let line = format!("corvette-media-bridge unit=\"{unit}\" event={event} detail=\"{detail}\"");
    eprintln!("{line}");
    #[cfg(test)]
    TEST_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(line);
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
