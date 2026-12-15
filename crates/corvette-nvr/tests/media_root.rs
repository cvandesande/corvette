//! Serves with the index in one directory and the media in another, proving the saved catalog,
//! event pictures, pieces, playlist and download read from the media root, that the unset
//! default is the index path's parent, and that nothing media-shaped lands beside the index.

use corvette_media_bridge::review_picture;
use corvette_nvr::api_server::config::{ConfigSource, DEFAULT_CACHE_TTL};
use corvette_nvr::api_server::{ApiServer, CONNECTION_TIMEOUT};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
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
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    camera TEXT NOT NULL,
    label TEXT NOT NULL,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER,
    last_motion_ts INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS reviews (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    camera TEXT NOT NULL,
    severity TEXT NOT NULL CHECK (severity IN ('alert', 'detection')),
    start_ts INTEGER NOT NULL,
    end_ts INTEGER,
    last_activity_ts INTEGER NOT NULL
);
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

const NOW: f64 = 2000.0;
const PICTURE_BYTES: &[u8] = b"\xff\xd8corvette review picture\xff\xd9";
const STUB_JPEG: &[u8] = b"\xff\xd8\xff";
const BASE_SECONDS: i64 = 1_700_000_000;
const BASE_MILLIS: i64 = 1_700_000_000_000;

struct TestEnv {
    socket: PathBuf,
    index_dir: PathBuf,
    media_dir: PathBuf,
    handle: JoinHandle<()>,
}

impl TestEnv {
    /// `split` puts the index in `<dir>/index-dir` and the media root at `<dir>/media`;
    /// otherwise both are `<dir>/media` and the server default, the index parent, applies.
    async fn start(tag: &str, split: bool) -> Self {
        let dir = unique_dir(tag);
        std::fs::create_dir_all(dir.join("media")).expect("media dir");
        let (index_dir, media_dir) = if split {
            std::fs::create_dir_all(dir.join("index-dir")).expect("index dir");
            (dir.join("index-dir"), dir.join("media"))
        } else {
            (dir.join("media"), dir.join("media"))
        };
        let index_path = index_dir.join("index.sqlite");
        seed_index(&index_path);
        let config_addr = start_config_backing().await;
        let config = Arc::new(ConfigSource::new(config_addr, DEFAULT_CACHE_TTL));
        let stub = jpeg_stub(&dir);
        let mut server = ApiServer::bind(
            &dir.join("api.sock"),
            CONNECTION_TIMEOUT,
            config,
            &dir.join("absent.db"),
        )
        .expect("bind")
        .with_index_path(&index_path)
        .with_ffmpeg_program(&stub)
        .with_clock(|| NOW);
        if split {
            server = server.with_media_root(&media_dir);
        }
        let socket = server.socket_path().to_path_buf();
        let handle = tokio::spawn(server.serve_until(std::future::pending::<()>()));
        Self {
            socket,
            index_dir,
            media_dir,
            handle,
        }
    }

    fn seed_saved_row(&self) {
        std::fs::create_dir_all(self.media_dir.join("saved")).expect("saved dir");
        let catalog_path = self.media_dir.join("saved/catalog.sqlite");
        let catalog = Connection::open(&catalog_path).expect("catalog opens");
        catalog.execute_batch(CATALOG_SCHEMA).expect("schema");
        catalog
            .execute(
                "INSERT INTO saved \
                 (id, camera, start_ms, end_ms, duration_s, bytes, parts, event, title, note, saved_by, saved_at, ready) \
                 VALUES (500, 'front', 5000000, 5012000, 12.0, 4096, 1, NULL, NULL, NULL, 'seed', 0.0, 1)",
                params![],
            )
            .expect("seed row");
    }

    fn seed_media(&self, piece: &[u8]) {
        self.seed_saved_row();
        self.seed_piece(piece);
        let path = review_picture::picture_path(&self.media_dir, "front", 1000 * 1000, 1);
        std::fs::create_dir_all(path.parent().expect("picture dir")).expect("picture dirs");
        std::fs::write(&path, PICTURE_BYTES).expect("write picture");
    }

    /// One piece row whose bytes sit at the recorder's tree location under the media directory.
    fn seed_piece(&self, bytes: &[u8]) {
        let relative = format!("recordings/front/2023-11-14/22/{BASE_MILLIS}-1.mp4");
        let path = self.media_dir.join(&relative);
        std::fs::create_dir_all(path.parent().expect("piece dir")).expect("piece dirs");
        std::fs::write(&path, bytes).expect("write piece");
        let index = Connection::open(self.index_dir.join("index.sqlite")).expect("open index");
        index
            .execute(
                "INSERT INTO pieces \
                 (camera, seq, start_ts, end_ts, duration_s, path, size_bytes, codec) \
                 VALUES ('front', 1, ?1, ?2, 4.0, ?3, ?4, 'h264')",
                params![
                    BASE_MILLIS,
                    BASE_MILLIS + 4000,
                    relative,
                    i64::try_from(bytes.len()).expect("size")
                ],
            )
            .expect("insert piece");
    }

    async fn get(&self, path: &str) -> Vec<u8> {
        let request =
            format!("GET {path} HTTP/1.0\r\nRemote-User: alice\r\nRemote-Role: admin\r\n\r\n");
        let mut stream = UnixStream::connect(&self.socket).await.expect("connect");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .await
            .expect("read to end");
        response
    }

    async fn picture_is_offered_and_served(&self) {
        let raw = self
            .get("/corvette/api/v1/events?after=0&before=2000")
            .await;
        let list: Value = serde_json::from_slice(&http_parts(&raw).2).expect("events list parses");
        assert_eq!(
            list["reviews"][0]["media"]["snapshot"],
            json!({"url": "/corvette/api/v1/events/1/picture.jpg"}),
            "the review is offered with its picture"
        );
        let raw = self.get("/corvette/api/v1/events/1/picture.jpg").await;
        let (status, _, body) = http_parts(&raw);
        assert_eq!(status_code(&status), "200", "status {status:?}");
        assert_eq!(body, PICTURE_BYTES);
    }

    async fn saved_is_listed(&self) {
        let raw = self.get("/corvette/api/v1/saved").await;
        let (status, _, body) = http_parts(&raw);
        assert_eq!(status_code(&status), "200", "status {status:?}");
        let answer: Value = serde_json::from_slice(&body).expect("saved list parses");
        let videos = answer["videos"].clone();
        assert_eq!(videos.as_array().expect("videos").len(), 1);
        assert_eq!(videos[0]["id"], json!(500));
    }

    async fn still_is_answered(&self) {
        let raw = self
            .get(&format!(
                "/corvette/api/v1/media/front/start/{BASE_SECONDS}/end/{}/still.jpg",
                BASE_SECONDS + 4
            ))
            .await;
        let (status, headers, body) = http_parts(&raw);
        assert_eq!(status_code(&status), "200", "status {status:?}");
        assert_eq!(
            headers.get("content-type").map(String::as_str),
            Some("image/jpeg")
        );
        assert_eq!(body, STUB_JPEG);
    }

    async fn playlist_and_download_are_answered(&self) {
        let directory = format!(
            "/corvette/api/v1/media/front/start/{BASE_SECONDS}/end/{}",
            BASE_SECONDS + 4
        );
        let raw = self.get(&format!("{directory}/index.m3u8")).await;
        let (status, _, body) = http_parts(&raw);
        assert_eq!(status_code(&status), "200", "playlist status {status:?}");
        assert!(
            String::from_utf8_lossy(&body).contains("seg-0.m4s"),
            "the plan lists the piece"
        );
        let raw = self.get(&format!("{directory}/download.mp4")).await;
        let (status, _, _) = http_parts(&raw);
        assert_eq!(status_code(&status), "200", "download status {status:?}");
    }

    fn finish(self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(self.index_dir.parent().expect("test dir"));
    }
}

fn unique_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = format!("corvette-media-root-test-{}-{tag}-{id}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn jpeg_stub(dir: &Path) -> PathBuf {
    let path = dir.join("stub-decoder.sh");
    std::fs::write(&path, "#!/bin/sh\nprintf '\\377\\330\\377'\n").expect("write stub");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    path
}

fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len() + 8)
        .expect("box size fits")
        .to_be_bytes();
    [size.as_slice(), &kind, body].concat()
}

fn mp4_words(values: &[u32]) -> Vec<u8> {
    values.iter().copied().flat_map(u32::to_be_bytes).collect()
}

/// One served piece as the bridge writes it: a 90 kHz `moov` init prefix and one 4 s fragment.
fn piece_bytes() -> Vec<u8> {
    let mut entry = vec![0_u8; 78];
    entry.extend_from_slice(&mp4_box(*b"avcC", &[1]));
    let stsd = [mp4_words(&[0, 1]), mp4_box(*b"avc1", &entry)].concat();
    let mdhd = mp4_box(*b"mdhd", &mp4_words(&[0, 0, 0, 90_000]));
    let minf = mp4_box(*b"minf", &mp4_box(*b"stbl", &mp4_box(*b"stsd", &stsd)));
    let mdia = mp4_box(*b"mdia", &[mdhd, minf].concat());
    let init = mp4_box(*b"moov", &mp4_box(*b"trak", &mdia));
    let header = mp4_box(*b"tfhd", &[0, 2, 0, 0, 0, 0, 0, 1]);
    let start = mp4_box(*b"tfdt", &mp4_words(&[0x0100_0000, 0, 0]));
    let samples = mp4_box(*b"trun", &mp4_words(&[0x0000_0101, 1, 0, 360_000]));
    let traf = mp4_box(*b"traf", &[header, start, samples].concat());
    let moof = mp4_box(
        *b"moof",
        &[mp4_box(*b"mfhd", &mp4_words(&[0, 1])), traf].concat(),
    );
    let mdat = mp4_box(*b"mdat", &[mp4_words(&[16]), vec![0x5A_u8; 16]].concat());
    [init, moof, mdat].concat()
}

fn seed_index(index_path: &Path) {
    let index = Connection::open(index_path).expect("create index");
    index.execute_batch(INDEX_SCHEMA).expect("index schema");
    index
        .execute(
            "INSERT INTO reviews (camera, severity, start_ts, end_ts, last_activity_ts) \
             VALUES ('front', 'alert', 1000000, 1100000, 1100000)",
            params![],
        )
        .expect("insert review");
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
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    (status, headers, body)
}

fn status_code(status: &str) -> &str {
    status.split_whitespace().nth(1).unwrap_or_default()
}

fn fixture_config() -> String {
    json!({
        "auth": { "roles": { "admin": [] } },
        "cameras": {
            "front": { "enabled": true, "friendly_name": null, "ui": { "order": 0 },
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
                let mut request = [0_u8; 512];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(&response).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn one_directory_answers_all_three_when_the_media_root_is_unset() {
    let env = TestEnv::start("single", false).await;
    env.seed_media(b"stub-input");
    env.picture_is_offered_and_served().await;
    env.saved_is_listed().await;
    env.still_is_answered().await;
    env.finish();
}

#[tokio::test]
async fn every_media_route_answers_from_the_media_root_and_leaves_the_index_directory_alone() {
    let env = TestEnv::start("split", true).await;
    env.seed_media(&piece_bytes());
    env.picture_is_offered_and_served().await;
    env.saved_is_listed().await;
    env.still_is_answered().await;
    env.playlist_and_download_are_answered().await;
    assert!(
        env.media_dir.join("saved/catalog.sqlite").exists(),
        "the saved catalog lives under the media directory"
    );
    let entries: Vec<String> = std::fs::read_dir(&env.index_dir)
        .expect("read index dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(entries, ["index.sqlite"]);
    env.finish();
}
