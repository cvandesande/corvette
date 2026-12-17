//! The camera on and off state: persistent per-camera threads behind the status entries, one async toggle lock per camera, and the `POST /corvette/api/v1/cameras/<name>/enabled` answers.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tokio::task::spawn_blocking;

use crate::detect::camera_plan::{CameraPlan, PlanError, StreamAddress};
use crate::detect::camera_runner::CameraHealth;
use crate::detect::camera_thread::{
    CameraChannels, CameraThreadSettings, CameraThreads, JoinReport, ProducerPlan, StartError,
    ThreadEnd,
};
use crate::detect::config::{CameraConfig, Config};
use crate::detect::config_routes::{header, remote_user_is_auditable, unauthorized};
use crate::detect::enabled_state::{self, EnabledState};
use crate::detect::frame_ring::FrameRing;
use crate::detect::log_event;
use crate::detect::object_stage::CameraObjects;
use crate::detect::record::json_string;
use crate::detect::service_socket::{CameraEntry, ServiceState, http_response, not_found};
use crate::detect::shared_link::SharedLink;

// The join budget when the reader gave none: the same proposal the service's shutdown uses.
pub const DEFAULT_TOGGLE_JOIN_TIMEOUT: Duration = Duration::from_secs(15);

const LATE_STOP_POLL: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub enum RestartFailure {
    Plan(PlanError),
    Thread(StartError),
}

impl std::fmt::Display for RestartFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plan(error) => write!(f, "{error}"),
            Self::Thread(error) => write!(f, "{error}"),
        }
    }
}

/// The inputs that restart one camera's threads: the plan, paths, stream address and worker link as the process started with, so a restart never picks up a configuration applied mid-run.
pub struct CameraRecipe {
    config: Config,
    camera: CameraConfig,
    ffmpeg: PathBuf,
    address: StreamAddress,
    link: SharedLink,
    settings: CameraThreadSettings,
}

impl std::fmt::Debug for CameraRecipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraRecipe")
            .field("camera", &self.camera.name)
            .finish_non_exhaustive()
    }
}

impl CameraRecipe {
    #[must_use]
    pub const fn new(
        config: Config,
        camera: CameraConfig,
        ffmpeg: PathBuf,
        address: StreamAddress,
        link: SharedLink,
        settings: CameraThreadSettings,
    ) -> Self {
        Self {
            config,
            camera,
            ffmpeg,
            address,
            link,
            settings,
        }
    }

    fn start(&self, channels: &CameraChannels) -> Result<CameraThreads, RestartFailure> {
        let plan = CameraPlan::new(&self.config, &self.camera).map_err(RestartFailure::Plan)?;
        let name = plan.name().to_owned();
        let make_command = plan.command_factory(self.ffmpeg.clone(), &self.address);
        CameraThreads::start(
            &name,
            self.settings,
            channels,
            ProducerPlan {
                spec: plan.spec(),
                clock: plan.clock(),
            },
            make_command,
            &self.link,
            move |ids, infer| plan.pipeline(ids, infer),
        )
        .map_err(RestartFailure::Thread)
    }
}

/// One camera as the routes see it: its channels and recipe, and the lock that serializes this camera's toggles; the entry and threads live in `state` behind a short std lock, taken and released with no await inside.
pub struct CameraSlot {
    pub(super) name: String,
    pub(super) channels: Option<CameraChannels>,
    pub(super) recipe: Option<Arc<CameraRecipe>>,
    pub(super) toggle: tokio::sync::Mutex<()>,
    pub(super) stopping: AtomicBool,
    pub(super) state: Mutex<SlotState>,
}

#[derive(Debug)]
pub struct SlotState {
    pub(super) entry: CameraEntry,
    pub(super) threads: Option<CameraThreads>,
}

impl std::fmt::Debug for CameraSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraSlot")
            .field("name", &self.name)
            .field(
                "entry",
                &self.state.lock().map_or("poisoned", |s| match &s.entry {
                    CameraEntry::Off => "off",
                    CameraEntry::Live(_) => "live",
                }),
            )
            .finish_non_exhaustive()
    }
}

pub fn slot_state(slot: &Arc<CameraSlot>) -> MutexGuard<'_, SlotState> {
    // A panic here could only interrupt these plain slot moves, so the state stays usable and reclaiming it beats failing every later route.
    slot.state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug)]
pub struct CameraStartup {
    pub name: String,
    pub channels: CameraChannels,
    pub recipe: CameraRecipe,
    pub enabled: bool,
}

/// A completed in-process toggle: the camera name and the enabled state the service now holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnabledOutcome {
    pub camera: String,
    pub enabled: bool,
}

/// A refused in-process toggle. `StartFailed` covers a camera without a source and a camera whose threads refused to start, matching the `start_failed` answer the route gives for both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleError {
    UnknownCamera,
    Stopping,
    StartFailed,
    StateWriteFailed,
}

impl std::fmt::Display for ToggleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownCamera => write!(f, "camera is not a configured camera"),
            Self::Stopping => write!(f, "the service is stopping"),
            Self::StartFailed => write!(f, "the camera could not be started"),
            Self::StateWriteFailed => write!(f, "the switch state file could not be written"),
        }
    }
}

/// A cloneable handle to the camera toggle state, held by the ipc listener and by shutdown.
#[derive(Clone)]
pub struct ToggleService {
    cameras: Arc<Mutex<Vec<Arc<CameraSlot>>>>,
    closing: Arc<AtomicBool>,
    stop_timeout: Duration,
    enabled_tx: tokio::sync::broadcast::Sender<EnabledOutcome>,
    enabled_state_path: Option<PathBuf>,
}

impl std::fmt::Debug for ToggleService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToggleService").finish_non_exhaustive()
    }
}

impl ToggleService {
    /// Ends every camera and refuses new toggles: the closing flag lands first, then each camera's toggle lock is held while its threads stop and join, so a toggle in progress is joined rather than missed and no start lands after the stop.
    pub async fn close(&self, budget: Duration) {
        self.closing.store(true, Ordering::SeqCst);
        let slots: Vec<Arc<CameraSlot>> = cameras_locked(&self.cameras).clone();
        let mut held = Vec::with_capacity(slots.len());
        for slot in &slots {
            held.push(slot.toggle.lock().await);
        }
        let start = Instant::now();
        let deadline = start.checked_add(budget).unwrap_or(start);
        let count = slots.len();
        let mut taken = Vec::new();
        for slot in &slots {
            if let Some(threads) = take_threads(slot) {
                threads.stop();
                taken.push((slot.name.clone(), threads));
            }
        }
        for (name, threads) in taken {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match spawn_blocking(move || threads.wait_ends(remaining)).await {
                Ok(report) => report_camera(&name, report),
                Err(error) => log_event("service", "join-task-failed", error),
            }
        }
        drop(held);
        log_event("service", "cameras-stopped", format!("count={count}"));
    }

    /// Refuses new toggles without stopping any camera: a toggle racing the end answers `Stopping`; [`ToggleService::close`] still stops and joins everything.
    pub fn mark_closing(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    /// Toggles one camera on or off in process: the same validation, audit line and persisted state as the HTTP route answers. A camera already in the asked state answers that state without touching its threads. Each completed change goes to [`ToggleService::subscribe_enabled`] listeners.
    ///
    /// # Errors
    /// `UnknownCamera` for a name no slot holds, `Stopping` once the service is closing, `StartFailed` for a camera without a source or whose start refused.
    pub async fn set_enabled(
        &self,
        camera: &str,
        enabled: bool,
        user: &str,
    ) -> Result<EnabledOutcome, ToggleError> {
        let slot = self.slot_for(camera).ok_or(ToggleError::UnknownCamera)?;
        let _toggle = slot.toggle.lock().await;
        if self.closing.load(Ordering::SeqCst) {
            return Err(ToggleError::Stopping);
        }
        if let Some(path) = &self.enabled_state_path {
            // The write lands before the camera moves: a failed write must leave every camera on its previous state.
            let mut states: BTreeMap<String, bool> = self.enabled_snapshot().into_iter().collect();
            states.insert(camera.to_owned(), enabled);
            if let Err(error) = write_enabled_state(path, &states) {
                log_event(
                    "service",
                    "enabled-state-write-failed",
                    format!("camera={camera} {error}"),
                );
                return Err(ToggleError::StateWriteFailed);
            }
        }
        let live = matches!(slot_state(&slot).entry, CameraEntry::Live(_));
        if live == enabled {
            return Ok(EnabledOutcome {
                camera: camera.to_owned(),
                enabled,
            });
        }
        let outcome = if enabled {
            self.toggle_on(&slot, camera, user).await
        } else {
            self.toggle_off(&slot, camera, user).await
        };
        if let Ok(done) = &outcome {
            let _unwatched = self.enabled_tx.send(done.clone());
        }
        outcome
    }

    /// A receiver of every completed toggle; a receiver that falls behind loses events and must resynchronise from [`ToggleService::enabled_snapshot`].
    #[must_use]
    pub fn subscribe_enabled(&self) -> tokio::sync::broadcast::Receiver<EnabledOutcome> {
        self.enabled_tx.subscribe()
    }

    /// The current enabled state of every camera, in configured order.
    #[must_use]
    pub fn enabled_snapshot(&self) -> Vec<(String, bool)> {
        cameras_locked(&self.cameras)
            .iter()
            .map(|slot| {
                let live = matches!(slot_state(slot).entry, CameraEntry::Live(_));
                (slot.name.clone(), live)
            })
            .collect()
    }

    fn slot_for(&self, name: &str) -> Option<Arc<CameraSlot>> {
        cameras_locked(&self.cameras)
            .iter()
            .find(|slot| slot.name == name)
            .cloned()
    }

    /// The ring of recent detector frames of every camera that has channels, keyed by camera name; rings live as long as the process, so a caller takes them once at startup.
    #[must_use]
    pub fn frame_rings(&self) -> HashMap<String, Arc<FrameRing>> {
        cameras_locked(&self.cameras)
            .iter()
            .filter_map(|slot| {
                let channels = slot.channels.as_ref()?;
                Some((slot.name.clone(), channels.frames()))
            })
            .collect()
    }

    async fn toggle_off(
        &self,
        slot: &Arc<CameraSlot>,
        camera: &str,
        user: &str,
    ) -> Result<EnabledOutcome, ToggleError> {
        let budget = self.stop_timeout;
        let timed_out = match take_threads(slot) {
            None => {
                log_event(
                    "service",
                    "toggle-state-broken",
                    format!("camera={camera} is live without threads"),
                );
                false
            }
            Some(threads) => {
                match spawn_blocking(move || {
                    threads.stop();
                    (threads.wait_ends(budget), threads)
                })
                .await
                {
                    Ok((report, threads)) => {
                        let timed_out = report.runner == ThreadEnd::TimedOut
                            || report.producer == ThreadEnd::TimedOut;
                        if timed_out {
                            slot.stopping.store(true, Ordering::SeqCst);
                            let finished = Arc::clone(slot);
                            let channels = slot.channels.clone();
                            let name = camera.to_owned();
                            let closing = Arc::clone(&self.closing);
                            // A runtime drop waits for blocking tasks, so this wait stops when shutdown starts and the camera stays recorded as stopping.
                            tokio::task::spawn_blocking(move || {
                                while !closing.load(Ordering::SeqCst) {
                                    let report = threads.wait_ends(LATE_STOP_POLL);
                                    if report.runner == ThreadEnd::TimedOut
                                        || report.producer == ThreadEnd::TimedOut
                                    {
                                        continue;
                                    }
                                    report_camera(&name, report);
                                    if let Some(channels) = channels {
                                        channels.mark_stopped();
                                    }
                                    finished.stopping.store(false, Ordering::SeqCst);
                                    return;
                                }
                            });
                        }
                        timed_out
                    }
                    Err(error) => {
                        log_event("service", "toggle-stop-task-failed", error);
                        false
                    }
                }
            }
        };
        if !timed_out && let Some(channels) = &slot.channels {
            channels.mark_stopped();
        }
        audit_toggle(user, camera, false);
        Ok(EnabledOutcome {
            camera: camera.to_owned(),
            enabled: false,
        })
    }

    async fn toggle_on(
        &self,
        slot: &Arc<CameraSlot>,
        camera: &str,
        user: &str,
    ) -> Result<EnabledOutcome, ToggleError> {
        if slot.stopping.load(Ordering::SeqCst) {
            return Err(ToggleError::Stopping);
        }
        let Some(recipe) = slot.recipe.clone() else {
            log_event(
                "service",
                "toggle-state-broken",
                format!("camera={camera} has no restart recipe"),
            );
            return Err(ToggleError::StartFailed);
        };
        let Some(channels) = slot.channels.clone() else {
            return Err(ToggleError::StartFailed);
        };
        let start_channels = channels.clone();
        match spawn_blocking(move || recipe.start(&start_channels)).await {
            Err(error) => {
                log_event("service", "toggle-start-task-failed", error);
                Err(ToggleError::StartFailed)
            }
            Ok(Err(failure)) => {
                log_event(
                    "service",
                    "camera-start-failed",
                    format!("camera={camera} {failure}"),
                );
                Err(ToggleError::StartFailed)
            }
            Ok(Ok(threads)) => {
                let mut state = slot_state(slot);
                state.threads = Some(threads);
                state.entry = CameraEntry::Live(channels.handle());
                drop(state);
                audit_toggle(user, camera, true);
                Ok(EnabledOutcome {
                    camera: camera.to_owned(),
                    enabled: true,
                })
            }
        }
    }
}

impl ServiceState {
    /// Replaces the plain camera entries with the full toggle state: one slot per startup, each Off until `start_camera` starts the ones the configuration file enables.
    #[must_use]
    pub fn with_cameras(self, startups: Vec<CameraStartup>) -> Self {
        let slots: Vec<Arc<CameraSlot>> = startups
            .into_iter()
            .map(|startup| {
                Arc::new(CameraSlot {
                    name: startup.name,
                    channels: Some(startup.channels),
                    recipe: Some(Arc::new(startup.recipe)),
                    toggle: tokio::sync::Mutex::new(()),
                    stopping: AtomicBool::new(false),
                    state: Mutex::new(SlotState {
                        entry: CameraEntry::Off,
                        threads: None,
                    }),
                })
            })
            .collect();
        *self.cameras_locked() = slots;
        self
    }

    #[must_use]
    pub fn toggles(&self) -> ToggleService {
        ToggleService {
            cameras: Arc::clone(&self.cameras),
            closing: Arc::clone(&self.closing),
            stop_timeout: self.stop_timeout,
            enabled_tx: self.enabled_tx.clone(),
            enabled_state_path: self.enabled_state_path.clone(),
        }
    }

    #[must_use]
    pub fn camera_object_receivers(
        &self,
    ) -> Vec<(
        String,
        watch::Receiver<CameraObjects>,
        watch::Receiver<CameraHealth>,
        CameraChannels,
    )> {
        self.camera_slots()
            .into_iter()
            .filter_map(|slot| {
                let channels = slot.channels.as_ref()?;
                Some((
                    slot.name.clone(),
                    channels.objects_receiver(),
                    channels.health_receiver(),
                    channels.clone(),
                ))
            })
            .collect()
    }

    pub(crate) fn camera_slots(&self) -> Vec<Arc<CameraSlot>> {
        cameras_locked(&self.cameras).clone()
    }

    /// Starts every camera at its startup value: the state file's entry where it has one, else the camera file's `enabled`. A file that cannot be read or parsed starts nothing and rewrites nothing: every camera stays off until an operator toggles it on, the fail-closed reading of a half-written file.
    /// False when a camera's start refused: every started camera is stopped first, as at any startup failure.
    #[must_use]
    pub fn start_cameras_at_startup(&self, config: &Config, stop_timeout: Duration) -> bool {
        let states = match self
            .enabled_state_path
            .as_deref()
            .map(enabled_state::read_enabled_state)
        {
            Some(EnabledState::Unreadable(reason)) => {
                log_event("service", "enabled-state-fail-closed", reason);
                return true;
            }
            Some(EnabledState::States(states)) => states,
            None | Some(EnabledState::Missing) => BTreeMap::new(),
        };
        for camera in config
            .cameras
            .iter()
            .filter(|camera| states.get(&camera.name).copied().unwrap_or(camera.enabled))
        {
            if let Err(reason) = self.start_camera(&camera.name) {
                log_event("service", "camera-start-failed", reason);
                self.stop_started(stop_timeout);
                return false;
            }
        }
        true
    }

    /// Starts one camera from its recipe on the calling thread; startup only, before any listener can toggle.
    ///
    /// # Errors
    /// The restart failure's text when the plan or a thread refuses.
    pub fn start_camera(&self, name: &str) -> Result<(), String> {
        let slot = self
            .slot_for(name)
            .ok_or_else(|| format!("camera={name} is not a configured camera"))?;
        let (Some(recipe), Some(channels)) = (slot.recipe.clone(), slot.channels.clone()) else {
            return Err(format!("camera={name} has no restart recipe"));
        };
        let threads = recipe
            .start(&channels)
            .map_err(|failure| format!("camera={name} {failure}"))?;
        let mut state = slot_state(&slot);
        state.threads = Some(threads);
        state.entry = CameraEntry::Live(channels.handle());
        drop(state);
        Ok(())
    }

    /// Stops and joins every camera that has threads, joining each with the time left of one shared `budget`; startup failure cleanup, before any listener runs.
    pub fn stop_started(&self, budget: Duration) {
        let start = Instant::now();
        let deadline = start.checked_add(budget).unwrap_or(start);
        let slots = self.camera_slots();
        let count = slots.len();
        let mut taken = Vec::new();
        for slot in &slots {
            if let Some(threads) = take_threads(slot) {
                threads.stop();
                taken.push((slot.name.clone(), threads));
            }
        }
        for (name, threads) in taken {
            let remaining = deadline.saturating_duration_since(Instant::now());
            report_camera(&name, threads.join(remaining));
        }
        log_event("service", "cameras-stopped", format!("count={count}"));
    }

    /// Answers `POST /corvette/api/v1/cameras/<name>/enabled`; `route` has checked the path shape, method, body length and listener already.
    pub(crate) async fn enabled_answer(
        &self,
        target: &str,
        camera: &str,
        head: &[u8],
        body: &[u8],
    ) -> String {
        let Some(enabled) = enabled_request(body) else {
            return bad_enabled_body();
        };
        let Some(user) = header(head, "Remote-User").filter(|user| remote_user_is_auditable(user))
        else {
            return unauthorized(target);
        };
        match self.toggles().set_enabled(camera, enabled, user).await {
            Ok(outcome) => toggle_answer(&outcome.camera, outcome.enabled),
            Err(ToggleError::UnknownCamera) => not_found(),
            Err(ToggleError::Stopping) => reason_answer(503, "stopping"),
            Err(ToggleError::StartFailed) => reason_answer(503, "start_failed"),
            Err(ToggleError::StateWriteFailed) => reason_answer(503, "state_write_failed"),
        }
    }

    pub(crate) fn slot_for(&self, name: &str) -> Option<Arc<CameraSlot>> {
        cameras_locked(&self.cameras)
            .iter()
            .find(|slot| slot.name == name)
            .cloned()
    }

    pub(crate) fn cameras_locked(&self) -> MutexGuard<'_, Vec<Arc<CameraSlot>>> {
        cameras_locked(&self.cameras)
    }
}

fn cameras_locked(
    cameras: &Arc<Mutex<Vec<Arc<CameraSlot>>>>,
) -> MutexGuard<'_, Vec<Arc<CameraSlot>>> {
    // A panic here could only interrupt these plain slot moves, so the table stays usable and reclaiming it beats failing every later route.
    cameras
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn take_threads(slot: &Arc<CameraSlot>) -> Option<CameraThreads> {
    let mut state = slot_state(slot);
    state.entry = CameraEntry::Off;
    state.threads.take()
}

fn report_camera(name: &str, report: JoinReport) {
    let timed_out = report.runner == ThreadEnd::TimedOut || report.producer == ThreadEnd::TimedOut;
    let event = if timed_out {
        "stop-timeout"
    } else if report.runner == ThreadEnd::Panicked || report.producer == ThreadEnd::Panicked {
        "camera-thread-panicked"
    } else {
        return;
    };
    let word = |end: ThreadEnd| match end {
        ThreadEnd::Finished => "finished",
        ThreadEnd::Panicked => "panicked",
        ThreadEnd::TimedOut => "timed_out",
    };
    log_event(
        "service",
        event,
        format!(
            "camera={name} runner={} producer={}",
            word(report.runner),
            word(report.producer)
        ),
    );
}

fn enabled_request(body: &[u8]) -> Option<bool> {
    let value = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object.get("enabled")?.as_bool()
}

fn bad_enabled_body() -> String {
    http_response(400, "Bad Request", "{\"reason\":\"bad_request\"}", None)
}

// Temp file in the same directory, one fsync, one rename: a failed write leaves the previous bytes standing.
fn write_enabled_state(path: &Path, states: &BTreeMap<String, bool>) -> Result<(), std::io::Error> {
    let bytes = serde_json::to_vec(states)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let temp = temp_path(path);
    let landed = write_temp_then_rename(&temp, path, &bytes);
    if landed.is_err() {
        // best effort: the previous bytes already stand whatever this cleanup does
        std::fs::remove_file(&temp).ok();
    }
    landed
}

fn write_temp_then_rename(temp: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temp, path)
}

fn temp_path(path: &Path) -> PathBuf {
    static TEMP_SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    let name = path.file_name().map_or_else(
        || "enabled-state".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    path.with_file_name(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

fn reason_answer(status: u16, reason: &str) -> String {
    let phrase = match status {
        503 => "Service Unavailable",
        _ => "Error",
    };
    http_response(
        status,
        phrase,
        &format!("{{\"reason\":\"{reason}\"}}"),
        None,
    )
}

fn toggle_answer(camera: &str, enabled: bool) -> String {
    http_response(
        200,
        "OK",
        &format!(
            "{{\"camera\":{},\"enabled\":{}}}",
            json_string(camera),
            enabled
        ),
        None,
    )
}

fn audit_toggle(user: &str, camera: &str, enabled: bool) {
    log_event(
        "service",
        "camera-toggled",
        format!("user=\"{user}\" camera={camera} enabled={enabled}"),
    );
}

#[cfg(test)]
mod tests {
    use super::{
        CameraRecipe, CameraSlot, CameraStartup, EnabledOutcome, ServiceState, SlotState,
        ToggleError, ToggleService,
    };
    use crate::detect::DEFAULT_POLICY;
    use crate::detect::camera_plan::stream_address;
    use crate::detect::camera_thread::{CameraChannels, CameraThreadSettings};
    use crate::detect::config::{CameraConfig, Config};
    use crate::detect::service_socket::CameraEntry;
    use crate::detect::shared_link::SharedLink;
    use crate::detect::worker_link::WorkerLink;
    use crate::detect::{DEFAULT_RENDER_NODE, Decode};
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "corvette-enabled-call-{tag}-{}",
            std::process::id()
        ));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn stub_ffmpeg(dir: &Path) -> PathBuf {
        let path = dir.join("stub-ffmpeg");
        fs::write(&path, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn camera_config(name: &str) -> CameraConfig {
        CameraConfig {
            track: vec!["person".to_owned()],
            alert_labels: vec!["person".to_owned(), "car".to_owned()],
            name: name.to_owned(),
            display: name.to_owned(),
            order: 0,
            width: 160,
            height: 120,
            fps: 10,
            decode: Decode::Cpu,
            render_node: DEFAULT_RENDER_NODE.to_owned(),
            enabled: true,
            confirm_threshold: 0.7,
            area: None,
            source: None,
        }
    }

    fn loaded_config(dir: &Path) -> Config {
        let labels = dir.join("labels.txt");
        fs::write(&labels, "0 person\n").unwrap();
        Config {
            worker_socket: dir.join("worker.sock"),
            labels,
            deadline: Duration::from_secs(5),
            access: None,
            media: None,
            mqtt: None,
            web: None,
            log: crate::detect::LogConfig::default(),
            cameras: vec![],
        }
    }

    struct Cameras(Arc<ServiceState>);

    // Covers a failed assertion: every started camera is stopped and joined on the way out.
    impl Drop for Cameras {
        fn drop(&mut self) {
            self.0.stop_started(Duration::from_secs(5));
        }
    }

    fn scenario(tag: &str, live: bool) -> (PathBuf, Cameras, Arc<ServiceState>) {
        scenario_in(tag, live, None)
    }

    fn scenario_in(
        tag: &str,
        live: bool,
        state_path: Option<&Path>,
    ) -> (PathBuf, Cameras, Arc<ServiceState>) {
        let dir = temp_dir(tag);
        let ffmpeg = stub_ffmpeg(&dir);
        let startup = CameraStartup {
            name: "front".to_owned(),
            channels: CameraChannels::new(),
            recipe: CameraRecipe::new(
                loaded_config(&dir),
                camera_config("front"),
                ffmpeg,
                stream_address(&camera_config("front"), "restream.invalid", &|_| None).unwrap(),
                SharedLink::new(WorkerLink::new(
                    dir.join("worker.sock"),
                    Duration::from_secs(5),
                    DEFAULT_POLICY,
                )),
                CameraThreadSettings {
                    frame_timeout: Duration::from_millis(500),
                    backoff: DEFAULT_POLICY,
                },
            ),
            enabled: true,
        };
        let state = ServiceState::new(Vec::new())
            .with_cameras(vec![startup])
            .with_stop_timeout(Duration::from_secs(5));
        let state = match state_path {
            Some(path) => state.with_enabled_state_path(path.to_path_buf()),
            None => state,
        };
        let state = Arc::new(state);
        state.cameras_locked().push(Arc::new(CameraSlot {
            name: "plain".to_owned(),
            channels: None,
            recipe: None,
            toggle: tokio::sync::Mutex::new(()),
            stopping: AtomicBool::new(false),
            state: std::sync::Mutex::new(SlotState {
                entry: CameraEntry::Off,
                threads: None,
            }),
        }));
        let guard = Cameras(Arc::clone(&state));
        if live {
            state.start_camera("front").expect("the stub camera starts");
        }
        (dir, guard, state)
    }

    fn audit_lines(captured: &[corvette_log::Triple], user: &str) -> Vec<String> {
        let marker = format!("user=\"{user}\"");
        captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Info
                    && *component == corvette_log::Component::Detect
                    && sentence.starts_with("service: camera-toggled")
                    && sentence.contains(&marker)
            })
            .map(|(_, _, sentence)| sentence.clone())
            .collect()
    }

    #[derive(Clone, Copy, Debug)]
    enum Want {
        Ok(bool),
        Unknown,
        StartFailed,
    }

    struct Row {
        name: &'static str,
        camera: &'static str,
        enabled: bool,
        live: bool,
        want: Want,
        status: u16,
        body: &'static str,
        audits: bool,
    }

    const ROWS: [Row; 5] = [
        Row {
            name: "on",
            camera: "front",
            enabled: true,
            live: false,
            want: Want::Ok(true),
            status: 200,
            body: r#"{"camera":"front","enabled":true}"#,
            audits: true,
        },
        Row {
            name: "off",
            camera: "front",
            enabled: false,
            live: true,
            want: Want::Ok(false),
            status: 200,
            body: r#"{"camera":"front","enabled":false}"#,
            audits: true,
        },
        Row {
            name: "unknown",
            camera: "garage",
            enabled: false,
            live: false,
            want: Want::Unknown,
            status: 404,
            body: r#"{"reason":"not_found"}"#,
            audits: false,
        },
        Row {
            name: "nosource-on",
            camera: "plain",
            enabled: true,
            live: false,
            want: Want::StartFailed,
            status: 503,
            body: r#"{"reason":"start_failed"}"#,
            audits: false,
        },
        Row {
            name: "nosource-off",
            camera: "plain",
            enabled: false,
            live: false,
            want: Want::Ok(false),
            status: 200,
            body: r#"{"camera":"plain","enabled":false}"#,
            audits: false,
        },
    ];

    #[tokio::test]
    async fn the_toggle_call_and_the_http_route_share_outcomes_validation_and_audit_user() {
        for row in ROWS {
            let call_user = format!("call-user-{}", row.name);
            let route_user = format!("route-user-{}", row.name);
            let body = format!("{{\"enabled\":{}}}", row.enabled);
            let target = format!("/corvette/api/v1/cameras/{}/enabled", row.camera);
            let head =
                format!("POST {target} HTTP/1.1\r\nRemote-User: {route_user}\r\n").into_bytes();

            let (_dir_call, _guard_call, state_call) =
                scenario(&format!("{}-call", row.name), row.live);
            let toggles: ToggleService = state_call.toggles();
            let (call, call_captured) = crate::startup::captured_while(toggles.set_enabled(
                row.camera,
                row.enabled,
                &call_user,
            ))
            .await;
            match (row.want, call) {
                (Want::Ok(wanted), Ok(EnabledOutcome { camera, enabled })) => {
                    assert_eq!(
                        (camera.as_str(), enabled),
                        (row.camera, wanted),
                        "row {}",
                        row.name
                    );
                }
                (Want::Unknown, Err(ToggleError::UnknownCamera))
                | (Want::StartFailed, Err(ToggleError::StartFailed)) => {}
                (want, got) => panic!("row {}: wanted {want:?}, got {got:?}", row.name),
            }

            let (_dir_route, _guard_route, state_route) =
                scenario(&format!("{}-route", row.name), row.live);
            let (answer, route_captured) = crate::startup::captured_while(
                state_route.enabled_answer(&target, row.camera, &head, body.as_bytes()),
            )
            .await;
            let (head_part, answer_body) =
                answer.split_once("\r\n\r\n").expect("a head and a body");
            assert!(
                head_part.starts_with(&format!("HTTP/1.1 {}", row.status)),
                "row {}: {head_part}",
                row.name
            );
            assert_eq!(answer_body, row.body, "row {}", row.name);

            let call_lines = audit_lines(&call_captured, &call_user);
            let route_lines = audit_lines(&route_captured, &route_user);
            if row.audits {
                assert!(
                    !call_captured.is_empty() && !route_captured.is_empty(),
                    "capture caught nothing; the counts below would be vacuous"
                );
                for (user, lines) in [(&call_user, &call_lines), (&route_user, &route_lines)] {
                    assert_eq!(
                        lines.len(),
                        1,
                        "row {name} user {user}: {lines:?}",
                        name = row.name
                    );
                    let expected = format!(
                        "user=\"{user}\" camera={} enabled={}",
                        row.camera, row.enabled
                    );
                    assert!(
                        lines[0].contains(&expected),
                        "row {}: {}",
                        row.name,
                        lines[0]
                    );
                }
            } else {
                assert!(
                    call_lines.is_empty() && route_lines.is_empty(),
                    "row {}",
                    row.name
                );
            }
        }
    }

    #[tokio::test]
    async fn mark_closing_answers_stopping_for_toggles_and_keeps_the_camera_running() {
        let (_dir, _guard, state) = scenario("mark-closing", true);
        let toggles = state.toggles();
        toggles.mark_closing();
        let outcome = toggles.set_enabled("front", false, "closing-user").await;
        assert!(
            matches!(outcome, Err(ToggleError::Stopping)),
            "got {outcome:?}"
        );
        assert!(
            toggles
                .enabled_snapshot()
                .contains(&("front".to_owned(), true)),
            "the flag refuses new toggles and changes no camera state"
        );
    }

    fn refused_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "corvette-enabled-call-{tag}-data-{}",
            std::process::id()
        ));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_refused_state_write_holds_the_camera_and_the_broadcast() {
        let data = refused_data_dir("write-refused");
        fs::set_permissions(&data, fs::Permissions::from_mode(0o555)).unwrap();
        let (_dir, _guard, state) = scenario_in(
            "write-refused",
            true,
            Some(data.join("enabled-state.json").as_path()),
        );
        let toggles = state.toggles();
        let mut received = toggles.subscribe_enabled();
        let (outcome, captured) =
            crate::startup::captured_while(toggles.set_enabled("front", false, "refused-user"))
                .await;
        assert!(
            matches!(outcome, Err(ToggleError::StateWriteFailed)),
            "got {outcome:?}"
        );
        assert!(
            toggles
                .enabled_snapshot()
                .contains(&("front".to_owned(), true)),
            "the camera keeps its previous state"
        );
        assert!(
            received.try_recv().is_err(),
            "a refused toggle broadcasts nothing"
        );
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the count below would be vacuous"
        );
        let lines: Vec<String> = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Error
                    && *component == corvette_log::Component::Detect
                    && sentence.starts_with("service: enabled-state-write-failed camera=front")
            })
            .map(|(_, _, sentence)| sentence.clone())
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn a_repeated_toggle_still_records_every_camera_state() {
        let data = refused_data_dir("repeat");
        let state_file = data.join("enabled-state.json");
        let (_dir, _guard, state) = scenario_in("repeat", true, Some(state_file.as_path()));
        let toggles = state.toggles();
        let outcome = toggles.set_enabled("front", true, "same-user").await;
        assert!(
            matches!(outcome, Ok(EnabledOutcome { ref camera, enabled: true }) if camera == "front")
        );
        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&state_file).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({"front": true, "plain": false}));
    }
}
