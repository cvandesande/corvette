//! The `[mqtt]` file table, the in-process camera control and the occupancy feed that the MQTT service runs on.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use corvette_detect_proto::{TrackFrame, decode_track_line};

use crate::detect::Config;
use crate::detect::resolve_mqtt_password;
use crate::detect_service::{DetectionHandle, EnabledOutcome, EventStream};
use crate::mqtt::client;
use crate::mqtt::service::{CameraControl, CameraInfo, ControlError, ServiceSettings, StateUpdate};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

/// Builds the service settings from the `[mqtt]` table; `Ok(None)` when the table is absent or `enabled = false`.
///
/// # Errors
/// A startup refusal naming the offending key and never a value.
pub fn settings(
    file: &Config,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<ServiceSettings>, String> {
    let Some(mqtt) = file.mqtt.as_ref().filter(|mqtt| mqtt.enabled) else {
        return Ok(None);
    };
    if mqtt.tls.is_some() {
        return Err("[mqtt.tls] is present; this build cannot reach a TLS broker yet".to_owned());
    }
    let host = mqtt
        .host
        .as_deref()
        .ok_or("[mqtt] is enabled without mqtt.host")?;
    let password = resolve_mqtt_password(mqtt, env).map_err(|error| {
        mqtt.secret_env.as_ref().map_or_else(
            || error.to_string(),
            |variable| format!("{error} ({variable})"),
        )
    })?;
    let broker = client::Settings {
        broker_addr: format!("{host}:{}", mqtt.port),
        username: mqtt.username.clone(),
        password,
        ..Default::default()
    };
    let cameras = file
        .cameras
        .iter()
        .map(|camera| CameraInfo {
            name: camera.name.clone(),
            display_name: camera.display.clone(),
            enabled: camera.enabled,
            alert_labels: camera.alert_labels.clone(),
        })
        .collect();
    Ok(Some(ServiceSettings {
        prefix: mqtt.prefix.clone(),
        discovery_prefix: mqtt.discovery_prefix.clone(),
        client_id: mqtt.client_id.clone(),
        commands: mqtt.commands,
        stats_interval: Duration::from_secs(u64::from(mqtt.stats_interval)),
        max_snapshot_bytes: usize::try_from(mqtt.max_snapshot_bytes).unwrap_or(usize::MAX),
        event_qos: mqtt.event_qos,
        still_interval: Duration::from_secs(u64::from(mqtt.still_interval_seconds)),
        // The startup owner attaches the shared window stills here; without them the loop stays off.
        stills: None,
        broker,
        cameras,
    }))
}

#[derive(Debug)]
pub struct DetectionToggle {
    handle: DetectionHandle,
    runtime: tokio::runtime::Handle,
}

impl DetectionToggle {
    #[must_use]
    pub const fn new(handle: DetectionHandle, runtime: tokio::runtime::Handle) -> Self {
        Self { handle, runtime }
    }
}

impl CameraControl for DetectionToggle {
    /// The service calls this on a blocking-pool thread, so `block_on` over the startup runtime handle bridges the async handle call from there.
    fn set_enabled(&self, camera: &str, enabled: bool, user: &str) -> Result<bool, ControlError> {
        // The bool answers accepted, not the resulting state: a completed off ends with `false` yet is accepted.
        self.runtime
            .block_on(self.handle.set_enabled(camera, enabled, user))
            .map(|_| true)
            .map_err(|error| ControlError {
                reason: error.to_string(),
            })
    }
}

const DEFAULT_ALERT_LABELS: [&str; 2] = ["person", "car"];

#[derive(Debug, Default)]
pub struct Occupancy {
    open: HashMap<String, HashSet<String>>,
    alert_labels: HashMap<String, HashSet<String>>,
}

impl Occupancy {
    /// Builds the sensor from each camera's alert labels; a camera absent from the list uses the default `["person", "car"]`.
    #[must_use]
    pub fn new(alert_labels: Vec<(String, Vec<String>)>) -> Self {
        Self {
            open: HashMap::new(),
            alert_labels: alert_labels
                .into_iter()
                .map(|(camera, labels)| (camera, labels.into_iter().collect()))
                .collect(),
        }
    }

    fn occupies(&self, camera: &str, label: &str) -> bool {
        self.alert_labels.get(camera).map_or_else(
            || DEFAULT_ALERT_LABELS.contains(&label),
            |labels| labels.contains(label),
        )
    }

    /// Applies one encoded track line; `Some` when one camera's occupancy flipped. A `Start` occupies only when its label is one of that camera's alert labels; an `End` carries no label, so it releases by track id and flips off only when that removal actually removed a member.
    pub fn apply(&mut self, line: &[u8]) -> Option<StateUpdate> {
        // The feed delivers newline-terminated lines; the codec decodes them without the terminator.
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        match decode_track_line(line).ok()? {
            TrackFrame::Start(info) => {
                if !self.occupies(&info.camera, &info.label) {
                    return None;
                }
                let camera = info.camera;
                let ids = self.open.entry(camera.clone()).or_default();
                let first = ids.is_empty();
                ids.insert(info.track_id);
                first.then_some(StateUpdate::Occupancy {
                    camera,
                    occupied: true,
                })
            }
            TrackFrame::End { camera, track_id } => {
                let ids = self.open.get_mut(&camera)?;
                let last_off = ids.remove(&track_id) && ids.is_empty();
                last_off.then_some(StateUpdate::Occupancy {
                    camera,
                    occupied: false,
                })
            }
            TrackFrame::Update(_) | TrackFrame::Motion { .. } => None,
        }
    }
}

#[must_use]
pub fn spawn_track_feed(
    handle: &DetectionHandle,
    updates: mpsc::Sender<StateUpdate>,
    alert_labels: Vec<(String, Vec<String>)>,
) -> Option<JoinHandle<()>> {
    let stream = handle.subscribe_tracks()?;
    let handle = handle.clone();
    Some(tokio::spawn(feed_lines(
        stream,
        handle,
        updates,
        alert_labels,
    )))
}

async fn feed_lines(
    stream: EventStream,
    handle: DetectionHandle,
    updates: mpsc::Sender<StateUpdate>,
    alert_labels: Vec<(String, Vec<String>)>,
) {
    let mut occupancy = Occupancy::new(alert_labels);
    while let Some(line) = stream.next_line().await {
        let Some(update) = occupancy.apply(&line) else {
            continue;
        };
        if updates.send(update).await.is_err() {
            break;
        }
    }
    handle.release_tracks(&stream);
}

/// Spawns a task forwarding each completed toggle into `updates`; it ends when the handle's senders close or the updates receiver is dropped.
#[must_use]
pub fn spawn_enabled_feed(
    handle: &DetectionHandle,
    updates: mpsc::Sender<StateUpdate>,
) -> JoinHandle<()> {
    let receiver = handle.subscribe_enabled();
    let snapshot = handle.clone();
    tokio::spawn(forward_enabled(receiver, updates, move || {
        snapshot.enabled_snapshot()
    }))
}

async fn forward_enabled(
    mut receiver: broadcast::Receiver<EnabledOutcome>,
    updates: mpsc::Sender<StateUpdate>,
    snapshot: impl Fn() -> Vec<(String, bool)>,
) {
    loop {
        match receiver.recv().await {
            Ok(outcome) => {
                let update = StateUpdate::Enabled {
                    camera: outcome.camera,
                    enabled: outcome.enabled,
                };
                if updates.send(update).await.is_err() {
                    return;
                }
            }
            // Missed events mean a newer truth already exists: republish every camera rather than let a stale one stand.
            Err(broadcast::error::RecvError::Lagged(_)) => {
                for (camera, enabled) in snapshot() {
                    let update = StateUpdate::Enabled { camera, enabled };
                    if updates.send(update).await.is_err() {
                        return;
                    }
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Occupancy, forward_enabled, settings};
    use crate::detect::Config;
    use crate::detect_service::EnabledOutcome;
    use crate::mqtt::service::StateUpdate;
    use tokio::sync::{broadcast, mpsc};

    const BASE: &str = "worker_socket = \"/tmp/w.sock\"\nlabels = \"/tmp/l.txt\"\ndeadline_ms = 5000\n\n[[cameras]]\nname = \"front\"\ndisplay = \"Front Door\"\nenabled = false\nwidth = 640\nheight = 480\nfps = 5\n\n";

    fn config(mqtt: &str) -> Config {
        Config::from_toml(&format!("{BASE}{mqtt}")).expect("valid camera file")
    }

    const fn no_secret(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn no_table_and_a_disabled_table_build_no_settings() {
        assert!(settings(&config(""), &no_secret).unwrap().is_none());
        let disabled = config("[mqtt]\nenabled = false\nhost = \"b\"\n");
        assert!(settings(&disabled, &no_secret).unwrap().is_none());
    }

    #[test]
    fn the_file_fills_broker_login_prefixes_and_cameras() {
        let built = config(
            "[mqtt]\nenabled = true\nhost = \"broker\"\nport = 5883\nusername = \"corvette\"\npassword = \"inline\"\nstats_interval = 7\nmax_snapshot_bytes = 12345\nevent_qos = 1\n\n",
        );
        let settings = settings(&built, &no_secret)
            .unwrap()
            .expect("the table is enabled");
        assert_eq!(settings.broker.broker_addr, "broker:5883");
        assert_eq!(settings.broker.username.as_deref(), Some("corvette"));
        assert_eq!(settings.broker.password.as_deref(), Some("inline"));
        assert_eq!(settings.client_id, "corvette");
        assert_eq!(settings.prefix, "corvette");
        assert_eq!(settings.discovery_prefix, "homeassistant");
        assert_eq!(settings.stats_interval, std::time::Duration::from_secs(7));
        assert_eq!(settings.max_snapshot_bytes, 12345);
        assert_eq!(settings.event_qos, 1);
        assert_eq!(
            settings.still_interval,
            std::time::Duration::from_secs(10),
            "the still interval defaults to ten seconds"
        );
        assert!(settings.stills.is_none(), "no capture rides the file alone");
        assert!(!settings.commands);
        let camera = &settings.cameras[0];
        assert_eq!(camera.name, "front");
        assert_eq!(camera.display_name, "Front Door");
    }

    #[test]
    fn the_secret_env_is_resolved_and_never_echoed() {
        let built = config(
            "[mqtt]\nenabled = true\nhost = \"b\"\nusername = \"u\"\nsecret_env = \"MQTT_PW\"\n",
        );
        let resolved = settings(&built, &|name| {
            (name == "MQTT_PW").then(|| "from-env".to_owned())
        })
        .unwrap()
        .expect("enabled");
        assert_eq!(resolved.broker.password.as_deref(), Some("from-env"));
        assert_eq!(
            resolved.event_qos, 0,
            "a table without event_qos keeps the default 0"
        );
        let refusal = settings(&built, &no_secret).expect_err("an unset variable refuses");
        assert!(refusal.contains("secret_env"), "{refusal}");
        assert!(
            refusal.contains("MQTT_PW"),
            "the refusal names the variable so the operator can tell which: {refusal}"
        );
        assert!(
            !refusal.contains("from-env"),
            "the refusal quotes no value: {refusal}"
        );
    }

    #[test]
    fn a_tls_table_refuses_naming_the_key_and_never_a_path() {
        let built = config(
            "[mqtt]\nenabled = true\nhost = \"b\"\n[mqtt.tls]\nca_file = \"/run/canary/ca.pem\"\n",
        );
        let refusal = settings(&built, &no_secret).expect_err("tls is not buildable yet");
        assert!(refusal.contains("[mqtt.tls]"), "{refusal}");
        assert!(
            !refusal.contains("canary"),
            "the refusal quotes no value: {refusal}"
        );
    }

    #[test]
    fn occupancy_flips_on_the_first_open_and_the_last_close() {
        let mut occupancy = Occupancy::default();
        let start_a = b"1\ts\tfront\tt1\tperson\t0\t0\t1\t1\t-\t-\t1\t2\n";
        let start_b = b"1\ts\tfront\tt2\tperson\t0\t0\t1\t1\t-\t-\t2\t3\n";
        let update = b"1\tu\tfront\tt1\tperson\t0\t0\t1\t1\t-\t-\t3\t4\n";
        let end_a = b"1\te\tfront\tt1\t2\n";
        let end_b = b"1\te\tfront\tt2\t3\n";
        let motion = b"1\tm\tfront\t123\n";
        assert_eq!(
            occupancy.apply(start_a),
            Some(StateUpdate::Occupancy {
                camera: "front".to_owned(),
                occupied: true,
            })
        );
        assert_eq!(occupancy.apply(start_b), None, "the second open holds");
        assert_eq!(occupancy.apply(update), None, "an update holds");
        assert_eq!(occupancy.apply(motion), None, "a motion tick holds");
        assert_eq!(occupancy.apply(end_a), None, "one track still open");
        assert_eq!(
            occupancy.apply(end_b),
            Some(StateUpdate::Occupancy {
                camera: "front".to_owned(),
                occupied: false,
            })
        );
    }

    #[test]
    fn occupancy_reads_sequenced_lines_and_passes_the_alive_line_by() {
        let mut occupancy = Occupancy::default();
        let start = b"1\ts\tfront\tt1\tperson\t0\t0\t1\t1\t-\t-\t1\t4\n";
        let alive = b"1\ta\tfront\t5\t10\t9\t4\t0\t0\tok\t5\n";
        let end = b"1\te\tfront\tt1\t6\n";
        assert_eq!(
            occupancy.apply(start),
            Some(StateUpdate::Occupancy {
                camera: "front".to_owned(),
                occupied: true,
            })
        );
        assert_eq!(
            occupancy.apply(alive),
            None,
            "the occupancy reader has no use for the health line"
        );
        assert_eq!(
            occupancy.apply(end),
            Some(StateUpdate::Occupancy {
                camera: "front".to_owned(),
                occupied: false,
            })
        );
    }

    #[tokio::test]
    async fn each_applied_enabled_change_reaches_the_state_queue() {
        let (event_tx, event_rx) = broadcast::channel::<EnabledOutcome>(4);
        let (updates_tx, mut updates_rx) = mpsc::channel(8);
        let feed = tokio::spawn(forward_enabled(event_rx, updates_tx, Vec::new));
        event_tx
            .send(EnabledOutcome {
                camera: "front".to_owned(),
                enabled: true,
            })
            .expect("a receiver listens");
        assert_eq!(
            updates_rx.recv().await,
            Some(StateUpdate::Enabled {
                camera: "front".to_owned(),
                enabled: true,
            })
        );
        drop(event_tx);
        feed.await.expect("the feed ends with the senders");
        assert!(
            updates_rx.recv().await.is_none(),
            "the updates close with the feed"
        );
    }

    #[tokio::test]
    async fn a_lagged_enabled_feed_republishes_the_whole_snapshot() {
        // The current-thread runtime does not poll the feed before the next await, so both sends land unseen and its first recv starts lagged.
        let (event_tx, event_rx) = broadcast::channel::<EnabledOutcome>(1);
        let (updates_tx, mut updates_rx) = mpsc::channel(8);
        let snapshot = || vec![("front".to_owned(), true), ("yard".to_owned(), false)];
        let feed = tokio::spawn(forward_enabled(event_rx, updates_tx, snapshot));
        event_tx
            .send(EnabledOutcome {
                camera: "gone".to_owned(),
                enabled: true,
            })
            .expect("a receiver listens");
        event_tx
            .send(EnabledOutcome {
                camera: "gone".to_owned(),
                enabled: false,
            })
            .expect("a receiver listens");
        let resync = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            assert_eq!(
                updates_rx.recv().await,
                Some(StateUpdate::Enabled {
                    camera: "front".to_owned(),
                    enabled: true,
                })
            );
            assert_eq!(
                updates_rx.recv().await,
                Some(StateUpdate::Enabled {
                    camera: "yard".to_owned(),
                    enabled: false,
                })
            );
        })
        .await;
        assert!(
            resync.is_ok(),
            "a lagged feed republishes the snapshot within the budget"
        );
        feed.abort();
    }
}
