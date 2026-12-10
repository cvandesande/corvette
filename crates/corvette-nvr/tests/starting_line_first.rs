// The process announces itself as its very first log line, before any config load can fail.
use std::process::Command;

fn nvr_without_api_socket(config: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_corvette-nvr"))
        .arg(config)
        .env_remove("CORVETTE_API_SOCKET")
        .output()
        .expect("the binary runs");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn first_line(stderr: &str) -> &str {
    stderr
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| panic!("the binary logged nothing to stderr: [{stderr}]"))
}

#[test]
fn the_first_log_line_names_the_process_version_and_commit() {
    let stderr = nvr_without_api_socket("/nonexistent/camera-config.toml");
    let first = first_line(&stderr);
    assert!(
        first.contains("INFO  nvr")
            && first.contains("starting ")
            && first.contains("corvette-nvr")
            && first.contains(" commit "),
        "the first line must be the starting line: [{first}]"
    );
}

// logging.md: the start line went out before the config could raise any level, and everything
// the silent config hides is gone; the bind failure proves the config was read and errors show.
#[test]
fn a_config_at_error_level_leaves_the_startup_silent_after_the_start_line() {
    let dir = std::env::temp_dir().join(format!(
        "corvette-nvr-silent-startup-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir created");
    let config = dir.join("quiet.toml");
    std::fs::write(
        &config,
        "worker_socket = \"/s\"\nlabels = \"l.txt\"\ndeadline_ms = 100\n\
         [media]\nrtsp_bind = \"127.0.0.1:8554\"\nfmp4_ws_bind = \"127.0.0.1:8890\"\nhls_bind = \"127.0.0.1:8891\"\n\
         [log]\nlevel = \"error\"\n\
         [[cameras]]\nname = \"a\"\nwidth = 640\nheight = 480\nfps = 5\nenabled = false\n",
    )
    .expect("config written");
    let output = Command::new(env!("CARGO_BIN_EXE_corvette-nvr"))
        .env(
            "CORVETTE_API_SOCKET",
            dir.join("no-such-dir").join("api.sock"),
        )
        .args([
            "--config",
            &config.display().to_string(),
            "--ffmpeg",
            "/bin/false",
            "--socket",
            &dir.join("service.sock").display().to_string(),
            "--ipc-socket",
            &dir.join("ipc.sock").display().to_string(),
            "--restream-address",
            "127.0.0.1:8554",
            "--dial-only",
        ])
        .output()
        .expect("the binary runs");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let first = first_line(&stderr);
    assert!(
        first.contains("INFO  nvr") && first.contains("starting "),
        "the start line stays: [{first}]"
    );
    let rest = &stderr[first.len()..];
    assert!(
        !rest.contains("INFO "),
        "nothing after the start line appears at info: [{stderr}]"
    );
    assert!(
        rest.contains("failed to bind") && rest.contains("ERROR api "),
        "the bind failure proves the config was read and answers under component api: [{stderr}]"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
