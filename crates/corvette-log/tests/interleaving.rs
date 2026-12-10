use corvette_log::Component;
use std::process::{Command, Stdio};

const THREAD_COUNT: usize = 8;
const LINES_PER_THREAD: usize = 200;
const FILLER: usize = 220;
const LINE_BYTES: usize = 25 + 2 + FILLER;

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

#[test]
fn concurrent_long_lines_reach_a_pipe_whole_and_unmixed() {
    if std::env::var_os("CORVETTE_LOG_CHILD").is_some() {
        std::thread::scope(|scope| {
            for number in 0..THREAD_COUNT {
                scope.spawn(move || {
                    let filler = "y".repeat(FILLER);
                    for _ in 0..LINES_PER_THREAD {
                        corvette_log::info(Component::Storage, format!("m{number}{filler}"));
                    }
                });
            }
        });
        std::process::exit(0);
    }
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .arg("--exact")
        .arg("concurrent_long_lines_reach_a_pipe_whole_and_unmixed")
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
    let lines: Vec<&[u8]> = payload.split(|byte| *byte == b'\n').collect();
    assert_eq!(lines.len(), THREAD_COUNT * LINES_PER_THREAD);
    let mut counts = [0_usize; THREAD_COUNT];
    for line in lines {
        assert_eq!(line.len(), LINE_BYTES, "every line must arrive whole");
        assert!(clock_field(&line[..8]));
        assert_eq!(&line[8..25], b" INFO  storage   ".as_slice());
        assert_eq!(line[25], b'm');
        let marker = line[26].wrapping_sub(b'0') as usize;
        assert!(
            marker < THREAD_COUNT,
            "line {line:?} carries no thread marker"
        );
        assert!(line[27..].iter().all(|byte| *byte == b'y'));
        counts[marker] += 1;
    }
    assert_eq!(counts, [LINES_PER_THREAD; THREAD_COUNT]);
}
