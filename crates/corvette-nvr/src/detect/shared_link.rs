//! One process-wide inference link that every camera thread queues behind, with one accumulator slot per camera name that outlives the camera threads.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use corvette_detect_proto::{Row, TENSOR_BYTES};

use crate::detect::candidate_stage::Infer;
use crate::detect::engine::{EngineError, WorkerHealth};
use crate::detect::worker_link::{LinkState, WorkerLink};

fn saturating_ms(elapsed: Duration) -> u32 {
    u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX)
}

// A panic elsewhere poisoned the lock; the link is plain data, so the recovered guard stays valid.
fn lock_link(link: &Arc<Mutex<WorkerLink>>) -> MutexGuard<'_, WorkerLink> {
    match link.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Clone, Debug)]
pub struct SharedLink {
    link: Arc<Mutex<WorkerLink>>,
    slots: Arc<Mutex<HashMap<String, Arc<LinkCounters>>>>,
}

impl SharedLink {
    #[must_use]
    pub fn new(link: WorkerLink) -> Self {
        Self {
            link: Arc::new(Mutex::new(link)),
            slots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[must_use]
    pub fn state(&self) -> LinkState {
        lock_link(&self.link).state()
    }

    #[must_use]
    pub fn infer_handle(&self, camera: &str) -> SharedInfer {
        SharedInfer {
            link: Arc::clone(&self.link),
            timings: LinkTimings {
                latest: Arc::default(),
                counters: self.counters_for(camera),
            },
        }
    }

    fn counters_for(&self, camera: &str) -> Arc<LinkCounters> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(slots.entry(camera.to_owned()).or_default())
    }

    /// Reads and resets each camera's request accumulators; the latest-value timings keep theirs.
    pub fn take_camera_totals(&self) -> Vec<(String, RequestTotals)> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slots
            .iter()
            .map(|(camera, counters)| (camera.clone(), counters.take_totals()))
            .collect()
    }

    /// Sends one health request over the link, queued behind inference like any request; its own time reaches no accumulator.
    ///
    /// # Errors
    /// As for `WorkerLink::infer`: `Io` when the link is gated or the exchange fails, `Worker` on an error reply.
    pub fn health(&self) -> Result<WorkerHealth, EngineError> {
        lock_link(&self.link).health()
    }
}

#[derive(Debug)]
pub struct SharedInfer {
    link: Arc<Mutex<WorkerLink>>,
    timings: LinkTimings,
}

impl SharedInfer {
    #[must_use]
    pub fn timings(&self) -> LinkTimings {
        self.timings.clone()
    }
}

impl Infer for SharedInfer {
    fn infer(&mut self, tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
        let waited_at = Instant::now();
        let (lock_wait, roundtrip, worker_us, outcome) = {
            let mut link = lock_link(&self.link);
            let lock_wait = waited_at.elapsed();
            let started = Instant::now();
            let outcome = link.infer(tensor);
            let roundtrip = started.elapsed();
            let worker_us = outcome.is_ok().then_some(link.last_worker_us());
            drop(link);
            (lock_wait, roundtrip, worker_us, outcome)
        };
        self.timings.record(lock_wait, roundtrip, worker_us);
        outcome
    }
}

// Relaxed access is enough: every counter is an independent reading and nothing else synchronises through them.
#[derive(Clone, Debug, Default)]
pub struct LinkTimings {
    latest: Arc<LinkLatest>,
    counters: Arc<LinkCounters>,
}

#[derive(Debug, Default)]
struct LinkLatest {
    lock_wait: AtomicU32,
    roundtrip: AtomicU32,
    worker: AtomicU32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RequestTotals {
    pub rtt_us_sum: u64,
    pub worker_us_sum: u64,
    pub request_count: u64,
    pub request_us_max: u64,
}

#[derive(Debug, Default)]
struct LinkCounters {
    rtt_us_sum: AtomicU64,
    worker_us_sum: AtomicU64,
    request_count: AtomicU64,
    request_us_max: AtomicU64,
}

impl LinkCounters {
    fn take_totals(&self) -> RequestTotals {
        RequestTotals {
            rtt_us_sum: self.rtt_us_sum.swap(0, Ordering::Relaxed),
            worker_us_sum: self.worker_us_sum.swap(0, Ordering::Relaxed),
            request_count: self.request_count.swap(0, Ordering::Relaxed),
            request_us_max: self.request_us_max.swap(0, Ordering::Relaxed),
        }
    }
}

impl LinkTimings {
    fn record(&self, lock_wait: Duration, roundtrip: Duration, worker_us: Option<u32>) {
        self.latest
            .lock_wait
            .store(saturating_ms(lock_wait), Ordering::Relaxed);
        self.latest
            .roundtrip
            .store(saturating_ms(roundtrip), Ordering::Relaxed);
        self.counters.rtt_us_sum.fetch_add(
            u64::try_from(roundtrip.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        if let Some(worker_us) = worker_us {
            self.latest.worker.store(worker_us, Ordering::Relaxed);
            self.counters
                .worker_us_sum
                .fetch_add(u64::from(worker_us), Ordering::Relaxed);
            self.counters.request_count.fetch_add(1, Ordering::Relaxed);
            self.counters
                .request_us_max
                .fetch_max(u64::from(worker_us), Ordering::Relaxed);
        }
    }

    #[must_use]
    pub fn lock_wait_ms(&self) -> u32 {
        self.latest.lock_wait.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn roundtrip_ms(&self) -> u32 {
        self.latest.roundtrip.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn worker_us(&self) -> u32 {
        self.latest.worker.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use crate::detect::backoff::DEFAULT_POLICY;

    use super::*;

    #[test]
    fn a_poisoned_link_lock_is_recovered_and_the_next_request_still_runs() {
        let socket = std::env::temp_dir().join("corvette-shared-link-poison-test.sock");
        let shared = SharedLink::new(WorkerLink::new(
            socket,
            Duration::from_secs(5),
            DEFAULT_POLICY,
        ));
        let poisoner = shared.clone();
        let crashed = thread::spawn(move || {
            let _guard = poisoner.link.lock().expect("link lock starts unpoisoned");
            panic!("dying while holding the link lock");
        });
        assert!(crashed.join().is_err(), "the poisoning thread must panic");
        let tensor_bytes = vec![0u8; TENSOR_BYTES];
        let tensor: &[u8; TENSOR_BYTES] =
            tensor_bytes.as_slice().try_into().expect("tensor length");
        let mut handle = shared.infer_handle("front");
        let outcome = handle.infer(tensor);
        assert!(matches!(outcome, Err(EngineError::Io(_))), "{outcome:?}");
        assert_eq!(shared.state(), LinkState::Unavailable);
    }

    #[test]
    fn milliseconds_saturate_at_the_u32_maximum() {
        assert_eq!(
            saturating_ms(Duration::from_millis(u64::from(u32::MAX) + 8)),
            u32::MAX
        );
        assert_eq!(saturating_ms(Duration::from_millis(7)), 7);
        assert_eq!(saturating_ms(Duration::from_micros(999)), 0);
    }
}
