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

struct Case {
    message: String,
    sentence: String,
}

fn cases() -> Vec<Case> {
    let spaced = "five ".repeat(80);
    let acute = "é";
    vec![
        Case {
            message: "u".repeat(279),
            sentence: "u".repeat(279),
        },
        Case {
            message: "u".repeat(280),
            sentence: "u".repeat(280),
        },
        Case {
            message: "u".repeat(281),
            sentence: "u".repeat(281),
        },
        Case {
            message: "u".repeat(300),
            sentence: "u".repeat(300),
        },
        Case {
            message: "a".repeat(280) + " " + &"b".repeat(20),
            sentence: "a".repeat(280) + " \u{2026} (cut 21 bytes)",
        },
        Case {
            message: spaced,
            sentence: "five ".repeat(55) + "five" + " \u{2026} (cut 121 bytes)",
        },
        Case {
            message: "w".repeat(300) + " x",
            sentence: "w".repeat(281) + " \u{2026} (cut 21 bytes)",
        },
        Case {
            message: "s".repeat(250) + " " + &"t".repeat(60),
            sentence: "s".repeat(250) + " \u{2026} (cut 61 bytes)",
        },
        Case {
            message: "ww".to_string() + &acute.repeat(200),
            sentence: "ww".to_string() + &acute.repeat(139) + " \u{2026} (cut 122 bytes)",
        },
        Case {
            message: "w".to_string() + &acute.repeat(200),
            sentence: "w".to_string() + &acute.repeat(140) + " \u{2026} (cut 120 bytes)",
        },
    ]
}

#[test]
fn sentences_over_300_bytes_are_cut_at_the_last_whole_word_at_280_or_before() {
    if std::env::var_os("CORVETTE_LOG_CHILD").is_some() {
        for case in cases() {
            corvette_log::info(Component::Gate, case.message);
        }
        std::process::exit(0);
    }
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .arg("--exact")
        .arg("sentences_over_300_bytes_are_cut_at_the_last_whole_word_at_280_or_before")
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
    let wanted = cases();
    assert_eq!(lines.len(), wanted.len());
    for (line, case) in lines.iter().zip(&wanted) {
        assert!(
            clock_field(&line[..8]),
            "line {line:?} must open with HH:MM:SS"
        );
        std::str::from_utf8(line).expect("every written line is valid UTF-8");
        assert_eq!(
            &line[25..],
            case.sentence.as_bytes(),
            "sentence columns must match exactly"
        );
        assert_eq!(&line[8..25], b" INFO  gate      ".as_slice());
    }
}
