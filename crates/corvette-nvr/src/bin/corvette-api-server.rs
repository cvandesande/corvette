//! Entrypoint: binds the Unix socket named by `CORVETTE_API_SOCKET` and serves until
//! termination. The `reset-password` and `list-users` subcommands act before serving.

use corvette_nvr::api_server::activity::{
    ACTIVITY_BACKING_ENV, ActivityBacking, DEFAULT_MEDIA_ROOT, MEDIA_ROOT_ENV,
};
use corvette_nvr::api_server::auth::wiring::{IdentitySetup, operator_subcommand};
use corvette_nvr::api_server::config::{
    CONFIG_ADDR_ENV, ConfigSource, DEFAULT_CACHE_TTL, DEFAULT_CONFIG_ADDR,
};
use corvette_nvr::api_server::database::{DB_PATH_ENV, DEFAULT_DB_PATH};
use corvette_nvr::api_server::detection::DETECTION_SOCKET_ENV;
use corvette_nvr::api_server::recordings::{DEFAULT_INDEX_PATH, INDEX_PATH_ENV};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT, SOCKET_PATH_ENV};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const BIN: &str = "corvette-api-server";

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = operator_subcommand(BIN, &args).await {
        return code;
    }
    let Ok(socket_path) = std::env::var(SOCKET_PATH_ENV) else {
        eprintln!("{BIN}: {SOCKET_PATH_ENV} is not set; it must name the Unix socket to listen on");
        return std::process::ExitCode::FAILURE;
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
                eprintln!("{BIN}: {reason}");
                return std::process::ExitCode::FAILURE;
            }
        };
    let setup = match IdentitySetup::from_env() {
        Ok(setup) => setup,
        Err(reason) => {
            eprintln!("{BIN}: {reason}");
            return std::process::ExitCode::FAILURE;
        }
    };
    setup.seed_store(Path::new(&db_path));
    let config = Arc::new(ConfigSource::new(config_addr, DEFAULT_CACHE_TTL));
    let server = match ApiServer::bind(
        Path::new(&socket_path),
        CONNECTION_TIMEOUT,
        config,
        Path::new(&db_path),
    ) {
        Ok(server) => {
            let server = server
                .with_media_root(Path::new(&media_root))
                .with_index_path(Path::new(&index_path))
                .with_activity_backing(activity_backing)
                .with_identity(setup.identity)
                .with_proxy_depth(setup.proxy_depth);
            match std::env::var(DETECTION_SOCKET_ENV) {
                Ok(path) => server.with_detection_socket(PathBuf::from(path)),
                Err(_env_not_set) => server,
            }
        }
        Err(err) => {
            eprintln!("{BIN}: failed to bind {socket_path}: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };

    server.serve_until(shutdown_signal()).await;
    std::process::ExitCode::SUCCESS
}

async fn shutdown_signal() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
        }
        Err(_) => {
            // No SIGTERM on this platform: stop on Ctrl-C alone.
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
