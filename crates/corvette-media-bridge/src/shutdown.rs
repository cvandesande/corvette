//! The process-wide one-shot stop signal and the shutdown drain that finalizes recording.

use crate::RecordUnit;
use crate::RunningCamera;
use crate::record_role::RecordingRuntime;
use crate::supervise::log_event;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Finalization budget after a stop signal: a quarter of the kubelet default 30 s grace.
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(8);

#[derive(Debug, PartialEq, Eq)]
pub enum BridgeExit {
    Served,
    Stopped,
    DeadlineExceeded,
}

#[derive(Clone)]
pub struct Shutdown(watch::Receiver<bool>);

impl std::fmt::Debug for Shutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shutdown")
            .field("triggered", &self.is_triggered())
            .finish()
    }
}

pub struct ShutdownTrigger(watch::Sender<bool>);

impl std::fmt::Debug for ShutdownTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShutdownTrigger").finish_non_exhaustive()
    }
}

impl Shutdown {
    #[must_use]
    pub fn channel() -> (ShutdownTrigger, Self) {
        let (sender, receiver) = watch::channel(false);
        (ShutdownTrigger(sender), Self(receiver))
    }

    #[must_use]
    pub fn is_triggered(&self) -> bool {
        *self.0.borrow()
    }

    pub async fn wait(&self) {
        let mut receiver = self.0.clone();
        while !self.is_triggered() {
            if receiver.changed().await.is_err() {
                std::future::pending::<()>().await; // trigger gone: no stop can arrive; keep serving
            }
        }
    }
}

impl ShutdownTrigger {
    pub fn trigger(&self) {
        let _ = self.0.send(true); // an error means every receiver is gone: nothing left to stop
    }
}

/// Releases one camera: the feed roles first, then the record role once its open piece has settled, then the client whose drop closes the connection every role shared.
pub(crate) async fn stop_running_camera(camera: RunningCamera) {
    let RunningCamera {
        client,
        restream_feed,
        fmp4_repackage,
        hls_segment,
        record,
    } = camera;
    drop((restream_feed, fmp4_repackage, hls_segment)); // these roles hold no files on disk
    if let Some(RecordUnit {
        supervised,
        mut settled,
    }) = record
    {
        if settled.wait_for(|done| *done).await.is_err() {
            log_event(
                "record",
                "settle-lost",
                "record role ended without finalizing",
            );
        }
        supervised.stop_and_join().await; // on return the supervisor's own values are dropped; the worker future's land one runtime poll later, awaited by the writer-thread join
    }
    drop(client);
}

/// The clean-stop body: each camera settles through [`stop_running_camera`], then dropping
/// the runtime releases the last index-row senders so the writer thread commits and joins and
/// the maintenance thread wakes on the stop-channel close and is joined after it.
pub(crate) async fn drain_for_stop(
    cameras: Vec<RunningCamera>,
    recording: Option<Arc<RecordingRuntime>>,
    events: Option<tokio::task::JoinHandle<()>>,
) {
    for camera in cameras {
        stop_running_camera(camera).await;
    }
    if let Some(task) = events
        && let Err(join_error) = task.await
    {
        log_event("events", "consumer-join", join_error);
    }
    let Some(runtime) = recording else {
        return;
    };
    let Some(mut runtime) = Arc::into_inner(runtime) else {
        log_event(
            "index",
            "runtime-still-shared",
            "a task still holds the recording runtime; writer join skipped",
        );
        return;
    };
    let maintenance = runtime.take_maintenance();
    let writer = runtime.into_writer();
    match tokio::task::spawn_blocking(move || writer.join()).await {
        Ok(Ok(_index)) => {}
        Ok(Err(_panic)) => log_event("index", "writer-panic", "index writer thread panicked"),
        Err(join_error) => log_event("index", "writer-join", join_error),
    }
    if let Some(maintenance) = maintenance {
        match tokio::task::spawn_blocking(move || maintenance.join()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => corvette_log::warn(
                corvette_log::Component::Index,
                "index maintenance did not end cleanly on stop",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::spawn_supervised_with;
    use corvette_rtsp_client::client::{CameraConfig, Client};
    use corvette_rtsp_client::session::Credentials;
    use std::net::IpAddr;

    fn dialing_nothing() -> Arc<Client> {
        let config = CameraConfig::new(
            "stuck",
            IpAddr::from([127, 0, 0, 1]),
            1,
            "/",
            Credentials::new(String::new(), String::new()),
        );
        Arc::new(Client::new(config))
    }

    fn hang() -> std::future::Pending<()> {
        std::future::pending()
    }

    #[tokio::test]
    async fn firing_the_trigger_resolves_waiters_and_flags_the_state() {
        let (trigger, stop) = Shutdown::channel();
        assert!(!stop.is_triggered());
        let waiter_stop = stop.clone();
        let waiter = tokio::spawn(async move { waiter_stop.wait().await });
        trigger.trigger();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("the waiter wakes on the trigger")
            .expect("the waiter does not panic");
        assert!(stop.is_triggered());
        stop.wait().await;
    }

    #[tokio::test]
    async fn a_record_role_that_never_settles_runs_out_the_deadline() {
        let (trigger, _stop) = Shutdown::channel();
        let (_settled_tx, settled_rx) = watch::channel(false);
        let camera = RunningCamera {
            client: dialing_nothing(),
            restream_feed: spawn_supervised_with("idle".to_string(), hang),
            fmp4_repackage: spawn_supervised_with("idle/fmp4".to_string(), hang),
            hls_segment: spawn_supervised_with("idle/hls".to_string(), hang),
            record: Some(RecordUnit {
                supervised: spawn_supervised_with("stuck/record".to_string(), hang),
                settled: settled_rx,
            }),
        };
        trigger.trigger();
        let drained = tokio::time::timeout(
            Duration::from_millis(100),
            drain_for_stop(vec![camera], None, None),
        )
        .await;
        assert!(
            drained.is_err(),
            "an unsettled record role must keep the drain from finishing"
        );
    }

    #[test]
    fn a_record_role_that_ends_without_the_final_flag_logs_the_loss_under_the_process() {
        let ((), captured) = crate::supervise::captured_during(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for the settle path");
            runtime.block_on(async {
                // A dropped sender is how the record role ends without setting the final flag.
                let (settled_tx, settled_rx) = watch::channel(false);
                drop(settled_tx);
                let camera = RunningCamera {
                    client: dialing_nothing(),
                    restream_feed: spawn_supervised_with("idle".to_string(), hang),
                    fmp4_repackage: spawn_supervised_with("idle/fmp4".to_string(), hang),
                    hls_segment: spawn_supervised_with("idle/hls".to_string(), hang),
                    record: Some(RecordUnit {
                        supervised: spawn_supervised_with("gone/record".to_string(), hang),
                        settled: settled_rx,
                    }),
                };
                stop_running_camera(camera).await;
            });
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the check below would be vacuous"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Nvr,
                "settle-lost record role ended without finalizing".to_string(),
            )),
            "the lost record role is named under the process it ran in: {captured:?}"
        );
    }

    #[tokio::test]
    async fn the_stop_drain_waits_for_the_maintenance_thread_to_finish() {
        let root = std::env::temp_dir().join(format!("corvette-stop-join-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp root created");
        let index =
            crate::index::Index::open(&root.join("index.sqlite"), &[("front".to_owned(), 4u32)])
                .expect("index opens");
        let seqs = index.allocator();
        let writer = std::thread::spawn(move || index);
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let maintenance_flag = Arc::clone(&stopped);
        let maintenance = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            maintenance_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let runtime =
            crate::record_role::RecordingRuntime::with_threads_for_tests(seqs, writer, maintenance);
        drain_for_stop(Vec::new(), Some(Arc::new(runtime)), None).await;
        assert!(
            stopped.load(std::sync::atomic::Ordering::SeqCst),
            "the drain returned while the maintenance thread was still running",
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
