//! The task that faces `Home Assistant` over the reconnecting client.
//!
//! Availability, discovery, state, commands and stats through one [`CameraControl`].

use corvette_log::Component;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, Interval, interval, sleep_until, timeout};

use crate::api_server::window_still::WindowStills;
use crate::mqtt::client::{self, Client, ClientEvent, InboundMessage};
use crate::mqtt::discovery::{self, Config};
use crate::mqtt::packet::{LastWill, QoS, Subscription};

/// At most one birth republish may run per this window.
const BIRTH_COOLDOWN: Duration = Duration::from_secs(30);
const BIRTH_MAX_SPREAD_MS: u64 = 5000;
const STOP_DEADLINE: Duration = Duration::from_secs(2);
const CONTROL_QUEUE: usize = 64;
const CONTROL_USER: &str = "mqtt";
const ONLINE: &[u8] = b"online";
const OFFLINE: &[u8] = b"offline";
const ON: &[u8] = b"ON";
const OFF: &[u8] = b"OFF";
const JPEG_START: [u8; 2] = [0xFF, 0xD8]; // JPEG start-of-image marker

/// Picture height of the periodic still: the dashboard tile size, above the still route's default.
const STILL_HEIGHT: u32 = 540;

pub const MQTT_PACKET_CEILING: usize = 1024 * 1024; // the client's default max packet length

/// The encoded wire length of the retained `QoS` 0 snapshot packet for
/// `<prefix>/<camera>/snapshot`: header, remaining length, topic length, topic and payload.
#[must_use]
pub const fn snapshot_packet_len(prefix: &str, camera: &str, payload_len: usize) -> usize {
    let remaining = 2usize
        .saturating_add(prefix.len())
        .saturating_add(camera.len())
        .saturating_add(10)
        .saturating_add(payload_len);
    let varint = match remaining {
        0..=127 => 1,
        128..=16_383 => 2,
        16_384..=2_097_151 => 3,
        _ => 4,
    };
    remaining.saturating_add(1).saturating_add(varint)
}

/// Whether the whole snapshot packet fits the smaller of the key and the packet ceiling.
#[must_use]
pub fn snapshot_fits(
    prefix: &str,
    camera: &str,
    payload_len: usize,
    max_snapshot_bytes: usize,
) -> bool {
    snapshot_packet_len(prefix, camera, payload_len) <= max_snapshot_bytes.min(MQTT_PACKET_CEILING)
}

pub fn log_still_line(line: &str) {
    corvette_log::warn(Component::Mqtt, line);
}

/// Quoted token of an unrecognised payload, at most 16 characters; raw bytes never reach a line.
fn payload_token(payload: &[u8]) -> String {
    let text = String::from_utf8_lossy(payload);
    let token: String = text.chars().take(16).collect();
    format!("\"{token}\"")
}

#[derive(Debug)]
struct StillCycle {
    camera: String,
    next_due: Instant,
    in_flight: bool,
    failures: u32,
}

#[derive(Debug, Default)]
struct StillLoop {
    armed: bool,
    cycles: Vec<StillCycle>,
}

/// One camera row; `enabled` is the state the toggle starts from.
#[derive(Debug, Clone)]
pub struct CameraInfo {
    pub name: String,
    pub display_name: String,
    pub enabled: bool,
    pub alert_labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlError {
    pub reason: String,
}

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)
    }
}

impl std::error::Error for ControlError {}

/// Applies the runtime camera toggle; may take seconds, so it runs on the blocking pool.
pub trait CameraControl: Send + Sync {
    /// Audits the change under `user`; `Ok(true)` means accepted.
    /// [`StateUpdate::Enabled`] confirms the state topic, not this return.
    ///
    /// # Errors
    /// Any failure to reach or apply the change.
    fn set_enabled(&self, camera: &str, enabled: bool, user: &str) -> Result<bool, ControlError>;
}

/// A runtime state change the caller observed and wants republished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateUpdate {
    Enabled { camera: String, enabled: bool },
    Occupancy { camera: String, occupied: bool },
    Event { camera: String, payload: Vec<u8> },
    Snapshot { camera: String, jpeg: Vec<u8> },
}

/// The task owns `client_id`, `last_will` and `subscriptions`; the rest of `broker` passes through.
#[derive(Debug, Clone)]
pub struct ServiceSettings {
    pub prefix: String,
    pub discovery_prefix: String,
    pub client_id: String,
    pub commands: bool,
    pub stats_interval: Duration,
    /// Bound on the whole snapshot packet published, capped at [`MQTT_PACKET_CEILING`].
    pub max_snapshot_bytes: usize,
    pub event_qos: u8,
    /// Seconds between per-camera still publishes; zero switches the still loop off.
    pub still_interval: Duration,
    /// The still route's shared capture; the still loop stays off while this is absent.
    pub stills: Option<Arc<WindowStills>>,
    pub broker: client::Settings,
    pub cameras: Vec<CameraInfo>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServiceCounters {
    pub ignored_retained: u64,
    pub ignored_payload: u64,
    pub unknown_updates: u64,
    pub failed_controls: u64,
    pub dropped_commands: u64,
    pub skipped_snapshots: u64,
    pub invalid_snapshots: u64,
    pub dropped_events: u64,
}

#[derive(Debug, Default)]
struct Counters {
    published: AtomicU64,
    ignored_retained: AtomicU64,
    ignored_payload: AtomicU64,
    unknown_updates: AtomicU64,
    failed_controls: AtomicU64,
    dropped_commands: AtomicU64,
    skipped_snapshots: AtomicU64,
    invalid_snapshots: AtomicU64,
    dropped_events: AtomicU64,
}

impl Counters {
    fn published(&self) {
        self.published.fetch_add(1, Ordering::Relaxed);
    }

    fn ignored_retained(&self) {
        self.ignored_retained.fetch_add(1, Ordering::Relaxed);
    }

    fn ignored_payload(&self) {
        self.ignored_payload.fetch_add(1, Ordering::Relaxed);
    }

    fn unknown_updates(&self) {
        self.unknown_updates.fetch_add(1, Ordering::Relaxed);
    }

    fn failed_controls(&self) {
        self.failed_controls.fetch_add(1, Ordering::Relaxed);
    }

    fn dropped_commands(&self) {
        self.dropped_commands.fetch_add(1, Ordering::Relaxed);
    }

    fn skipped_snapshots(&self) {
        self.skipped_snapshots.fetch_add(1, Ordering::Relaxed);
    }

    fn invalid_snapshots(&self) {
        self.invalid_snapshots.fetch_add(1, Ordering::Relaxed);
    }

    fn dropped_events(&self) {
        self.dropped_events.fetch_add(1, Ordering::Relaxed);
    }

    fn snapshot(&self) -> ServiceCounters {
        ServiceCounters {
            ignored_retained: self.ignored_retained.load(Ordering::Relaxed),
            ignored_payload: self.ignored_payload.load(Ordering::Relaxed),
            unknown_updates: self.unknown_updates.load(Ordering::Relaxed),
            failed_controls: self.failed_controls.load(Ordering::Relaxed),
            dropped_commands: self.dropped_commands.load(Ordering::Relaxed),
            skipped_snapshots: self.skipped_snapshots.load(Ordering::Relaxed),
            invalid_snapshots: self.invalid_snapshots.load(Ordering::Relaxed),
            dropped_events: self.dropped_events.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
struct CameraState {
    enabled: bool,
    occupied: bool,
}

struct Birth {
    pending: bool,
    armed: bool,
    due: Instant,
    last_run: Option<Instant>,
}

#[derive(Debug)]
pub struct ServiceHandle {
    availability_topic: String,
    client: client::Handle,
    counters: Arc<Counters>,
    task: JoinHandle<()>,
    control_task: JoinHandle<()>,
    still_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

fn abort_stills(still_tasks: &Mutex<Vec<JoinHandle<()>>>) {
    let mut tasks = still_tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for task in tasks.drain(..) {
        task.abort();
    }
}

fn still_cycles(settings: &ServiceSettings) -> StillLoop {
    let on = settings.still_interval > Duration::ZERO && settings.stills.is_some();
    let cycles = on
        .then(|| {
            settings.cameras.iter().map(|camera| StillCycle {
                camera: camera.name.clone(),
                next_due: Instant::now(),
                in_flight: false,
                failures: 0,
            })
        })
        .into_iter()
        .flatten()
        .collect();
    StillLoop {
        armed: false,
        cycles,
    }
}

impl ServiceHandle {
    #[must_use]
    pub fn counters(&self) -> ServiceCounters {
        self.counters.snapshot()
    }

    /// Publishes `offline` availability and ends the task; returns within 2 s.
    pub async fn stop(self) {
        let _in_time = timeout(STOP_DEADLINE, self.finish()).await;
    }

    async fn finish(self) {
        publish(
            &self.client,
            &self.counters,
            &self.availability_topic,
            OFFLINE,
            QoS::AtLeastOnce,
            true,
        );
        self.client.stop().await;
        self.task.abort();
        self.control_task.abort();
        abort_stills(&self.still_tasks);
    }
}

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        self.task.abort();
        self.control_task.abort();
        abort_stills(&self.still_tasks);
    }
}

#[derive(Debug)]
pub struct Service;

impl Service {
    /// Publishes on every connect, applies `updates`, and with `commands`
    /// on routes the exact per-camera set topics to `control`.
    /// With `stills` set it also captures and publishes one still per camera per interval, as tasks the handle aborts.
    #[must_use]
    pub fn start(
        settings: ServiceSettings,
        control: Arc<dyn CameraControl>,
        updates: mpsc::Receiver<StateUpdate>,
    ) -> ServiceHandle {
        Self::start_with_seed(settings, control, updates, system_seed, log_still_line)
    }

    fn start_with_seed(
        settings: ServiceSettings,
        control: Arc<dyn CameraControl>,
        updates: mpsc::Receiver<StateUpdate>,
        seed: fn() -> u64,
        still_log: fn(&str),
    ) -> ServiceHandle {
        let prefix = settings.prefix.clone();
        let availability_topic = format!("{prefix}/available");
        let status_topic = format!("{}/status", settings.discovery_prefix);
        let mut set_topics = HashMap::new();
        for camera in &settings.cameras {
            let topic = format!("{}/{}/enabled/set", settings.prefix, camera.name);
            set_topics.insert(topic, camera.name.clone());
        }
        let mut broker = settings.broker.clone();
        broker.client_id.clone_from(&settings.client_id);
        broker.last_will = Some(LastWill {
            topic: availability_topic.clone(),
            payload: OFFLINE.to_vec(),
            qos: QoS::AtLeastOnce,
            retain: true,
        });
        let mut subscriptions = vec![Subscription {
            topic: status_topic.clone(),
            qos: QoS::AtMostOnce,
        }];
        if settings.commands {
            subscriptions.extend(set_topics.keys().cloned().map(|topic| Subscription {
                topic,
                qos: QoS::AtLeastOnce,
            }));
        }
        broker.subscriptions = subscriptions;
        let client = Client::connect(broker);
        let client_handle = client.handle.clone();
        let states = settings
            .cameras
            .iter()
            .map(|camera| {
                (
                    camera.name.clone(),
                    CameraState {
                        enabled: camera.enabled,
                        occupied: false,
                    },
                )
            })
            .collect();
        let counters = Arc::new(Counters::default());
        let (control_done_tx, control_done_rx) = mpsc::unbounded_channel();
        let (control_tx, control_rx) = mpsc::channel(CONTROL_QUEUE);
        let control_task = tokio::spawn(control_worker(control, control_done_tx, control_rx));
        let still_loop = still_cycles(&settings);
        let (still_report_tx, still_report_rx) = mpsc::unbounded_channel();
        let still_tasks = Arc::new(Mutex::new(Vec::new()));
        let context = Context {
            settings,
            control_queue: control_tx,
            client: client.handle.clone(),
            counters: Arc::clone(&counters),
            states,
            snapshots: HashMap::new(),
            set_topics,
            status_topic,
            availability_topic: availability_topic.clone(),
            stats_topic: format!("{prefix}/stats"),
            birth: Birth {
                pending: false,
                armed: false,
                due: Instant::now(),
                last_run: None,
            },
            seed,
            still_report_tx,
            still_tasks: Arc::clone(&still_tasks),
            still_log,
        };
        let task = tokio::spawn(run(
            context,
            client,
            control_done_rx,
            updates,
            still_loop,
            still_report_rx,
        ));
        ServiceHandle {
            availability_topic,
            client: client_handle,
            counters,
            task,
            control_task,
            still_tasks,
        }
    }
}

struct Context {
    settings: ServiceSettings,
    control_queue: mpsc::Sender<(String, bool)>,
    client: client::Handle,
    counters: Arc<Counters>,
    states: HashMap<String, CameraState>,
    snapshots: HashMap<String, Vec<u8>>,
    set_topics: HashMap<String, String>,
    status_topic: String,
    availability_topic: String,
    stats_topic: String,
    birth: Birth,
    seed: fn() -> u64,
    still_report_tx: mpsc::UnboundedSender<(String, Result<Vec<u8>, String>)>,
    still_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    still_log: fn(&str),
}

impl Context {
    fn publish(&self, topic: &str, payload: &[u8], qos: QoS, retain: bool) {
        publish(&self.client, &self.counters, topic, payload, qos, retain);
    }

    fn publish_all(&self) {
        self.publish(&self.availability_topic, ONLINE, QoS::AtLeastOnce, true);
        let configs: Vec<Config> = discovery::configs(
            &self.settings.prefix,
            &self.settings.discovery_prefix,
            &self.settings.client_id,
            self.settings.commands,
            &self.settings.cameras,
            self.stills_active(),
        );
        for config in configs {
            self.publish(&config.topic, &config.payload, QoS::AtLeastOnce, true);
        }
        for camera in &self.settings.cameras {
            let previous_camera_config = format!(
                "{}/camera/{}/still/config",
                self.settings.discovery_prefix, camera.name
            );
            self.publish(&previous_camera_config, &[], QoS::AtLeastOnce, true);
            self.publish_enabled(&camera.name);
            let occupied = self
                .states
                .get(&camera.name)
                .is_some_and(|state| state.occupied);
            let topic = format!("{}/{}/occupancy", self.settings.prefix, camera.name);
            let payload = if occupied { ON } else { OFF };
            self.publish(&topic, payload, QoS::AtLeastOnce, true);
        }
        // A broker restart without persistence loses the retained pictures.
        for camera in &self.settings.cameras {
            let topic = self.snapshot_topic(&camera.name);
            if let Some(jpeg) = self.snapshots.get(&camera.name) {
                self.publish(&topic, jpeg, QoS::AtMostOnce, true);
            } else if !camera.enabled {
                // A starts-disabled camera owns no picture; the empty payload clears a stale one.
                self.publish(&topic, &[], QoS::AtMostOnce, true);
                let still = self.still_topic(&camera.name);
                self.publish(&still, &[], QoS::AtMostOnce, true);
            }
        }
    }

    fn publish_enabled(&self, camera: &str) {
        let enabled = self.states.get(camera).is_some_and(|state| state.enabled);
        let topic = format!("{}/{}/enabled/state", self.settings.prefix, camera);
        let payload = if enabled { ON } else { OFF };
        self.publish(&topic, payload, QoS::AtLeastOnce, true);
    }

    fn publish_occupancy(&self, camera: &str) {
        let occupied = self.states.get(camera).is_some_and(|state| state.occupied);
        let topic = format!("{}/{}/occupancy", self.settings.prefix, camera);
        let payload = if occupied { ON } else { OFF };
        self.publish(&topic, payload, QoS::AtLeastOnce, true);
    }

    fn event_topic(&self, camera: &str) -> String {
        format!("{}/{}/event", self.settings.prefix, camera)
    }

    fn snapshot_topic(&self, camera: &str) -> String {
        format!("{}/{}/snapshot", self.settings.prefix, camera)
    }

    fn publish_snapshot(&self, camera: &str, jpeg: &[u8]) {
        let topic = self.snapshot_topic(camera);
        self.publish(&topic, jpeg, QoS::AtMostOnce, true);
    }

    fn publish_event(&self, camera: &str, payload: &[u8]) {
        self.counters.published();
        let topic = self.event_topic(camera);
        let qos = if self.settings.event_qos == 1 {
            QoS::AtLeastOnce
        } else {
            QoS::AtMostOnce
        };
        let queued = self.client.publish(&topic, payload.to_vec(), qos, false);
        if queued == client::PublishResult::Dropped {
            self.counters.dropped_events();
        }
    }

    fn publish_stats(&self) {
        let payload = format!(
            "{{\"published\":{},\"dropped\":{},\"skipped_snapshots\":{},\
             \"invalid_snapshots\":{},\"dropped_events\":{}}}",
            self.counters.published.load(Ordering::Relaxed),
            self.client.dropped(),
            self.counters.skipped_snapshots.load(Ordering::Relaxed),
            self.counters.invalid_snapshots.load(Ordering::Relaxed),
            self.counters.dropped_events.load(Ordering::Relaxed),
        );
        self.publish(&self.stats_topic, payload.as_bytes(), QoS::AtMostOnce, true);
    }

    fn stills_active(&self) -> bool {
        self.settings.still_interval > Duration::ZERO && self.settings.stills.is_some()
    }

    fn still_topic(&self, camera: &str) -> String {
        format!("{}/{}/still", self.settings.prefix, camera)
    }

    fn arm_stills(&self, loop_state: &mut StillLoop) {
        if loop_state.armed || loop_state.cycles.is_empty() {
            return;
        }
        loop_state.armed = true;
        let now = Instant::now();
        let count = u32::try_from(loop_state.cycles.len()).unwrap_or(1).max(1);
        for (index, cycle) in loop_state.cycles.iter_mut().enumerate() {
            let place = u32::try_from(index).unwrap_or(0);
            let stagger_nanos = self
                .settings
                .still_interval
                .as_nanos()
                .saturating_mul(u128::from(place))
                .div_euclid(u128::from(count));
            let step = Duration::from_nanos(u64::try_from(stagger_nanos).unwrap_or(u64::MAX));
            cycle.next_due = now.checked_add(step).unwrap_or_else(Instant::now);
        }
    }

    /// Each due time rolls to the next slot: lost cycles are skipped, never queued.
    fn on_still_due(&self, loop_state: &mut StillLoop) {
        let now = Instant::now();
        let Some(stills) = &self.settings.stills else {
            return;
        };
        let interval = self.settings.still_interval;
        let interval_secs = interval.as_secs().max(1);
        for cycle in &mut loop_state.cycles {
            if cycle.next_due > now {
                continue;
            }
            let elapsed = now.saturating_duration_since(cycle.next_due);
            let slots = u32::try_from(
                elapsed
                    .as_secs()
                    .div_euclid(interval_secs)
                    .saturating_add(1),
            )
            .unwrap_or(u32::MAX);
            let advance = Duration::from_nanos(
                u64::try_from(interval.as_nanos().saturating_mul(u128::from(slots)))
                    .unwrap_or(u64::MAX),
            );
            cycle.next_due = cycle
                .next_due
                .checked_add(advance)
                .unwrap_or_else(Instant::now);
            if cycle.in_flight
                || !self
                    .states
                    .get(&cycle.camera)
                    .is_some_and(|state| state.enabled)
            {
                continue;
            }
            cycle.in_flight = true;
            let camera = cycle.camera.clone();
            let stills = Arc::clone(stills);
            let report = self.still_report_tx.clone();
            let task = tokio::spawn(async move {
                let outcome = stills.picture(&camera, STILL_HEIGHT).await;
                let _noted = report.send((camera, outcome));
            });
            self.still_tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(task);
        }
    }

    fn on_still_report(
        &self,
        loop_state: &mut StillLoop,
        report: Option<(String, Result<Vec<u8>, String>)>,
    ) {
        self.still_tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|task| !task.is_finished());
        let Some((camera, outcome)) = report else {
            return;
        };
        let Some(cycle) = loop_state
            .cycles
            .iter_mut()
            .find(|cycle| cycle.camera == camera)
        else {
            return;
        };
        cycle.in_flight = false;
        match outcome {
            Ok(jpeg) => {
                if cycle.failures > 0 {
                    (self.still_log)(&format!(
                        "the still capture for camera {camera} recovered after {} failures",
                        cycle.failures
                    ));
                    cycle.failures = 0;
                }
                let camera_enabled = self.states.get(&camera).is_some_and(|state| state.enabled);
                if camera_enabled {
                    let topic = self.still_topic(&camera);
                    self.publish(&topic, &jpeg, QoS::AtMostOnce, true);
                }
            }
            Err(detail) => {
                cycle.failures = cycle.failures.saturating_add(1);
                if cycle.failures == 1 {
                    (self.still_log)(&format!(
                        "the still capture for camera {camera} is failing: {detail}"
                    ));
                }
            }
        }
    }

    fn on_message(&mut self, message: &InboundMessage) {
        if message.topic == self.status_topic {
            self.on_status(message);
            return;
        }
        let Some(camera) = self.set_topics.get(&message.topic).cloned() else {
            corvette_log::warn(
                Component::Mqtt,
                format!(
                    "switch command refused: unknown camera for topic {}",
                    message.topic
                ),
            );
            return;
        };
        self.on_command(&camera, message);
    }

    fn on_status(&mut self, message: &InboundMessage) {
        if message.payload.as_slice() != ONLINE || self.birth.pending {
            return;
        }
        self.birth.pending = true;
        let spread = (self.seed)() % (BIRTH_MAX_SPREAD_MS + 1);
        self.birth.due = Instant::now()
            .checked_add(Duration::from_millis(spread))
            .unwrap_or_else(Instant::now);
        self.birth.armed = true;
    }

    fn on_birth_due(&mut self) {
        self.birth.armed = false;
        if !self.birth.pending {
            return;
        }
        let cooldown_over = self.birth.last_run.is_none_or(|ran| {
            ran.checked_add(BIRTH_COOLDOWN)
                .is_none_or(|due| due <= Instant::now())
        });
        if cooldown_over {
            self.birth.pending = false;
            self.birth.last_run = Some(Instant::now());
            self.publish_all();
            return;
        }
        let Some(ran) = self.birth.last_run else {
            return;
        };
        self.birth.due = ran.checked_add(BIRTH_COOLDOWN).unwrap_or_else(Instant::now);
        self.birth.armed = true;
    }

    fn on_update(&mut self, update: StateUpdate) {
        match update {
            StateUpdate::Enabled { camera, enabled } => {
                let Some(state) = self.states.get_mut(&camera) else {
                    self.counters.unknown_updates();
                    return;
                };
                state.enabled = enabled;
                self.publish_enabled(&camera);
                if !enabled {
                    self.snapshots.remove(&camera);
                    let topic = self.snapshot_topic(&camera);
                    self.publish(&topic, &[], QoS::AtMostOnce, true);
                    let still = self.still_topic(&camera);
                    self.publish(&still, &[], QoS::AtMostOnce, true);
                }
            }
            StateUpdate::Occupancy { camera, occupied } => {
                let Some(state) = self.states.get_mut(&camera) else {
                    self.counters.unknown_updates();
                    return;
                };
                state.occupied = occupied;
                self.publish_occupancy(&camera);
            }
            StateUpdate::Event { camera, payload } => {
                if !self.states.contains_key(&camera) {
                    self.counters.unknown_updates();
                    return;
                }
                self.publish_event(&camera, &payload);
            }
            StateUpdate::Snapshot { camera, jpeg } => {
                if !self.states.contains_key(&camera) {
                    self.counters.unknown_updates();
                    return;
                }
                let max_bytes = self.settings.max_snapshot_bytes;
                if !snapshot_fits(&self.settings.prefix, &camera, jpeg.len(), max_bytes) {
                    self.counters.skipped_snapshots();
                    return;
                }
                if !jpeg.starts_with(&JPEG_START) {
                    self.counters.invalid_snapshots();
                    return;
                }
                self.publish_snapshot(&camera, &jpeg);
                self.snapshots.insert(camera, jpeg);
            }
        }
    }

    fn on_command(&self, camera: &str, message: &InboundMessage) {
        if message.retain {
            self.counters.ignored_retained();
            return;
        }
        let wanted = match message.payload.as_slice() {
            ON => true,
            OFF => false,
            other => {
                self.counters.ignored_payload();
                corvette_log::warn(
                    Component::Mqtt,
                    format!(
                        "{camera}: switch command refused: payload not ON or OFF, got {}",
                        payload_token(other)
                    ),
                );
                return;
            }
        };
        let action = if wanted { "on" } else { "off" };
        if self
            .control_queue
            .try_send((camera.to_string(), wanted))
            .is_err()
        {
            self.counters.dropped_commands();
            corvette_log::warn(
                Component::Mqtt,
                format!("{camera}: switch command {action} not sent: the command queue is full"),
            );
            return;
        }
        let outcome = if self
            .states
            .get(camera)
            .is_some_and(|state| state.enabled == wanted)
        {
            "unchanged"
        } else {
            "applied"
        };
        corvette_log::info(
            Component::Mqtt,
            format!("{camera}: switch command {action} {outcome}"),
        );
    }

    fn on_control_outcome(&self, outcome: Option<(String, Result<bool, ControlError>)>) {
        let Some((camera, result)) = outcome else {
            return;
        };
        let reason = match result {
            Ok(true) => return,
            Ok(false) => "the camera switch refused".to_string(),
            Err(err) => err.to_string(),
        };
        self.counters.failed_controls();
        corvette_log::warn(
            Component::Mqtt,
            format!("{camera}: switch command failed: {reason}"),
        );
        self.publish_enabled(&camera);
    }
}

/// Runs control calls one at a time; a panic counts as a failed call.
async fn control_worker(
    control: Arc<dyn CameraControl>,
    done: mpsc::UnboundedSender<(String, Result<bool, ControlError>)>,
    mut queue: mpsc::Receiver<(String, bool)>,
) {
    while let Some((camera, wanted)) = queue.recv().await {
        let worker = Arc::clone(&control);
        let name = camera.clone();
        let outcome = match tokio::task::spawn_blocking(move || {
            worker.set_enabled(&name, wanted, CONTROL_USER)
        })
        .await
        {
            Ok(result) => result,
            Err(err) => Err(ControlError {
                reason: err.to_string(),
            }),
        };
        let _noted = done.send((camera, outcome));
    }
}

fn publish(
    handle: &client::Handle,
    counters: &Counters,
    topic: &str,
    payload: &[u8],
    qos: QoS,
    retain: bool,
) {
    counters.published();
    let _queued = handle.publish(topic, payload.to_vec(), qos, retain);
}

async fn run(
    mut context: Context,
    mut client: Client,
    mut control_done: mpsc::UnboundedReceiver<(String, Result<bool, ControlError>)>,
    mut updates: mpsc::Receiver<StateUpdate>,
    mut still_loop: StillLoop,
    mut still_reports: mpsc::UnboundedReceiver<(String, Result<Vec<u8>, String>)>,
) {
    let mut ticker = (context.settings.stats_interval > Duration::ZERO)
        .then(|| interval(context.settings.stats_interval));
    if let Some(ticker) = ticker.as_mut() {
        ticker.tick().await;
    }
    let (mut events_open, mut messages_open, mut updates_open) = (true, true, true);
    loop {
        tokio::select! {
            event = client.events.recv(), if events_open => {
                match event {
                    Some(ClientEvent::Connected) => {
                        context.publish_all();
                        context.arm_stills(&mut still_loop);
                    }
                    Some(_) => {}
                    None => events_open = false,
                }
            }
            message = client.messages.recv(), if messages_open => {
                match message {
                    Some(message) => context.on_message(&message),
                    None => messages_open = false,
                }
            }
            update = updates.recv(), if updates_open => {
                match update {
                    Some(update) => context.on_update(update),
                    None => updates_open = false,
                }
            }
            outcome = control_done.recv() => {
                context.on_control_outcome(outcome);
            }
            report = still_reports.recv() => context.on_still_report(&mut still_loop, report),
            () = sleep_until(context.birth.due), if context.birth.armed => {
                context.on_birth_due();
            }
            () = still_due(&still_loop), if still_loop.armed => context.on_still_due(&mut still_loop),
            () = stats_due(&mut ticker) => context.publish_stats(),
        }
        if !events_open && !messages_open {
            return;
        }
    }
}

async fn still_due(loop_state: &StillLoop) {
    match loop_state.cycles.iter().map(|cycle| cycle.next_due).min() {
        Some(due) => sleep_until(due).await,
        None => std::future::pending().await,
    }
}

async fn stats_due(ticker: &mut Option<Interval>) {
    match ticker {
        Some(ticker) => {
            ticker.tick().await;
        }
        None => std::future::pending().await,
    }
}

fn system_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| u64::from(since_epoch.subsec_nanos()))
}

#[cfg(test)]
mod still_tests;
#[cfg(test)]
mod tests;
