#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::missing_asserts_for_indexing,
    clippy::let_underscore_must_use,
    clippy::arithmetic_side_effects
)]

pub mod config;
pub mod coverage;
pub mod disk_free;
pub mod event_consumer;
pub mod expiry;
pub mod fmp4;
pub mod gate;
pub mod gate_pass;
pub mod hls;
pub mod index;
pub mod parameter_sets;
pub mod piece_walk;
pub mod pressure;
pub mod record_config;
pub mod record_role;
pub mod recorder;
pub mod recovery;
pub mod restream_provider;
pub mod review_picture;
pub mod review_transitions;
pub mod reviews;
pub mod rtp_clock;
pub mod shutdown;
pub mod staging_move;
pub mod startup;
pub mod strip_expiry;
pub mod supervise;
pub mod utc;
pub mod ws_repackager;

use config::{CameraSpec, Config};
use corvette_rtsp_client::client::Client;
use hls::MultiCameraHlsStore;
use restream_provider::MultiCameraProvider;
use std::collections::HashMap;
use std::sync::Arc;
use supervise::{Supervised, log_event};
use ws_repackager::{Fmp4Camera, MultiCameraFmp4Store};

/// An accepted switch of one camera registration: start it when `enabled` is true, release it when false.
#[derive(Clone, Debug)]
pub struct CameraSwitch {
    pub camera: String,
    pub enabled: bool,
}

#[derive(Default)]
pub struct CameraControl {
    pub off_at_boot: Vec<String>,
    pub switches: Option<CameraSwitchReceiver>,
}

impl std::fmt::Debug for CameraControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraControl")
            .field("off_at_boot", &self.off_at_boot)
            .field("switches_present", &self.switches.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct CameraSwitchSender(tokio::sync::mpsc::UnboundedSender<CameraSwitch>);

impl std::fmt::Debug for CameraSwitchSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraSwitchSender").finish_non_exhaustive()
    }
}

impl CameraSwitchSender {
    /// Delivers one switch to the bridge's camera loop; false once that loop is gone.
    #[must_use]
    pub fn set(&self, camera: &str, enabled: bool) -> bool {
        self.0
            .send(CameraSwitch {
                camera: camera.to_owned(),
                enabled,
            })
            .is_ok()
    }
}

pub type CameraSwitchReceiver = tokio::sync::mpsc::UnboundedReceiver<CameraSwitch>;

#[must_use]
pub fn switch_channel() -> (CameraSwitchSender, CameraSwitchReceiver) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    (CameraSwitchSender(sender), receiver)
}

#[derive(Debug)]
pub struct RecordUnit {
    pub supervised: Supervised,
    pub settled: tokio::sync::watch::Receiver<bool>, // flips when the record role finalizes its open piece
}

#[derive(Debug)]
pub struct RunningCamera {
    pub client: Arc<Client>,
    pub restream_feed: Supervised,
    pub fmp4_repackage: Supervised,
    pub hls_segment: Supervised,
    pub record: Option<RecordUnit>,
}

struct CameraRoles<'a> {
    provider: &'a Arc<MultiCameraProvider>,
    hls_store: &'a Arc<MultiCameraHlsStore>,
    recording: Option<&'a Arc<record_role::RecordingRuntime>>,
    stop: &'a shutdown::Shutdown,
}

fn spawn_camera_roles(
    camera: &CameraSpec,
    client: &Arc<Client>,
    roles: &CameraRoles<'_>,
    fmp4_camera: &Fmp4Camera,
    camera_stop: shutdown::Shutdown,
) -> RunningCamera {
    let name = camera.name.clone();

    let restream_feed = {
        let name = name.clone();
        let client = Arc::clone(client);
        let provider = Arc::clone(roles.provider);
        supervise::spawn_supervised_with(format!("{name}/restream-feed"), {
            move || {
                restream_provider::run_restream_feed(
                    name.clone(),
                    client.subscribe(),
                    Arc::clone(&provider),
                )
            }
        })
    };

    let fmp4_repackage = {
        let client = Arc::clone(client);
        let camera = fmp4_camera.clone();
        supervise::spawn_supervised_with(format!("{name}/fmp4-repackage"), {
            move || ws_repackager::run_fmp4_repackage(camera.clone(), client.subscribe())
        })
    };

    let hls_segment = {
        let client = Arc::clone(client);
        let hls_store = Arc::clone(roles.hls_store);
        supervise::spawn_supervised_with(format!("{name}/hls-segment"), {
            move || hls::run_hls_segment(name.clone(), client.subscribe(), Arc::clone(&hls_store))
        })
    };

    let record = roles.recording.and_then(|runtime| {
        runtime
            .maybe_spawn_record(&camera.name, client, roles.stop, camera_stop)
            .map(|(supervised, settled)| RecordUnit {
                supervised,
                settled,
            })
    });

    log_event(
        &camera.name,
        "camera-started",
        format_args!("host={}", camera.host),
    );
    RunningCamera {
        client: Arc::clone(client),
        restream_feed,
        fmp4_repackage,
        hls_segment,
        record,
    }
}

struct CameraHandle {
    camera_stop: shutdown::ShutdownTrigger,
    running: RunningCamera,
}

/// Dials one camera and spawns its roles from its stored spec: the same path at boot and on every accepted on; the returned handle owns the roles and the per-camera stop.
fn dial_camera(
    camera: &CameraSpec,
    fmp4_camera: &Fmp4Camera,
    roles: &CameraRoles<'_>,
) -> CameraHandle {
    let client = Arc::new(Client::new(camera.to_camera_config()));
    let (camera_stop, watched) = shutdown::Shutdown::channel();
    let running = spawn_camera_roles(camera, &client, roles, fmp4_camera, watched);
    CameraHandle {
        camera_stop,
        running,
    }
}

/// Applies one accepted switch to the handle table: off releases the roles through the stop drain's per-camera path after the open piece settles, on dials from the stored spec if not already running. Spawns and releases one camera's tasks; a name no spec holds is logged and ignored.
async fn apply_switch(
    handles: &mut HashMap<String, CameraHandle>,
    specs: &HashMap<String, (CameraSpec, Fmp4Camera)>,
    roles: &CameraRoles<'_>,
    switch: CameraSwitch,
) {
    if switch.enabled {
        if handles.contains_key(&switch.camera) {
            return;
        }
        let Some((camera, fmp4_camera)) = specs.get(&switch.camera) else {
            log_event(
                &switch.camera,
                "switch-unknown-camera",
                "no registration of this name is configured",
            );
            return;
        };
        handles.insert(
            switch.camera.clone(),
            dial_camera(camera, fmp4_camera, roles),
        );
        return;
    }
    let Some(handle) = handles.remove(&switch.camera) else {
        return;
    };
    handle.camera_stop.trigger();
    if tokio::time::timeout(
        shutdown::SHUTDOWN_DEADLINE,
        shutdown::stop_running_camera(handle.running),
    )
    .await
    .is_err()
    {
        log_event(
            &switch.camera,
            "switch-off-settle-timeout",
            "the open piece did not settle; the roles and connection were released by the drop anyway",
        );
    }
    roles.hls_store.clear_window(&switch.camera);
    if let Some((_, fmp4_camera)) = specs.get(&switch.camera) {
        fmp4_camera.forget_init();
    }
    if let Some(runtime) = roles.recording {
        runtime.close_reviews_at_switch_off(&switch.camera);
    }
}

/// # Errors
pub async fn start(
    config: Config,
    stop: shutdown::Shutdown,
) -> std::io::Result<impl std::future::Future<Output = shutdown::BridgeExit>> {
    let mut hls_store = MultiCameraHlsStore::default();
    for camera in &config.cameras {
        hls_store.register(&camera.name);
    }
    start_with_recording(
        config,
        None,
        Arc::new(hls_store),
        stop,
        CameraControl::default(),
    )
    .await
}

/// Spawns the configured events consumer against the recording index, or `None` when no events socket is set or no recording runtime backs it.
fn spawn_event_consumer_if_configured(
    recording: Option<&Arc<record_role::RecordingRuntime>>,
    stop: &shutdown::Shutdown,
) -> Option<tokio::task::JoinHandle<()>> {
    let (socket, transport) = std::env::var_os(event_consumer::EVENTS_SOCKET_ENV_VAR)
        .map(|socket| (socket, event_consumer::Transport::EventsHttp))
        .or_else(|| {
            std::env::var_os(event_consumer::TRACK_EVENTS_SOCKET_ENV_VAR)
                .map(|socket| (socket, event_consumer::Transport::TrackEvents))
        })?;
    let Some(runtime) = recording else {
        log_event(
            "events",
            "track-events-socket-unbacked",
            "no recording index to write events to",
        );
        return None;
    };
    Some(runtime.spawn_event_consumer(std::path::PathBuf::from(socket), transport, stop))
}

/// Starts the camera units, the recording runtime and the three serving sockets, ending with the exit reason.
///
/// `hls_store` must already hold [`hls::MultiCameraHlsStore::register`]ed entries for every
/// camera in `config`; a camera missing from it ends its segment task with a logged refusal.
///
/// # Errors
///
/// Returns an error if a listener fails to bind.
pub async fn start_with_recording(
    config: Config,
    recording: Option<Arc<record_role::RecordingRuntime>>,
    hls_store: Arc<MultiCameraHlsStore>,
    stop: shutdown::Shutdown,
    control: CameraControl,
) -> std::io::Result<impl std::future::Future<Output = shutdown::BridgeExit>> {
    if let Some(runtime) = &recording {
        runtime.warn_unknown_cameras(config.cameras.iter().map(|camera| camera.name.as_str()));
    }
    let mut provider = MultiCameraProvider::default();
    for camera in &config.cameras {
        provider.register(&camera.name);
    }
    let provider = Arc::new(provider);
    let (fmp4_store, fmp4_handles) =
        MultiCameraFmp4Store::new(config.cameras.iter().map(|camera| camera.name.clone()));
    let fmp4_store = Arc::new(fmp4_store);

    let mut specs = HashMap::with_capacity(config.cameras.len());
    let mut handles = HashMap::with_capacity(config.cameras.len());
    {
        let roles = CameraRoles {
            provider: &provider,
            hls_store: &hls_store,
            recording: recording.as_ref(),
            stop: &stop,
        };
        for (camera, fmp4_camera) in config.cameras.iter().zip(fmp4_handles) {
            specs.insert(camera.name.clone(), (camera.clone(), fmp4_camera.clone()));
            if !control.off_at_boot.contains(&camera.name) {
                let dialed = dial_camera(camera, &fmp4_camera, &roles);
                handles.insert(camera.name.clone(), dialed);
            }
        }
    }
    supervise::note_startup_done();

    let events = spawn_event_consumer_if_configured(recording.as_ref(), &stop);

    let rtsp_server = rtsp_restream::RtspServer::bind(config.rtsp_bind_addr).await?;
    let fmp4_ws_server = ws_repackager::Fmp4WsServer::bind(config.fmp4_ws_bind_addr).await?;
    let hls_server = hls::HlsServer::bind(config.hls_bind_addr).await?;
    let mut switches = control.switches;
    let role_provider = Arc::clone(&provider);
    let role_hls_store = Arc::clone(&hls_store);
    // Only a weak reference lives in the loop: the stop drain needs the last strong count to join the index writer.
    let role_recording = recording.as_ref().map(std::sync::Arc::downgrade);
    let role_stop = stop.clone();
    let listener = async move {
        let mut fmp4_ws_task = tokio::spawn(fmp4_ws_server.serve(fmp4_store));
        let mut hls_task = tokio::spawn(hls_server.serve(hls_store));
        let serve = rtsp_server.serve(provider as Arc<dyn rtsp_restream::StreamProvider>);
        tokio::pin!(serve);
        loop {
            tokio::select! {
                switch = async {
                    match switches.as_mut() {
                        Some(receiver) => receiver.recv().await,
                        None => std::future::pending::<Option<CameraSwitch>>().await,
                    }
                } => {
                    match switch {
                        Some(switch) => {
                            let recording_runtime =
                                role_recording.as_ref().and_then(std::sync::Weak::upgrade);
                            let roles = CameraRoles {
                                provider: &role_provider,
                                hls_store: &role_hls_store,
                                recording: recording_runtime.as_ref(),
                                stop: &role_stop,
                            };
                            apply_switch(&mut handles, &specs, &roles, switch).await;
                        }
                        None => switches = None,
                    }
                }
                () = &mut serve => {
                    return shutdown::BridgeExit::Served;
                }
                joined = &mut fmp4_ws_task => {
                    let join_error = joined.expect_err("the fMP4-WS listener task never returns Ok");
                    std::panic::resume_unwind(join_error.into_panic());
                }
                joined = &mut hls_task => {
                    let join_error = joined.expect_err("the HLS listener task never returns Ok");
                    std::panic::resume_unwind(join_error.into_panic());
                }
                () = stop.wait() => {
                    fmp4_ws_task.abort(); // best effort: an aborted listener closes its socket on the runtime's next poll, so a connecting client may briefly still land
                    hls_task.abort();
                    let running: Vec<RunningCamera> = handles
                        .into_values()
                        .map(|handle| handle.running)
                        .collect();
                    let drained = tokio::time::timeout(
                        shutdown::SHUTDOWN_DEADLINE,
                        shutdown::drain_for_stop(running, recording, events),
                    )
                    .await;
                    return match drained {
                        Ok(()) => shutdown::BridgeExit::Stopped,
                        Err(_elapsed) => shutdown::BridgeExit::DeadlineExceeded,
                    };
                }
            }
        }
    };

    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvette_log::{Component, Level};
    use std::net::{IpAddr, Ipv4Addr};

    struct Fixture {
        provider: Arc<MultiCameraProvider>,
        hls_store: Arc<MultiCameraHlsStore>,
        stop: shutdown::Shutdown,
    }

    impl Fixture {
        fn new() -> Self {
            let (_trigger, stop) = shutdown::Shutdown::channel();
            Self {
                provider: Arc::new(MultiCameraProvider::default()),
                hls_store: Arc::new(MultiCameraHlsStore::default()),
                stop,
            }
        }

        fn roles(&self) -> CameraRoles<'_> {
            CameraRoles {
                provider: &self.provider,
                hls_store: &self.hls_store,
                recording: None,
                stop: &self.stop,
            }
        }
    }

    fn parked(name: &str) -> Supervised {
        let name = name.to_owned();
        supervise::spawn_supervised_with(name, std::future::pending::<()>)
    }

    #[test]
    fn a_switch_on_for_a_name_no_spec_holds_logs_a_cameras_warn() {
        let fixture = Fixture::new();
        let ((), triples) = supervise::captured_during(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for one switch")
                .block_on(async {
                    let specs: HashMap<String, (CameraSpec, Fmp4Camera)> = HashMap::new();
                    let mut handles: HashMap<String, CameraHandle> = HashMap::new();
                    apply_switch(
                        &mut handles,
                        &specs,
                        &fixture.roles(),
                        CameraSwitch {
                            camera: "ghost".to_owned(),
                            enabled: true,
                        },
                    )
                    .await;
                    assert!(handles.is_empty(), "an unknown name dials nothing");
                });
        });
        assert!(
            !triples.is_empty(),
            "capture caught nothing; the count below would be vacuous"
        );
        let refused = (
            Level::Warn,
            Component::Cameras,
            "ghost: switch-unknown-camera no registration of this name is configured".to_string(),
        );
        assert_eq!(
            triples.iter().filter(|line| *line == &refused).count(),
            1,
            "the switch that found no registration logs once: {triples:?}"
        );
    }

    #[test]
    fn a_switch_off_whose_open_piece_never_settles_logs_a_cameras_warn() {
        let fixture = Fixture::new();
        let ((), triples) = supervise::captured_during(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .expect("a paused runtime for one settle deadline")
                .block_on(async {
                    let spec = CameraSpec {
                        name: "settle".to_owned(),
                        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        port: 1,
                        path: "/live".to_owned(),
                        username: String::new(),
                        password: String::new(),
                        channel_capacity: None,
                    };
                    let (_settled, settled) = tokio::sync::watch::channel(false);
                    let running = RunningCamera {
                        client: Arc::new(Client::new(spec.to_camera_config())),
                        restream_feed: parked("settle/restream-feed"),
                        fmp4_repackage: parked("settle/fmp4-repackage"),
                        hls_segment: parked("settle/hls-segment"),
                        record: Some(RecordUnit {
                            supervised: parked("settle/record"),
                            settled,
                        }),
                    };
                    let (camera_stop, _watched) = shutdown::Shutdown::channel();
                    let mut handles: HashMap<String, CameraHandle> = HashMap::new();
                    handles.insert(
                        "settle".to_owned(),
                        CameraHandle {
                            camera_stop,
                            running,
                        },
                    );
                    let specs: HashMap<String, (CameraSpec, Fmp4Camera)> = HashMap::new();
                    apply_switch(
                        &mut handles,
                        &specs,
                        &fixture.roles(),
                        CameraSwitch {
                            camera: "settle".to_owned(),
                            enabled: false,
                        },
                    )
                    .await;
                    assert!(handles.is_empty(), "the off switch took the handle out");
                });
        });
        assert!(
            !triples.is_empty(),
            "capture caught nothing; the count below would be vacuous"
        );
        let timeout_line = (
            Level::Warn,
            Component::Cameras,
            "settle: switch-off-settle-timeout the open piece did not settle; the roles and connection were released by the drop anyway".to_string(),
        );
        assert_eq!(
            triples.iter().filter(|line| *line == &timeout_line).count(),
            1,
            "the settle deadline logs once: {triples:?}"
        );
    }
}
