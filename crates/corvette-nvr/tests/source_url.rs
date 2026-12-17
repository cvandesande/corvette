use std::cell::RefCell;

use corvette_nvr::detect::{
    StreamAddressError, StreamKind, StreamSource, mode_readable_beyond_owner, resolve_stream_url,
};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

fn source(username: &str, secret_env: Option<&str>) -> StreamSource {
    StreamSource {
        host: "cam.example".to_owned(),
        port: 554,
        path: "/live".to_owned(),
        username: username.to_owned(),
        password: None,
        secret_env: secret_env.map(str::to_owned),
        secret_file: None,
    }
}

const CANARY: &str = "p@ss:wor/d 1";
const CANARY_ENCODED: &str = "p%40ss%3Awor%2Fd%201";
const VARIABLE: &str = "CAM_FRONT_SECRET";

enum Outcome {
    Address(&'static str),
    Refusal(&'static str),
}

struct Row {
    camera: &'static str,
    kind: StreamKind,
    host: &'static str,
    port: u32,
    path: &'static str,
    username: &'static str,
    secret_env: Option<&'static str>,
    secret_value: Option<&'static str>,
    outcome: Outcome,
}

fn stream(row: &Row) -> StreamSource {
    StreamSource {
        host: row.host.to_owned(),
        port: row.port,
        path: row.path.to_owned(),
        username: row.username.to_owned(),
        password: None,
        secret_env: row.secret_env.map(str::to_owned),
        secret_file: None,
    }
}

fn lookup(row: &Row) -> impl Fn(&str) -> Option<String> + '_ {
    move |name: &str| {
        if row.secret_env == Some(name) {
            row.secret_value.map(str::to_owned)
        } else {
            Some(CANARY.to_owned())
        }
    }
}

fn rows() -> Vec<Row> {
    vec![
        Row {
            camera: "front",
            kind: StreamKind::Main,
            host: "cam.example",
            port: 554,
            path: "/live",
            username: "admin",
            secret_env: Some(VARIABLE),
            secret_value: Some(CANARY),
            outcome: Outcome::Address("rtsp://admin:p%40ss%3Awor%2Fd%201@cam.example:554/live"),
        },
        Row {
            camera: "front",
            kind: StreamKind::Sub,
            host: "cam.example",
            port: 8554,
            path: "/sub",
            username: "front.cam-1_x2",
            secret_env: None,
            secret_value: None,
            outcome: Outcome::Address("rtsp://front.cam-1_x2@cam.example:8554/sub"),
        },
        Row {
            camera: "back",
            kind: StreamKind::Main,
            host: "cam.example",
            port: 554,
            path: "/",
            username: "café",
            secret_env: None,
            secret_value: None,
            outcome: Outcome::Address("rtsp://caf%C3%A9@cam.example:554/"),
        },
        Row {
            camera: "back",
            kind: StreamKind::Sub,
            host: "cam.example",
            port: 554,
            path: "/media",
            username: "user",
            secret_env: Some(VARIABLE),
            secret_value: Some("pw1"),
            outcome: Outcome::Address("rtsp://user:pw1@cam.example:554/media"),
        },
        Row {
            camera: "back",
            kind: StreamKind::Main,
            host: "cam.example",
            port: 554,
            path: "/live",
            username: "",
            secret_env: None,
            secret_value: None,
            outcome: Outcome::Address("rtsp://cam.example:554/live"),
        },
        Row {
            camera: "front",
            kind: StreamKind::Main,
            host: "cam.example",
            port: 554,
            path: "/live",
            username: "admin",
            secret_env: Some(VARIABLE),
            secret_value: None,
            outcome: Outcome::Refusal("camera front: source main: secret_env: variable is not set"),
        },
        Row {
            camera: "front",
            kind: StreamKind::Sub,
            host: "cam.example",
            port: 554,
            path: "/sub",
            username: "admin",
            secret_env: Some(VARIABLE),
            secret_value: Some(""),
            outcome: Outcome::Refusal("camera front: source sub: secret_env: variable is empty"),
        },
    ]
}

#[test]
fn assembled_addresses_and_refusals_match_the_table() {
    for row in rows() {
        let source = stream(&row);
        let result = resolve_stream_url(row.camera, row.kind, &source, lookup(&row));
        match &row.outcome {
            Outcome::Address(want) => {
                let address = result.expect("configured address");
                assert_eq!(*want, address, "camera {}", row.camera);
                assert!(address.starts_with("rtsp://"));
                assert!(address.ends_with(row.path));
            }
            Outcome::Refusal(want) => {
                let error = result.expect_err("refusal");
                assert_eq!(*want, error.to_string());
                assert_no_secret(format!("{error}").as_str());
                assert_no_secret(format!("{error:?}").as_str());
            }
        }
    }
}

fn assert_no_secret(text: &str) {
    assert!(!text.contains(CANARY), "canary in {text}");
    assert!(!text.contains(CANARY_ENCODED), "encoded canary in {text}");
}

#[test]
fn the_password_is_percent_encoded_and_appears_once() {
    let stream = source("admin", Some(VARIABLE));
    let address = resolve_stream_url("front", StreamKind::Main, &stream, |_| {
        Some(CANARY.to_owned())
    })
    .expect("configured address");
    for token in ["%40", "%3A", "%2F", "%20"] {
        assert!(address.contains(token), "missing {token}");
    }
    assert!(!address.contains('+'));
    assert_eq!(1, address.matches(CANARY_ENCODED).count());
    let (userinfo, _host) = address
        .strip_prefix("rtsp://")
        .and_then(|rest| rest.split_once('@'))
        .expect("userinfo");
    let (_user, password) = userinfo.split_once(':').expect("separator");
    for byte in ['@', ':', '/', ' '] {
        assert!(!password.contains(byte), "raw {byte:?} in the userinfo");
    }
    assert!(!userinfo.contains(CANARY));
}

#[test]
fn the_secret_variable_is_looked_up_exactly_once() {
    let names = RefCell::new(Vec::new());
    let stream = source("admin", Some(VARIABLE));
    let address = resolve_stream_url("front", StreamKind::Main, &stream, |name| {
        names.borrow_mut().push(name.to_owned());
        Some(CANARY.to_owned())
    })
    .expect("configured address");
    assert!(address.contains(CANARY_ENCODED));
    assert_eq!(vec![VARIABLE.to_owned()], *names.borrow());
}

#[test]
fn the_refusal_names_camera_kind_and_key() {
    let stream = source("admin", Some("CAM_ABSENT_SECRET"));
    let error = resolve_stream_url("front", StreamKind::Main, &stream, |name| {
        (name != "CAM_ABSENT_SECRET").then(|| CANARY.to_owned())
    })
    .expect_err("refusal");
    assert_eq!(
        StreamAddressError {
            camera: "front".to_owned(),
            kind: StreamKind::Main,
            key: "secret_env",
            rule: "variable is not set".to_owned(),
        },
        error
    );
    assert_no_secret(&error.to_string());
    assert_no_secret(&format!("{error:?}"));
}

fn secret_file_path(tag: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("csrc-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("secret-{tag}"));
    std::fs::write(&path, bytes)?;
    Ok(path)
}

fn file_stream(path: &Path) -> StreamSource {
    StreamSource {
        secret_file: Some(path.display().to_string()),
        ..source("admin", None)
    }
}

fn dials_inline(canary_at_end: &str) -> String {
    format!("rtsp://admin:{CANARY_ENCODED}{canary_at_end}@cam.example:554/live")
}

#[test]
fn inline_password_dials_and_stays_out_of_debug() {
    let stream = StreamSource {
        password: Some(CANARY.to_owned()),
        ..source("admin", None)
    };
    let address =
        resolve_stream_url("front", StreamKind::Main, &stream, |_| None).expect("inline dials");
    assert_eq!(dials_inline(""), address);
    assert_no_secret(&format!("{stream:?}"));
    assert_no_secret(&format!("{stream:#?}"));
}

#[test]
fn secret_file_dials_with_one_trailing_newline_trimmed() {
    let one = secret_file_path("one", format!("{CANARY}\n").as_bytes()).expect("secret file");
    let address = resolve_stream_url("front", StreamKind::Main, &file_stream(&one), |_| None)
        .expect("one newline dials");
    assert_eq!(dials_inline(""), address);
    let two = secret_file_path("two", format!("{CANARY}\n\n").as_bytes()).expect("secret file");
    let address = resolve_stream_url("front", StreamKind::Main, &file_stream(&two), |_| None)
        .expect("two newlines keep one");
    assert_eq!(dials_inline("%0A"), address);
}

#[test]
fn absent_secret_file_refuses_naming_camera_stream_and_key() {
    let missing = std::env::temp_dir().join(format!("csrc-absent-{}", std::process::id()));
    let error = resolve_stream_url("front", StreamKind::Main, &file_stream(&missing), |_| None)
        .expect_err("absent file refuses");
    let shown = error.to_string();
    assert!(shown.contains("camera front"), "{shown}");
    assert!(shown.contains("source main"), "{shown}");
    assert!(shown.contains("secret_file"), "{shown}");
    assert!(shown.contains(&missing.display().to_string()), "{shown}");
    assert_no_secret(&shown);
    assert_no_secret(&format!("{error:?}"));
}

#[test]
fn unreadable_secret_file_refuses_without_its_content() {
    let path = secret_file_path("mode0", CANARY.as_bytes()).expect("secret file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let error = resolve_stream_url("front", StreamKind::Main, &file_stream(&path), |_| None)
        .expect_err("unreadable file refuses");
    assert!(error.to_string().contains("secret_file"));
    assert_no_secret(&error.to_string());
    assert_no_secret(&format!("{error:?}"));
}

#[test]
fn empty_secret_file_refuses() {
    let path = secret_file_path("empty", b"\n").expect("secret file");
    let error = resolve_stream_url("front", StreamKind::Main, &file_stream(&path), |_| None)
        .expect_err("empty trimmed secret refuses");
    assert!(error.to_string().contains("secret_file"));
    assert!(error.to_string().contains("is empty"));
}

#[test]
fn group_or_world_readable_modes_warn_and_owner_only_modes_do_not() {
    let rows = [
        (0o600_u32, false),
        (0o640, true),
        (0o604, true),
        (0o060, true),
    ];
    for (mode, warns) in rows {
        assert_eq!(warns, mode_readable_beyond_owner(mode), "mode {mode:o}");
    }
    for (mode, warns) in [(0o640_u32, true), (0o600, false)] {
        let path = secret_file_path(&format!("perm{mode:o}"), b"x").expect("secret file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        let observed = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(
            warns,
            mode_readable_beyond_owner(observed),
            "real mode {mode:o}"
        );
    }
}
