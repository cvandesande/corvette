//! One process running the API server, the media bridge and the detection service under one ordered drain.
#![forbid(unsafe_code)]

pub mod api_server;
pub mod api_source;
pub mod bridge_source;
pub mod detect;
pub mod detect_service;
pub mod motion;
pub mod mqtt;
pub mod mqtt_source;
pub mod review_picture;
pub mod review_publisher;
pub mod startup;
pub mod strip_store;
pub mod strip_writer;
pub mod track;

use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use crate::api_server::ApiServer;
use corvette_log::Component;
use corvette_media_bridge::shutdown::BridgeExit;
use corvette_media_bridge::{config, record_role, shutdown};
use tokio::sync::watch;

/// What the review picture store takes from the recording runtime: the storage root plus each camera's alert labels.
pub type ReviewStore = (PathBuf, HashMap<String, Vec<String>>);

pub struct Components {
    pub api: ApiServer,
    pub bridge_config: config::Config,
    pub bridge_hls_store: Arc<corvette_media_bridge::hls::MultiCameraHlsStore>,
    pub bridge_recording: Option<Arc<record_role::RecordingRuntime>>,
    pub bridge_boot_off: Vec<String>,
    pub bridge_switch_names: HashMap<String, Vec<String>>,
    pub review_transitions: Option<corvette_media_bridge::review_transitions::ReviewReceiver>,
    pub window_stills: Arc<api_server::window_still::WindowStills>,
    pub detect_args: Vec<OsString>,
    pub detect_env_socket: Option<OsString>,
    pub detect_env_ipc_socket: Option<OsString>,
    pub mqtt: Option<crate::mqtt::service::ServiceSettings>,
    pub review_store: Option<ReviewStore>,
    pub public_url: Option<String>,
}

impl std::fmt::Debug for Components {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Components").finish_non_exhaustive()
    }
}

const STATE_UPDATES_QUEUE: usize = 256;

#[derive(Debug)]
pub struct Outcome {
    pub ended_first: Option<&'static str>,
    pub exit: ExitCode,
}

pub async fn wait_flag(mut flag: watch::Receiver<bool>) {
    while !*flag.borrow_and_update() {
        if flag.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Starts the three components, plus the MQTT service when `mqtt` is given, and serves until `first_stop` resolves or one of the three ends on its own.
///
/// # Errors
/// A bridge listener failed to bind, reported before any component is serving.
pub async fn run(
    components: Components,
    first_stop: impl Future<Output = ()> + Send + 'static,
) -> Result<Outcome, std::io::Error> {
    let (api_stop, api_stop_rx) = watch::channel(false);
    let (bridge_trigger, bridge_stop) = shutdown::Shutdown::channel();
    let (detect_stop, detect_stop_rx) = watch::channel(false);
    let (switch_sender, switch_receiver) = corvette_media_bridge::switch_channel();
    let window_stills = Arc::clone(&components.window_stills);
    let mut api_task = tokio::spawn(components.api.serve_until(wait_flag(api_stop_rx)));
    let picture_cameras: Option<std::collections::HashSet<String>> = components
        .bridge_recording
        .as_ref()
        .map(|runtime| runtime.strip_enabled.clone());
    let media_step = startup::Step::begin("bridge", "bridge-start", startup::BRIDGE_DOING);
    let mut bridge_task = start_bridge(
        components.bridge_config,
        components.bridge_recording,
        components.bridge_hls_store,
        bridge_stop,
        corvette_media_bridge::CameraControl {
            off_at_boot: components.bridge_boot_off,
            switches: Some(switch_receiver),
        },
    )
    .await?;
    media_step.end("");
    let detection_step =
        startup::Step::begin("detection", "detection-start", startup::DETECTION_DOING);
    let (mut done_rx, detect_ready_rx) = spawn_detection(
        components.detect_args,
        components.detect_env_socket,
        components.detect_env_ipc_socket,
        detect_stop_rx,
    );
    let detect_handle = detect_ready_rx.await.ok();
    detection_step.end(format_args!("ready={}", detect_handle.is_some()));
    if let Some(handle) = detect_handle.as_ref() {
        tokio::spawn(forward_switches(
            handle.toggles.clone(),
            components.bridge_switch_names,
            switch_sender,
        ));
    }
    let (mqtt, publisher, writer) = start_publishing(
        picture_cameras.as_ref(),
        components.mqtt,
        detect_handle.as_ref(),
        components.review_transitions,
        components.review_store,
        components.public_url,
        &window_stills,
    );
    let mqtt_state = if mqtt.is_some() { "on" } else { "off" };
    startup::announce_ready(format!("{} mqtt={mqtt_state}", startup::READY_SERVING));

    let ended_first =
        serve_until_first_end(first_stop, &mut api_task, &mut bridge_task, &mut done_rx).await;

    let mut clean = ended_first.is_none();
    // A dropped receiver already ended that task: the stop answer is dropped on purpose.
    api_stop.send(true).ok();
    if api_task.await.is_err() {
        announce_drain_panic("api server");
        clean = false;
    }
    bridge_trigger.trigger();
    match bridge_task.await {
        Ok(BridgeExit::Served | BridgeExit::Stopped) => {}
        Ok(BridgeExit::DeadlineExceeded) => {
            announce_bridge_deadline();
            clean = false;
        }
        Err(_) => {
            announce_drain_panic("media bridge");
            clean = false;
        }
    }
    stop_publishing(publisher, writer, mqtt).await;
    if !drain_detection(done_rx, detect_stop, ended_first).await {
        clean = false;
    }
    Ok(Outcome {
        ended_first,
        exit: if clean {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        },
    })
}

/// Holds the extra drain, asks the detection service to stop and reports whether it ended cleanly.
async fn drain_detection(
    mut done_rx: tokio::sync::mpsc::Receiver<ExitCode>,
    detect_stop: watch::Sender<bool>,
    ended_first: Option<&'static str>,
) -> bool {
    let hold_ms = drain_hold_ms();
    if hold_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
    }
    // The detection role may already be gone after a panic: the stop answer is dropped on purpose.
    detect_stop.send(true).ok();
    if let Some(code) = done_rx.recv().await {
        return code == ExitCode::SUCCESS;
    }
    if ended_first != Some("detection service") {
        corvette_log::error(Component::Nvr, "detection service panicked");
    }
    false
}

/// Serves until `first_stop` resolves or one of the three components ends on its own, naming the one that left first.
async fn serve_until_first_end<T>(
    first_stop: impl Future<Output = ()>,
    api_task: &mut tokio::task::JoinHandle<T>,
    bridge_task: &mut tokio::task::JoinHandle<BridgeExit>,
    done_rx: &mut tokio::sync::mpsc::Receiver<ExitCode>,
) -> Option<&'static str> {
    let mut ended_first: Option<&'static str> = None;
    tokio::select! {
        biased;
        () = first_stop => {}
        joined = &mut *api_task => {
            ended_first = Some("api server");
            announce_component_ended(
                "api server",
                if joined.is_err() { "panicked" } else { "serving ended" },
            );
        }
        joined = &mut *bridge_task => {
            ended_first = Some("media bridge");
            let detail =
                joined.map_or_else(|_| "panicked".to_owned(), |exit| format!("serving ended with {exit:?}"));
            announce_component_ended("media bridge", &detail);
        }
        ended = done_rx.recv() => {
            ended_first = Some("detection service");
            let detail =
                ended.map_or_else(|| "panicked".to_owned(), |code| format!("exit code {code:?}"));
            announce_component_ended("detection service", &detail);
        }
    }
    ended_first
}

/// The process-end summary: one component left before the drain was asked of it.
fn announce_component_ended(name: &str, detail: &str) {
    corvette_log::info(Component::Nvr, format_args!("{name} ended first: {detail}"));
}

/// The drain line for a task whose join failed: it panicked while the drain waited for it.
fn announce_drain_panic(name: &str) {
    corvette_log::error(
        Component::Nvr,
        format_args!("{name} panicked during the drain"),
    );
}

/// The drain line for a bridge stop pass that ran past its deadline.
fn announce_bridge_deadline() {
    corvette_log::warn(Component::Nvr, "media bridge drain exceeded its deadline");
}

/// Optional extra drain hold from the environment, in milliseconds; zero when unset or unparsable.
fn drain_hold_ms() -> u64 {
    std::env::var("CORVETTE_NVR_DRAIN_HOLD_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Binds the bridge listeners and spawns its task; the returned handle ends when the drain completes.
///
/// # Errors
/// A bridge listener failed to bind.
async fn start_bridge(
    bridge_config: config::Config,
    bridge_recording: Option<Arc<record_role::RecordingRuntime>>,
    bridge_hls_store: Arc<corvette_media_bridge::hls::MultiCameraHlsStore>,
    bridge_stop: shutdown::Shutdown,
    control: corvette_media_bridge::CameraControl,
) -> Result<tokio::task::JoinHandle<BridgeExit>, std::io::Error> {
    let bridge = corvette_media_bridge::start_with_recording(
        bridge_config,
        bridge_recording,
        bridge_hls_store,
        bridge_stop,
        control,
    )
    .await?;
    Ok(tokio::spawn(bridge))
}

/// Hands every accepted camera switch to the bridge, each one driving that camera's registrations. The task starts from the toggle snapshot, so a change accepted before it subscribed is delivered too, and a lagged receiver resynchronises from the same snapshot; the task ends when either side is gone.
async fn forward_switches(
    toggles: crate::detect::ToggleService,
    names: HashMap<String, Vec<String>>,
    sender: corvette_media_bridge::CameraSwitchSender,
) {
    let mut changes = toggles.subscribe_enabled();
    for (camera, enabled) in toggles.enabled_snapshot() {
        if !send_switches(&sender, &names, &camera, enabled) {
            return;
        }
    }
    loop {
        match changes.recv().await {
            Ok(change) => {
                if !send_switches(&sender, &names, &change.camera, change.enabled) {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                for (camera, enabled) in toggles.enabled_snapshot() {
                    if !send_switches(&sender, &names, &camera, enabled) {
                        return;
                    }
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

fn send_switches(
    sender: &corvette_media_bridge::CameraSwitchSender,
    names: &HashMap<String, Vec<String>>,
    camera: &str,
    enabled: bool,
) -> bool {
    names
        .get(camera)
        .is_none_or(|registrations| registrations.iter().all(|name| sender.set(name, enabled)))
}

/// Runs the detection service on its own thread; the thread ends when `run_until_with_ready` returns after the stop.
fn spawn_detection(
    detect_args: Vec<OsString>,
    detect_env_socket: Option<OsString>,
    detect_env_ipc_socket: Option<OsString>,
    detect_stop_rx: watch::Receiver<bool>,
) -> (
    tokio::sync::mpsc::Receiver<ExitCode>,
    tokio::sync::oneshot::Receiver<crate::detect_service::DetectionHandle>,
) {
    let (done_tx, done_rx) = tokio::sync::mpsc::channel(1);
    let (detect_ready_tx, detect_ready_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let secret_lookup =
            |name: &str| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
        let code = crate::detect_service::run_until_with_ready(
            &detect_args,
            detect_env_socket.as_deref(),
            detect_env_ipc_socket.as_deref(),
            secret_lookup,
            detect_stop_rx,
            Some(detect_ready_tx),
        );
        // Nobody collects the exit code when the reader is gone: dropped on purpose.
        done_tx.blocking_send(code).ok();
    });
    (done_rx, detect_ready_rx)
}

/// Ends the publishing trio on the drain's order: the review publisher is joined first, then the strip writer, then the MQTT service publishes offline and ends its feeds.
async fn stop_publishing(
    publisher: Option<review_publisher::ReviewPublisher>,
    writer: Option<strip_writer::StripWriter>,
    mqtt: Option<MqttRun>,
) {
    if let Some(publisher) = publisher {
        publisher.stop().await;
    }
    if let Some(writer) = writer {
        writer.stop().await;
    }
    if let Some(mqtt) = mqtt {
        mqtt.stop().await;
    }
}

/// Starts the MQTT service, the review publisher and the strip writer on one update queue after detection is ready: the publisher writes every review's picture whether MQTT is configured or not, and its sender exists only while the service consumes it.
fn start_publishing(
    picture_cameras: Option<&std::collections::HashSet<String>>,
    mqtt_settings: Option<crate::mqtt::service::ServiceSettings>,
    handle: Option<&crate::detect_service::DetectionHandle>,
    reviews: Option<corvette_media_bridge::review_transitions::ReviewReceiver>,
    review_store: Option<ReviewStore>,
    public_url: Option<String>,
    window_stills: &Arc<api_server::window_still::WindowStills>,
) -> (
    Option<MqttRun>,
    Option<review_publisher::ReviewPublisher>,
    Option<strip_writer::StripWriter>,
) {
    let (updates_tx, updates_rx) =
        tokio::sync::mpsc::channel::<crate::mqtt::service::StateUpdate>(STATE_UPDATES_QUEUE);
    let snapshot_bounds = mqtt_settings
        .as_ref()
        .map(|settings| (settings.prefix.clone(), settings.max_snapshot_bytes));
    let mqtt = start_mqtt(
        mqtt_settings,
        handle,
        window_stills,
        updates_tx.clone(),
        updates_rx,
    );
    let strip_root = review_store.as_ref().map(|(root, _)| root.clone());
    let publisher = start_publisher(
        reviews,
        review_store,
        public_url,
        handle,
        snapshot_bounds,
        mqtt.is_some().then_some(updates_tx),
    );
    let writer = match (strip_root, handle) {
        (Some(root), Some(handle)) => Some(strip_writer::spawn(strip_writer::from_handle(
            root,
            handle,
            picture_cameras,
        ))),
        (None, _) | (_, None) => None,
    };
    (mqtt, publisher, writer)
}

struct MqttRun {
    service: crate::mqtt::service::ServiceHandle,
    feed: Option<tokio::task::JoinHandle<()>>,
    enabled: tokio::task::JoinHandle<()>,
}

impl MqttRun {
    /// Publishes offline within 2 s and ends the feed tasks; the drain calls this after joining the review publisher and before the detection handle is dropped.
    async fn stop(self) {
        self.service.stop().await;
        if let Some(feed) = self.feed {
            feed.abort();
        }
        self.enabled.abort();
    }
}

/// Starts the review publisher when detection came up, a transition receiver exists and a storage root exists: every review's picture is owed a file whether or not MQTT is configured.
fn start_publisher(
    reviews: Option<corvette_media_bridge::review_transitions::ReviewReceiver>,
    review_store: Option<ReviewStore>,
    public_url: Option<String>,
    handle: Option<&crate::detect_service::DetectionHandle>,
    snapshot_bounds: Option<(String, usize)>,
    updates: Option<tokio::sync::mpsc::Sender<crate::mqtt::service::StateUpdate>>,
) -> Option<review_publisher::ReviewPublisher> {
    let (Some(receiver), Some((root, alert_labels)), Some(handle)) =
        (reviews, review_store, handle)
    else {
        return None;
    };
    let (prefix, max_snapshot_bytes) = snapshot_bounds.unwrap_or_default();
    Some(review_publisher::spawn(
        receiver,
        updates,
        review_publisher::PublisherSettings {
            root,
            alert_labels,
            rings: handle.frame_rings(),
            public_url,
            prefix,
            max_snapshot_bytes,
        },
    ))
}

fn start_mqtt(
    settings: Option<crate::mqtt::service::ServiceSettings>,
    handle: Option<&crate::detect_service::DetectionHandle>,
    window_stills: &Arc<api_server::window_still::WindowStills>,
    updates_tx: tokio::sync::mpsc::Sender<crate::mqtt::service::StateUpdate>,
    updates_rx: tokio::sync::mpsc::Receiver<crate::mqtt::service::StateUpdate>,
) -> Option<MqttRun> {
    let settings = settings?;
    let step = startup::Step::begin("mqtt", "mqtt-start", startup::MQTT_DOING);
    let run = build_mqtt(settings, handle, window_stills, updates_tx, updates_rx);
    step.end("");
    run
}

fn attach_stills(
    settings: &mut crate::mqtt::service::ServiceSettings,
    window_stills: &Arc<api_server::window_still::WindowStills>,
) {
    if settings.still_interval > std::time::Duration::ZERO {
        settings.stills = Some(Arc::clone(window_stills));
    }
}

fn build_mqtt(
    mut settings: crate::mqtt::service::ServiceSettings,
    handle: Option<&crate::detect_service::DetectionHandle>,
    window_stills: &Arc<api_server::window_still::WindowStills>,
    updates_tx: tokio::sync::mpsc::Sender<crate::mqtt::service::StateUpdate>,
    updates_rx: tokio::sync::mpsc::Receiver<crate::mqtt::service::StateUpdate>,
) -> Option<MqttRun> {
    let Some(handle) = handle else {
        corvette_log::warn(
            Component::Nvr,
            "detection did not come up, so the mqtt service did not start",
        );
        return None;
    };
    attach_stills(&mut settings, window_stills);
    let live = handle.enabled_snapshot();
    for camera in &mut settings.cameras {
        camera.enabled = live.iter().any(|(name, on)| *name == camera.name && *on);
    }
    let control = std::sync::Arc::new(mqtt_source::DetectionToggle::new(
        handle.clone(),
        tokio::runtime::Handle::current(),
    ));
    let occupancy_labels = settings
        .cameras
        .iter()
        .map(|camera| (camera.name.clone(), camera.alert_labels.clone()))
        .collect();
    let feed = mqtt_source::spawn_track_feed(handle, updates_tx.clone(), occupancy_labels);
    let enabled = mqtt_source::spawn_enabled_feed(handle, updates_tx);
    Some(MqttRun {
        service: crate::mqtt::service::Service::start(settings, control, updates_rx),
        feed,
        enabled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::path::Path;
    use std::time::Duration;

    const MINIMAL_CAMERA_FILE: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
name = "a"
width = 640
height = 480
fps = 5
enabled = false
"#;

    /// The run inputs with no cameras and no mqtt: only the startup step lines are under test.
    fn startup_components(
        api: ApiServer,
        hls_store: Arc<corvette_media_bridge::hls::MultiCameraHlsStore>,
        window_stills: Arc<api_server::window_still::WindowStills>,
    ) -> Components {
        let local: SocketAddr = "127.0.0.1:0".parse().expect("a port-zero address parses");
        Components {
            api,
            bridge_config: config::Config {
                rtsp_bind_addr: local,
                fmp4_ws_bind_addr: local,
                hls_bind_addr: local,
                cameras: Vec::new(),
            },
            bridge_hls_store: hls_store,
            bridge_recording: None,
            bridge_boot_off: Vec::new(),
            bridge_switch_names: HashMap::new(),
            review_transitions: None,
            window_stills,
            detect_args: vec![std::ffi::OsString::from("--bogus-detect-arg")],
            detect_env_socket: None,
            detect_env_ipc_socket: None,
            mqtt: None,
            review_store: None,
            public_url: None,
        }
    }

    /// Index of the last captured triple with this level, component and sentence prefix.
    fn last_line(
        logs: &[corvette_log::Triple],
        level: corvette_log::Level,
        component: corvette_log::Component,
        prefix: &str,
    ) -> usize {
        logs.iter()
            .rposition(|(seen, maker, sentence)| {
                *seen == level && *maker == component && sentence.starts_with(prefix)
            })
            .unwrap_or_else(|| panic!("no {prefix} line in {logs:?}"))
    }

    #[tokio::test]
    async fn the_ready_line_follows_every_step_end_line() {
        let dir =
            std::env::temp_dir().join(format!("corvette-nvr-startup-run-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("temp dir created");
        let camera_file = crate::detect::Config::from_toml(MINIMAL_CAMERA_FILE)
            .expect("the minimal camera file parses");
        let hls_store = Arc::new(corvette_media_bridge::hls::MultiCameraHlsStore::default());
        let window_stills = Arc::new(api_server::window_still::WindowStills::new(
            Path::new(api_server::range_still::DEFAULT_PROGRAM),
            api_server::window_still::FRESH_WINDOW,
            api_server::window_still::DECODE_DEADLINE,
            HashMap::new(),
            api_server::window_still::bridge_picture_source(Arc::clone(&hls_store)),
        ));
        let config_source = Arc::new(api_server::config::ConfigSource::with_config(
            crate::api_source::from_camera_file(&camera_file),
            "127.0.0.1:1".to_owned(),
        ));
        let socket_path = dir.join("api.sock");
        let (outcome, logs) = startup::captured_while(async {
            let api = ApiServer::bind(
                &socket_path,
                Duration::from_secs(30),
                config_source,
                &dir.join("db.sqlite"),
            )
            .expect("the api socket binds");
            run(startup_components(api, hls_store, window_stills), async {})
                .await
                .expect("run drains on the immediate stop")
        })
        .await;
        assert!(
            !logs.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let ready = last_line(
            &logs,
            corvette_log::Level::Info,
            corvette_log::Component::Nvr,
            "startup-ready ",
        );
        let ready_sentence = &logs[ready].2;
        assert!(
            ready_sentence.contains("elapsed_ms=") && ready_sentence.contains("serving="),
            "{ready_sentence}"
        );
        let bind = last_line(
            &logs,
            corvette_log::Level::Info,
            corvette_log::Component::Api,
            &format!("socket {} bound in ", socket_path.display()),
        );
        assert!(
            logs[bind].2.ends_with(" ms"),
            "the bind line states the time in milliseconds: {}",
            logs[bind].2
        );
        assert!(
            bind < ready,
            "the api socket line must precede startup-ready"
        );
        for step in ["bridge-start", "detection-start"] {
            let end = last_line(
                &logs,
                corvette_log::Level::Info,
                corvette_log::Component::Nvr,
                &format!("{step}-end "),
            );
            assert!(
                logs[end].2.contains("elapsed_ms="),
                "the collapsed end line carries the elapsed time: {}",
                logs[end].2
            );
            assert!(
                end < ready,
                "the {step}-end line must precede startup-ready"
            );
        }
        assert!(
            !logs
                .iter()
                .any(|(_, _, sentence)| sentence.contains("-begin")),
            "a startup step logs only its collapsed end line: {logs:?}"
        );
        let _ = outcome.exit;
        std::fs::remove_dir_all(&dir).expect("temp dir removed");
    }

    fn wired_settings(still_interval: Duration) -> crate::mqtt::service::ServiceSettings {
        crate::mqtt::service::ServiceSettings {
            prefix: "corvette".to_owned(),
            discovery_prefix: "homeassistant".to_owned(),
            client_id: "test".to_owned(),
            commands: false,
            stats_interval: Duration::from_secs(30),
            max_snapshot_bytes: 1_000_000,
            event_qos: 0,
            still_interval,
            stills: None,
            broker: crate::mqtt::client::Settings::default(),
            cameras: Vec::new(),
        }
    }

    #[test]
    fn the_mqtt_wiring_carries_the_shared_stills_only_above_a_zero_interval() {
        let hls_store = Arc::new(corvette_media_bridge::hls::MultiCameraHlsStore::default());
        let stills = Arc::new(api_server::window_still::WindowStills::new(
            Path::new(api_server::range_still::DEFAULT_PROGRAM),
            api_server::window_still::FRESH_WINDOW,
            api_server::window_still::DECODE_DEADLINE,
            HashMap::new(),
            api_server::window_still::bridge_picture_source(hls_store),
        ));
        let mut on = wired_settings(Duration::from_secs(5));
        attach_stills(&mut on, &stills);
        assert!(
            on.stills.is_some(),
            "a positive interval carries the capture"
        );
        let mut off = wired_settings(Duration::ZERO);
        attach_stills(&mut off, &stills);
        assert!(off.stills.is_none(), "a zero interval keeps the loop off");
    }

    use crate::detect::{
        CameraChannels, CameraRecipe, CameraStartup, CameraThreadSettings, DEFAULT_POLICY,
        DEFAULT_RENDER_NODE, Decode, EnabledOutcome, ServiceState, SharedLink, WorkerLink,
        stream_address,
    };
    use std::os::unix::fs::PermissionsExt as _;

    struct ToggleCameras(Arc<ServiceState>);

    impl Drop for ToggleCameras {
        fn drop(&mut self) {
            self.0.stop_started(Duration::from_secs(5));
        }
    }

    fn toggle_cameras(tag: &str) -> (ToggleCameras, Arc<ServiceState>) {
        let dir =
            std::env::temp_dir().join(format!("corvette-nvr-forward-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).expect("temp dir created");
        std::fs::write(dir.join("labels.txt"), "0 person\n").expect("labels written");
        let ffmpeg = dir.join("stub-ffmpeg");
        std::fs::write(&ffmpeg, "#!/bin/sh\nexec sleep 30\n").expect("stub ffmpeg written");
        std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755))
            .expect("stub ffmpeg executable");
        let startup = |name: &str| {
            let camera = crate::detect::CameraConfig {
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
            };
            CameraStartup {
                name: name.to_owned(),
                channels: CameraChannels::new(),
                recipe: CameraRecipe::new(
                    crate::detect::Config {
                        worker_socket: dir.join("worker.sock"),
                        labels: dir.join("labels.txt"),
                        deadline: Duration::from_secs(5),
                        access: None,
                        media: None,
                        mqtt: None,
                        web: None,
                        log: crate::detect::LogConfig::default(),
                        cameras: Vec::new(),
                    },
                    camera.clone(),
                    ffmpeg.clone(),
                    stream_address(&camera, "restream.invalid", &|_| None)
                        .expect("a sub-only camera has a stream address"),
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
            }
        };
        let state = Arc::new(
            ServiceState::new(Vec::new())
                .with_cameras(vec![startup("front"), startup("yard")])
                .with_stop_timeout(Duration::from_secs(5)),
        );
        (ToggleCameras(Arc::clone(&state)), state)
    }

    fn bridge_names() -> HashMap<String, Vec<String>> {
        HashMap::from([
            (
                "front".to_owned(),
                vec!["front".to_owned(), "front_sub".to_owned()],
            ),
            ("yard".to_owned(), vec!["yard".to_owned()]),
        ])
    }

    async fn next_switch(
        receiver: &mut corvette_media_bridge::CameraSwitchReceiver,
    ) -> corvette_media_bridge::CameraSwitch {
        tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("the next switch arrives within five seconds")
            .expect("the switch channel is open")
    }

    #[tokio::test]
    async fn a_change_before_the_forwarder_subscribes_still_reaches_the_bridge() {
        let (_cameras, state) = toggle_cameras("late-subscribe");
        let toggles = state.toggles();
        state.start_camera("front").expect("the stub camera starts");
        toggles
            .set_enabled("front", false, "test")
            .await
            .expect("front turns off");
        let (sender, mut receiver) = corvette_media_bridge::switch_channel();
        let forward = tokio::spawn(forward_switches(toggles, bridge_names(), sender));
        let mut saw_front_off = false;
        for _ in 0..3 {
            let switch = next_switch(&mut receiver).await;
            saw_front_off |= switch.camera == "front" && !switch.enabled;
        }
        assert!(
            saw_front_off,
            "a change made before the forwarder subscribed was never delivered"
        );
        forward.abort();
    }

    #[tokio::test]
    async fn one_toggle_fans_out_to_every_registration_of_its_camera() {
        let (_cameras, state) = toggle_cameras("fanout");
        let toggles = state.toggles();
        state.start_camera("front").expect("the stub camera starts");
        let (sender, mut receiver) = corvette_media_bridge::switch_channel();
        let forward = tokio::spawn(forward_switches(toggles.clone(), bridge_names(), sender));
        for _ in 0..3 {
            next_switch(&mut receiver).await; // the startup snapshot: front, front_sub, yard
        }
        toggles
            .set_enabled("front", false, "test")
            .await
            .expect("front turns off");
        let mut delivered = Vec::new();
        for _ in 0..2 {
            let switch = next_switch(&mut receiver).await;
            delivered.push((switch.camera, switch.enabled));
        }
        assert!(
            delivered.contains(&("front".to_owned(), false))
                && delivered.contains(&("front_sub".to_owned(), false)),
            "both registrations of the camera must be switched, got {delivered:?}"
        );
        forward.abort();
    }

    #[tokio::test]
    async fn a_lagged_forwarder_resynchronises_from_the_toggle_snapshot() {
        let (_cameras, state) = toggle_cameras("lagged");
        let toggles = state.toggles();
        state.start_camera("front").expect("the stub camera starts");
        let (sender, mut receiver) = corvette_media_bridge::switch_channel();
        let forward = tokio::spawn(forward_switches(toggles.clone(), bridge_names(), sender));
        for _ in 0..3 {
            next_switch(&mut receiver).await;
        }
        // Fill the broadcast ring past its capacity while the forwarder sits unread:
        // a fresh probe receiver reports the overflow, whatever the queue size is.
        let mut probe = state.enabled_tx.subscribe();
        let mut sent = 0usize;
        loop {
            for _ in 0..65 {
                state
                    .enabled_tx
                    .send(EnabledOutcome {
                        camera: "front".to_owned(),
                        enabled: true,
                    })
                    .expect("the forwarder's subscription keeps the channel open");
                sent += 1;
            }
            assert!(
                sent <= 4096,
                "a fresh receiver never lagged after {sent} sends"
            );
            if matches!(
                probe.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
            ) {
                break;
            }
        }
        toggles
            .set_enabled("front", false, "test")
            .await
            .expect("front turns off");
        let mut saw_yard_off = false;
        for _ in 0..80 {
            let switch = next_switch(&mut receiver).await;
            if switch.camera == "yard" {
                saw_yard_off = !switch.enabled;
                break;
            }
        }
        assert!(
            saw_yard_off,
            "the lagged forwarder never resent the snapshot naming the untouched camera"
        );
        forward.abort();
    }

    #[tokio::test]
    async fn forwarding_ends_when_the_bridge_receiver_is_gone() {
        let (_cameras, state) = toggle_cameras("closed");
        let toggles = state.toggles();
        state.start_camera("front").expect("the stub camera starts");
        let (sender, receiver) = corvette_media_bridge::switch_channel();
        let forward = tokio::spawn(forward_switches(toggles.clone(), bridge_names(), sender));
        drop(receiver);
        toggles
            .set_enabled("front", false, "test")
            .await
            .expect("front turns off");
        tokio::time::timeout(Duration::from_secs(5), forward)
            .await
            .expect("the forwarder ends once the bridge receiver is gone")
            .expect("the forwarder does not panic");
    }

    #[test]
    fn the_process_end_summaries_and_panic_lines_land_under_the_process() {
        let ((), captured) = startup::captured_during(|| {
            announce_component_ended("api server", "panicked");
            announce_component_ended("media bridge", "serving ended with Served");
            announce_bridge_deadline();
            announce_drain_panic("media bridge");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        for (level, sentence) in [
            (
                corvette_log::Level::Info,
                "api server ended first: panicked",
            ),
            (
                corvette_log::Level::Info,
                "media bridge ended first: serving ended with Served",
            ),
            (
                corvette_log::Level::Warn,
                "media bridge drain exceeded its deadline",
            ),
            (
                corvette_log::Level::Error,
                "media bridge panicked during the drain",
            ),
        ] {
            assert!(
                captured.contains(&(level, corvette_log::Component::Nvr, sentence.to_string())),
                "no nvr {level:?} triple for: {sentence}: {captured:?}"
            );
        }
    }
}
