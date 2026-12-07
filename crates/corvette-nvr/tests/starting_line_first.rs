// The process announces itself as its very first log line, before any config load can fail.
use std::process::Command;

#[test]
fn the_first_log_line_names_the_process_version_and_commit() {
    let output = Command::new(env!("CARGO_BIN_EXE_corvette-nvr"))
        .arg("/nonexistent/camera-config.toml")
        .env_remove("CORVETTE_API_SOCKET")
        .output()
        .expect("the binary runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first = stderr
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_else(|| panic!("the binary logged nothing to stderr: [{stderr}]"));
    assert!(
        first.contains("event=starting")
            && first.contains("name=corvette-nvr")
            && first.contains("version=")
            && first.contains("commit="),
        "the first line must be the starting line: [{first}]"
    );
}
