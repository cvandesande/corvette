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
pub mod review_publisher;
pub mod track;

use std::ffi::OsString;
use std::future::Future;
use std::process::ExitCode;
use std::sync::Arc;

use crate::api_server::ApiServer;
use corvette_media_bridge::shutdown::BridgeExit;
use corvette_media_bridge::{config, record_role, shutdown};
use tokio::sync::watch;

pub struct Components {
    pub api: ApiServer,
    pub bridge_config: config::Config,
    pub bridge_hls_store: Arc<corvette_media_bridge::hls::MultiCameraHlsStore>,
    pub bridge_recording: Option<Arc<record_role::RecordingRuntime>>,
    pub review_transitions: Option<corvette_media_bridge::review_transitions::ReviewReceiver>,
    pub window_stills: Arc<api_server::window_still::WindowStills>,
    pub detect_args: Vec<OsString>,
    pub detect_env_socket: Option<OsString>,
    pub detect_env_ipc_socket: Option<OsString>,
    pub mqtt: Option<crate::mqtt::service::ServiceSettings>,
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
    let window_stills = Arc::clone(&components.window_stills);
    let mut api_task = tokio::spawn(components.api.serve_until(wait_flag(api_stop_rx)));
    let bridge = corvette_media_bridge::start_with_recording(
        components.bridge_config,
        components.bridge_recording,
        components.bridge_hls_store,
        bridge_stop,
    )
    .await?;
    let mut bridge_task = tokio::spawn(bridge);
    let (mut done_rx, detect_ready_rx) = spawn_detection(
        components.detect_args,
        components.detect_env_socket,
        components.detect_env_ipc_socket,
        detect_stop_rx,
    );
    let detect_handle = detect_ready_rx.await.ok();
    let mqtt = start_mqtt(
        components.mqtt,
        detect_handle.as_ref(),
        components.review_transitions,
        &window_stills,
    );

    let mut ended_first: Option<&'static str> = None;
    tokio::select! {
        biased;
        () = first_stop => {}
        joined = &mut api_task => {
            ended_first = Some("api server");
            eprintln!("corvette-nvr: api server ended first: {}", if joined.is_err() { "panicked" } else { "serving ended" });
        }
        joined = &mut bridge_task => {
            ended_first = Some("media bridge");
            let detail =
                joined.map_or_else(|_| "panicked".to_owned(), |exit| format!("serving ended with {exit:?}"));
            eprintln!("corvette-nvr: media bridge ended first: {detail}");
        }
        ended = done_rx.recv() => {
            ended_first = Some("detection service");
            let detail =
                ended.map_or_else(|| "panicked".to_owned(), |code| format!("exit code {code:?}"));
            eprintln!("corvette-nvr: detection service ended first: {detail}");
        }
    }

    let mut clean = ended_first.is_none();
    let _ = api_stop.send(true);
    if api_task.await.is_err() {
        eprintln!("corvette-nvr: api server panicked during the drain");
        clean = false;
    }
    bridge_trigger.trigger();
    match bridge_task.await {
        Ok(BridgeExit::Served | BridgeExit::Stopped) => {}
        Ok(BridgeExit::DeadlineExceeded) => {
            eprintln!("corvette-nvr: media bridge drain exceeded its deadline");
            clean = false;
        }
        Err(_) => {
            eprintln!("corvette-nvr: media bridge panicked during the drain");
            clean = false;
        }
    }
    if let Some(mqtt) = mqtt {
        mqtt.stop().await;
    }
    let hold_ms = std::env::var("CORVETTE_NVR_DRAIN_HOLD_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if hold_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
    }
    let _ = detect_stop.send(true);
    if let Some(code) = done_rx.recv().await {
        if code != ExitCode::SUCCESS {
            clean = false;
        }
    } else {
        if ended_first != Some("detection service") {
            eprintln!("corvette-nvr: detection service panicked");
        }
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
        let _ = done_tx.blocking_send(code);
    });
    (done_rx, detect_ready_rx)
}

struct MqttRun {
    service: crate::mqtt::service::ServiceHandle,
    feed: Option<tokio::task::JoinHandle<()>>,
    enabled: tokio::task::JoinHandle<()>,
    review: Option<review_publisher::ReviewPublisher>,
}

impl MqttRun {
    /// Joins the review publisher, publishes offline within 2 s and ends the feed tasks; the drain calls this before the detection handle is dropped.
    async fn stop(self) {
        if let Some(review) = self.review {
            review.stop().await;
        }
        self.service.stop().await;
        if let Some(feed) = self.feed {
            feed.abort();
        }
        self.enabled.abort();
    }
}

fn start_mqtt(
    settings: Option<crate::mqtt::service::ServiceSettings>,
    handle: Option<&crate::detect_service::DetectionHandle>,
    reviews: Option<corvette_media_bridge::review_transitions::ReviewReceiver>,
    window_stills: &Arc<api_server::window_still::WindowStills>,
) -> Option<MqttRun> {
    let mut settings = settings?;
    let Some(handle) = handle else {
        eprintln!("corvette-nvr: detection did not come up, so the mqtt service did not start");
        return None;
    };
    let live = handle.enabled_snapshot();
    for camera in &mut settings.cameras {
        camera.enabled = live.iter().any(|(name, on)| *name == camera.name && *on);
    }
    let control = std::sync::Arc::new(mqtt_source::DetectionToggle::new(
        handle.clone(),
        tokio::runtime::Handle::current(),
    ));
    let (updates_tx, updates_rx) = tokio::sync::mpsc::channel(STATE_UPDATES_QUEUE);
    let feed = mqtt_source::spawn_track_feed(handle, updates_tx.clone());
    let review = reviews.map(|receiver| {
        review_publisher::spawn(receiver, updates_tx.clone(), Arc::clone(window_stills))
    });
    let enabled = mqtt_source::spawn_enabled_feed(handle, updates_tx);
    Some(MqttRun {
        service: crate::mqtt::service::Service::start(settings, control, updates_rx),
        feed,
        enabled,
        review,
    })
}
