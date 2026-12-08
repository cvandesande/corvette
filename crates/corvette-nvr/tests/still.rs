//! Tests the still route over a fixture window: stub decoder programs, byte fixtures,
//! and a real `ffmpeg` decoding a real H.264 keyframe when one is present.

use corvette_api::ErrorBody;
use corvette_nvr::api_server::config::ConfigSource;
use corvette_nvr::api_server::window_still::{
    DECODE_DEADLINE, DecodeArm, FRESH_WINDOW, PictureBytes, WindowStills,
};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use corvette_nvr::detect::Decode;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as SystemCommand;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::task::JoinHandle;

/// Long enough that every request in one test shares a single config fetch.
const CACHE_TTL: Duration = Duration::from_mins(5);

/// What the picture stub prints: JPEG magic plus a printable marker.
const STUB_JPEG: &[u8] = b"\xFF\xD8\xFF\xE0 stub jpeg body";

/// The window bytes a decode is fed: init followed by the newest finished segment.
const WINDOW_BYTES: &[u8] = b"fixture init and one finished segment";

/// Text a failing stub writes to stderr; it must never reach the client.
const DECODER_DETAIL: &str = "decoder-secret-detail";

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    handle: JoinHandle<()>,
}

impl TestEnv {
    /// A server whose window always holds [`WINDOW_BYTES`] and whose decoders are real `ffmpeg`.
    async fn start(tag: &str) -> Self {
        Self::with_window(tag, Some(WINDOW_BYTES.to_vec()), None).await
    }

    async fn with_window(tag: &str, window: Option<Vec<u8>>, program: Option<&Path>) -> Self {
        Self::with_window_decoded(tag, window, program, HashMap::new(), DECODE_DEADLINE).await
    }

    /// As [`TestEnv::with_window`], with the camera decode table and the decode deadline given.
    async fn with_window_decoded(
        tag: &str,
        window: Option<Vec<u8>>,
        program: Option<&Path>,
        decode: HashMap<String, DecodeArm>,
        decode_deadline: Duration,
    ) -> Self {
        let config_addr = start_config_backing().await;
        Self::build_decoded(tag, &config_addr, window, program, decode, decode_deadline)
    }

    /// Points the configuration source at an address nothing listens on.
    async fn start_refusing_config(tag: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("reserve a dead config address");
        let addr = listener.local_addr().expect("dead config addr").to_string();
        drop(listener);
        Self::build(tag, &addr, Some(WINDOW_BYTES.to_vec()), None)
    }

    fn build(
        tag: &str,
        config_addr: &str,
        window: Option<Vec<u8>>,
        program: Option<&Path>,
    ) -> Self {
        Self::build_decoded(
            tag,
            config_addr,
            window,
            program,
            HashMap::new(),
            DECODE_DEADLINE,
        )
    }

    fn build_decoded(
        tag: &str,
        config_addr: &str,
        window: Option<Vec<u8>>,
        program: Option<&Path>,
        decode: HashMap<String, DecodeArm>,
        decode_deadline: Duration,
    ) -> Self {
        let dir = unique_dir(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test directory");
        let socket = dir.join("api.sock");
        let db_path = dir.join("frigate.db");
        let config = Arc::new(ConfigSource::new(config_addr.to_owned(), CACHE_TTL));
        let source: PictureBytes = Arc::new(move |_camera| window.clone());
        let mut server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &db_path)
            .expect("bind")
            .with_window_stills(Arc::new(WindowStills::new(
                program.unwrap_or_else(|| Path::new("ffmpeg")),
                FRESH_WINDOW,
                decode_deadline,
                decode,
                Arc::clone(&source),
            )));
        if let Some(program) = program {
            server = server.with_ffmpeg_program(program);
        }
        let socket = server.socket_path().to_owned();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            handle,
        }
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    async fn still(&self, role: &str, path: &str) -> Vec<u8> {
        exchange(
            &self.socket,
            &get(
                path,
                &["Remote-User: alice", &format!("Remote-Role: {role}")],
            ),
        )
        .await
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-still-test-{}-{tag}-{id}",
        std::process::id()
    ))
}

fn get(path: &str, headers: &[&str]) -> Vec<u8> {
    let mut request = format!("GET {path} HTTP/1.0\r\n");
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.into_bytes()
}

async fn exchange(socket: &Path, request: &[u8]) -> Vec<u8> {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    stream.write_all(request).await.expect("write");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("read to end");
    response
}

fn http_parts(raw: &[u8]) -> (String, HashMap<String, String>, Vec<u8>) {
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response has no header/body separator");
    let head = &raw[..separator];
    let body = raw[separator + 4..].to_vec();
    let mut lines = std::str::from_utf8(head)
        .expect("response head is ASCII")
        .split("\r\n");
    let status = lines.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    (status, headers, body)
}

fn status_code(status: &str) -> &str {
    status.split_whitespace().nth(1).unwrap_or_default()
}

fn assert_framing(headers: &HashMap<String, String>, content_type: &str, body: &[u8]) {
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some(content_type),
        "Content-Type must be exactly {content_type}"
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(headers.get("connection").map(String::as_str), Some("close"));
    let declared: usize = headers
        .get("content-length")
        .expect("response carries a Content-Length")
        .parse()
        .expect("Content-Length is a number");
    assert_eq!(declared, body.len(), "Content-Length must match the body");
}

fn assert_error_shape(raw: &[u8], status_prefix: &str, code: &str) {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(
        status_code(&status),
        status_prefix,
        "status line {status:?}"
    );
    assert_framing(&headers, "application/json", &body);
    let error: ErrorBody = serde_json::from_slice(&body).expect("body parses as ErrorBody");
    assert_eq!(error.code, code);
}

fn write_stub(tag: &str, body: &str) -> PathBuf {
    let path = unique_dir(tag).join("stub.sh");
    std::fs::create_dir_all(path.parent().expect("stub directory")).expect("stub directory");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    path
}

fn counter_path(tag: &str) -> PathBuf {
    let path = unique_dir(tag).join("runs.txt");
    std::fs::create_dir_all(path.parent().expect("counter directory")).expect("counter dir");
    path
}

fn run_count(counter: &Path) -> usize {
    std::fs::read_to_string(counter).map_or(0, |text| text.matches("run").count())
}

const PRINT_STUB_JPEG: &str = "printf '\\377\\330\\377\\340 stub jpeg body'";

fn ffmpeg_available() -> bool {
    SystemCommand::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn build_real_segment(path: &Path) {
    let status = SystemCommand::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=15:duration=4",
        ])
        .args(["-c:v", "libx264", "-preset", "ultrafast"])
        .args([
            "-f",
            "mp4",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
        ])
        .arg(path)
        .status()
        .expect("run ffmpeg fixture");
    assert!(status.success(), "fixture ffmpeg failed");
}

fn jpeg_dimensions(body: &[u8]) -> (u32, u32) {
    let mut at = 2;
    while at + 9 < body.len() {
        if body[at] != 0xFF {
            at += 1;
            continue;
        }
        let marker = body[at + 1];
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let height = u32::from(u16::from_be_bytes([body[at + 5], body[at + 6]]));
            let width = u32::from(u16::from_be_bytes([body[at + 7], body[at + 8]]));
            return (width, height);
        }
        at += 2 + usize::from(u16::from_be_bytes([body[at + 2], body[at + 3]]));
    }
    panic!("no start-of-frame marker in the JPEG body");
}

/// The backing: answers config requests with the fixture and records every request line.
async fn start_config_backing() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind config backing");
    let addr = listener.local_addr().expect("backing addr").to_string();
    let response = config_response(&fixture_config());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let response = response.clone();
            tokio::spawn(async move {
                let request_line = read_request_line(&mut stream).await;
                if request_line.starts_with("GET /api/config") {
                    let _ = stream.write_all(&response).await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

async fn read_request_line(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = &request[..end];
            let line_end = head
                .windows(2)
                .position(|window| window == b"\r\n")
                .unwrap_or(head.len());
            return String::from_utf8_lossy(&head[..line_end]).into_owned();
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&request).into_owned(),
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
}

fn config_response(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Enables `front`, `back` and `back yard`; disables `living`; `ghost` names no camera.
fn fixture_config() -> String {
    serde_json::json!({
        "auth": { "roles": {
            "admin": [],
            "frontonly": ["front"]
        } },
        "cameras": {
            "front":     { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 704, "height": 576 } },
            "back":      { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 704, "height": 576 } },
            "back yard": { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 704, "height": 576 } },
            "living":    { "enabled": false, "friendly_name": null, "ui": { "order": 0 },
                           "detect": { "width": 640, "height": 480 } }
        }
    })
    .to_string()
}

#[tokio::test]
async fn still_returns_the_captured_picture_and_feeds_it_the_window_bytes() {
    let stdin_file = unique_dir("fed-stdin").join("stdin.bin");
    std::fs::create_dir_all(stdin_file.parent().expect("stdin dir")).expect("stdin dir");
    let stub = write_stub(
        "capture",
        &format!("cat > '{}'\n{PRINT_STUB_JPEG}", stdin_file.display()),
    );
    let env =
        TestEnv::with_window("default-height", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert_framing(&headers, "image/jpeg", &body);
    assert_eq!(body, STUB_JPEG, "the decoder's bytes must arrive unchanged");
    assert_eq!(
        std::fs::read(&stdin_file).expect("stub stdin"),
        WINDOW_BYTES,
        "the decoder was fed the window's bytes on stdin"
    );
    env.finish();
}

#[tokio::test]
async fn the_camera_decode_key_selects_the_vaapi_or_cpu_decoder_arguments() {
    let argv_file = unique_dir("decode-arms").join("argv.txt");
    std::fs::create_dir_all(argv_file.parent().expect("argv dir")).expect("argv dir");
    let stub = write_stub(
        "decode-arms",
        &format!(
            "cat >/dev/null\necho \"$*\" >> '{}'\n{PRINT_STUB_JPEG}",
            argv_file.display()
        ),
    );
    let mut decode = HashMap::new();
    decode.insert(
        "front".to_owned(),
        DecodeArm {
            decode: Decode::Vaapi,
            render_node: "/dev/dri/renderTest".to_owned(),
        },
    );
    decode.insert(
        "back".to_owned(),
        DecodeArm {
            decode: Decode::Cpu,
            render_node: "/dev/dri/renderTest".to_owned(),
        },
    );
    let env = TestEnv::with_window_decoded(
        "decode-arms",
        Some(WINDOW_BYTES.to_vec()),
        Some(&stub),
        decode,
        DECODE_DEADLINE,
    )
    .await;

    for camera in ["front", "back", "back%20yard"] {
        let raw = env
            .still(
                "admin",
                &format!("/corvette/api/v1/cameras/{camera}/still.jpg"),
            )
            .await;
        let (status, _, _) = http_parts(&raw);
        assert_eq!(status_code(&status), "200", "camera {camera}: {status:?}");
    }
    let argv_lines: Vec<String> = std::fs::read_to_string(&argv_file)
        .expect("stub argv")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(argv_lines.len(), 3, "one decoder run per camera");
    let vaapi_args = "-hide_banner -loglevel error -nostdin -hwaccel_flags allow_profile_mismatch -hwaccel vaapi -hwaccel_device /dev/dri/renderTest -hwaccel_output_format vaapi -i pipe:0 -frames:v 1 -vf hwdownload,format=nv12,scale=-2:270 -f image2 -c:v mjpeg -q:v 2 pipe:1";
    let cpu_args = "-hide_banner -loglevel error -nostdin -i pipe:0 -frames:v 1 -vf scale=-2:270 -f image2 -c:v mjpeg -q:v 2 pipe:1";
    assert_eq!(argv_lines[0], vaapi_args, "the vaapi camera's arguments");
    assert_eq!(argv_lines[1], cpu_args, "the cpu camera's arguments");
    assert_eq!(argv_lines[2], cpu_args, "an unlisted camera decodes on cpu");
    env.finish();
}

#[tokio::test]
async fn still_of_a_camera_outside_the_role_answers_not_found() {
    let env = TestEnv::start("outside-role").await;

    let raw = env
        .still("frontonly", "/corvette/api/v1/cameras/back/still.jpg")
        .await;
    assert_error_shape(&raw, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn still_answers_the_same_body_for_an_unknown_camera_and_a_camera_outside_the_role() {
    let env = TestEnv::start("same-404").await;

    let outside_role = env
        .still("frontonly", "/corvette/api/v1/cameras/back/still.jpg")
        .await;
    let unknown_camera = env
        .still("frontonly", "/corvette/api/v1/cameras/ghost/still.jpg")
        .await;

    let (outside_status, _, outside_body) = http_parts(&outside_role);
    let (unknown_status, _, unknown_body) = http_parts(&unknown_camera);
    assert_eq!(
        unknown_status, outside_status,
        "both answers share the status line"
    );
    assert_eq!(
        unknown_body, outside_body,
        "both answers share the body bytes"
    );
    env.finish();
}

#[tokio::test]
async fn still_of_a_camera_that_is_off_answers_no_picture_without_running_the_decoder() {
    let counter = counter_path("off-camera");
    let stub = write_stub(
        "off-camera",
        &format!(
            "cat >/dev/null\necho run >> '{}'\n{PRINT_STUB_JPEG}",
            counter.display()
        ),
    );
    let env = TestEnv::with_window("off-camera", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/living/still.jpg")
        .await;
    assert_error_shape(&raw, "404", "no_picture");
    assert_eq!(
        run_count(&counter),
        0,
        "a camera that is off decodes nothing"
    );
    env.finish();
}

#[tokio::test]
async fn still_requires_an_identity() {
    let env = TestEnv::start("no-identity").await;

    for headers in [
        &["Remote-Role: admin"][..],
        &["Remote-User:", "Remote-Role: admin"][..],
    ] {
        let raw = exchange(
            &env.socket,
            &get("/corvette/api/v1/cameras/front/still.jpg", headers),
        )
        .await;
        assert_error_shape(&raw, "401", "unauthorized");
    }
    env.finish();
}

#[tokio::test]
async fn still_refuses_a_malformed_height_before_running_the_decoder() {
    let counter = counter_path("bad-height");
    let stub = write_stub(
        "bad-height",
        &format!(
            "cat >/dev/null\necho run >> '{}'\n{PRINT_STUB_JPEG}",
            counter.display()
        ),
    );
    let env = TestEnv::with_window("bad-height", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    for query in [
        "height=0",
        "height=577",
        "height=abc",
        "height=",
        "height=+5",
        "height=-1",
        "height=1.5",
        "height=99999999999999999999",
        "width=1",
        "height=5&height=6",
        "height",
        "height=5&",
        "&height=5",
    ] {
        let raw = env
            .still(
                "admin",
                &format!("/corvette/api/v1/cameras/front/still.jpg?{query}"),
            )
            .await;
        assert_error_shape(&raw, "400", "bad_request");
        let (_, _, body) = http_parts(&raw);
        let error: ErrorBody = serde_json::from_slice(&body).expect("error body");
        assert!(
            !error.message.is_empty(),
            "query {query:?} must name a reason"
        );
    }
    assert_eq!(
        run_count(&counter),
        0,
        "a refused height must not run a decoder"
    );
    env.finish();
}

#[tokio::test]
async fn still_refuses_a_malformed_camera_escape_before_running_the_decoder() {
    let counter = counter_path("bad-escape");
    let stub = write_stub(
        "bad-escape",
        &format!(
            "cat >/dev/null\necho run >> '{}'\n{PRINT_STUB_JPEG}",
            counter.display()
        ),
    );
    let env = TestEnv::with_window("bad-escape", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    for segment in ["bad%2", "%zz", "%ff"] {
        let raw = env
            .still(
                "admin",
                &format!("/corvette/api/v1/cameras/{segment}/still.jpg"),
            )
            .await;
        assert_error_shape(&raw, "400", "bad_request");
    }
    assert_eq!(
        run_count(&counter),
        0,
        "a refused escape must not run a decoder"
    );
    env.finish();
}

#[tokio::test]
async fn still_answers_config_unavailable_when_no_configuration_can_be_fetched() {
    let env = TestEnv::start_refusing_config("config-unavailable").await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    assert_error_shape(&raw, "503", "config_unavailable");
    env.finish();
}

#[tokio::test]
async fn still_answers_picture_unavailable_when_the_window_holds_no_segment() {
    let env = TestEnv::with_window("empty-window", None, None).await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    assert_error_shape(&raw, "503", "picture_unavailable");
    let (_, _, body) = http_parts(&raw);
    let error: ErrorBody = serde_json::from_slice(&body).expect("error body");
    assert_eq!(error.message, "The camera's picture could not be fetched.");
    env.finish();
}

#[tokio::test]
async fn still_answers_picture_unavailable_when_the_decoder_fails() {
    let failing = write_stub(
        "failing",
        &format!("cat >/dev/null\necho {DECODER_DETAIL} >&2\nexit 1"),
    );
    let env =
        TestEnv::with_window("decoder-fails", Some(WINDOW_BYTES.to_vec()), Some(&failing)).await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    assert_error_shape(&raw, "503", "picture_unavailable");
    let (_, _, body) = http_parts(&raw);
    let error: ErrorBody = serde_json::from_slice(&body).expect("error body");
    assert_eq!(error.message, "The camera's picture could not be fetched.");
    assert!(
        !String::from_utf8_lossy(&raw).contains(DECODER_DETAIL),
        "the decoder's own detail must never be returned"
    );
    env.finish();
}

#[tokio::test]
async fn a_decoder_that_exits_after_one_frame_still_answers_its_jpeg() {
    // Bigger than the 64 KiB stdin pipe, so bytes remain unwritten when the stub exits.
    let big_window = vec![0_u8; 128 * 1024];
    let stub = write_stub("exits-early", PRINT_STUB_JPEG);
    let env = TestEnv::with_window("exits-early", Some(big_window), Some(&stub)).await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    let (status, headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert_framing(&headers, "image/jpeg", &body);
    assert_eq!(body, STUB_JPEG, "the early exit's frame must arrive whole");
    env.finish();
}

#[tokio::test]
async fn still_answers_picture_unavailable_when_the_decoder_is_absent() {
    let env = TestEnv::with_window(
        "decoder-absent",
        Some(WINDOW_BYTES.to_vec()),
        Some(Path::new("/nonexistent/ffmpeg-ghost")),
    )
    .await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    assert_error_shape(&raw, "503", "picture_unavailable");
    env.finish();
}

#[tokio::test]
async fn two_concurrent_requests_for_one_camera_and_height_run_one_decoder() {
    let counter = counter_path("concurrent");
    let stub = write_stub(
        "concurrent",
        &format!(
            "cat >/dev/null\necho run >> '{}'\nsleep 0.5\n{PRINT_STUB_JPEG}",
            counter.display()
        ),
    );
    let env = TestEnv::with_window("concurrent", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    let (first, second) = tokio::join!(
        env.still("admin", "/corvette/api/v1/cameras/front/still.jpg"),
        env.still("admin", "/corvette/api/v1/cameras/front/still.jpg"),
    );
    for raw in <[Vec<u8>; 2]>::from((first, second)) {
        let (status, _, _) = http_parts(&raw);
        assert_eq!(status_code(&status), "200", "status line {status:?}");
    }
    assert_eq!(
        run_count(&counter),
        1,
        "concurrent callers share one decode"
    );
    env.finish();
}

#[tokio::test]
async fn a_second_request_within_five_seconds_runs_no_decoder() {
    let counter = counter_path("cached");
    let stub = write_stub(
        "cached",
        &format!(
            "cat >/dev/null\necho run >> '{}'\n{PRINT_STUB_JPEG}",
            counter.display()
        ),
    );
    let env = TestEnv::with_window("cached", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    let first = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    let second = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    assert_eq!(
        http_parts(&second).2,
        http_parts(&first).2,
        "the fresh capture answers unchanged"
    );
    assert_eq!(run_count(&counter), 1, "the second request decoded nothing");

    env.still(
        "admin",
        "/corvette/api/v1/cameras/front/still.jpg?height=120",
    )
    .await;
    assert_eq!(run_count(&counter), 2, "another height is another capture");
    env.finish();
}

#[tokio::test]
async fn the_cache_evicts_the_stalest_capture_at_the_entry_cap() {
    let counter = counter_path("evict");
    let stub = write_stub(
        "evict",
        &format!(
            "cat >/dev/null\necho run >> '{}'\n{PRINT_STUB_JPEG}",
            counter.display()
        ),
    );
    let env = TestEnv::with_window("evict", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    for height in 1..=32_u32 {
        env.still(
            "admin",
            &format!("/corvette/api/v1/cameras/front/still.jpg?height={height}"),
        )
        .await;
    }
    assert_eq!(run_count(&counter), 32, "each height captured once");
    env.still(
        "admin",
        "/corvette/api/v1/cameras/front/still.jpg?height=33",
    )
    .await;
    assert_eq!(
        run_count(&counter),
        33,
        "the new height decodes; the entry cap holds at 32"
    );
    env.still("admin", "/corvette/api/v1/cameras/front/still.jpg?height=1")
        .await;
    assert_eq!(
        run_count(&counter),
        34,
        "the evicted stalest height re-captures inside its fresh window"
    );
    env.finish();
}

#[tokio::test]
async fn a_failed_decoder_runs_again_for_the_next_request() {
    let counter = counter_path("failed-not-cached");
    let failing = write_stub(
        "failed-not-cached",
        &format!(
            "cat >/dev/null\necho run >> '{}'\nexit 1",
            counter.display()
        ),
    );
    let env = TestEnv::with_window(
        "failed-not-cached",
        Some(WINDOW_BYTES.to_vec()),
        Some(&failing),
    )
    .await;

    for _ in 0..2 {
        let raw = env
            .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
            .await;
        assert_error_shape(&raw, "503", "picture_unavailable");
    }
    assert_eq!(
        run_count(&counter),
        2,
        "a failure is never cached; the next request decodes again"
    );
    env.finish();
}

#[tokio::test]
async fn a_decoder_past_the_connection_deadline_leaves_no_child() {
    let pid_file = unique_dir("deadline-pid").join("child.pid");
    std::fs::create_dir_all(pid_file.parent().expect("pid dir")).expect("pid dir");
    let stub = write_stub(
        "deadline",
        &format!(
            "cat >/dev/null\necho $$ > '{}'\nexec sleep 30",
            pid_file.display()
        ),
    );
    let env = TestEnv::with_window("deadline", Some(WINDOW_BYTES.to_vec()), Some(&stub)).await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    assert!(
        !raw.starts_with(b"HTTP/1.0 200"),
        "the deadline closes the connection without an answer"
    );
    assert_child_killed(&pid_file).await;
    env.finish();
}

/// The stub's own pid, recorded on its first line, must stop existing within 3 s.
async fn assert_child_killed(pid_file: &Path) {
    let child_pid = wait_for_pid_file(pid_file).await.trim().to_owned();
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let alive = SystemCommand::new("sh")
            .args(["-c", &format!("kill -0 {child_pid} 2>/dev/null")])
            .status()
            .is_ok_and(|status| status.success());
        if !alive {
            return;
        }
    }
    panic!("the stub child {child_pid} outlived the deadline");
}

async fn wait_for_pid_file(path: &Path) -> String {
    for _ in 0..80 {
        match std::fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => return text,
            _ => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    panic!("the stub never reported its pid");
}

#[tokio::test]
async fn a_decoder_past_the_decode_deadline_fails_gets_killed_and_is_not_cached() {
    let counter = counter_path("decode-deadline");
    let pid_file = unique_dir("decode-deadline").join("child.pid");
    std::fs::create_dir_all(pid_file.parent().expect("pid dir")).expect("pid dir");
    let stub = write_stub(
        "decode-deadline",
        &format!(
            "cat >/dev/null\necho $$ > '{}'\necho run >> '{}'\nexec sleep 30",
            pid_file.display(),
            counter.display()
        ),
    );
    let deadline = Duration::from_millis(400);
    let env = TestEnv::with_window_decoded(
        "decode-deadline",
        Some(WINDOW_BYTES.to_vec()),
        Some(&stub),
        HashMap::new(),
        deadline,
    )
    .await;

    let started = Instant::now();
    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    let waited = started.elapsed();
    assert_error_shape(&raw, "503", "picture_unavailable");
    assert!(
        waited >= deadline,
        "the answer after {waited:?} came before the deadline could fire"
    );
    assert!(
        waited < Duration::from_secs(2),
        "the answer after {waited:?} waited far past the 400 ms deadline"
    );
    assert_child_killed(&pid_file).await;

    let raw = env
        .still("admin", "/corvette/api/v1/cameras/front/still.jpg")
        .await;
    assert_error_shape(&raw, "503", "picture_unavailable");
    assert_eq!(run_count(&counter), 2, "the failed capture was not cached");
    env.finish();
}

#[tokio::test]
async fn a_real_decoder_captures_one_jpeg_at_the_requested_height() {
    if !ffmpeg_available() {
        eprintln!("skipping: ffmpeg is not in this environment");
        return;
    }
    let dir = unique_dir("real-ffmpeg");
    std::fs::create_dir_all(&dir).expect("real fixture dir");
    let segment = dir.join("segment.m4s");
    build_real_segment(&segment);
    let bytes = std::fs::read(&segment).expect("read fixture segment");
    let source: PictureBytes = Arc::new(move |_camera| Some(bytes.clone()));
    let stills = Arc::new(WindowStills::new(
        Path::new("ffmpeg"),
        FRESH_WINDOW,
        DECODE_DEADLINE,
        HashMap::new(),
        Arc::clone(&source),
    ));
    let config_addr = start_config_backing().await;
    let socket_dir = dir.join("api");
    std::fs::create_dir_all(&socket_dir).expect("socket dir");
    let socket = socket_dir.join("api.sock");
    let config = Arc::new(ConfigSource::new(config_addr, CACHE_TTL));
    let server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &dir.join("frigate.db"))
        .expect("bind")
        .with_window_stills(stills);
    let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));

    let raw = exchange(
        &socket,
        &get(
            "/corvette/api/v1/cameras/front/still.jpg?height=120",
            &["Remote-User: alice", "Remote-Role: admin"],
        ),
    )
    .await;
    handle.abort();
    let (status, _headers, body) = http_parts(&raw);
    assert_eq!(status_code(&status), "200", "status line {status:?}");
    assert!(body.starts_with(&[0xFF, 0xD8, 0xFF]), "JPEG magic first");
    let (width, height) = jpeg_dimensions(&body);
    assert_eq!(height, 120, "the requested height");
    assert_eq!(width % 2, 0, "scaled width stays even");
    let _ = std::fs::remove_dir_all(&dir);
}
