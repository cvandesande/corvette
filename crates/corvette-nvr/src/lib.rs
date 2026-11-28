//! One process running the API server, the media bridge and the detection service under one ordered drain.
#![forbid(unsafe_code)]

pub mod api_source;
pub mod bridge_source;

use std::ffi::OsString;
use std::future::Future;
use std::process::ExitCode;
use std::sync::Arc;

use corvette_api_server::ApiServer;
use corvette_media_bridge::shutdown::BridgeExit;
use corvette_media_bridge::{config, record_role, shutdown};
use tokio::sync::watch;

pub struct Components {
    pub api: ApiServer,
    pub bridge_config: config::Config,
    pub bridge_recording: Option<Arc<record_role::RecordingRuntime>>,
    pub detect_args: Vec<OsString>,
    pub detect_env_socket: Option<OsString>,
    pub detect_env_ipc_socket: Option<OsString>,
}

impl std::fmt::Debug for Components {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Components").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct Outcome {
    pub ended_first: Option<&'static str>,
    pub exit: ExitCode,
}

#[must_use]
pub fn force_dial_only(mut args: Vec<OsString>) -> Vec<OsString> {
    let flag = OsString::from("--dial-only");
    if !args.contains(&flag) {
        args.push(flag);
    }
    args
}

pub async fn wait_flag(mut flag: watch::Receiver<bool>) {
    while !*flag.borrow_and_update() {
        if flag.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Starts the three components and serves until `first_stop` resolves or one of the three ends on its own.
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
    let mut api_task = tokio::spawn(components.api.serve_until(wait_flag(api_stop_rx)));
    let bridge = corvette_media_bridge::start_with_recording(
        components.bridge_config,
        components.bridge_recording,
        bridge_stop,
    )
    .await?;
    let mut bridge_task = tokio::spawn(bridge);
    let (done_tx, mut done_rx) = tokio::sync::mpsc::channel(1);
    let (detect_ready_tx, detect_ready_rx) = tokio::sync::oneshot::channel();
    let detect_args = components.detect_args;
    let detect_env_socket = components.detect_env_socket;
    let detect_env_ipc_socket = components.detect_env_ipc_socket;
    std::thread::spawn(move || {
        let secret_lookup =
            |name: &str| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned());
        let code = corvette_detect_service::run_until_with_ready(
            &detect_args,
            detect_env_socket.as_deref(),
            detect_env_ipc_socket.as_deref(),
            secret_lookup,
            detect_stop_rx,
            Some(detect_ready_tx),
        );
        let _ = done_tx.blocking_send(code);
    });
    let _detect_handle = detect_ready_rx.await.ok();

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
