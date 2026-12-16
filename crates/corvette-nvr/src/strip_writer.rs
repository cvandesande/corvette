//! One beat loop per camera turns a fresh detector frame into a strip picture: at most one per active second, one per ten quiet seconds, encoded through the review picture's bounded children and appended to the minute store.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::detect::{FrameRing, RingFrame};
use crate::review_picture::{encode_jpeg, shrink_jpeg};
use crate::strip_store::{self, AppendOutcome};
use corvette_log::{Component, Occurrence, RateWindow};

const BEAT_INTERVAL: Duration = Duration::from_millis(250);
const FRESH_MS: i64 = 2_000;
const ACTIVE_WINDOW_S: i64 = 5;
const QUIET_INTERVAL_S: i64 = 10;
const STRIP_WIDTH_PX: u64 = 320;
const MS_PER_SECOND: i64 = 1_000;
const MS_PER_MINUTE: i64 = 60_000;
const SKIP_WORD: &str = "strip writer skipped beats without a fresh frame";
const APPEND_WORD: &str = "strip picture append failed";
const ENCODE_WORD: &str = "strip picture encode failed";

pub(crate) type Enabled = Arc<dyn Fn() -> Vec<(String, bool)> + Send + Sync>;

type Encoder<'a> = dyn Fn(&RingFrame) -> Result<Vec<u8>, String> + 'a;

/// Everything the writer reads each beat: the media root the store lives under, each camera's ring, and the live per-camera enabled switch re-read every beat.
pub(crate) struct WriterSettings {
    pub(crate) root: PathBuf,
    pub(crate) rings: HashMap<String, Arc<FrameRing>>,
    pub(crate) enabled: Enabled,
}

/// The running writer: one thread per camera, each ending within one beat interval of `stop` being set; every encode child is waited on by the encode call that spawned it.
pub(crate) struct StripWriter {
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl StripWriter {
    pub(crate) async fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let panicked = tokio::task::spawn_blocking(move || {
            self.workers
                .into_iter()
                .map(|worker| usize::from(worker.join().is_err()))
                .sum::<usize>()
        })
        .await;
        if panicked.map_or(true, |count| count > 0) {
            corvette_log::error(Component::Nvr, "a strip writer thread panicked");
        }
    }
}

/// Builds the settings from the detection handle: rings and the live per-camera privacy switch come from there, the root from the review store's media root.
pub(crate) fn from_handle(
    root: PathBuf,
    handle: &crate::detect_service::DetectionHandle,
    picture_cameras: Option<&std::collections::HashSet<String>>,
) -> WriterSettings {
    let switch = handle.clone();
    let mut rings = handle.frame_rings();
    keep_picture_rings(&mut rings, picture_cameras);
    WriterSettings {
        root,
        rings,
        enabled: Arc::new(move || switch.enabled_snapshot()),
    }
}

/// Keeps the rings of the cameras whose `scrub.enabled` is on; no camera list means every camera keeps pictures. The list is read when the writer is built, so the switch is restart-required.
pub(crate) fn keep_picture_rings(
    rings: &mut HashMap<String, Arc<FrameRing>>,
    picture_cameras: Option<&std::collections::HashSet<String>>,
) {
    if let Some(allowed) = picture_cameras {
        rings.retain(|camera, _| allowed.contains(camera));
    }
}

/// Starts one beat thread per camera in `settings.rings`; needs a tokio runtime handle for the encode children, so call it from async context.
pub(crate) fn spawn(settings: WriterSettings) -> StripWriter {
    corvette_log::info(
        Component::Scrub,
        format_args!("strip writer started: {} cameras", settings.rings.len()),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let runtime = tokio::runtime::Handle::current();
    let mut workers = Vec::with_capacity(settings.rings.len());
    for (camera, ring) in settings.rings {
        let worker_stop = Arc::clone(&stop);
        let worker_runtime = runtime.clone();
        let enabled = Arc::clone(&settings.enabled);
        let root = settings.root.clone();
        workers.push(std::thread::spawn(move || {
            let encode = |frame: &RingFrame| encode_frame(&worker_runtime, frame);
            let worker = CameraWorker {
                camera: &camera,
                ring: &ring,
                root: &root,
                enabled: &*enabled,
                encode: &encode,
            };
            let mut state = Beat::default();
            while !worker_stop.load(Ordering::Relaxed) {
                beat(&worker, &mut state, epoch_ms());
                std::thread::sleep(BEAT_INTERVAL);
            }
        }));
    }
    StripWriter { stop, workers }
}

fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

struct CameraWorker<'a> {
    camera: &'a str,
    ring: &'a FrameRing,
    root: &'a Path,
    enabled: &'a dyn Fn() -> Vec<(String, bool)>,
    encode: &'a Encoder<'a>,
}

#[derive(Default)]
struct Beat {
    last_picture_second: Option<i64>,
    minute_start_ms: Option<i64>,
    minute_pictures: u64,
    minute_bytes: u64,
    window: RateWindow,
}

/// One camera beat: privacy gate, cadence gate, freshness, encode, append; a failed attempt still consumes the camera's current window so a persistent fault retries at most at the cadence.
fn beat(worker: &CameraWorker<'_>, state: &mut Beat, now_ms: i64) {
    let now_seconds = now_ms.div_euclid(MS_PER_SECOND);
    let now_seconds64 = epoch_seconds(now_ms);
    state.window.close_expired(now_seconds64);
    if !(worker.enabled)()
        .into_iter()
        .any(|(camera, on)| camera == worker.camera && on)
    {
        return;
    }
    let active = worker.ring.active_within(now_seconds, ACTIVE_WINDOW_S);
    let floor = match state.last_picture_second {
        None => i64::MIN,
        Some(last) if active => last,
        Some(last) => last.saturating_add(QUIET_INTERVAL_S).saturating_sub(1),
    };
    if now_seconds <= floor {
        return;
    }
    let Some(frame) = worker.ring.nearest(now_ms, FRESH_MS) else {
        rate_warn(
            state,
            worker.camera,
            now_seconds64,
            SKIP_WORD,
            &format!("{}: {SKIP_WORD}", worker.camera),
        );
        return;
    };
    state.last_picture_second = Some(now_seconds);
    let Some(jpeg) = encode_picture(worker, state, &frame, now_seconds64) else {
        return;
    };
    match strip_store::append(worker.root, worker.camera, frame.time_ms, &jpeg) {
        Ok(AppendOutcome::Written) => note_minute(worker.camera, state, frame.time_ms, jpeg.len()),
        Ok(AppendOutcome::DroppedStale) => {}
        Err(fault) => rate_warn(
            state,
            worker.camera,
            now_seconds64,
            APPEND_WORD,
            &format!("{}: {APPEND_WORD}: {fault}", worker.camera),
        ),
    }
}

fn epoch_seconds(now_ms: i64) -> u64 {
    u64::try_from(now_ms.div_euclid(MS_PER_SECOND)).unwrap_or(0)
}

fn rate_warn(state: &mut Beat, camera: &str, now_seconds: u64, word: &str, first_line: &str) {
    match state
        .window
        .observe(now_seconds, Component::Scrub, Some(camera), word)
    {
        Occurrence::First => corvette_log::warn(Component::Scrub, first_line),
        Occurrence::Repeat => {}
    }
}

fn encode_picture(
    worker: &CameraWorker<'_>,
    state: &mut Beat,
    frame: &RingFrame,
    now_seconds: u64,
) -> Option<Vec<u8>> {
    match (worker.encode)(frame) {
        Ok(jpeg) => Some(jpeg),
        Err(reason) => {
            rate_warn(
                state,
                worker.camera,
                now_seconds,
                ENCODE_WORD,
                &format!("{}: {ENCODE_WORD}: {reason}", worker.camera),
            );
            None
        }
    }
}

fn encode_frame(runtime: &tokio::runtime::Handle, frame: &RingFrame) -> Result<Vec<u8>, String> {
    let mut jpeg = runtime
        .block_on(encode_jpeg(&frame.data, frame.width, frame.height))
        .map_err(|reason| format!("{reason}"))?;
    let divisor = shrink_divisor(u64::from(frame.width));
    if divisor > 1 {
        jpeg = runtime
            .block_on(shrink_jpeg(&jpeg, divisor))
            .map_err(|reason| format!("{reason}"))?;
    }
    Ok(jpeg)
}

/// The nearest whole ratio of frame width to strip width, never below one; at this ratio a multiple of 320 lands exactly on it.
fn shrink_divisor(width: u64) -> u32 {
    let rounded = width.saturating_add(STRIP_WIDTH_PX / 2) / STRIP_WIDTH_PX;
    u32::try_from(rounded).unwrap_or(1).max(1)
}

/// Accumulates one written record; opening a new minute closes the previous one's debug line.
fn note_minute(camera: &str, state: &mut Beat, wall_ms: i64, jpeg_len: usize) {
    let minute_ms = wall_ms
        .div_euclid(MS_PER_MINUTE)
        .saturating_mul(MS_PER_MINUTE);
    if state.minute_start_ms != Some(minute_ms) {
        close_previous_minute(camera, state);
        state.minute_start_ms = Some(minute_ms);
    }
    state.minute_pictures = state.minute_pictures.saturating_add(1);
    state.minute_bytes = state.minute_bytes.saturating_add(jpeg_len as u64);
}

fn close_previous_minute(camera: &str, state: &mut Beat) {
    let Some(start) = state.minute_start_ms else {
        return;
    };
    if state.minute_pictures > 0 {
        let when = corvette_log::utc_time(epoch_seconds(start));
        let kilobytes = state.minute_bytes.saturating_add(512) / 1024;
        corvette_log::debug(
            Component::Scrub,
            format_args!(
                "{camera}: minute {:02}:{:02} written: {} pictures, {kilobytes} KB",
                when.hour, when.minute, state.minute_pictures
            ),
        );
    }
    state.minute_pictures = 0;
    state.minute_bytes = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn a_camera_with_pictures_switched_off_keeps_no_ring() {
        use std::collections::HashSet;
        let all = || {
            HashMap::from([
                ("front".to_owned(), Arc::new(FrameRing::new())),
                ("back".to_owned(), Arc::new(FrameRing::new())),
            ])
        };
        let mut listed = all();
        keep_picture_rings(&mut listed, Some(&HashSet::from(["front".to_owned()])));
        assert!(
            listed.contains_key("front") && !listed.contains_key("back"),
            "a camera without picture settings keeps no ring, so it writes no store bytes"
        );
        let mut unlisted = all();
        keep_picture_rings(&mut unlisted, None);
        assert_eq!(unlisted.len(), 2, "no camera list leaves every camera in");
    }

    fn test_frame(time_ms: i64, width: u32, height: u32) -> RingFrame {
        let len = usize::try_from(
            u64::from(width)
                .saturating_mul(u64::from(height))
                .saturating_mul(3)
                / 2,
        )
        .expect("small");
        RingFrame {
            time_ms,
            width,
            height,
            data: Arc::new(vec![0x80u8; len]),
            objects: Vec::new(),
        }
    }

    fn always_on() -> Vec<(String, bool)> {
        vec![("front".to_owned(), true)]
    }

    fn privacy_off() -> Vec<(String, bool)> {
        vec![("front".to_owned(), false)]
    }

    fn both_on() -> Vec<(String, bool)> {
        vec![("front".to_owned(), true), ("back".to_owned(), true)]
    }

    /// utime + stime + waited-for children, jiffies at 100 Hz: /proc/self/stat fields after the comm field.
    fn cpu_jiffies(stat: &str) -> u64 {
        stat.get(stat.rfind(')').expect("comm").saturating_add(2)..)
            .expect("past comm")
            .split(' ')
            .skip(11)
            .take(4)
            .fold(0u64, |acc, word| {
                acc.saturating_add(word.parse::<u64>().expect("jiffies"))
            })
    }

    fn tools_present() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    }

    struct Harness {
        root: PathBuf,
        runtime: tokio::runtime::Runtime,
        t0: i64,
        encode: Box<Encoder<'static>>,
    }

    impl Harness {
        fn new(tag: &str) -> Self {
            let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "corvette-strip-writer-{}-{tag}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).expect("temp root");
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            let handle = runtime.handle().clone();
            Self {
                root,
                t0: epoch_ms(),
                encode: Box::new(move |frame| encode_frame(&handle, frame)),
                runtime,
            }
        }

        fn worker<'a>(
            &'a self,
            ring: &'a FrameRing,
            enabled: &'a dyn Fn() -> Vec<(String, bool)>,
        ) -> CameraWorker<'a> {
            CameraWorker {
                camera: "front",
                ring,
                root: &self.root,
                enabled,
                encode: &self.encode,
            }
        }

        fn records(&self, camera: &str) -> Vec<strip_store::StripRecord> {
            strip_store::read_range(
                &self.root,
                camera,
                self.t0.saturating_sub(3_600_000),
                self.t0.saturating_add(3_600_000),
            )
            .expect("store reads")
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _cleaned = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn the_cadence_gate_holds_one_picture_per_active_second_and_one_per_ten_quiet_seconds() {
        if !tools_present() {
            eprintln!("skipping: ffmpeg is not on the PATH");
            return;
        }
        let harness = Harness::new("cadence");
        let now = epoch_ms();
        let now_seconds = now / MS_PER_SECOND;
        let base = now_seconds * MS_PER_SECOND + 100;
        let ring = FrameRing::new();
        ring.push(test_frame(base, 64, 48));
        ring.mark_active(now_seconds);
        let worker = harness.worker(&ring, &always_on);
        let mut state = Beat::default();
        beat(&worker, &mut state, base);
        ring.push(test_frame(base + 100, 64, 48));
        beat(&worker, &mut state, base + 100);
        assert_eq!(
            harness.records("front").len(),
            1,
            "two fresh frames in one active second write one picture"
        );
        ring.push(test_frame(base + 1_000, 64, 48));
        ring.mark_active(now_seconds + 1);
        beat(&worker, &mut state, base + 1_000);
        assert_eq!(
            harness.records("front").len(),
            2,
            "the next active second writes again"
        );
        let quiet_ring = FrameRing::new();
        quiet_ring.push(test_frame(now + 1_200, 64, 48));
        let quiet_worker = harness.worker(&quiet_ring, &always_on);
        for gap in [9, 10] {
            let mut quiet = Beat {
                last_picture_second: Some(now_seconds - gap),
                ..Beat::default()
            };
            beat(&quiet_worker, &mut quiet, now);
        }
        assert_eq!(
            harness.records("front").len(),
            3,
            "an inactive ring writes again only once its quiet gap reached ten seconds"
        );
    }

    #[test]
    fn an_empty_or_stale_ring_skips_beats_and_closes_its_rate_window() {
        let harness = Harness::new("skip-window");
        let now = epoch_ms();
        let ring = FrameRing::new();
        let worker = harness.worker(&ring, &always_on);
        let mut state = Beat::default();
        let ((), captured) = crate::startup::captured_during(|| {
            beat(&worker, &mut state, now);
            beat(&worker, &mut state, now + 250);
            ring.push(test_frame(now - FRESH_MS - 500, 64, 48));
            beat(&worker, &mut state, now + 500);
            state.window.close_expired(epoch_seconds(now + 61_000));
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let lines: Vec<String> = captured
            .iter()
            .filter(|(_, component, _)| *component == Component::Scrub)
            .map(|(_, _, sentence)| sentence.clone())
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "first warns once, the window closes: {lines:?}"
        );
        assert_eq!(
            lines[0],
            "front: strip writer skipped beats without a fresh frame"
        );
        assert!(lines[1].ends_with("3 lines rejected in 60 s"), "{lines:?}");
        assert!(harness.records("front").is_empty());
    }

    #[test]
    fn a_privacy_off_camera_writes_no_store_bytes() {
        let harness = Harness::new("privacy");
        let now = epoch_ms();
        let ring = FrameRing::new();
        ring.push(test_frame(now - 500, 64, 48));
        ring.mark_active(now / MS_PER_SECOND);
        let worker = harness.worker(&ring, &privacy_off);
        let mut state = Beat::default();
        for step in 0..20 {
            beat(&worker, &mut state, now + step * 500);
        }
        assert!(harness.records("front").is_empty());
        assert!(!harness.root.join("strip").exists());
    }

    #[test]
    fn a_written_picture_lands_under_ten_kib() {
        if !tools_present() {
            eprintln!("skipping: ffmpeg is not on the PATH");
            return;
        }
        let harness = Harness::new("record-size");
        let now = epoch_ms();
        let ring = FrameRing::new();
        ring.push(test_frame(now, 640, 480));
        let worker = harness.worker(&ring, &always_on);
        let mut state = Beat::default();
        beat(&worker, &mut state, now);
        let records = harness.records("front");
        assert_eq!(records.len(), 1);
        assert!(
            records[0].jpeg.starts_with(&[0xFF, 0xD8, 0xFF]),
            "a jpeg was stored"
        );
        assert!(
            records[0].jpeg.len() <= 10_240,
            "record is {} bytes",
            records[0].jpeg.len()
        );
    }

    #[test]
    fn a_failing_encoder_is_attempted_at_most_once_per_active_second() {
        static FAIL_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        fn failing(_frame: &RingFrame) -> Result<Vec<u8>, String> {
            FAIL_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            Err("injected encode fault".to_owned())
        }
        let harness = Harness::new("encode-fail");
        let base = epoch_ms() / MS_PER_SECOND * MS_PER_SECOND + 100;
        let ring = FrameRing::new();
        ring.push(test_frame(base, 64, 48));
        ring.mark_active(base / MS_PER_SECOND);
        let worker = CameraWorker {
            encode: &failing,
            ..harness.worker(&ring, &always_on)
        };
        let mut state = Beat::default();
        for at in (0..16).map(|step| base + i64::from(step) * 250) {
            ring.push(test_frame(at, 64, 48));
            beat(&worker, &mut state, at);
        }
        assert_eq!(
            FAIL_ATTEMPTS.load(Ordering::Relaxed),
            4,
            "four active seconds of beats encode once each"
        );
    }

    #[test]
    fn a_frame_a_second_behind_the_wall_clock_is_attempted_once_per_second() {
        static LAG_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        fn counting(_frame: &RingFrame) -> Result<Vec<u8>, String> {
            LAG_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            Err("counted attempt".to_owned())
        }
        let harness = Harness::new("lagging-frame");
        let base = epoch_ms() / MS_PER_SECOND * MS_PER_SECOND + 100;
        let ring = FrameRing::new();
        ring.mark_active(base / MS_PER_SECOND);
        let worker = CameraWorker {
            encode: &counting,
            ..harness.worker(&ring, &always_on)
        };
        let mut state = Beat::default();
        for at in (0..4).map(|second| base + i64::from(second) * MS_PER_SECOND) {
            ring.push(test_frame(at - MS_PER_SECOND, 64, 48));
            beat(&worker, &mut state, at);
            beat(&worker, &mut state, at + 250);
        }
        assert_eq!(
            LAG_ATTEMPTS.load(Ordering::Relaxed),
            4,
            "lagging frames encode once per wall-clock second"
        );
    }

    /// The reviewer's price run: set `CORVETTE_STRIP_MEASURE=1` with ffmpeg present for 60 s at ceiling cadence on two cameras; the plain run skips it.
    #[test]
    fn the_sustained_ceiling_run_holds_the_price() {
        if std::env::var_os("CORVETTE_STRIP_MEASURE").is_none() || !tools_present() {
            eprintln!("measurement run skipped: needs CORVETTE_STRIP_MEASURE=1 and ffmpeg");
            return;
        }
        let harness = Harness::new("measure");
        let probe = test_frame(0, 640, 480);
        let began = std::time::Instant::now();
        harness
            .runtime
            .block_on(encode_jpeg(&probe.data, probe.width, probe.height))
            .expect("probe encode");
        let encode_child_ms = began.elapsed().as_millis();
        let stat = std::fs::read_to_string("/proc/self/stat").expect("proc stat");
        let cpu0 = cpu_jiffies(&stat);
        let wall0 = epoch_ms();
        let mut rings: Vec<(&str, FrameRing)> =
            vec![("front", FrameRing::new()), ("back", FrameRing::new())];
        let mut states = [Beat::default(), Beat::default()];
        while epoch_ms() - wall0 < 60_000 {
            let now = epoch_ms();
            for ((name, ring), state) in rings.iter_mut().zip(&mut states) {
                ring.push(test_frame(now, 640, 480));
                ring.mark_active(now / MS_PER_SECOND);
                let worker = CameraWorker {
                    camera: name,
                    ..harness.worker(ring, &both_on)
                };
                beat(&worker, state, now);
            }
            std::thread::sleep(BEAT_INTERVAL);
        }
        let wall_ms = u64::try_from((epoch_ms() - wall0).max(1)).expect("elapsed wall clock");
        let used_ms =
            (cpu_jiffies(&std::fs::read_to_string("/proc/self/stat").expect("proc stat")) - cpu0)
                * 10;
        let mut sizes: Vec<usize> = Vec::new();
        for (name, _) in &rings {
            let found = harness.records(name);
            let mut seconds: Vec<i64> = found
                .iter()
                .map(|record| record.wall_ms / MS_PER_SECOND)
                .collect();
            let count = seconds.len();
            seconds.sort_unstable();
            seconds.dedup();
            assert!(
                count >= 55 && seconds.len() == count,
                "{name}: {count} pictures, {} distinct seconds",
                seconds.len()
            );
            sizes.extend(found.iter().map(|record| record.jpeg.len()));
        }
        sizes.sort_unstable();
        let p95 = sizes[(sizes.len() * 95) / 100];
        assert!(
            sizes.iter().all(|len| *len <= 10_240),
            "p95 {p95}, largest {}",
            sizes[sizes.len() - 1]
        );
        let cores = used_ms * 100 / wall_ms;
        assert!(
            cores < 10,
            "all cameras together averaged {cores}% of one core"
        );
        let proc_status = std::fs::read_to_string("/proc/self/status").expect("proc status");
        let vmhwm = proc_status
            .lines()
            .find(|line| line.starts_with("VmHWM:"))
            .unwrap_or("VmHWM: unknown kB");
        eprintln!(
            "MEASURE pictures={} cores_used={cores}% cpu_ms_per_picture={} encode_child_ms={encode_child_ms} p95_bytes={p95} max_bytes={} {vmhwm} wall_ms={wall_ms}",
            sizes.len(),
            used_ms / sizes.len().max(1) as u64,
            sizes[sizes.len() - 1],
        );
    }
}
