//! Entrypoint: reads the camera file once, owns the process's one signal handler, and hands every component's configuration to the library wiring.
#![forbid(unsafe_code)]

use corvette_log::Component;
use corvette_media_bridge::record_role::RecordingRuntime;
use corvette_nvr::api_server::activity::MEDIA_ROOT_ENV;
use corvette_nvr::api_server::auth::wiring::{IdentitySetup, operator_subcommand};
use corvette_nvr::api_server::config::{CONFIG_ADDR_ENV, ConfigSource, DEFAULT_CONFIG_ADDR};
use corvette_nvr::api_server::database::{DB_PATH_ENV, DEFAULT_DB_PATH};
use corvette_nvr::api_server::detection::DETECTION_SOCKET_ENV;
use corvette_nvr::api_server::recordings::{DEFAULT_INDEX_PATH, INDEX_PATH_ENV};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT, SOCKET_PATH_ENV};
use corvette_nvr::detect_service::Invocation;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::watch;

const FORCED_EXIT_CODE: i32 = 1;
const BIN: &str = "corvette-nvr";

#[tokio::main]
async fn main() -> ExitCode {
    corvette_nvr::startup::announce_start();
    let command_args: Vec<String> = std::env::args().collect();
    if let Some(code) = operator_subcommand(BIN, &command_args).await {
        return code;
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let env_socket = std::env::var_os("CORVETTE_DETECTION_SOCKET");
    let env_ipc_socket = std::env::var_os("CORVETTE_IPC_SOCKET");
    let camera_path = match corvette_nvr::detect_service::parse(
        &args,
        env_socket.as_deref(),
        env_ipc_socket.as_deref(),
    ) {
        Ok(Invocation::Serve(options)) => options.config.clone(),
        Ok(Invocation::Help | Invocation::Probe { .. }) | Err(_) => {
            return corvette_nvr::detect_service::run(
                &args,
                env_socket.as_deref(),
                env_ipc_socket.as_deref(),
                secret_lookup,
            );
        }
    };
    let (camera_file, camera_text) = match load_camera_file(&camera_path) {
        Ok(loaded) => loaded,
        Err(err) => {
            corvette_log::error(Component::Nvr, format_args!("{err}"));
            return ExitCode::FAILURE;
        }
    };
    corvette_nvr::startup::apply_levels(&camera_file.log);
    let (record, index) = index_setup(&camera_text);
    let mqtt = match corvette_nvr::mqtt_source::settings(&camera_file, &secret_lookup) {
        Ok(mqtt) => mqtt,
        Err(reason) => {
            corvette_log::error(Component::Nvr, format_args!("{reason}"));
            return ExitCode::FAILURE;
        }
    };
    warn_mqtt_commands_without_login(&camera_file);
    // The one signal handler goes up before any socket exists: a stop during startup still drains.
    let (first_stop_tx, first_stop_rx) = watch::channel(false);
    if let Err(err) = watch_stop_signals(first_stop_tx) {
        corvette_log::error(
            Component::Nvr,
            format_args!("cannot watch stop signals: {err}"),
        );
        return ExitCode::FAILURE;
    }
    let bridge_config =
        match corvette_nvr::bridge_source::bridge_config(&camera_file, &secret_lookup) {
            Ok(config) => config,
            Err(err) => {
                corvette_log::error(Component::Nvr, format_args!("{err}"));
                return ExitCode::FAILURE;
            }
        };
    let mut hls_store = corvette_media_bridge::hls::MultiCameraHlsStore::default();
    for camera in &bridge_config.cameras {
        hls_store.register(&camera.name);
    }
    let hls_store = Arc::new(hls_store);
    let stills = window_stills(&camera_file, Arc::clone(&hls_store));
    let Some(api) = api_server(&camera_file, record.as_ref(), &index, Arc::clone(&stills)) else {
        return ExitCode::FAILURE;
    };
    let Ok(recording) = record_setup() else {
        return ExitCode::FAILURE;
    };
    let (bridge_boot_off, bridge_switch_names) = bridge_boot_switches(&camera_file, &args, &index);

    let (review_transitions, review_store) = review_picture_wiring(recording.as_deref());
    let outcome = corvette_nvr::run(
        corvette_nvr::Components {
            api,
            bridge_config,
            bridge_hls_store: Arc::clone(&hls_store),
            bridge_recording: recording,
            bridge_boot_off,
            bridge_switch_names,
            review_transitions,
            window_stills: Arc::clone(&stills),
            detect_args: enabled_state(args, &index),
            detect_env_socket: env_socket,
            detect_env_ipc_socket: env_ipc_socket,
            mqtt,
            review_store,
            public_url: camera_file.web.as_ref().map(|web| web.public_url.clone()),
        },
        corvette_nvr::wait_flag(first_stop_rx),
    )
    .await;
    match outcome {
        Ok(outcome) => outcome.exit,
        Err(err) => {
            corvette_log::error(Component::Nvr, format_args!("failed to start: {err}"));
            if let Ok(socket_path) = std::env::var(SOCKET_PATH_ENV) {
                std::fs::remove_file(socket_path).ok();
            }
            ExitCode::FAILURE
        }
    }
}

fn secret_lookup(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

fn warn_mqtt_commands_without_login(camera_file: &corvette_nvr::detect::Config) {
    if camera_file
        .mqtt
        .as_ref()
        .is_some_and(|mqtt| mqtt.enabled && mqtt.commands_without_login())
    {
        corvette_log::warn(
            Component::Mqtt,
            format_args!(
                "commands are on without a username: anyone reaching the broker can switch cameras off"
            ),
        );
    }
}

fn index_setup(
    camera_text: &str,
) -> (
    Option<corvette_media_bridge::record_config::RecordConfig>,
    PathBuf,
) {
    let record = camera_file_record(camera_text);
    let index = index_path_choice(std::env::var(INDEX_PATH_ENV).ok(), record.as_ref());
    (record, index)
}

/// The recording index path, resolved once: the env value wins when set, then the camera
/// file's resolved index path, then the built-in default.
fn index_path_choice(
    env_value: Option<String>,
    record: Option<&corvette_media_bridge::record_config::RecordConfig>,
) -> PathBuf {
    env_value
        .map(PathBuf::from)
        .or_else(|| record.and_then(|record| record.storage.index_db_path()))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_INDEX_PATH))
}

fn state_path_from(index_path: &Path) -> PathBuf {
    corvette_nvr::detect::state_path_in(index_path.parent().unwrap_or_else(|| Path::new(".")))
}

/// The detection arguments with the switch state file added when absent, handed to the detection role as it starts.
fn enabled_state(mut args: Vec<OsString>, index_path: &Path) -> Vec<OsString> {
    if !args.iter().any(|arg| arg == "--enabled-state") {
        args.push("--enabled-state".into());
        args.push(state_path_from(index_path).into());
    }
    args
}

fn enabled_state_path(args: &[OsString], index_path: &Path) -> PathBuf {
    args.iter()
        .position(|arg| arg == "--enabled-state")
        .and_then(|position| args.get(position.saturating_add(1)))
        .map_or_else(|| state_path_from(index_path), PathBuf::from)
}

/// What the bridge needs from the switch state before startup: the registrations to hold quiet, and which bridge registrations each camera's switch drives. An unreadable state file is fail-closed here too, matching the detection service. This is where the startup switch value is settled for every camera, so the startup line naming the cameras that start on and off is logged here, once.
fn bridge_boot_switches(
    camera_file: &corvette_nvr::detect::Config,
    args: &[OsString],
    index_path: &Path,
) -> (Vec<String>, std::collections::HashMap<String, Vec<String>>) {
    let states =
        match corvette_nvr::detect::read_enabled_state(&enabled_state_path(args, index_path)) {
            corvette_nvr::detect::EnabledState::States(states) => Some(states),
            corvette_nvr::detect::EnabledState::Missing => Some(std::collections::BTreeMap::new()),
            corvette_nvr::detect::EnabledState::Unreadable(reason) => {
                corvette_log::warn(
                    Component::Cameras,
                    format_args!("switch state unreadable, every camera starts off: {reason}"),
                );
                None
            }
        };
    let (on, off) = corvette_nvr::bridge_source::boot_switches(camera_file, states.as_ref());
    corvette_nvr::startup::announce_cameras(&on, &off);
    (
        corvette_nvr::bridge_source::off_at_boot(camera_file, states.as_ref()),
        corvette_nvr::bridge_source::camera_registrations(camera_file),
    )
}

/// The review wiring the recording runtime owns: its transition receiver if one remains, and the storage root plus per-camera alert labels pictures are written under.
fn review_picture_wiring(
    recording: Option<&RecordingRuntime>,
) -> (
    Option<corvette_media_bridge::review_transitions::ReviewReceiver>,
    Option<corvette_nvr::ReviewStore>,
) {
    let Some(runtime) = recording else {
        return (None, None);
    };
    let transitions = runtime.take_review_transition_receiver();
    let alert_labels = runtime
        .review_settings()
        .iter()
        .map(|(camera, review)| (camera.clone(), review.alert_labels.clone()))
        .collect();
    (
        transitions,
        Some((runtime.storage_root().to_path_buf(), alert_labels)),
    )
}

/// Reads the camera file once with the loader's message; a parse failure becomes the
/// path plus a rule, so no startup refusal quotes a line of the file.
fn load_camera_file(path: &Path) -> Result<(corvette_nvr::detect::Config, String), String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|error| format!("{} is not valid UTF-8: {error}", path.display()))?;
    let config = corvette_nvr::detect::Config::from_toml(text).map_err(|error| match error {
        corvette_nvr::detect::ConfigError::Syntax { .. } => {
            format!("{}: invalid TOML", path.display())
        }
        corvette_nvr::detect::ConfigError::Field { .. } => {
            format!("{}: {error}", path.display())
        }
    })?;
    Ok((config, text.to_owned()))
}

/// The camera file's record view; a rejected record rule is logged and read as absent,
/// leaving the defaults to stand for this reader.
fn camera_file_record(text: &str) -> Option<corvette_media_bridge::record_config::RecordConfig> {
    match corvette_media_bridge::record_config::parse(text) {
        Ok(record) => Some(record),
        Err(err) => {
            corvette_log::warn(Component::Nvr, format_args!("{err}"));
            None
        }
    }
}

/// The directory the API reads media from and its supplying source: the environment value, else the camera file's block path; `None` leaves the server default, the index path's parent.
fn media_root_choice(
    env_value: Option<String>,
    block_path: Option<&Path>,
) -> Option<(PathBuf, &'static str)> {
    if let Some(root) = env_value {
        return Some((PathBuf::from(root), MEDIA_ROOT_ENV));
    }
    block_path.map(|root| (root.to_owned(), "storage.block.path"))
}

/// The still source for the live window: one decode arm per camera, the bridge store as
/// the byte source.
fn window_stills(
    camera_file: &corvette_nvr::detect::Config,
    hls_store: Arc<corvette_media_bridge::hls::MultiCameraHlsStore>,
) -> Arc<corvette_nvr::api_server::window_still::WindowStills> {
    let decode = camera_file
        .cameras
        .iter()
        .map(|camera| {
            (
                camera.name.clone(),
                corvette_nvr::api_server::window_still::DecodeArm {
                    decode: camera.decode,
                    render_node: camera.render_node.clone(),
                },
            )
        })
        .collect();
    Arc::new(corvette_nvr::api_server::window_still::WindowStills::new(
        Path::new(corvette_nvr::api_server::range_still::DEFAULT_PROGRAM),
        corvette_nvr::api_server::window_still::FRESH_WINDOW,
        corvette_nvr::api_server::window_still::DECODE_DEADLINE,
        decode,
        corvette_nvr::api_server::window_still::bridge_picture_source(hls_store),
    ))
}

fn api_server(
    camera_file: &corvette_nvr::detect::Config,
    record: Option<&corvette_media_bridge::record_config::RecordConfig>,
    index_path: &Path,
    window_stills: Arc<corvette_nvr::api_server::window_still::WindowStills>,
) -> Option<ApiServer> {
    let Ok(socket_path) = std::env::var(SOCKET_PATH_ENV) else {
        corvette_log::error(
            Component::Nvr,
            format_args!("{SOCKET_PATH_ENV} is not set; it must name the Unix socket to listen on"),
        );
        return None;
    };
    let config_addr =
        std::env::var(CONFIG_ADDR_ENV).unwrap_or_else(|_| DEFAULT_CONFIG_ADDR.to_owned());
    let db_path = std::env::var(DB_PATH_ENV).unwrap_or_else(|_| DEFAULT_DB_PATH.to_owned());
    let env_media_root = std::env::var(MEDIA_ROOT_ENV).ok();
    let block_path = record.and_then(|record| record.storage.block_path.clone());
    let saved = if env_media_root.is_some() {
        corvette_media_bridge::record_config::Saved::default()
    } else {
        record.map_or_else(
            corvette_media_bridge::record_config::Saved::default,
            |record| record.saved,
        )
    };
    let media_root = media_root_choice(env_media_root, block_path.as_deref());
    if let Some((root, source)) = &media_root {
        corvette_log::info(
            Component::Nvr,
            format_args!("media root {} supplied by {source}", root.display()),
        );
    }
    let setup = match IdentitySetup::from_env() {
        Ok(setup) => setup,
        Err(reason) => {
            corvette_log::error(Component::Nvr, format_args!("{reason}"));
            return None;
        }
    };
    setup.seed_store(Path::new(&db_path));
    let api_config = corvette_nvr::api_source::from_camera_file(camera_file);
    let config = Arc::new(
        ConfigSource::with_config(api_config, config_addr)
            .with_enabled_state_path(state_path_from(index_path)),
    );
    let server = match ApiServer::bind(
        Path::new(&socket_path),
        CONNECTION_TIMEOUT,
        config,
        Path::new(&db_path),
    ) {
        Ok(server) => {
            let server = server
                .with_index_path(index_path)
                .with_identity(setup.identity)
                .with_proxy_depth(setup.proxy_depth)
                .with_saved_shares(u64::from(saved.max_percent), u64::from(saved.warn_percent))
                .with_window_stills(window_stills);
            match media_root {
                Some((root, _source)) => server.with_media_root(&root),
                None => server,
            }
        }
        Err(err) => {
            corvette_log::error(
                Component::Api,
                format_args!("failed to bind {socket_path}: {err}"),
            );
            return None;
        }
    };
    Some(match std::env::var(DETECTION_SOCKET_ENV) {
        Ok(path) => server.with_detection_socket(PathBuf::from(path)),
        Err(_env_not_set) => server,
    })
}

fn record_setup() -> Result<Option<Arc<RecordingRuntime>>, ()> {
    let record = match corvette_media_bridge::record_config::load_from_env() {
        Ok(record) => record,
        Err(err) => {
            corvette_log::error(Component::Nvr, format_args!("{err}"));
            return Err(());
        }
    };
    let Some(record) = record else {
        return Ok(None);
    };
    for warning in &record.warnings {
        corvette_log::warn(Component::Nvr, format_args!("{warning}"));
    }
    match corvette_media_bridge::record_role::prepare(&record) {
        Ok(runtime) => Ok(runtime.map(Arc::new)),
        Err(err) => {
            corvette_log::error(Component::Nvr, format_args!("{err}"));
            Err(())
        }
    }
}

/// Resolves the drain on the first SIGTERM or SIGINT, and exits nonzero on a second one, mid-drain, for an operator who needs the process gone now.
fn watch_stop_signals(stop: watch::Sender<bool>) -> std::io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        stop.send(true).ok();
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        corvette_log::warn(Component::Nvr, "second stop signal; exiting immediately");
        std::process::exit(FORCED_EXIT_CODE);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_media_root_wins_over_the_camera_file_block_path() {
        let (root, source) = media_root_choice(
            Some("/env/media".to_owned()),
            Some(Path::new("/media/corvette")),
        )
        .expect("environment value supplied");
        assert_eq!(root, PathBuf::from("/env/media"));
        assert_eq!(source, MEDIA_ROOT_ENV);
    }

    #[test]
    fn the_camera_file_block_path_is_used_when_the_environment_is_unset() {
        let (root, source) =
            media_root_choice(None, Some(Path::new("/media/corvette"))).expect("block path");
        assert_eq!(root, PathBuf::from("/media/corvette"));
        assert_eq!(source, "storage.block.path");
    }

    #[test]
    fn neither_source_leaves_the_media_directory_to_the_server_default() {
        assert!(media_root_choice(None, None).is_none());
    }

    #[test]
    fn a_block_path_with_a_trailing_slash_is_kept_as_written() {
        let (root, source) =
            media_root_choice(None, Some(Path::new("/media/corvette/"))).expect("block path");
        assert_eq!(root.display().to_string(), "/media/corvette/");
        assert_eq!(source, "storage.block.path");
    }

    fn parsed_record(tail: &str) -> corvette_media_bridge::record_config::RecordConfig {
        let text = format!("[[cameras]]\nname = \"front\"\n{tail}");
        corvette_media_bridge::record_config::parse(&text).expect("the record parser accepts it")
    }

    #[test]
    fn the_index_path_environment_value_wins_over_the_camera_file() {
        let record = parsed_record("[storage.index]\ndir = \"/srv/index\"\n");
        let path = index_path_choice(Some("/env/index.sqlite".to_owned()), Some(&record));
        assert_eq!(path, PathBuf::from("/env/index.sqlite"));
    }

    #[test]
    fn a_set_index_dir_moves_the_index_path_to_it() {
        let record = parsed_record(
            "[storage.block]\npath = \"/media/corvette\"\n[storage.index]\ndir = \"/srv/index\"\n",
        );
        let path = index_path_choice(None, Some(&record));
        assert_eq!(path, PathBuf::from("/srv/index/index.sqlite"));
    }

    #[test]
    fn an_unset_index_dir_keeps_the_index_in_the_media_directory() {
        let record = parsed_record("[storage.block]\npath = \"/media/corvette\"\n");
        let path = index_path_choice(None, Some(&record));
        assert_eq!(path, PathBuf::from("/media/corvette/index.sqlite"));
        let state = state_path_from(&path);
        assert_eq!(state, PathBuf::from("/media/corvette/enabled-state.json"));
    }

    #[test]
    fn the_index_path_falls_back_to_the_default_when_the_file_names_no_dir() {
        let record = parsed_record("");
        let path = index_path_choice(None, Some(&record));
        assert_eq!(path, PathBuf::from(DEFAULT_INDEX_PATH));
        let path = index_path_choice(None, None);
        assert_eq!(path, PathBuf::from(DEFAULT_INDEX_PATH));
    }

    #[test]
    fn an_explicit_enabled_state_argument_still_wins() {
        let explicit = vec![
            OsString::from("--enabled-state"),
            OsString::from("/elsewhere/state.json"),
        ];
        let path = enabled_state_path(&explicit, Path::new("/srv/index/index.sqlite"));
        assert_eq!(path, PathBuf::from("/elsewhere/state.json"));
        let args = enabled_state(vec![], Path::new("/srv/index/index.sqlite"));
        assert_eq!(
            enabled_state_path(&args, Path::new("/srv/index/index.sqlite")),
            PathBuf::from("/srv/index/enabled-state.json")
        );
    }
}
