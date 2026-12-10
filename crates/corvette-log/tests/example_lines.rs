use corvette_log::Component;
use std::process::{Command, Stdio};

fn clock_field(bytes: &[u8]) -> bool {
    bytes.len() == 8
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b':'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
        && bytes[5] == b':'
        && bytes[6].is_ascii_digit()
        && bytes[7].is_ascii_digit()
}

fn child_lines(test_name: &str) -> Vec<Vec<u8>> {
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .arg("--exact")
        .arg(test_name)
        .env("CORVETTE_LOG_CHILD", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn the test child");
    assert!(output.status.success(), "child failed: {}", output.status);
    assert_eq!(
        output.stderr.last(),
        Some(&b'\n'),
        "stderr must end with a newline"
    );
    let payload = &output.stderr[..output.stderr.len() - 1];
    payload
        .split(|byte| *byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect()
}

const EXPECTED_TAILS: &[&str] = &[
    " INFO  recorder  checked 34,306 files in 17 s; nothing to repair",
    " INFO  cameras   on: front, back   off: living",
    " WARN  mqtt      no still picture yet for front",
    " INFO  rtsp      front: reconnect attempt 3",
    " INFO  nvr       starting 2026-12-09: corvette-nvr 0.4.0 commit 9f3c2ab",
];

#[test]
fn every_design_example_line_is_written_byte_for_byte() {
    if std::env::var_os("CORVETTE_LOG_CHILD").is_some() {
        corvette_log::info(
            Component::Recorder,
            "checked 34,306 files in 17 s; nothing to repair",
        );
        corvette_log::info(Component::Cameras, "on: front, back   off: living");
        corvette_log::warn(Component::Mqtt, "no still picture yet for front");
        corvette_log::info(Component::Rtsp, "front: reconnect attempt 3");
        corvette_log::info(
            Component::Nvr,
            "starting 2026-12-09: corvette-nvr 0.4.0 commit 9f3c2ab",
        );
        std::process::exit(0);
    }
    let lines = child_lines("every_design_example_line_is_written_byte_for_byte");
    assert_eq!(lines.len(), EXPECTED_TAILS.len());
    for (line, tail) in lines.iter().zip(EXPECTED_TAILS) {
        assert!(
            clock_field(&line[..8]),
            "line {line:?} must open with HH:MM:SS"
        );
        assert_eq!(
            &line[8..],
            tail.as_bytes(),
            "time-stripped line must match byte for byte"
        );
    }
}

#[test]
fn a_newline_inside_a_message_becomes_a_single_space() {
    if std::env::var_os("CORVETTE_LOG_CHILD").is_some() {
        corvette_log::info(Component::Scrub, "scan began\nended at once");
        std::process::exit(0);
    }
    let lines = child_lines("a_newline_inside_a_message_becomes_a_single_space");
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert!(clock_field(&line[..8]));
    assert_eq!(
        &line[8..],
        b" INFO  scrub     scan began ended at once".as_slice()
    );
}
