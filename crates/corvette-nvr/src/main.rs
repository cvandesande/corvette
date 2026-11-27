//! Entrypoint: loads each component's own configuration, owns the process's one signal handler, and hands everything to the library wiring.
#![forbid(unsafe_code)]

use corvette_api_server::activity::{
    ACTIVITY_BACKING_ENV, ActivityBacking, DEFAULT_MEDIA_ROOT, MEDIA_ROOT_ENV,
};
use corvette_api_server::config::{
    CONFIG_ADDR_ENV, ConfigSource, DEFAULT_CACHE_TTL, DEFAULT_CONFIG_ADDR,
};
use corvette_api_server::database::{DB_PATH_ENV, DEFAULT_DB_PATH};
use corvette_api_server::detection::DETECTION_SOCKET_ENV;
use corvette_api_server::recordings::{DEFAULT_INDEX_PATH, INDEX_PATH_ENV};
use corvette_api_server::{ApiServer, CONNECTION_TIMEOUT, SOCKET_PATH_ENV};
use corvette_detect_service::Invocation;
use corvette_media_bridge::record_role::RecordingRuntime;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use tokio::sync::watch;

const FORCED_EXIT_CODE: i32 = 1;

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let env_socket = std::env::var_os("CORVETTE_DETECTION_SOCKET");
    let env_ipc_socket = std::env::var_os("CORVETTE_IPC_SOCKET");
    if !matches!(
        corvette_detect_service::parse(&args, env_socket.as_deref(), env_ipc_socket.as_deref()),
        Ok(Invocation::Serve(_))
    ) {
        return corvette_detect_service::run(
            &args,
            env_socket.as_deref(),
            env_ipc_socket.as_deref(),
            secret_lookup,
        );
    }
    // The one signal handler goes up before any socket exists: a stop during startup still drains.
    let (first_stop_tx, first_stop_rx) = watch::channel(false);
    if let Err(err) = watch_stop_signals(first_stop_tx) {
        eprintln!("corvette-nvr: cannot watch stop signals: {err}");
        return ExitCode::FAILURE;
    }
    let Some(api) = api_server() else {
        return ExitCode::FAILURE;
    };
    let bridge_config = match corvette_media_bridge::config::load_from_env() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("corvette-nvr: {err}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(recording) = record_setup() else {
        return ExitCode::FAILURE;
    };

    let outcome = corvette_nvr::run(
        corvette_nvr::Components {
            api,
            bridge_config,
            bridge_recording: recording,
            // The worker lives in its own container: the NVR binary owns the flag, not the operator.
            detect_args: corvette_nvr::force_dial_only(args),
            detect_env_socket: env_socket,
            detect_env_ipc_socket: env_ipc_socket,
        },
        corvette_nvr::wait_flag(first_stop_rx),
    )
    .await;
    match outcome {
        Ok(outcome) => outcome.exit,
        Err(err) => {
            eprintln!("corvette-nvr: failed to start: {err}");
            if let Ok(socket_path) = std::env::var(SOCKET_PATH_ENV) {
                let _ = std::fs::remove_file(socket_path);
            }
            ExitCode::FAILURE
        }
    }
}

fn secret_lookup(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

fn api_server() -> Option<ApiServer> {
    let Ok(socket_path) = std::env::var(SOCKET_PATH_ENV) else {
        eprintln!(
            "corvette-nvr: {SOCKET_PATH_ENV} is not set; it must name the Unix socket to listen on"
        );
        return None;
    };
    let config_addr =
        std::env::var(CONFIG_ADDR_ENV).unwrap_or_else(|_| DEFAULT_CONFIG_ADDR.to_owned());
    let db_path = std::env::var(DB_PATH_ENV).unwrap_or_else(|_| DEFAULT_DB_PATH.to_owned());
    let index_path =
        std::env::var(INDEX_PATH_ENV).unwrap_or_else(|_| DEFAULT_INDEX_PATH.to_owned());
    let media_root =
        std::env::var(MEDIA_ROOT_ENV).unwrap_or_else(|_| DEFAULT_MEDIA_ROOT.to_owned());
    let activity_backing =
        match ActivityBacking::from_setting(std::env::var(ACTIVITY_BACKING_ENV).ok().as_deref()) {
            Ok(backing) => backing,
            Err(reason) => {
                eprintln!("corvette-nvr: {reason}");
                return None;
            }
        };
    let config = Arc::new(ConfigSource::new(config_addr, DEFAULT_CACHE_TTL));
    let server = match ApiServer::bind(
        Path::new(&socket_path),
        CONNECTION_TIMEOUT,
        config,
        Path::new(&db_path),
    ) {
        Ok(server) => server
            .with_media_root(Path::new(&media_root))
            .with_index_path(Path::new(&index_path))
            .with_activity_backing(activity_backing),
        Err(err) => {
            eprintln!("corvette-nvr: failed to bind {socket_path}: {err}");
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
            eprintln!("corvette-nvr: {err}");
            return Err(());
        }
    };
    let Some(record) = record else {
        return Ok(None);
    };
    for warning in &record.warnings {
        eprintln!("corvette-nvr: {warning}");
    }
    match corvette_media_bridge::record_role::prepare(&record) {
        Ok(runtime) => Ok(runtime.map(Arc::new)),
        Err(err) => {
            eprintln!("corvette-nvr: {err}");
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
        let _ = stop.send(true);
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        eprintln!("corvette-nvr: second stop signal; exiting immediately");
        std::process::exit(FORCED_EXIT_CODE);
    });
    Ok(())
}
