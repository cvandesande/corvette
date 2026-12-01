//! Entrypoint: binds the Unix socket named by `CORVETTE_API_SOCKET` and serves
//! until the process is asked to terminate (issue #4 A2, A3). The `reset-password`
//! and `list-users` subcommands act on the stored users before any serving.

use corvette_nvr::api_server::activity::{
    ACTIVITY_BACKING_ENV, ActivityBacking, DEFAULT_MEDIA_ROOT, MEDIA_ROOT_ENV,
};
use corvette_nvr::api_server::auth::hash;
use corvette_nvr::api_server::auth::identity::{
    IDENTITY_ENV, IdentityMode, IdentityState, PREVIOUS_SESSION_KEY_ENV,
};
use corvette_nvr::api_server::auth::import::{counts_line, import_frigate_users};
use corvette_nvr::api_server::auth::rate_limit::{PROXY_DEPTH_ENV, proxy_depth_from_setting};
use corvette_nvr::api_server::auth::recovery::{self, RecoveryError};
use corvette_nvr::api_server::auth::session::SigningKey;
use corvette_nvr::api_server::auth::store::{AUTH_DIR_ENV, StoreError};
use corvette_nvr::api_server::config::{
    CONFIG_ADDR_ENV, ConfigSource, DEFAULT_CACHE_TTL, DEFAULT_CONFIG_ADDR,
};
use corvette_nvr::api_server::database::{DB_PATH_ENV, DEFAULT_DB_PATH};
use corvette_nvr::api_server::detection::DETECTION_SOCKET_ENV;
use corvette_nvr::api_server::recordings::{DEFAULT_INDEX_PATH, INDEX_PATH_ENV};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT, SOCKET_PATH_ENV};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("reset-password") => return reset_password_command(&args).await,
        Some("list-users") => return list_users_command(&args),
        _ => {}
    }
    let Ok(socket_path) = std::env::var(SOCKET_PATH_ENV) else {
        eprintln!(
            "corvette-api-server: {SOCKET_PATH_ENV} is not set; it must name the Unix socket to listen on"
        );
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
                eprintln!("corvette-api-server: {reason}");
                return std::process::ExitCode::FAILURE;
            }
        };
    let auth_identity = match std::env::var(IDENTITY_ENV) {
        Err(_env_not_set) => IdentityMode::Headers,
        Ok(value) => match IdentityMode::parse(&value) {
            Ok(mode) => mode,
            Err(reason) => {
                eprintln!("corvette-api-server: {reason}");
                return std::process::ExitCode::FAILURE;
            }
        },
    };
    let proxy_depth = match proxy_depth_from_setting(std::env::var(PROXY_DEPTH_ENV).ok().as_deref())
    {
        Ok(depth) => depth,
        Err(reason) => {
            eprintln!("corvette-api-server: {reason}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let auth_dir = std::env::var(AUTH_DIR_ENV).ok();
    let identity = match IdentityState::open(auth_identity, auth_dir.as_deref().map(Path::new)) {
        Ok(identity) => identity,
        Err(reason) => {
            eprintln!("corvette-api-server: {reason}");
            return std::process::ExitCode::FAILURE;
        }
    };
    let identity = match std::env::var(PREVIOUS_SESSION_KEY_ENV) {
        Err(_env_not_set) => identity,
        Ok(text) => {
            let Some(key) = SigningKey::from_hex(&text) else {
                eprintln!(
                    "corvette-api-server: {PREVIOUS_SESSION_KEY_ENV} must be a signing key as hex; remove it to sign with the stored key alone"
                );
                return std::process::ExitCode::FAILURE;
            };
            identity.with_previous_key(key)
        }
    };
    if let Some(store) = identity.store() {
        let frigate_db = Path::new(&db_path);
        if frigate_db.exists() && store.users().is_ok_and(|users| users.is_empty()) {
            eprintln!("{}", counts_line(&import_frigate_users(frigate_db, store)));
        }
    }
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
                .with_identity(identity)
                .with_proxy_depth(proxy_depth);
            match std::env::var(DETECTION_SOCKET_ENV) {
                Ok(path) => server.with_detection_socket(PathBuf::from(path)),
                Err(_env_not_set) => server,
            }
        }
        Err(err) => {
            eprintln!("corvette-api-server: failed to bind {socket_path}: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };

    server.serve_until(shutdown_signal()).await;
    std::process::ExitCode::SUCCESS
}

async fn reset_password_command(args: &[String]) -> std::process::ExitCode {
    if args.len() != 3 {
        eprintln!("corvette-api-server: reset-password needs one user name");
        return std::process::ExitCode::from(2);
    }
    let user = args[2].as_str();
    let Some(dir) = auth_dir_or_refuse() else {
        return std::process::ExitCode::from(2);
    };
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) => {
            eprintln!("corvette-api-server: the password read from standard input is empty");
            return std::process::ExitCode::from(4);
        }
        Ok(_) => {}
        Err(err) => {
            eprintln!("corvette-api-server: read standard input: {err}");
            return std::process::ExitCode::from(1);
        }
    }
    let body = line.strip_suffix('\n').unwrap_or(&line);
    let password = body.strip_suffix('\r').unwrap_or(body);
    if password.is_empty() {
        eprintln!("corvette-api-server: the password read from standard input is empty");
        return std::process::ExitCode::from(4);
    }
    if password.chars().count() < hash::MIN_PASSWORD_LEN {
        eprintln!(
            "corvette-api-server: password shorter than {} characters",
            hash::MIN_PASSWORD_LEN
        );
        return std::process::ExitCode::from(4);
    }
    match recovery::reset_password(Path::new(&dir), user, password).await {
        Ok(()) => {
            println!("password updated for {user}");
            std::process::ExitCode::SUCCESS
        }
        Err(err) => report_recovery_error(err),
    }
}

fn list_users_command(args: &[String]) -> std::process::ExitCode {
    if args.len() != 2 {
        eprintln!("corvette-api-server: list-users takes no arguments");
        return std::process::ExitCode::from(2);
    }
    let Some(dir) = auth_dir_or_refuse() else {
        return std::process::ExitCode::from(2);
    };
    match recovery::list_users(Path::new(&dir)) {
        Ok(users) => {
            for user in &users {
                println!("{} {}", user.name, user.role);
            }
            std::process::ExitCode::SUCCESS
        }
        Err(err) => report_recovery_error(err),
    }
}

fn auth_dir_or_refuse() -> Option<String> {
    match std::env::var(AUTH_DIR_ENV) {
        Ok(dir) => Some(dir),
        Err(_env_not_set) => {
            eprintln!("corvette-api-server: {AUTH_DIR_ENV} is not set; it names the store folder");
            None
        }
    }
}

fn report_recovery_error(err: RecoveryError) -> std::process::ExitCode {
    match err {
        RecoveryError::NotInitialised(path) => {
            eprintln!("corvette-api-server: {path} is missing; this command creates no store");
            std::process::ExitCode::from(2)
        }
        RecoveryError::Store(StoreError::NoSuchUser(name)) => {
            eprintln!("corvette-api-server: no user {name} in the store");
            std::process::ExitCode::from(3)
        }
        other => {
            eprintln!("corvette-api-server: {other}");
            std::process::ExitCode::from(1)
        }
    }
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
