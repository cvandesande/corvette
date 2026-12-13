//! Exercises the saved-video routes against a fixture index and hand-built piece files.

use corvette_api::{ErrorBody, SavedList, SavedVideo};
use corvette_media_bridge::disk_free::total_bytes;
use corvette_media_bridge::expiry::run_pass;
use corvette_media_bridge::index::{ClassDays, Index, PieceRow};
use corvette_media_bridge::pressure::{PressureBudget, run_pressure_pass};
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};
use tokio::task::JoinHandle;

const INDEX_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pieces (
    camera TEXT NOT NULL,
    seq INTEGER NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL,
    duration_s REAL NOT NULL,
    path TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    codec TEXT NOT NULL,
    upload_state TEXT NOT NULL DEFAULT 'local',
    PRIMARY KEY (camera, seq)
);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";
const CATALOG_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS saved (
    id INTEGER PRIMARY KEY,
    camera TEXT NOT NULL,
    start_ms INTEGER NOT NULL,
    end_ms INTEGER NOT NULL,
    duration_s REAL NOT NULL,
    bytes INTEGER NOT NULL,
    parts INTEGER NOT NULL,
    event INTEGER,
    title TEXT,
    note TEXT,
    saved_by TEXT NOT NULL,
    saved_at REAL NOT NULL,
    ready INTEGER NOT NULL,
    UNIQUE (camera, start_ms, end_ms)
);
";

/// Capture installs once per test binary: a later install would clear what an earlier test logs.
fn ensure_capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(corvette_log::install_capture);
}

const TICKS_4S: u32 = 360_000;
const FOUR_SECONDS: f64 = 4.0;
const DAY_MS: i64 = 86_400_000;
const SAVED_API: &str = "/corvette/api/v1/saved";

struct TestEnv {
    socket: PathBuf,
    dir: PathBuf,
    root: PathBuf,
    index_path: PathBuf,
    handle: JoinHandle<()>,
}

impl TestEnv {
    async fn start(tag: &str) -> Self {
        let dir = unique_dir(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("storage")).expect("storage root");
        Self::start_seeded(dir, |_| {}).await
    }

    async fn start_seeded(dir: PathBuf, seed: impl FnOnce(&Path)) -> Self {
        Self::start_seeded_shares(dir, seed, None).await
    }

    /// `Some((max, warn))` builds the server with those configured shares; `None`
    /// keeps the built-in defaults.
    async fn start_seeded_shares(
        dir: PathBuf,
        seed: impl FnOnce(&Path),
        shares: Option<(u64, u64)>,
    ) -> Self {
        let config_addr = start_config_backing().await;
        let root = dir.join("storage");
        std::fs::create_dir_all(&root).expect("storage root");
        let socket = dir.join("api.sock");
        let index_path = root.join("index.sqlite");
        seed(&root);
        let config = Arc::new(ConfigSource::new(config_addr, DEFAULT_CACHE_TTL));
        let server = ApiServer::bind(&socket, CONNECTION_TIMEOUT, config, &dir.join("absent.db"))
            .expect("bind")
            .with_index_path(&index_path);
        let server = match shares {
            Some((max_percent, warn_percent)) => {
                server.with_saved_shares(max_percent, warn_percent)
            }
            None => server,
        };
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            dir,
            root,
            index_path,
            handle,
        }
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn saved_dir(&self) -> PathBuf {
        self.root.join("saved")
    }

    fn insert_row(&self, camera: &str, seq: i64, start: i64, end: i64, path: &str, size: i64) {
        let index = Connection::open(&self.index_path).expect("open index");
        index.execute_batch(INDEX_SCHEMA).expect("index schema");
        index
            .execute(
                "INSERT INTO pieces \
                 (camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'h264')",
                params![camera, seq, start, end, FOUR_SECONDS, path, size],
            )
            .expect("insert piece");
    }

    fn seed_piece(&self, camera: &str, seq: i64, start_ms: i64, end_ms: i64, bytes: &[u8]) {
        let relative = format!("recordings/{camera}/1970-01-01/00/{start_ms}-{seq}.mp4");
        let path = self.root.join(&relative);
        std::fs::create_dir_all(path.parent().expect("piece directory")).expect("piece dirs");
        std::fs::write(&path, bytes).expect("write piece");
        let size = i64::try_from(bytes.len()).expect("fixture size fits i64");
        self.insert_row(camera, seq, start_ms, end_ms, &relative, size);
    }

    async fn exchange(&self, request: &[u8]) -> Vec<u8> {
        exchange(&self.socket, request).await
    }

    async fn get(&self, path: &str, role: &str, extra: &[&str]) -> Vec<u8> {
        self.exchange(&request("GET", path, None, role, extra))
            .await
    }

    async fn post_save(&self, body: &str, role: &str) -> Vec<u8> {
        self.exchange(&request("POST", SAVED_API, Some(body), role, &[]))
            .await
    }

    async fn list(&self, role: &str) -> SavedList {
        let raw = self.get(SAVED_API, role, &[]).await;
        let (_, _, body) = http_parts(&raw);
        serde_json::from_slice(&body).expect("saved list parses")
    }

    async fn save_front_range(&self) -> SavedVideo {
        let raw = self
            .post_save(r#"{"camera":"front","start":1000,"end":1012}"#, "admin")
            .await;
        assert_eq!(status_code(&http_parts(&raw).0), "201");
        serde_json::from_slice(&http_parts(&raw).2).expect("saved entry parses")
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "corvette-saved-test-{}-{tag}-{id}",
        std::process::id()
    ))
}

fn request(method: &str, path: &str, body: Option<&str>, role: &str, extra: &[&str]) -> Vec<u8> {
    let mut text =
        format!("{method} {path} HTTP/1.0\r\nRemote-User: alice\r\nRemote-Role: {role}\r\n");
    if let Some(body) = body {
        use std::fmt::Write;
        let _ = write!(text, "Content-Length: {}\r\n", body.len());
    }
    for header in extra {
        text.push_str(header);
        text.push_str("\r\n");
    }
    text.push_str("\r\n");
    if let Some(body) = body {
        text.push_str(body);
    }
    text.into_bytes()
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

fn assert_error(raw: &[u8], status_prefix: &str, code: &str) -> String {
    let (status, headers, body) = http_parts(raw);
    assert_eq!(status_code(&status), status_prefix, "status {status:?}");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/json"),
        "error body is JSON"
    );
    let error: ErrorBody = serde_json::from_slice(&body).expect("error body parses");
    assert_eq!(error.code, code);
    error.message
}

fn dechunk(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut cursor = 0_usize;
    loop {
        let line_end = body.get(cursor..)?.windows(2).position(|w| w == b"\r\n")?;
        let text = std::str::from_utf8(body.get(cursor..cursor + line_end)?).ok()?;
        let size = usize::from_str_radix(text, 16).ok()?;
        cursor += line_end + 2;
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(cursor..cursor + size)?);
        cursor += size + 2;
    }
}

fn entry_files(dir: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(dir)
        .expect("entry directory reads")
        .map(|entry| {
            entry
                .expect("entry file")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn catalog_rows(root: &Path) -> Vec<(i64, i64)> {
    let catalog = Connection::open(root.join("saved/catalog.sqlite")).expect("catalog opens");
    catalog
        .prepare("SELECT id, ready FROM saved ORDER BY id")
        .expect("statement")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("rows")
        .map(|row| row.expect("row"))
        .collect()
}

fn seed_catalog_row(
    root: &Path,
    id: i64,
    camera: &str,
    start_ms: i64,
    end_ms: i64,
    bytes: i64,
    ready: i64,
) {
    std::fs::create_dir_all(root.join("saved")).expect("saved dir");
    let catalog = Connection::open(root.join("saved/catalog.sqlite")).expect("catalog opens");
    catalog
        .execute_batch(CATALOG_SCHEMA)
        .expect("catalog schema");
    catalog
        .execute(
            "INSERT INTO saved \
             (id, camera, start_ms, end_ms, duration_s, bytes, parts, event, title, note, saved_by, saved_at, ready) \
             VALUES (?1, ?2, ?3, ?4, 12.0, ?5, 1, NULL, NULL, NULL, 'seed', 0.0, ?6)",
            params![id, camera, start_ms, end_ms, bytes, ready],
        )
        .expect("seed row");
}

fn fixture_config() -> String {
    json!({
        "auth": { "roles": {
            "admin": [],
            "frontonly": ["front"]
        } },
        "cameras": {
            "front": { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                       "detect": { "width": 704, "height": 576 } },
            "back":  { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
                       "detect": { "width": 704, "height": 576 } }
        }
    })
    .to_string()
}

async fn start_config_backing() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind config backing");
    let addr = listener
        .local_addr()
        .expect("config backing addr")
        .to_string();
    let body = format!(
        "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        fixture_config().len(),
        fixture_config()
    );
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _peer)) = listener.accept().await else {
                break;
            };
            let response = body.clone().into_bytes();
            tokio::spawn(async move {
                let mut buf = [0_u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

struct InitSpec {
    timescale: u32,
    fourcc: [u8; 4],
    width: u16,
    height: u16,
    config_kind: [u8; 4],
    config_body: Vec<u8>,
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    put_u32(
        &mut out,
        u32::try_from(body.len() + 8).expect("fixture box fits u32"),
    );
    out.extend_from_slice(&kind);
    out.extend_from_slice(body);
    out
}

fn ftyp_box() -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"iso5");
    put_u32(&mut body, 0);
    body.extend_from_slice(b"iso5iso6isommp41");
    mp4_box(*b"ftyp", &body)
}

fn default_init_spec() -> InitSpec {
    InitSpec {
        timescale: 90_000,
        fourcc: *b"avc1",
        width: 1920,
        height: 1080,
        config_kind: *b"avcC",
        config_body: vec![0x01, 0x42, 0xC0, 0x1F, 0xE1, 0xFF],
    }
}

fn mdhd_body(timescale: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(0);
    body.extend_from_slice(&[0, 0, 0]);
    put_u32(&mut body, 0);
    put_u32(&mut body, 0);
    put_u32(&mut body, timescale);
    put_u64(&mut body, 0);
    put_u16(&mut body, 0x55C4);
    put_u16(&mut body, 0);
    body
}

fn sample_entry_body(width: u16, height: u16) -> Vec<u8> {
    let mut body = vec![0_u8; 6];
    put_u16(&mut body, 1);
    put_u16(&mut body, 0);
    put_u16(&mut body, 0);
    put_u32(&mut body, 0);
    put_u64(&mut body, 0);
    put_u16(&mut body, width);
    put_u16(&mut body, height);
    put_u32(&mut body, 0x0048_0000);
    put_u32(&mut body, 0x0048_0000);
    put_u32(&mut body, 0);
    put_u16(&mut body, 1);
    body.extend_from_slice(&[0_u8; 32]);
    put_u16(&mut body, 0x0018);
    put_u16(&mut body, 0xFFFF);
    body
}

fn init_bytes(spec: &InitSpec) -> Vec<u8> {
    let mut entry_body = sample_entry_body(spec.width, spec.height);
    entry_body.extend_from_slice(&mp4_box(spec.config_kind, &spec.config_body));
    let mut stsd = Vec::new();
    put_u32(&mut stsd, 0);
    put_u32(&mut stsd, 1);
    stsd.extend_from_slice(&mp4_box(spec.fourcc, &entry_body));
    let stbl = mp4_box(*b"stbl", &mp4_box(*b"stsd", &stsd));
    let mut minf_body = mp4_box(*b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
    minf_body.extend_from_slice(&stbl);
    let minf = mp4_box(*b"minf", &minf_body);
    let mut mdia_body = mp4_box(*b"mdhd", &mdhd_body(spec.timescale));
    mdia_body.extend_from_slice(&minf);
    let mdia = mp4_box(*b"mdia", &mdia_body);
    let mut trak_body = mp4_box(*b"tkhd", &[0_u8; 84]);
    trak_body.extend_from_slice(&mdia);
    let trak = mp4_box(*b"trak", &trak_body);
    let mut out = ftyp_box();
    out.extend_from_slice(&mp4_box(*b"moov", &trak));
    out
}

fn tfdt_box(value: u64) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, 1 << 24);
    put_u64(&mut body, value);
    mp4_box(*b"tfdt", &body)
}

fn trun_box(durations: &[u32]) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(&mut body, 0x0000_0101);
    put_u32(
        &mut body,
        u32::try_from(durations.len()).expect("fixture count fits u32"),
    );
    put_u32(&mut body, 0);
    for duration in durations {
        put_u32(&mut body, *duration);
    }
    mp4_box(*b"trun", &body)
}

fn mdat_box(payload_len: usize) -> Vec<u8> {
    let mut body = Vec::new();
    put_u32(
        &mut body,
        u32::try_from(payload_len).expect("fixture payload fits u32"),
    );
    body.extend_from_slice(&vec![0x5A_u8; payload_len]);
    mp4_box(*b"mdat", &body)
}

fn fragment(durations: &[u32], tfdt_value: u64) -> Vec<u8> {
    let mut mfhd_body = Vec::new();
    put_u32(&mut mfhd_body, 0);
    put_u32(&mut mfhd_body, 1);
    let mut traf_body = mp4_box(*b"tfhd", &[0, 2, 0, 0, 0, 0, 0, 1]);
    traf_body.extend_from_slice(&tfdt_box(tfdt_value));
    traf_body.extend_from_slice(&trun_box(durations));
    let mut moof_body = mp4_box(*b"mfhd", &mfhd_body);
    moof_body.extend_from_slice(&mp4_box(*b"traf", &traf_body));
    let mut out = mp4_box(*b"moof", &moof_body);
    out.extend_from_slice(&mdat_box(durations.len() * 8 + 4));
    out
}

fn fixture_piece(trailing_junk: usize) -> Vec<u8> {
    let mut bytes = init_bytes(&default_init_spec());
    bytes.extend_from_slice(&fragment(&[TICKS_4S], 0));
    bytes.extend_from_slice(&vec![0_u8; trailing_junk]);
    bytes
}

fn seed_three_contiguous(env: &TestEnv) {
    for index in 0..3_i64 {
        let start = 1_000_000 + index * 4_000;
        env.seed_piece("front", index, start, start + 4_000, &fixture_piece(0));
    }
}

#[tokio::test]
async fn saving_the_same_range_twice_leaves_one_file_set() {
    let env = TestEnv::start("twice").await;
    seed_three_contiguous(&env);
    let first = env.save_front_range().await;
    assert_eq!(first.camera, "front");
    assert!((first.start - 1_000.0).abs() < f64::EPSILON);
    assert!((first.end - 1_012.0).abs() < f64::EPSILON);
    assert!(first.bytes > 0 && first.parts >= 1);
    assert_eq!(first.saved_by, "alice");
    let files = entry_files(&env.saved_dir().join(first.id.to_string()));
    assert!(files.iter().all(|name| {
        std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext == "mp4")
    }));
    let raw = env
        .post_save(r#"{"camera":"front","start":1000,"end":1012}"#, "admin")
        .await;
    assert_eq!(status_code(&http_parts(&raw).0), "200");
    let second: SavedVideo = serde_json::from_slice(&http_parts(&raw).2).expect("entry");
    assert_eq!(second, first);
    assert_eq!(
        entry_files(&env.saved_dir().join(first.id.to_string())),
        files
    );
    assert_eq!(catalog_rows(&env.root).len(), 1);
    let video = env
        .get(&format!("{SAVED_API}/{}/video.mp4", first.id), "admin", &[])
        .await;
    let (status, headers, body) = http_parts(&video);
    assert_eq!(status_code(&status), "200");
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("video/mp4")
    );
    assert_eq!(
        body.len(),
        usize::try_from(first.bytes).expect("entry bytes fit usize")
    );
    let download = env
        .get(
            &format!("{SAVED_API}/{}/download.mp4", first.id),
            "admin",
            &[],
        )
        .await;
    let (_, download_headers, download_body) = http_parts(&download);
    assert_eq!(download_body, body);
    assert_eq!(
        download_headers
            .get("content-disposition")
            .map(String::as_str),
        Some("attachment; filename=\"front-1000-1012.mp4\"")
    );
    let media = env
        .exchange(&request(
            "GET",
            "/corvette/api/v1/media/front/start/1000/end/1012/download.mp4",
            None,
            "admin",
            &[],
        ))
        .await;
    assert_eq!(
        dechunk(&http_parts(&media).2).expect("chunked download body"),
        body,
        "one stitched file per range"
    );
    let listed = env.list("admin").await;
    assert_eq!(listed.videos.len(), 1);
    assert_eq!(listed.usage.saved_bytes, first.bytes);
    assert!(listed.usage.volume_bytes > 0);
    assert_eq!(
        (listed.usage.max_percent, listed.usage.warn_percent),
        (30, 20)
    );
    env.finish();
}

#[tokio::test]
async fn delete_is_403_for_a_signedin_nonadmin_and_204_for_an_admin() {
    let env = TestEnv::start("delete").await;
    seed_three_contiguous(&env);
    let entry = env.save_front_range().await;
    let path = format!("{SAVED_API}/{}", entry.id);
    let denied = env
        .exchange(&request("DELETE", &path, None, "frontonly", &[]))
        .await;
    assert_error(&denied, "403", "forbidden");
    assert!(env.saved_dir().join(entry.id.to_string()).exists());
    let removed = env
        .exchange(&request("DELETE", &path, None, "admin", &[]))
        .await;
    assert_eq!(status_code(&http_parts(&removed).0), "204");
    assert!(http_parts(&removed).2.is_empty());
    assert!(!env.saved_dir().join(entry.id.to_string()).exists());
    assert!(catalog_rows(&env.root).is_empty());
    let missing = env
        .get(&format!("{SAVED_API}/{}/video.mp4", entry.id), "admin", &[])
        .await;
    assert_error(&missing, "404", "not_found");
    env.finish();
}

#[tokio::test]
async fn save_past_the_share_is_refused() {
    let dir = unique_dir("share");
    let root = dir.join("storage");
    let env = TestEnv::start_seeded(dir, |root| {
        seed_catalog_row(root, 500, "front", 5_000_000, 5_012_000, 1 << 62, 1);
    })
    .await;
    seed_three_contiguous(&env);
    let raw = env
        .post_save(r#"{"camera":"front","start":1000,"end":1012}"#, "admin")
        .await;
    assert_error(&raw, "409", "saved_full");
    assert!(!env.saved_dir().join("1").exists());
    assert_eq!(catalog_rows(&root).len(), 1);
    env.finish();
}

#[tokio::test]
async fn a_duplicate_at_the_share_limit_answers_200_and_a_put_is_never_refused() {
    let env = TestEnv::start_seeded(unique_dir("duplimit"), |root| {
        seed_catalog_row(root, 500, "front", 1_000_000, 1_012_000, 1 << 62, 1);
    })
    .await;
    seed_three_contiguous(&env);
    let raw = env
        .post_save(r#"{"camera":"front","start":1000,"end":1012}"#, "admin")
        .await;
    assert_eq!(status_code(&http_parts(&raw).0), "200");
    let entry: SavedVideo = serde_json::from_slice(&http_parts(&raw).2).expect("entry");
    assert_eq!(entry.id, 500);
    let updated = env
        .exchange(&request(
            "PUT",
            &format!("{SAVED_API}/500"),
            Some(r#"{"title":"kept"}"#),
            "admin",
            &[],
        ))
        .await;
    assert_eq!(status_code(&http_parts(&updated).0), "200");
    let titled: SavedVideo = serde_json::from_slice(&http_parts(&updated).2).expect("entry");
    assert_eq!(titled.title.as_deref(), Some("kept"));
    env.finish();
}

#[tokio::test]
async fn a_save_landing_exactly_on_the_share_is_refused_and_one_byte_under_saves() {
    let dir = unique_dir("shareedge");
    std::fs::create_dir_all(dir.join("storage/saved")).expect("saved dir");
    let volume = total_bytes(&dir.join("storage/saved")).expect("volume bytes");
    let add_bytes = u64::try_from(fixture_piece(0).len() * 3).expect("piece sizes fit u64");
    // The least usage total share_check refuses, computed from the same statvfs volume
    // the server reads: on this filesystem it is exactly 30 % of the volume.
    let least_refused =
        u64::try_from((u128::from(volume) * 30).div_ceil(100)).expect("share fits u64");
    let seed_bytes = i64::try_from(least_refused - add_bytes).expect("seed fits i64");
    let root = dir.join("storage");
    let env = TestEnv::start_seeded(dir, move |root| {
        seed_catalog_row(root, 500, "front", 5_000_000, 5_012_000, seed_bytes, 1);
    })
    .await;
    seed_three_contiguous(&env);
    let refused = env
        .post_save(r#"{"camera":"front","start":1000,"end":1012}"#, "admin")
        .await;
    assert_error(&refused, "409", "saved_full");
    assert!(!env.saved_dir().join("1").exists());
    assert_eq!(catalog_rows(&root).len(), 1);
    let catalog = Connection::open(root.join("saved/catalog.sqlite")).expect("catalog opens");
    catalog
        .execute(
            "UPDATE saved SET bytes = ?1 WHERE id = 500",
            params![seed_bytes - 1],
        )
        .expect("seed row lowered one byte");
    drop(catalog);
    let saved = env
        .post_save(r#"{"camera":"front","start":1000,"end":1012}"#, "admin")
        .await;
    assert_eq!(status_code(&http_parts(&saved).0), "201");
    env.finish();
}

#[tokio::test]
async fn the_list_usage_answers_the_configured_shares() {
    let env = TestEnv::start_seeded_shares(unique_dir("shareusage"), |_| {}, Some((10, 5))).await;
    let listed = env.list("admin").await;
    assert_eq!(
        (listed.usage.max_percent, listed.usage.warn_percent),
        (10, 5)
    );
    env.finish();
}

#[tokio::test]
async fn a_save_landing_on_the_configured_share_is_refused_where_the_default_allows() {
    let probe = unique_dir("sharecfg");
    std::fs::create_dir_all(probe.join("storage/saved")).expect("probe dir");
    let volume = total_bytes(&probe.join("storage/saved")).expect("volume bytes");
    let _ = std::fs::remove_dir_all(&probe);
    let add_bytes = u64::try_from(fixture_piece(0).len() * 3).expect("piece sizes fit u64");
    // Seed so the save lands exactly on 10 % of the same volume the servers read:
    // at or past a 10 % max, and well under the default 30 %.
    let landing = u64::try_from((u128::from(volume) * 10).div_ceil(100)).expect("share fits u64");
    let seed_bytes = i64::try_from(landing - add_bytes).expect("seed fits i64");
    let body = r#"{"camera":"front","start":1000,"end":1012}"#;

    let tight_dir = unique_dir("sharecfgtight");
    let tight_root = tight_dir.join("storage");
    let tight = TestEnv::start_seeded_shares(
        tight_dir,
        |root| {
            seed_catalog_row(root, 500, "front", 5_000_000, 5_012_000, seed_bytes, 1);
        },
        Some((10, 5)),
    )
    .await;
    seed_three_contiguous(&tight);
    let refused = tight.post_save(body, "admin").await;
    assert_error(&refused, "409", "saved_full");
    assert!(!tight.saved_dir().join("1").exists());
    assert_eq!(catalog_rows(&tight_root).len(), 1);
    tight.finish();

    let wide_dir = unique_dir("sharecfgwide");
    let wide = TestEnv::start_seeded_shares(
        wide_dir,
        |root| {
            seed_catalog_row(root, 500, "front", 5_000_000, 5_012_000, seed_bytes, 1);
        },
        None,
    )
    .await;
    seed_three_contiguous(&wide);
    let accepted = wide.post_save(body, "admin").await;
    assert_eq!(status_code(&http_parts(&accepted).0), "201");
    wide.finish();
}

#[tokio::test]
async fn a_part_larger_than_the_stream_chunk_serves_its_ranges_bytewise() {
    let env = TestEnv::start("stream").await;
    seed_three_contiguous(&env);
    let entry = env.save_front_range().await;
    let total: usize = 1 << 20;
    let pattern: Vec<u8> = (0..total)
        .map(|index| {
            let mixed = (index as u64).wrapping_mul(2_654_435_761) >> 17;
            (mixed ^ index as u64).to_le_bytes()[0]
        })
        .collect();
    std::fs::write(
        env.saved_dir().join(format!("{}/part-1.mp4", entry.id)),
        &pattern,
    )
    .expect("overwrite the part");
    let url = format!("{SAVED_API}/{}/video.mp4", entry.id);
    let full = env.get(&url, "admin", &[]).await;
    let (status, headers, body) = http_parts(&full);
    assert_eq!(status_code(&status), "200");
    assert_eq!(
        headers.get("content-length").map(String::as_str),
        Some("1048576")
    );
    assert_eq!(
        headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(body, pattern);
    let middle = env
        .get(&url, "admin", &["Range: bytes=262144-327679"])
        .await;
    let (status, headers, body) = http_parts(&middle);
    assert_eq!(status_code(&status), "206");
    assert_eq!(
        headers.get("content-range").map(String::as_str),
        Some("bytes 262144-327679/1048576")
    );
    assert_eq!(
        headers.get("content-length").map(String::as_str),
        Some("65536")
    );
    assert_eq!(body, &pattern[262_144..327_680]);
    let last = env.get(&url, "admin", &["Range: bytes=1048000-"]).await;
    let (status, headers, body) = http_parts(&last);
    assert_eq!(status_code(&status), "206");
    assert_eq!(
        headers.get("content-range").map(String::as_str),
        Some("bytes 1048000-1048575/1048576")
    );
    assert_eq!(body, pattern[1_048_000..].to_vec());
    let suffix = env.get(&url, "admin", &["Range: bytes=-5000"]).await;
    let (status, headers, body) = http_parts(&suffix);
    assert_eq!(status_code(&status), "206");
    assert_eq!(
        headers.get("content-range").map(String::as_str),
        Some("bytes 1043576-1048575/1048576")
    );
    assert_eq!(body, pattern[total - 5_000..].to_vec());
    let past = env.get(&url, "admin", &["Range: bytes=1048576-"]).await;
    assert_error(&past, "416", "range_unsatisfiable");
    assert_eq!(
        http_parts(&past).1.get("content-range").map(String::as_str),
        Some("bytes */1048576")
    );
    env.finish();
}

#[tokio::test]
async fn a_range_over_the_length_bound_answers_400_naming_it_and_leaves_no_trace() {
    let env = TestEnv::start("bound").await;
    seed_three_contiguous(&env);
    let raw = env
        .post_save(r#"{"camera":"front","start":1000,"end":15401}"#, "admin")
        .await;
    let message = assert_error(&raw, "400", "bad_request");
    assert!(
        message.contains("14400"),
        "message names the bound: {message}"
    );
    let inverted = env
        .post_save(r#"{"camera":"front","start":1012,"end":1000}"#, "admin")
        .await;
    assert_error(&inverted, "400", "bad_request");
    let missing = env
        .post_save(r#"{"camera":"ghost","start":1000,"end":1012}"#, "admin")
        .await;
    assert_error(&missing, "404", "not_found");
    assert!(env.list("admin").await.videos.is_empty());
    assert!(!env.saved_dir().join("1").exists());
    env.finish();
}

#[tokio::test]
async fn title_and_note_over_their_limits_answer_400() {
    let env = TestEnv::start("limits").await;
    seed_three_contiguous(&env);
    let long_title = "t".repeat(121);
    let raw = env
        .post_save(
            &format!(r#"{{"camera":"front","start":1000,"end":1012,"title":"{long_title}"}}"#),
            "admin",
        )
        .await;
    assert_error(&raw, "400", "bad_request");
    let long_note = "n".repeat(501);
    let raw = env
        .post_save(
            &format!(r#"{{"camera":"front","start":1000,"end":1012,"note":"{long_note}"}}"#),
            "admin",
        )
        .await;
    assert_error(&raw, "400", "bad_request");
    assert!(env.list("admin").await.videos.is_empty());
    let entry = env.save_front_range().await;
    let raw = env
        .exchange(&request(
            "PUT",
            &format!("{SAVED_API}/{}", entry.id),
            Some(&format!(r#"{{"title":"{long_title}"}}"#)),
            "admin",
            &[],
        ))
        .await;
    assert_error(&raw, "400", "bad_request");
    let kept = env
        .list("admin")
        .await
        .videos
        .into_iter()
        .find(|video| video.id == entry.id)
        .expect("entry still listed");
    assert_eq!(kept.title, None);
    env.finish();
}

#[tokio::test]
async fn get_saved_hides_cameras_the_caller_may_not_see_and_carries_usage() {
    let env = TestEnv::start("grants").await;
    seed_three_contiguous(&env);
    for index in 0..3_i64 {
        let start = 1_000_000 + index * 4_000;
        env.seed_piece("back", index, start, start + 4_000, &fixture_piece(0));
    }
    let front = env.save_front_range().await;
    let raw = env
        .post_save(r#"{"camera":"back","start":1000,"end":1012}"#, "admin")
        .await;
    assert_eq!(status_code(&http_parts(&raw).0), "201");
    let back: SavedVideo = serde_json::from_slice(&http_parts(&raw).2).expect("entry");
    let hidden = env.list("frontonly").await;
    assert_eq!(hidden.videos.len(), 1);
    assert_eq!(hidden.videos[0].camera, "front");
    assert_eq!(hidden.usage.saved_bytes, front.bytes + back.bytes);
    assert_eq!(env.list("admin").await.videos.len(), 2);
    env.finish();
}

#[tokio::test]
async fn unknown_id_a_hidden_camera_and_a_nondecimal_id_answer_the_same_404() {
    let env = TestEnv::start("notfound").await;
    seed_three_contiguous(&env);
    for index in 0..3_i64 {
        let start = 1_000_000 + index * 4_000;
        env.seed_piece("back", index, start, start + 4_000, &fixture_piece(0));
    }
    let raw = env
        .post_save(r#"{"camera":"back","start":1000,"end":1012}"#, "admin")
        .await;
    let back: SavedVideo = serde_json::from_slice(&http_parts(&raw).2).expect("entry");
    let unknown = env
        .get(&format!("{SAVED_API}/987654/video.mp4"), "admin", &[])
        .await;
    let unknown_message = assert_error(&unknown, "404", "not_found");
    let hidden = env
        .get(
            &format!("{SAVED_API}/{}/video.mp4", back.id),
            "frontonly",
            &[],
        )
        .await;
    assert_eq!(assert_error(&hidden, "404", "not_found"), unknown_message);
    let letters = env
        .get(&format!("{SAVED_API}/abc/video.mp4"), "admin", &[])
        .await;
    assert_eq!(assert_error(&letters, "404", "not_found"), unknown_message);
    let query = env
        .get(
            &format!("{SAVED_API}/{}/video.mp4?x=1", back.id),
            "admin",
            &[],
        )
        .await;
    assert_error(&query, "400", "bad_request");
    env.finish();
}

#[tokio::test]
async fn the_video_route_answers_byte_ranges_and_refuses_a_part_that_does_not_exist() {
    let env = TestEnv::start("ranges").await;
    seed_three_contiguous(&env);
    let entry = env.save_front_range().await;
    let full = env
        .get(&format!("{SAVED_API}/{}/video.mp4", entry.id), "admin", &[])
        .await;
    let (_, headers, body) = http_parts(&full);
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let total = body.len();
    let partial = env
        .get(
            &format!("{SAVED_API}/{}/video.mp4", entry.id),
            "admin",
            &["Range: bytes=0-99"],
        )
        .await;
    let (status, headers, slice) = http_parts(&partial);
    assert_eq!(status_code(&status), "206");
    assert_eq!(
        headers.get("content-range").map(String::as_str),
        Some(format!("bytes 0-99/{total}").as_str())
    );
    assert_eq!(slice, &body[..100]);
    let past = env
        .get(
            &format!("{SAVED_API}/{}/video.mp4", entry.id),
            "admin",
            &[&format!("Range: bytes={total}-")],
        )
        .await;
    assert_error(&past, "416", "range_unsatisfiable");
    let part_attachment = env
        .get(
            &format!("{SAVED_API}/{}/part-1.download.mp4", entry.id),
            "admin",
            &[],
        )
        .await;
    let (_, part_headers, part_body) = http_parts(&part_attachment);
    assert_eq!(status_code(&http_parts(&part_attachment).0), "200");
    assert_eq!(part_body, body);
    assert_eq!(
        part_headers.get("content-disposition").map(String::as_str),
        Some("attachment; filename=\"front-1000-1012.mp4\"")
    );
    let second_part = env
        .get(
            &format!("{SAVED_API}/{}/part-2.mp4", entry.id),
            "admin",
            &[],
        )
        .await;
    assert_error(&second_part, "404", "not_found");
    env.finish();
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis()
        .try_into()
        .expect("clock fits i64")
}

#[tokio::test]
async fn survives_expiry_and_pressure_below_the_floor() {
    let env = TestEnv::start("survives").await;
    let now_ms = now_millis();
    let mut index =
        Index::open(&env.index_path, &[("front".to_owned(), 1)]).expect("bridge index opens");
    let bytes = fixture_piece(0);
    let size = u64::try_from(bytes.len()).expect("fixture fits u64");
    let mut insert = |seq: u64, start_ms: i64| {
        let relative = format!("recordings/front/2026-12-13/10/{start_ms}-{seq}.mp4");
        let path = env.root.join(&relative);
        std::fs::create_dir_all(path.parent().expect("piece dir")).expect("piece dirs");
        std::fs::write(&path, &bytes).expect("piece file");
        index
            .insert(&PieceRow {
                camera: "front".to_owned(),
                seq,
                start_ms,
                end_ms: start_ms + 4_000,
                duration_s: FOUR_SECONDS,
                path: relative,
                size_bytes: size,
                codec: "h264".to_owned(),
            })
            .expect("piece row");
    };
    insert(1, now_ms - 10 * DAY_MS);
    let recent_start = now_ms - 5 * 3_600_000;
    insert(2, recent_start);
    insert(3, recent_start + 4_000);
    // The camera's newest hour is kept; a later piece puts the saved pair outside it.
    insert(4, now_ms - 3_600_000);
    drop(index);
    let save_start = seconds_of(recent_start);
    let save_end = seconds_of(recent_start + 8_000);
    let raw = env
        .post_save(
            &format!(r#"{{"camera":"front","start":{save_start},"end":{save_end}}}"#),
            "admin",
        )
        .await;
    assert_eq!(status_code(&http_parts(&raw).0), "201");
    let entry: SavedVideo = serde_json::from_slice(&http_parts(&raw).2).expect("entry");
    let part_path = env.saved_dir().join(format!("{}/part-1.mp4", entry.id));
    let saved_before = std::fs::read(&part_path).expect("saved part reads");
    assert_eq!(
        u64::try_from(saved_before.len()).expect("part fits u64"),
        entry.bytes
    );
    let mut index =
        Index::open(&env.index_path, &[("front".to_owned(), 1)]).expect("bridge index reopens");
    // The plan's mutation: a pieces row naming the saved file itself. The layout check
    // (bridge expiry.rs visible_piece_path) is what keeps the pass from reaching saved/.
    index
        .insert(&PieceRow {
            camera: "front".to_owned(),
            seq: 99,
            start_ms: now_ms - 6_000_000,
            end_ms: now_ms - 5_996_000,
            duration_s: FOUR_SECONDS,
            path: format!("saved/{}/part-1.mp4", entry.id),
            size_bytes: size,
            codec: "h264".to_owned(),
        })
        .expect("saved-file row inserted");
    let class_days = HashMap::from([(
        "front".to_owned(),
        ClassDays {
            motion_days: 1,
            detection_days: 1,
            alert_days: 1,
        },
    )]);
    run_pass(&env.root, &mut index, now_ms, &class_days, true, &mut || 0)
        .expect("expiry pass runs");
    run_pressure_pass(
        &env.root,
        &mut index,
        now_ms,
        &class_days,
        PressureBudget {
            recording_cameras: 1,
            free_bytes: 0,
        },
        true,
    )
    .expect("pressure pass runs");
    let recent_path = env.root.join(format!(
        "recordings/front/2026-12-13/10/{recent_start}-2.mp4"
    ));
    assert!(
        !recent_path.exists(),
        "the pressure pass should have removed the recent piece file"
    );
    let saved_after = std::fs::read(&part_path).expect("saved part survives both passes");
    assert_eq!(saved_after, saved_before);
    assert_eq!(catalog_rows(&env.root), vec![(entry.id, 1)]);
    let listed = env.list("admin").await;
    assert_eq!(listed.videos.len(), 1);
    let served = env
        .get(&format!("{SAVED_API}/{}/video.mp4", entry.id), "admin", &[])
        .await;
    assert_eq!(http_parts(&served).2, saved_after);
    env.finish();
}

fn seconds_of(millis: i64) -> String {
    format!("{}.{:03}", millis / 1000, millis % 1000)
}

#[tokio::test]
async fn orphan_directory_and_not_ready_row_are_swept() {
    ensure_capture();
    let env = TestEnv::start_seeded(unique_dir("sweep"), |root| {
        seed_catalog_row(root, 998, "front", 1_000_000, 1_012_000, 10, 0);
        for id in [998_i64, 999] {
            std::fs::create_dir_all(root.join("saved").join(id.to_string()))
                .expect("orphan directory");
        }
    })
    .await;
    assert!(env.list("admin").await.videos.is_empty());
    assert!(!env.saved_dir().join("998").exists());
    assert!(!env.saved_dir().join("999").exists());
    assert!(catalog_rows(&env.root).is_empty());
    let sweeps = corvette_log::captured()
        .into_iter()
        .filter(|(_, _, sentence)| sentence.contains("startup-sweep"))
        .collect::<Vec<_>>();
    assert_eq!(sweeps.len(), 1, "one line for one sweep: {sweeps:?}");
    assert!(sweeps[0].2.contains("2 removed"), "text: {}", sweeps[0].2);
    env.finish();
}

#[tokio::test]
async fn read_only_directory_leaves_no_partial_file() {
    ensure_capture();
    let dir = unique_dir("refused");
    std::fs::create_dir_all(dir.join("storage/saved")).expect("saved dir");
    std::fs::write(dir.join("storage/saved/1"), b"placeholder").expect("entry name is a file");
    let env = TestEnv::start_seeded(dir, |_| {}).await;
    seed_three_contiguous(&env);
    let raw = env
        .post_save(r#"{"camera":"front","start":1000,"end":1012}"#, "admin")
        .await;
    assert_error(&raw, "507", "no_space");
    assert!(
        std::fs::metadata(env.saved_dir().join("1"))
            .expect("name untouched")
            .is_file()
    );
    let files = std::fs::read_dir(env.saved_dir())
        .expect("saved dir reads")
        .filter_map(|entry| {
            entry
                .ok()
                .map(|e| e.file_name().to_string_lossy().to_string())
        })
        .filter(|name| name != "catalog.sqlite")
        .collect::<Vec<_>>();
    assert_eq!(files, vec!["1".to_owned()], "no partial files were left");
    assert!(
        catalog_rows(&env.root).is_empty(),
        "the row was removed with the entry"
    );
    let refusals = corvette_log::captured()
        .into_iter()
        .filter(|(_, _, sentence)| sentence.contains("write-refused"))
        .collect::<Vec<_>>();
    assert_eq!(refusals.len(), 1, "one fixed line: {refusals:?}");
    env.finish();
}
