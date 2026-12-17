//! Keeps one worker connection and reconnects it only when the back-off says it is due.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use corvette_detect_proto::{Row, TENSOR_BYTES};

use crate::detect::backoff::{Backoff, Policy};
use crate::detect::candidate_stage::Infer;
use crate::detect::engine::{EngineError, WorkerClient, WorkerHealth};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkState {
    Connected,
    Unavailable,
}

#[derive(Debug)]
pub struct WorkerLink {
    path: PathBuf,
    deadline: Duration,
    backoff: Backoff,
    client: Option<WorkerClient>,
    connected_at: Option<Instant>,
    retry_at: Instant,
    last_worker_us: u32,
}

impl WorkerLink {
    #[must_use]
    pub fn new(path: PathBuf, deadline: Duration, policy: Policy) -> Self {
        Self {
            path,
            deadline,
            backoff: Backoff::new(policy),
            client: None,
            connected_at: None,
            retry_at: Instant::now(),
            last_worker_us: 0,
        }
    }

    #[must_use]
    pub const fn state(&self) -> LinkState {
        if self.client.is_some() {
            LinkState::Connected
        } else {
            LinkState::Unavailable
        }
    }

    /// # Errors
    /// `Io` when gated, connecting or exchanging fails; `Worker` on an error reply.
    pub fn infer(&mut self, tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
        let mut client = self.take_client()?;
        let outcome = client.infer(tensor);
        if outcome.is_ok() {
            self.last_worker_us = client.last_worker_us();
        }
        let reusable = matches!(&outcome, Ok(_) | Err(EngineError::Worker(_)));
        self.put_client(client, reusable);
        outcome
    }

    pub(crate) fn health(&mut self) -> Result<WorkerHealth, EngineError> {
        let mut client = self.take_client()?;
        let outcome = client.health();
        let reusable = matches!(&outcome, Ok(_) | Err(EngineError::Worker(_)));
        self.put_client(client, reusable);
        outcome
    }

    fn take_client(&mut self) -> Result<WorkerClient, EngineError> {
        if let Some(client) = self.client.take() {
            return Ok(client);
        }
        let now = Instant::now();
        if now < self.retry_at {
            return Err(EngineError::Io(format!(
                "worker at {} is unavailable until its retry",
                self.path.display()
            )));
        }
        match WorkerClient::connect(&self.path, self.deadline) {
            Ok(client) => {
                self.connected_at = Some(now);
                Ok(client)
            }
            Err(error) => {
                self.retry_at = now
                    .checked_add(self.backoff.after_run(Duration::ZERO))
                    .unwrap_or(now);
                Err(error)
            }
        }
    }

    fn put_client(&mut self, client: WorkerClient, reusable: bool) {
        if reusable {
            self.client = Some(client);
            return;
        }
        let now = Instant::now();
        let ran_for = self
            .connected_at
            .take()
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        self.retry_at = now
            .checked_add(self.backoff.after_run(ran_for))
            .unwrap_or(now);
    }

    #[must_use]
    pub const fn last_worker_us(&self) -> u32 {
        self.last_worker_us
    }
}

impl Infer for WorkerLink {
    fn infer(&mut self, tensor: &[u8; TENSOR_BYTES]) -> Result<Vec<Row>, EngineError> {
        Self::infer(self, tensor)
    }
}
