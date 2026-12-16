//! The runtime camera switch through the real bridge loop: an accepted off releases
//! the connection and every role, an accepted on dials again through the boot path,
//! and a boot-off camera stays quiet until its first accepted on. Connections and
//! bytes are counted at a relay in front of the RTSP stub, so the assertions observe
//! the transport rather than internal tables.

use corvette_detect_proto::{TrackFrame, TrackInfo, encode_track_line};
use corvette_media_bridge::config::{CameraSpec, Config};
use corvette_media_bridge::event_consumer::Transport;
use corvette_media_bridge::hls::MultiCameraHlsStore;
use corvette_media_bridge::record_config::{
    CameraRecord, Gating, RecordConfig, RecordKeep, RecordMode, Saved, Scrub, Storage, Streams,
    WhenDetectionDown,
};
use corvette_media_bridge::{CameraControl, record_role, shutdown, switch_channel};
use corvette_rtsp_client::depacketize::{Codec, Frame as ClientFrame};
use corvette_rtsp_client::mock_camera::{MockCamera, MockCameraConfig};
use futures_util::StreamExt;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio_tungstenite::tungstenite::Message;

const USERNAME: &str = "admin";
const PASSWORD: &str = "test-password-not-real";

async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..250 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition never held within 5 s: {what}");
}

async fn pump<R, W>(mut reader: R, mut writer: W, counted: Option<Arc<AtomicU64>>)
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut buffer = vec![0u8; 16_384];
    loop {
        let Ok(read) = reader.read(&mut buffer).await else {
            return;
        };
        if read == 0 {
            return;
        }
        if let Some(counter) = &counted {
            counter.fetch_add(read as u64, Ordering::Relaxed);
        }
        if writer.write_all(&buffer[..read]).await.is_err() {
            return;
        }
    }
}

struct CountingRelay {
    addr: SocketAddr,
    accepts: Arc<AtomicUsize>,
    active: Arc<AtomicUsize>,
    bytes: Arc<AtomicU64>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl CountingRelay {
    async fn spawn(target: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the relay binds");
        let addr = listener.local_addr().expect("the relay address");
        let accepts = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let bytes = Arc::new(AtomicU64::new(0));
        let accept_task = {
            let (accepts, active, bytes) = (
                Arc::clone(&accepts),
                Arc::clone(&active),
                Arc::clone(&bytes),
            );
            tokio::spawn(async move {
                loop {
                    let Ok((client, _peer)) = listener.accept().await else {
                        return;
                    };
                    let Ok(camera_link) = TcpStream::connect(target).await else {
                        continue;
                    };
                    accepts.fetch_add(1, Ordering::Relaxed);
                    active.fetch_add(1, Ordering::Relaxed);
                    let (bytes, active) = (Arc::clone(&bytes), Arc::clone(&active));
                    tokio::spawn(async move {
                        let (camera_read, camera_write) = camera_link.into_split();
                        let (client_read, client_write) = client.into_split();
                        let down = pump(camera_read, client_write, Some(bytes));
                        let up = pump(client_read, camera_write, None);
                        tokio::join!(down, up);
                        active.fetch_sub(1, Ordering::Relaxed);
                    });
                }
            })
        };
        Self {
            addr,
            accepts,
            active,
            bytes,
            accept_task,
        }
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::Relaxed)
    }

    fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }
}

impl Drop for CountingRelay {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

struct Running {
    bridge: tokio::task::JoinHandle<shutdown::BridgeExit>,
    sender: corvette_media_bridge::CameraSwitchSender,
    stop: shutdown::ShutdownTrigger,
}

async fn run_bridge(
    relay_addr: SocketAddr,
    recording: Option<Arc<record_role::RecordingRuntime>>,
    off_at_boot: Vec<String>,
) -> Running {
    let mut hls_store = MultiCameraHlsStore::default();
    hls_store.register("cam");
    run_bridge_with_store(relay_addr, recording, off_at_boot, Arc::new(hls_store)).await
}

async fn run_bridge_with_store(
    relay_addr: SocketAddr,
    recording: Option<Arc<record_role::RecordingRuntime>>,
    off_at_boot: Vec<String>,
    hls_store: Arc<MultiCameraHlsStore>,
) -> Running {
    let local: SocketAddr = "127.0.0.1:0".parse().expect("a port-zero address parses");
    let (sender, receiver) = switch_channel();
    let config = Config {
        rtsp_bind_addr: local,
        fmp4_ws_bind_addr: local,
        hls_bind_addr: local,
        cameras: vec![CameraSpec {
            name: "cam".to_owned(),
            host: relay_addr.ip(),
            port: relay_addr.port(),
            path: "/stream/".to_owned(),
            username: USERNAME.to_owned(),
            password: PASSWORD.to_owned(),
            channel_capacity: None,
        }],
    };
    let (stop, watched) = shutdown::Shutdown::channel();
    let listener = corvette_media_bridge::start_with_recording(
        config,
        recording,
        hls_store,
        watched,
        CameraControl {
            off_at_boot,
            switches: Some(receiver),
        },
    )
    .await
    .expect("the three sockets bind");
    Running {
        bridge: tokio::spawn(listener),
        sender,
        stop,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_off_closes_the_connection_and_on_dials_again() {
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let running = run_bridge(relay.addr, None, Vec::new()).await;
    wait_until("the boot connection carries frames", || {
        relay.active() == 1 && relay.bytes() > 0
    })
    .await;
    assert_eq!(relay.accepts(), 1, "boot dialled exactly once");

    assert!(running.sender.set("cam", false));
    wait_until("the switch off closed the connection", || {
        relay.active() == 0
    })
    .await;
    let frozen = relay.bytes();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(relay.bytes(), frozen, "no role is still pulling frames");
    assert_eq!(relay.accepts(), 1, "releasing dialled nothing new");

    assert!(running.sender.set("cam", true));
    wait_until("the switch on redialled and frames flow", || {
        relay.accepts() == 2 && relay.active() == 1 && relay.bytes() > frozen
    })
    .await;

    assert!(running.sender.set("cam", false));
    wait_until("the second off closed the connection", || {
        relay.active() == 0
    })
    .await;
    assert!(running.sender.set("cam", true));
    wait_until("the second on carries frames again", || {
        relay.accepts() == 3 && relay.active() == 1
    })
    .await;
    let before = relay.bytes();
    wait_until("frames keep flowing", || relay.bytes() > before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_switches_and_quick_cycles_leave_one_running_set() {
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let running = run_bridge(relay.addr, None, Vec::new()).await;
    wait_until("the boot connection carries frames", || {
        relay.active() == 1 && relay.bytes() > 0
    })
    .await;

    assert!(running.sender.set("cam", false));
    wait_until("the first off closed the connection", || {
        relay.active() == 0
    })
    .await;
    let frozen = relay.bytes();
    assert!(running.sender.set("cam", false));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(relay.accepts(), 1, "a duplicate off changes nothing");
    assert_eq!(relay.bytes(), frozen, "a duplicate off wakes no traffic");

    assert!(running.sender.set("cam", true));
    wait_until("the on redialled", || {
        relay.accepts() == 2 && relay.active() == 1
    })
    .await;
    assert!(running.sender.set("cam", true));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        relay.accepts(),
        2,
        "an on while running dials no second set"
    );
    assert_eq!(relay.active(), 1, "exactly one running set");

    assert!(running.sender.set("cam", false));
    assert!(running.sender.set("cam", true));
    wait_until("the quick off-on cycle runs on a fresh set", || {
        relay.accepts() == 3 && relay.active() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        relay.active(),
        1,
        "the quick cycle left one connection and none behind"
    );
    let before = relay.bytes();
    wait_until("the single running set streams", || relay.bytes() > before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_boot_off_camera_is_not_dialled_until_its_first_on() {
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let running = run_bridge(relay.addr, None, vec!["cam".to_owned()]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(relay.accepts(), 0, "a boot-off camera is never dialled");
    assert_eq!(relay.bytes(), 0, "nothing flows for a boot-off camera");

    assert!(running.sender.set("cam", true));
    wait_until("the first on dials and frames flow", || {
        relay.accepts() == 1 && relay.bytes() > 0
    })
    .await;
    assert!(running.sender.set("cam", false));
    wait_until("the following off closes it again", || relay.active() == 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_reaches_a_clean_exit_after_a_switch_off_and_with_a_boot_off_camera() {
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let running = run_bridge(relay.addr, None, Vec::new()).await;
    wait_until("the boot connection carries frames", || relay.active() == 1).await;
    assert!(running.sender.set("cam", false));
    wait_until("the switch off closed the connection", || {
        relay.active() == 0
    })
    .await;
    running.stop.trigger();
    let exit = tokio::time::timeout(Duration::from_secs(10), running.bridge)
        .await
        .expect("the bridge ends within its deadline")
        .expect("the bridge loop does not panic");
    assert_eq!(exit, shutdown::BridgeExit::Stopped);

    let quiet = run_bridge(relay.addr, None, vec!["cam".to_owned()]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    quiet.stop.trigger();
    let exit = tokio::time::timeout(Duration::from_secs(10), quiet.bridge)
        .await
        .expect("a bridge with only a boot-off camera ends within its deadline")
        .expect("the bridge loop does not panic");
    assert_eq!(exit, shutdown::BridgeExit::Stopped);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_off_with_a_recording_camera_settles_well_inside_the_deadline() {
    let root = std::env::temp_dir().join(format!("corvette-privacy-switch-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).expect("temp root created");
    let runtime = record_role::prepare(&recording_config(&root))
        .expect("prepare succeeds")
        .expect("a recording camera prepares");
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let running = run_bridge(relay.addr, Some(Arc::new(runtime)), Vec::new()).await;
    wait_until("the boot connection carries frames", || {
        relay.active() == 1 && relay.bytes() > 0
    })
    .await;

    let began = tokio::time::Instant::now();
    assert!(running.sender.set("cam", false));
    wait_until("the recording camera released on the switch off", || {
        relay.active() == 0
    })
    .await;
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "the off must settle through the per-camera stop, not run out the 8 s deadline"
    );

    let part_dir = root.join("recordings/.part");
    let parts_left = part_dir.read_dir().map_or(0, std::iter::Iterator::count);
    assert_eq!(
        parts_left, 0,
        "the switch off left no half-written part file"
    );

    drop(running.sender);
    running.stop.trigger();
    let exit = tokio::time::timeout(Duration::from_secs(10), running.bridge)
        .await
        .expect("the bridge ends within its deadline")
        .expect("the bridge loop does not panic");
    assert_eq!(exit, shutdown::BridgeExit::Stopped);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_cycle_leaves_no_record_worker_holding_the_runtime() {
    let root = std::env::temp_dir().join(format!("corvette-privacy-join-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).expect("temp root created");
    let runtime = Arc::new(
        record_role::prepare(&recording_config(&root))
            .expect("prepare succeeds")
            .expect("a recording camera prepares"),
    );
    let hold = Arc::downgrade(&runtime);
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let running = run_bridge(relay.addr, Some(runtime), Vec::new()).await;
    wait_until("the boot connection carries frames", || {
        relay.active() == 1 && relay.bytes() > 0
    })
    .await;

    assert!(running.sender.set("cam", false));
    wait_until("the switch off closed the connection", || {
        relay.active() == 0
    })
    .await;
    assert!(running.sender.set("cam", true));
    wait_until("the switch on dialled a fresh recording set", || {
        relay.accepts() == 2 && relay.active() == 1
    })
    .await;
    assert!(running.sender.set("cam", false));
    wait_until("the second off closed the connection", || {
        relay.active() == 0
    })
    .await;

    drop(running.sender);
    running.stop.trigger();
    let exit = tokio::time::timeout(Duration::from_secs(10), running.bridge)
        .await
        .expect("the bridge ends within its deadline")
        .expect("the bridge loop does not panic");
    assert_eq!(exit, shutdown::BridgeExit::Stopped);
    assert!(
        hold.upgrade().is_none(),
        "the runtime outlived the stop drain: a record worker parked after finalizing still holds \
         it, so into_inner failed, the runtime-still-shared line was logged, and the index writer \
         was never joined"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

// The decodable triple g3 feeds its synthetic camera: undecodable stub frames never fill a window.
const SPS: &[u8] = &[
    0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe9, 0xb8, 0x08, 0x08, 0x0a, 0x00, 0x00, 0x07,
    0xd0, 0x00, 0x01, 0xd4, 0xc0, 0x80,
];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];

fn annex_b(nal: &[u8]) -> bytes::Bytes {
    let mut payload = Vec::with_capacity(nal.len().saturating_add(4));
    payload.extend_from_slice(&[0, 0, 0, 1]);
    payload.extend_from_slice(nal);
    bytes::Bytes::from(payload)
}

fn synthetic_frame(nal: &[u8], timestamp: u32) -> ClientFrame {
    ClientFrame {
        codec: Codec::H264,
        timestamp,
        payload: annex_b(nal),
    }
}

async fn feed_synthetic_h264(sender: tokio::sync::broadcast::Sender<ClientFrame>) {
    let mut timestamp: u32 = 0;
    loop {
        for nal in [SPS, PPS, IDR] {
            if sender.send(synthetic_frame(nal, timestamp)).is_err() {
                return;
            }
        }
        timestamp = timestamp.wrapping_add(3000);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn http_get(addr: SocketAddr, path: &str) -> (u16, Vec<u8>) {
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connects to the HLS listener");
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("writes the request");
    let mut response = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut response)
        .await
        .expect("reads the response");
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a well-formed response separates headers from its body");
    let status_line = String::from_utf8_lossy(&response[..split])
        .lines()
        .next()
        .expect("a status line")
        .to_owned();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status line has a code")
        .parse()
        .expect("status code is numeric");
    (status, response[split.saturating_add(4)..].to_vec())
}

async fn playlist_at(addr: SocketAddr) -> String {
    let (status, body) = http_get(addr, "/cam/playlist.m3u8").await;
    assert_eq!(status, 200, "a registered camera's playlist is always 200");
    String::from_utf8(body).expect("a playlist is UTF-8 text")
}

fn segment_count(playlist: &str) -> usize {
    playlist
        .lines()
        .filter(|line| line.starts_with("segment-"))
        .count()
}

async fn wait_for_window(addr: SocketAddr, want_segments: bool) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let text = playlist_at(addr).await;
            if segment_count(&text) >= 2 && text.contains("#EXT-X-MAP") == want_segments {
                return text;
            }
            if !want_segments && segment_count(&text) == 0 && !text.contains("#EXT-X-MAP") {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the window reaches the wanted shape before the timeout")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_off_empties_the_live_window_and_the_on_refills_it() {
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let mut registry = MultiCameraHlsStore::default();
    registry.register("cam");
    let store = Arc::new(registry);
    let running = run_bridge_with_store(relay.addr, None, Vec::new(), Arc::clone(&store)).await;
    wait_until("the boot connection carries frames", || {
        relay.active() == 1 && relay.bytes() > 0
    })
    .await;

    let hls = corvette_media_bridge::hls::HlsServer::bind("127.0.0.1:0".parse().unwrap())
        .await
        .expect("the HLS server binds");
    let hls_addr = hls
        .local_addr()
        .expect("the HLS server reports its address");
    tokio::spawn(hls.serve(Arc::clone(&store)));

    let (frames, _anchor) = tokio::sync::broadcast::channel::<ClientFrame>(64);
    let feeder = tokio::spawn(feed_synthetic_h264(frames.clone()));
    let segmenter = tokio::spawn(corvette_media_bridge::hls::run_hls_segment(
        "cam".to_owned(),
        frames.subscribe(),
        Arc::clone(&store),
    ));
    wait_for_window(hls_addr, true).await;
    let (init_status, init_body) = http_get(hls_addr, "/cam/init.mp4").await;
    assert_eq!(init_status, 200, "the live window serves its init segment");
    assert_eq!(&init_body[4..8], b"ftyp");

    feeder.abort();
    segmenter.abort();
    assert!(running.sender.set("cam", false));
    wait_until("the switch off closed the connection", || {
        relay.active() == 0
    })
    .await;
    let empty = wait_for_window(hls_addr, false).await;
    assert!(empty.starts_with("#EXTM3U\n"), "{empty}");
    assert!(
        empty.contains("#EXT-X-MEDIA-SEQUENCE:0"),
        "the emptied window answers with the boot-time no-stream shape: {empty}"
    );
    let (init_status, init_body) = http_get(hls_addr, "/cam/init.mp4").await;
    assert_eq!(init_status, 404, "no init survives the off");
    assert!(
        String::from_utf8_lossy(&init_body).contains("not resolved a parameter set"),
        "the init route keeps its existing no-stream answer"
    );

    assert!(running.sender.set("cam", true));
    wait_until("the switch on dialled again", || {
        relay.accepts() == 2 && relay.active() == 1
    })
    .await;
    let (refill_frames, _refill_anchor) = tokio::sync::broadcast::channel::<ClientFrame>(64);
    let refill_feeder = tokio::spawn(feed_synthetic_h264(refill_frames.clone()));
    let refill_segmenter = tokio::spawn(corvette_media_bridge::hls::run_hls_segment(
        "cam".to_owned(),
        refill_frames.subscribe(),
        Arc::clone(&store),
    ));
    wait_for_window(hls_addr, true).await;
    let (init_status, _) = http_get(hls_addr, "/cam/init.mp4").await;
    assert_eq!(init_status, 200, "the on repopulates the window");
    refill_feeder.abort();
    refill_segmenter.abort();
}

fn recording_config(root: &Path) -> RecordConfig {
    RecordConfig {
        saved: Saved::default(),
        cameras: vec![CameraRecord {
            name: "cam".to_owned(),
            enabled: true,
            record_enabled: true,
            piece_seconds: 4,
            motion_retention_days: 7,
            detection_retention_days: 30,
            alert_retention_days: 30,
            decode: corvette_media_bridge::record_config::Decode::Cpu,
            render_node: "/dev/dri/renderD128".to_owned(),
            gating: Gating {
                mode: RecordMode::All,
                keep: RecordKeep::Detections,
                keep_motion: false,
                pre_roll_seconds: 5,
                when_detection_down: WhenDetectionDown::Keep,
                gate_enforce: false,
            },
            scrub: Scrub::default(),
            streams: Streams {
                main: true,
                sub: false,
            },
            review: corvette_media_bridge::record_config::Review::default(),
        }],
        storage: Storage {
            block_path: Some(root.to_path_buf()),
            index_dir: None,
            retention_enforce: false,
            staging_path: None,
            staging_max_mb: 640,
        },
        warnings: Vec::new(),
    }
}

/// A camera that streams the decodable triple through the restream server, so the bridge's own
/// segmenter and record roles receive frames a stub camera's fabricated packets never provide.
async fn restream_camera() -> SocketAddr {
    let mut provider = corvette_media_bridge::restream_provider::MultiCameraProvider::default();
    provider.register("cam");
    let provider = Arc::new(provider);
    let (frames, _anchor) = tokio::sync::broadcast::channel::<ClientFrame>(64);
    tokio::spawn(feed_synthetic_h264(frames.clone()));
    tokio::spawn(corvette_media_bridge::restream_provider::run_restream_feed(
        "cam".to_owned(),
        frames.subscribe(),
        Arc::clone(&provider),
    ));
    let server =
        rtsp_restream::RtspServer::bind("127.0.0.1:0".parse().expect("a port-zero address parses"))
            .await
            .expect("the restream camera binds");
    let addr = server
        .local_addr()
        .expect("the restream camera reports its address");
    let resolved = Arc::clone(&provider);
    tokio::spawn(server.serve(provider as Arc<dyn rtsp_restream::StreamProvider>));
    wait_until("the restream camera resolves its parameter sets", || {
        rtsp_restream::StreamProvider::describe(resolved.as_ref(), "cam").is_some()
    })
    .await;
    addr
}

/// A loopback port reserved for the bridge to rebind: the fMP4-WS socket is bound inside
/// `start_with_recording` at port 0 and the chosen port is never reported back to the caller.
async fn reserved_local_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port can be reserved");
    let addr = listener
        .local_addr()
        .expect("the reserved port is reported");
    drop(listener);
    addr
}

async fn next_binary_message(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Binary(bytes))) => return bytes.to_vec(),
                Some(Ok(_)) => {}
                Some(Err(err)) => panic!("the WebSocket read failed: {err}"),
                None => panic!("the WebSocket closed before a binary message arrived"),
            }
        }
    })
    .await
    .expect("a binary message arrives within 10 s")
}

async fn run_restream_bridge(
    camera_addr: SocketAddr,
    recording: Option<Arc<record_role::RecordingRuntime>>,
    hls_store: Arc<MultiCameraHlsStore>,
    fmp4_ws_addr: SocketAddr,
) -> Running {
    let local: SocketAddr = "127.0.0.1:0".parse().expect("a port-zero address parses");
    let (sender, receiver) = switch_channel();
    let config = Config {
        rtsp_bind_addr: local,
        fmp4_ws_bind_addr: fmp4_ws_addr,
        hls_bind_addr: local,
        cameras: vec![CameraSpec {
            name: "cam".to_owned(),
            host: camera_addr.ip(),
            port: camera_addr.port(),
            path: "/cam/".to_owned(),
            username: USERNAME.to_owned(),
            password: PASSWORD.to_owned(),
            channel_capacity: None,
        }],
    };
    let (stop, watched) = shutdown::Shutdown::channel();
    let listener = corvette_media_bridge::start_with_recording(
        config,
        recording,
        hls_store,
        watched,
        CameraControl {
            off_at_boot: Vec::new(),
            switches: Some(receiver),
        },
    )
    .await
    .expect("the three sockets bind");
    Running {
        bridge: tokio::spawn(listener),
        sender,
        stop,
    }
}

fn parts_open(part_dir: &Path) -> bool {
    std::fs::read_dir(part_dir).is_ok_and(|mut entries| entries.next().is_some())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_with_a_recording_camera_joins_the_index_writer() {
    let root = std::env::temp_dir().join(format!("corvette-privacy-writer-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).expect("temp root created");
    let mut record = recording_config(&root);
    record.cameras[0].piece_seconds = 1;
    let runtime = Arc::new(
        record_role::prepare(&record)
            .expect("prepare succeeds")
            .expect("a recording camera prepares"),
    );
    let camera_addr = restream_camera().await;
    let mut registry = MultiCameraHlsStore::default();
    registry.register("cam");
    let store = Arc::new(registry);
    let zero_ws: SocketAddr = "127.0.0.1:0".parse().expect("a port-zero address parses");
    let running = run_restream_bridge(camera_addr, Some(runtime), store, zero_ws).await;
    let index_path = root.join("index.sqlite");
    let cams = [("cam".to_owned(), 1u32)];
    wait_until("a closed piece row reaches the index", || {
        corvette_media_bridge::index::Index::open(&index_path, &cams)
            .is_ok_and(|index| index.all_pieces().is_ok_and(|rows| !rows.is_empty()))
    })
    .await;

    drop(running.sender);
    running.stop.trigger();
    let exit = tokio::time::timeout(Duration::from_secs(10), running.bridge)
        .await
        .expect("the bridge ends within its deadline")
        .expect("the bridge loop does not panic");
    assert_eq!(exit, shutdown::BridgeExit::Stopped);
    // The drain joins the writer thread, so by the moment the stop returns its WAL is committed
    // and the connection closed; a skipped join leaves the side file until the runtime drops later.
    assert!(
        !root.join("index.sqlite-wal").exists(),
        "the index writer had not committed and closed when the stop returned: the drain skipped the writer join"
    );
    let index = corvette_media_bridge::index::Index::open(&index_path, &cams)
        .expect("the closed index reopens");
    assert!(
        !index
            .all_pieces()
            .expect("the closed index is readable")
            .is_empty(),
        "the finalized open piece is missing from the index: its rows landed after the stop returned"
    );
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_off_clears_the_window_only_after_the_open_piece_is_finalized() {
    let root = std::env::temp_dir().join(format!("corvette-privacy-order-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).expect("temp root created");
    let runtime = Arc::new(
        record_role::prepare(&recording_config(&root))
            .expect("prepare succeeds")
            .expect("a recording camera prepares"),
    );
    let camera_addr = restream_camera().await;
    let mut registry = MultiCameraHlsStore::default();
    registry.register("cam");
    let store = Arc::new(registry);
    let zero_ws: SocketAddr = "127.0.0.1:0".parse().expect("a port-zero address parses");
    let running =
        run_restream_bridge(camera_addr, Some(runtime), Arc::clone(&store), zero_ws).await;
    let part_dir = root.join("recordings/.part");
    wait_until(
        "the live window is full and the recorder holds an open piece",
        || store.newest_picture("cam").is_some() && parts_open(&part_dir),
    )
    .await;

    assert!(running.sender.set("cam", false));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if store.newest_picture("cam").is_none() {
            assert!(
                !parts_open(&part_dir),
                "the live window was cleared while the record role still held its open piece: the clear ran before the settle"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the switch off never cleared the live window"
        );
        tokio::task::yield_now().await;
    }

    drop(running.sender);
    running.stop.trigger();
    let exit = tokio::time::timeout(Duration::from_secs(10), running.bridge)
        .await
        .expect("the bridge ends within its deadline")
        .expect("the bridge loop does not panic");
    assert_eq!(exit, shutdown::BridgeExit::Stopped);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fmp4_viewer_opened_during_the_off_waits_for_the_next_init() {
    let camera_addr = restream_camera().await;
    let mut registry = MultiCameraHlsStore::default();
    registry.register("cam");
    let store = Arc::new(registry);
    let ws_addr = reserved_local_addr().await;
    let running = run_restream_bridge(camera_addr, None, Arc::clone(&store), ws_addr).await;
    wait_until("the dialled stream fills the live window", || {
        store.newest_picture("cam").is_some()
    })
    .await;

    // A viewer on the connected stream is served the published init straight away.
    let (mut first, _response) = tokio_tungstenite::connect_async(format!("ws://{ws_addr}/cam"))
        .await
        .expect("the fMP4 route accepts a viewer");
    let published_init = next_binary_message(&mut first).await;
    assert_eq!(
        &published_init[4..8],
        *b"ftyp",
        "the first message on a live stream is its init segment"
    );
    drop(first);

    assert!(running.sender.set("cam", false));
    wait_until("the off empties the live window", || {
        store.newest_picture("cam").is_none()
    })
    .await;
    // One await-free switch stretch runs the clear then the forget: an empty window implies a forgotten init.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (mut waiting, _response) = tokio_tungstenite::connect_async(format!("ws://{ws_addr}/cam"))
        .await
        .expect("the fMP4 route accepts a viewer while the camera is off");
    let stale =
        tokio::time::timeout(Duration::from_secs(2), next_binary_message(&mut waiting)).await;
    assert!(
        stale.is_err(),
        "a viewer opened during the off was handed the previous stream's init: the off must forget \
         the published init so the viewer blocks until a live stream publishes one"
    );

    assert!(running.sender.set("cam", true));
    let late_init = next_binary_message(&mut waiting).await;
    assert_eq!(
        &late_init[4..8],
        *b"ftyp",
        "the redialled stream's init reaches the viewer that was blocked on it"
    );
    assert!(
        late_init.windows(SPS.len()).any(|window| window == SPS),
        "the init the viewer waited for carries the live stream's parameter set"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_worker_releases_the_runtime_once_its_recorder_is_built() {
    let root = std::env::temp_dir().join(format!("corvette-privacy-park-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).expect("temp root created");
    let runtime = Arc::new(
        record_role::prepare(&recording_config(&root))
            .expect("prepare succeeds")
            .expect("a recording camera prepares"),
    );
    let (frames, _anchor) = tokio::sync::broadcast::channel::<ClientFrame>(64);
    tokio::spawn(feed_synthetic_h264(frames.clone()));
    let worker_frames = frames.clone();
    let (_process_stop, stop) = shutdown::Shutdown::channel();
    let (camera_stop_trigger, camera_stop) = shutdown::Shutdown::channel();
    let (settled_tx, mut settled_rx) = tokio::sync::watch::channel(false);
    let closure_runtime = Arc::clone(&runtime);
    let supervised = corvette_media_bridge::supervise::spawn_supervised_with(
        "cam/record".to_owned(),
        move || {
            record_role::record_task(
                Arc::clone(&closure_runtime),
                "cam".to_owned(),
                worker_frames.subscribe(),
                stop.clone(),
                camera_stop.clone(),
                settled_tx.clone(),
            )
        },
    );
    let part_dir = root.join("recordings/.part");
    wait_until("the worker opened its first piece", || {
        parts_open(&part_dir)
    })
    .await;
    // An open piece proves the worker ran past building its recorder, so the holders left while
    // parked are this Arc and the supervisor's respawn closure; the worker's own clone must be
    // gone then, or no stop can ever take the runtime back.
    wait_until(
        "the worker released the runtime after building its recorder",
        || Arc::strong_count(&runtime) == 2,
    )
    .await;
    camera_stop_trigger.trigger();
    // The same watch production's drain waits: the stop arm's blocking finalize lands before it.
    tokio::time::timeout(Duration::from_secs(10), settled_rx.wait_for(|done| *done))
        .await
        .expect("the record worker finalizes within its deadline")
        .expect("the settled sender is held by this test until then");
    drop(supervised);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}

fn cam_reviews(root: &Path) -> Vec<(Option<i64>, i64)> {
    let raw = rusqlite::Connection::open_with_flags(
        root.join("index.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("read-only reopen");
    let mut statement = raw
        .prepare("SELECT end_ts, last_activity_ts FROM reviews WHERE camera = 'cam' ORDER BY id")
        .expect("reviews readable");
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("reviews query");
    rows.map(|row| row.expect("review row")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_off_closes_the_open_review_and_the_on_does_not_reopen_it() {
    let root = std::env::temp_dir().join(format!("corvette-privacy-review-{}", std::process::id()));
    std::fs::remove_dir_all(&root).ok();
    std::fs::create_dir_all(&root).expect("temp root created");
    let runtime = Arc::new(
        record_role::prepare(&recording_config(&root))
            .expect("prepare succeeds")
            .expect("a recording camera prepares"),
    );
    let socket = root.join("events.sock");
    let listener = UnixListener::bind(&socket).expect("the events socket binds");
    let (consumer_stop, consumer_watch) = shutdown::Shutdown::channel();
    let _consumer = runtime.spawn_event_consumer(socket, Transport::TrackEvents, &consumer_watch);
    let camera = MockCamera::spawn(MockCameraConfig::new().credentials(USERNAME, PASSWORD))
        .await
        .expect("the stub camera starts");
    let relay = CountingRelay::spawn(camera.addr()).await;
    let running = run_bridge(relay.addr, Some(runtime), Vec::new()).await;
    wait_until("the boot connection carries frames", || relay.active() == 1).await;
    let (mut feed, _peer) = listener.accept().await.expect("the consumer connects");
    let seen = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is past the epoch")
        .as_secs_f64();
    let activity_ms = i64::try_from(std::time::Duration::from_secs_f64(seen).as_millis())
        .expect("the clock fits i64 milliseconds");
    let start = TrackInfo {
        camera: "cam".to_owned(),
        track_id: "p".to_owned(),
        label: "person".to_owned(),
        bounds: [0.1, 0.2, 0.3, 0.4],
        zones: Vec::new(),
        first_motion: Some(seen),
        last_seen: seen,
    };
    let line = encode_track_line(&TrackFrame::Start(start), 1);
    feed.write_all(&line).await.expect("the line is written");
    let opened = || {
        cam_reviews(&root)
            .first()
            .is_some_and(|(end, activity)| end.is_none() && *activity == activity_ms)
    };
    wait_until(
        "the event line opened an alert review at its own time",
        opened,
    )
    .await;
    let closed_at = activity_ms + corvette_media_bridge::index::ALERT_EVENT_CUTOFF_MS;
    assert!(running.sender.set("cam", false));
    wait_until("the switch off closed the connection", || {
        relay.active() == 0
    })
    .await;
    wait_until(
        "the off closed the review at last activity plus the alert cutoff",
        || {
            cam_reviews(&root)
                .first()
                .is_some_and(|(end, _)| *end == Some(closed_at))
        },
    )
    .await;
    assert!(running.sender.set("cam", true));
    wait_until("the on dialled again", || {
        relay.accepts() == 2 && relay.active() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        cam_reviews(&root),
        vec![(Some(closed_at), activity_ms)],
        "the on leaves the review closed and opens none"
    );

    drop(feed);
    drop(listener);
    drop(running.sender);
    consumer_stop.trigger();
    running.stop.trigger();
    let exit = tokio::time::timeout(Duration::from_secs(10), running.bridge)
        .await
        .expect("the bridge ends within its deadline")
        .expect("the bridge loop does not panic");
    assert_eq!(exit, shutdown::BridgeExit::Stopped);
    std::fs::remove_dir_all(&root).expect("temp root removed");
}
