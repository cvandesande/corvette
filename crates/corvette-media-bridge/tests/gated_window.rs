//! Whole-range gate integration: encoded feed lines arrive over an events socket into the production consumer and index writer, review and coverage follow them, and the writer-thread gate tick decides every staged camera in one range.

use bytes::Bytes;
use corvette_detect_proto::{
    AliveLine, AliveState, TrackFrame, TrackInfo, encode_alive_line, encode_track_line,
};
use corvette_media_bridge::coverage::Coverage;
use corvette_media_bridge::event_consumer::Transport;
use corvette_media_bridge::fmp4::{Fragmenter, InitSegmentTracker};
use corvette_media_bridge::index::{Index, ReviewOverlap};
use corvette_media_bridge::record_config::{self, RecordConfig};
use corvette_media_bridge::record_role;
use corvette_media_bridge::shutdown::Shutdown;
use corvette_rtsp_client::depacketize::{Codec, Frame};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

const S: i64 = 1_000;
const LEAD: i64 = 5 * S;
const SETTLE: i64 = LEAD + 90 * S;
const HEAD: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\n\r\n";

fn epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            let millis = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
            i64::try_from(millis).unwrap_or(i64::MAX)
        })
}

fn wall_seconds() -> u64 {
    u64::try_from(epoch_ms() / S).unwrap_or(0)
}

fn toml_with(block: &Path, staging: &Path) -> String {
    let mut text = String::new();
    for (camera, enforce) in [
        ("front", true),
        ("back", true),
        ("porch", true),
        ("dry", false),
        ("shed", true),
    ] {
        write!(text, "[[cameras]]\nname = \"{camera}\"\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n\n[cameras.record]\nmode = \"events\"\ngate_enforce = {enforce}\n\n")
            .expect("writing to a String cannot fail");
    }
    write!(
        text,
        "[storage.block]\npath = \"{}\"\n\n[storage.staging]\npath = \"{}\"\nmax_mb = 64\n",
        block.display(),
        staging.display()
    )
    .expect("writing to a String cannot fail");
    text
}

fn annex_b(nal: &[u8]) -> Bytes {
    let mut payload = Vec::with_capacity(nal.len().saturating_add(4));
    payload.extend_from_slice(&[0, 0, 0, 1]);
    payload.extend_from_slice(nal);
    Bytes::from(payload)
}

fn frame(timestamp: u32, nal: &[u8]) -> Frame {
    Frame {
        codec: Codec::H264,
        timestamp,
        payload: annex_b(nal),
    }
}

fn piece_bytes() -> Vec<u8> {
    let mut tracker = InitSegmentTracker::default();
    tracker.observe(&frame(0, &[0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01]));
    let mut piece = tracker
        .observe(&frame(0, &[0x68, 0xce, 0x3c, 0x80]))
        .expect("SPS and PPS complete the init segment")
        .to_vec();
    let mut fragmenter = Fragmenter::default();
    for (index, timestamp) in [0u32, 3000].iter().enumerate() {
        let nal: &[u8] = if index == 0 {
            &[0x65, 0x88, 0x84, 0x21]
        } else {
            &[0x41, 0x9a, 0x24, 0x6c]
        };
        piece.extend_from_slice(
            &fragmenter
                .next(&frame(*timestamp, nal))
                .expect("each VCL slice yields one fragment")
                .bytes,
        );
    }
    piece
}

fn stage(staging: &Path, camera: &str, seq: u64, start_ms: i64, end_ms: i64) -> PathBuf {
    let dir = staging.join(camera);
    fs::create_dir_all(&dir).expect("staging camera directory created");
    let path = dir.join(format!("{start_ms}-{seq}-{end_ms}.mp4"));
    fs::write(&path, piece_bytes()).expect("staged piece written");
    path
}

fn chunk_frame(line: &[u8]) -> Vec<u8> {
    let mut framed = format!("{:x}\r\n", line.len()).into_bytes();
    framed.extend_from_slice(line);
    framed.extend_from_slice(b"\r\n");
    framed
}

fn alive(camera: &str, sequence: u64, second: u64) -> Vec<u8> {
    encode_alive_line(&AliveLine {
        camera: camera.to_owned(),
        sequence,
        second,
        produced_through: second,
        processed_through: second,
        processed_in_second: 5,
        skipped_from_ms: 0,
        skipped_to_ms: 0,
        state: AliveState::Ok,
    })
}

fn front_track(kind: char, seconds: u64) -> TrackFrame {
    let seen = f64::from(u32::try_from(seconds).unwrap_or(u32::MAX));
    match kind {
        's' => TrackFrame::Start(TrackInfo {
            camera: "front".to_owned(),
            track_id: "t1".to_owned(),
            label: "person".to_owned(),
            bounds: [0.1, 0.2, 0.3, 0.4],
            zones: vec!["yard".to_owned()],
            first_motion: Some(seen),
            last_seen: seen,
        }),
        'u' => TrackFrame::Update(TrackInfo {
            camera: "front".to_owned(),
            track_id: "t1".to_owned(),
            label: "person".to_owned(),
            bounds: [0.1, 0.2, 0.3, 0.4],
            zones: vec!["yard".to_owned()],
            first_motion: Some(f64::from(
                u32::try_from(seconds.saturating_sub(40)).unwrap_or(u32::MAX),
            )),
            last_seen: seen,
        }),
        _ => TrackFrame::End {
            camera: "front".to_owned(),
            track_id: "t1".to_owned(),
        },
    }
}

async fn serve_events(socket: PathBuf, track_seconds: HashMap<u64, char>, shed_gap: (u64, u64)) {
    let listener = UnixListener::bind(&socket).expect("events stub socket binds");
    let (mut stream, _) = listener.accept().await.expect("consumer connects");
    let mut head = [0u8; 1024];
    let mut seen = Vec::new();
    while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut head).await.expect("request read");
        if read == 0 {
            return;
        }
        seen.extend_from_slice(&head[..read]);
    }
    stream.write_all(HEAD).await.expect("head written");
    let mut sequences: HashMap<&'static str, u64> = HashMap::new();
    let mut next_sequence = |camera: &'static str| {
        *sequences
            .entry(camera)
            .and_modify(|number| *number = number.saturating_add(1))
            .or_insert(1)
    };
    let start_second = wall_seconds().saturating_sub(315);
    for second in start_second..=wall_seconds() {
        let mut lines = Vec::new();
        for camera in ["front", "back", "dry", "shed"] {
            if camera == "shed" && (shed_gap.0..=shed_gap.1).contains(&second) {
                next_sequence(camera);
                continue;
            }
            lines.push(chunk_frame(&alive(camera, next_sequence(camera), second)));
            if camera == "front"
                && let Some(kind) = track_seconds.get(&second)
            {
                let line = encode_track_line(&front_track(*kind, second), next_sequence(camera));
                lines.push(chunk_frame(&line));
            }
        }
        for line in lines {
            stream.write_all(&line).await.expect("line written");
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    loop {
        for camera in ["front", "back", "dry", "shed"] {
            let second = wall_seconds();
            let line = chunk_frame(&alive(camera, next_sequence(camera), second));
            if stream.write_all(&line).await.is_err() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn count_matching_files_outside_scrub(dir: &Path, needle: &str) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries.flatten().fold(0, |count, entry| {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "scrub") {
                return count;
            }
            count.saturating_add(count_matching_files_outside_scrub(&path, needle))
        } else if path.to_string_lossy().contains(needle) {
            count.saturating_add(1)
        } else {
            count
        }
    })
}

fn track_map(now_ms: i64) -> HashMap<u64, char> {
    [
        ((now_ms.saturating_sub(290 * S)) / S, 's'),
        ((now_ms.saturating_sub(250 * S)) / S, 'u'),
        ((now_ms.saturating_sub(245 * S)) / S, 'e'),
    ]
    .into_iter()
    .map(|(second, kind)| {
        (
            u64::try_from(second).expect("a post-epoch track second"),
            kind,
        )
    })
    .collect()
}

fn open_reader(block: &Path) -> Index {
    Index::open(
        &block.join("index.sqlite"),
        &[
            ("front".to_owned(), 60u32),
            ("back".to_owned(), 60u32),
            ("porch".to_owned(), 60u32),
            ("dry".to_owned(), 60u32),
            ("shed".to_owned(), 60u32),
        ],
    )
    .expect("reader index opens")
}

fn wait_for(label: &str, timeout: Duration, condition: impl Fn() -> bool) {
    let deadline = Instant::now()
        .checked_add(timeout)
        .expect("deadline inside the clock range");
    while !condition() {
        assert!(Instant::now() < deadline, "{label}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn proven(coverage: &Coverage, camera: &str, start: i64, settled: i64) -> bool {
    coverage
        .processed_through(camera)
        .is_some_and(|through| through >= settled)
        && coverage.is_covered(camera, start.saturating_sub(LEAD), settled)
}

fn feed_applied(coverage: &Coverage, reader: &Index, start: i64, end: i64, settled: i64) -> bool {
    reader
        .has_review_overlap(&ReviewOverlap {
            camera: "front",
            from_ms: start,
            to_ms: end.saturating_add(LEAD),
            now_ms: epoch_ms(),
            alerts_only: false,
        })
        .expect("review overlap reads")
        && proven(coverage, "front", start, settled)
        && proven(coverage, "back", start, settled)
        && proven(coverage, "dry", start, settled)
}

fn assert_outcome(block: &Path, index: &Index, coverage: &Coverage, start: i64, end: i64) {
    let rows = index.all_pieces().expect("rows read");
    let cameras: HashMap<String, usize> = rows.iter().fold(HashMap::new(), |mut counts, row| {
        counts
            .entry(row.camera.clone())
            .and_modify(|count| *count = count.saturating_add(1))
            .or_insert(1);
        counts
    });
    assert_eq!(
        cameras.get("front"),
        Some(&1),
        "the matched piece moved with its row"
    );
    assert_eq!(cameras.get("dry"), Some(&1), "the dry-run piece moved");
    assert_eq!(
        cameras.get("porch"),
        Some(&2),
        "the outage keeps both pieces"
    );
    assert_eq!(
        cameras.get("shed"),
        Some(&1),
        "the camera whose coverage lost its proof span is kept, not dropped"
    );
    assert_eq!(
        cameras.get("back"),
        None,
        "the proven unmatched piece is dropped without a row"
    );
    for row in &rows {
        assert!(
            block.join(&row.path).is_file(),
            "a moved piece sits at its row path"
        );
    }
    assert_eq!(
        count_matching_files_outside_scrub(block, "back"),
        0,
        "a dropped piece never creates a block-root file"
    );
    let moved_front = rows
        .iter()
        .find(|row| row.camera == "front")
        .expect("the front row");
    assert_eq!(
        fs::read(block.join(&moved_front.path)).expect("moved piece read"),
        piece_bytes(),
        "the moved piece keeps its bytes"
    );
    assert!(
        !index
            .has_review_overlap(&ReviewOverlap {
                camera: "back",
                from_ms: start,
                to_ms: end.saturating_add(LEAD),
                now_ms: epoch_ms(),
                alerts_only: false,
            })
            .expect("back overlap reads"),
        "the dropped camera has no review row"
    );
    assert!(
        coverage.processed_through("porch").is_none(),
        "the silent camera was never proved processed"
    );
    assert!(
        coverage
            .processed_through("shed")
            .is_some_and(|through| through >= end.saturating_add(SETTLE)),
        "the shed camera was proved processed past the settle time, so only the coverage gap holds its piece"
    );
}

#[test]
fn feed_lines_over_a_range_move_matched_keep_the_outage_and_drop_proven_footage() {
    let root = std::env::temp_dir().join(format!("corvette-gated-window-{}", std::process::id()));
    fs::remove_dir_all(&root).ok();
    let block = root.join("block");
    let staging = std::path::Path::new("/dev/shm")
        .join(format!("corvette-gated-window-{}", std::process::id()))
        .join("staging");
    fs::create_dir_all(&block).expect("block directory created");
    fs::create_dir_all(&staging).expect("staging directory created");

    let now_ms = epoch_ms();
    let start = now_ms - 300 * S;
    let end = now_ms - 240 * S;
    let settled = end + SETTLE;
    // The shed camera's feed loses seconds inside its proof span, and the sequence counts
    // the lost lines, so the gap is visible to the coverage proof either way.
    let shed_gap = (
        u64::try_from((now_ms - 230 * S) / S).expect("post-epoch gap start"),
        u64::try_from((now_ms - 225 * S) / S).expect("post-epoch gap end"),
    );

    let record: RecordConfig =
        record_config::parse(&toml_with(&block, &staging)).expect("window toml parses");
    let runtime = Arc::new(
        record_role::prepare(&record)
            .expect("record role prepares")
            .expect("events cameras record"),
    );
    let coverage = runtime.coverage();
    let reader = open_reader(&block);

    let runtime_handle = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime builds");
    let _guard = runtime_handle.enter();
    let socket = root.join("events.sock");
    let server = tokio::spawn(serve_events(socket.clone(), track_map(now_ms), shed_gap));
    let (stop_trigger, stop) = Shutdown::channel();
    let consumer = runtime.spawn_event_consumer(socket, Transport::EventsHttp, &stop);

    wait_for(
        "feed lines never reached the index",
        Duration::from_secs(15),
        || feed_applied(&coverage, &reader, start, end, settled),
    );

    let staged = [
        stage(&staging, "front", 1, start, end),
        stage(&staging, "back", 1, start, end),
        stage(&staging, "porch", 1, start, end),
        stage(&staging, "porch", 2, start + 61 * S, end + 61 * S),
        stage(&staging, "dry", 1, start, end),
        stage(&staging, "shed", 1, start, end),
    ];
    wait_for(
        "the writer-thread gate tick never decided every staged piece without touching the block root",
        Duration::from_secs(25),
        || {
            !staged.iter().any(|path| path.exists())
                && count_matching_files_outside_scrub(&block, "back") == 0
        },
    );

    stop_trigger.trigger();
    runtime_handle
        .block_on(consumer)
        .expect("consumer ends on stop");
    drop(server);
    let index = Arc::try_unwrap(runtime)
        .expect("the consumer released the runtime")
        .into_writer()
        .join()
        .expect("the writer thread ends");
    runtime_handle.shutdown_timeout(Duration::from_secs(2));

    assert_outcome(&block, &index, &coverage, start, end);
    fs::remove_dir_all(&root).ok();
    fs::remove_dir_all(staging.parent().expect("staging parent")).ok();
}
