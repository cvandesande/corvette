use crate::detect_service::{
    EnabledOutcome, EventFeed, EventStream, FrameRing, ToggleError, ToggleService,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A cloneable handle to a running detection service: the toggle call turns one camera's detection on or off and audits `user`, a camera already in the asked state answers that state; the snapshot gives per-camera enabled states in configured order; track-line subscriptions admit while the feed's queue bound allows. `run_until_with_ready` sends it once the sockets are bound, and once the service has ended `set_enabled` returns `Stopping`, open subscriptions close, new ones return `None`, and `enabled_snapshot` keeps reporting the last snapshot.
#[derive(Clone)]
pub struct DetectionHandle {
    pub(crate) toggles: ToggleService,
    pub(crate) feed: Arc<EventFeed>,
    pub(crate) stopped: Arc<AtomicBool>,
}

impl std::fmt::Debug for DetectionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetectionHandle").finish_non_exhaustive()
    }
}

impl DetectionHandle {
    /// # Errors
    /// `UnknownCamera` for a name the service does not hold, `StartFailed` for a camera without a source or whose start refused, `Stopping` once the service is closing or has ended.
    pub async fn set_enabled(
        &self,
        camera: &str,
        enabled: bool,
        user: &str,
    ) -> Result<EnabledOutcome, ToggleError> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ToggleError::Stopping);
        }
        self.toggles.set_enabled(camera, enabled, user).await
    }

    #[must_use]
    pub fn enabled_snapshot(&self) -> Vec<(String, bool)> {
        self.toggles.enabled_snapshot()
    }

    #[must_use]
    pub fn frame_rings(&self) -> HashMap<String, Arc<FrameRing>> {
        self.toggles.frame_rings()
    }

    #[must_use]
    pub fn subscribe_enabled(&self) -> tokio::sync::broadcast::Receiver<EnabledOutcome> {
        self.toggles.subscribe_enabled()
    }

    #[must_use]
    pub fn subscribe_tracks(&self) -> Option<EventStream> {
        if self.stopped.load(Ordering::SeqCst) {
            return None;
        }
        self.feed.admit_stream()
    }

    pub fn release_tracks(&self, stream: &EventStream) {
        self.feed.release_stream(stream);
    }
}
