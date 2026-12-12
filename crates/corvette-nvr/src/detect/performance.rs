//! One sampler tick every interval: link accumulators, camera watches and host files become one sample in a fixed in-memory ring; a source this machine does not provide is recorded missing and its figure stays absent, never zero.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::detect::enabled::CameraSlot;
use crate::detect::enabled::slot_state;
use crate::detect::host_usage::{HostFiles, MemLimit, bytes_to_mib};
use crate::detect::service_socket::CameraEntry;
use crate::detect::shared_link::{RequestTotals, SharedLink};

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
// 180 x 10 s is the half hour the metrics page charts.
const RING_SAMPLES: usize = 180;
const SLEEP_SLICE: Duration = Duration::from_millis(200);
const ABSENT_FIGURE: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Sources(u8);

impl Sources {
    const NVR_CPU: u8 = 0b0001;
    const NVR_MEM: u8 = 0b0010;
    const WORKER_CPU: u8 = 0b0100;
    const WORKER_MEM: u8 = 0b1000;

    #[must_use]
    pub const fn nvr_cpu(self) -> bool {
        self.0 & Self::NVR_CPU != 0
    }

    #[must_use]
    pub const fn nvr_mem(self) -> bool {
        self.0 & Self::NVR_MEM != 0
    }

    #[must_use]
    pub const fn worker_cpu(self) -> bool {
        self.0 & Self::WORKER_CPU != 0
    }

    #[must_use]
    pub const fn worker_mem(self) -> bool {
        self.0 & Self::WORKER_MEM != 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CameraSample {
    pub name: String,
    pub is_live: bool,
    pub share_permille: u32,
    pub fps_in_tenths: u32,
    pub fps_processed_tenths: u32,
    pub frames_dropped: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sample {
    pub worker_load_permille: u32,
    pub request_us_sum: u32,
    pub request_count: u32,
    pub request_us_max: u32,
    pub nvr_cpu_usec: Option<u32>,
    pub nvr_mem_mib: Option<u32>,
    pub worker_cpu_usec: Option<u32>,
    pub worker_mem_mib: Option<u32>,
    pub cameras: Vec<CameraSample>,
}

#[derive(Clone, Debug)]
pub struct PerformanceSnapshot {
    pub interval_secs: u64,
    pub samples: Vec<Sample>,
    pub latest: Option<Sample>,
    pub sources: Sources,
    pub model: Option<String>,
    pub cpu_limit_cores_permille: Option<u32>,
    pub mem_limit: Option<MemLimit>,
    pub worker_mem_limit: Option<MemLimit>,
}

struct SampleRecord {
    sample: Sample,
    sources: Sources,
    model: Option<String>,
    cpu_limit_cores_permille: Option<u32>,
    mem_limit: Option<MemLimit>,
    worker_mem_limit: Option<MemLimit>,
}

#[derive(Debug, Default)]
struct RingState {
    samples: std::collections::VecDeque<Sample>,
    sources: Sources,
    model: Option<String>,
    cpu_limit_cores_permille: Option<u32>,
    mem_limit: Option<MemLimit>,
    worker_mem_limit: Option<MemLimit>,
}

#[derive(Clone, Debug, Default)]
pub struct Performance {
    state: Arc<Mutex<RingState>>,
}

impl Performance {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn record(&self, record: SampleRecord) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.samples.push_back(record.sample);
        while state.samples.len() > RING_SAMPLES {
            state.samples.pop_front();
        }
        state.sources = record.sources;
        if record.model.is_some() {
            state.model = record.model;
        }
        state.cpu_limit_cores_permille = record
            .cpu_limit_cores_permille
            .or(state.cpu_limit_cores_permille);
        state.mem_limit = record.mem_limit.or(state.mem_limit);
        state.worker_mem_limit = record.worker_mem_limit.or(state.worker_mem_limit);
    }

    #[must_use]
    pub fn snapshot(&self) -> PerformanceSnapshot {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PerformanceSnapshot {
            interval_secs: SAMPLE_INTERVAL.as_secs(),
            samples: state.samples.iter().cloned().collect(),
            latest: state.samples.back().cloned(),
            sources: state.sources,
            model: state.model.clone(),
            cpu_limit_cores_permille: state.cpu_limit_cores_permille,
            mem_limit: state.mem_limit,
            worker_mem_limit: state.worker_mem_limit,
        }
    }
}

struct CameraSource {
    name: String,
    live: Option<watch::Receiver<crate::detect::camera_runner::CameraStatus>>,
}

#[derive(Debug, Default)]
struct Sampler {
    cpu_usec: Option<u64>,
    worker_cpu_usec: Option<u64>,
    dropped: HashMap<String, u64>,
}

impl Sampler {
    fn sample(
        &mut self,
        link: &SharedLink,
        cameras: &[CameraSource],
        files: &HostFiles,
        elapsed: Duration,
    ) -> SampleRecord {
        let totals: HashMap<String, RequestTotals> =
            link.take_camera_totals().into_iter().collect();
        let mut rtt_us_sum = 0_u64;
        let mut request_us_sum = 0_u64;
        let mut request_count = 0_u64;
        let mut request_us_max = 0_u64;
        for camera_totals in totals.values() {
            rtt_us_sum = rtt_us_sum.saturating_add(camera_totals.rtt_us_sum);
            request_us_sum = request_us_sum.saturating_add(camera_totals.worker_us_sum);
            request_count = request_count.saturating_add(camera_totals.request_count);
            request_us_max = request_us_max.max(camera_totals.request_us_max);
        }
        let camera_samples = cameras
            .iter()
            .map(|camera| self.camera_sample(camera, &totals, elapsed))
            .collect();

        let host = files.read();
        let nvr_cpu_usec = match (host.cpu_usec, self.cpu_usec) {
            (Some(current), Some(previous)) => {
                Some(saturating_u32(current.saturating_sub(previous)))
            }
            _ => None,
        };
        self.cpu_usec = host.cpu_usec;
        let nvr_mem_mib = host.working_set_bytes.map(bytes_to_mib);

        let (worker_cpu_usec, worker_mem_mib, model, worker_mem_limit) = match link.health() {
            Ok(health) => {
                let worker_cpu_usec = if health.cpu_usec == ABSENT_FIGURE {
                    None
                } else {
                    let previous = self.worker_cpu_usec.unwrap_or(health.cpu_usec);
                    self.worker_cpu_usec = Some(health.cpu_usec);
                    Some(saturating_u32(health.cpu_usec.saturating_sub(previous)))
                };
                let worker_mem_mib =
                    (health.mem_current != ABSENT_FIGURE).then(|| bytes_to_mib(health.mem_current));
                let worker_mem_limit = Some(if health.mem_max == ABSENT_FIGURE {
                    MemLimit::Unlimited
                } else {
                    MemLimit::Mib(bytes_to_mib(health.mem_max))
                });
                (
                    worker_cpu_usec,
                    worker_mem_mib,
                    Some(health.model),
                    worker_mem_limit,
                )
            }
            Err(_) => (None, None, None, None),
        };

        let mut source_bits = 0_u8;
        if nvr_cpu_usec.is_some() {
            source_bits |= Sources::NVR_CPU;
        }
        if nvr_mem_mib.is_some() {
            source_bits |= Sources::NVR_MEM;
        }
        if worker_cpu_usec.is_some() {
            source_bits |= Sources::WORKER_CPU;
        }
        if worker_mem_mib.is_some() {
            source_bits |= Sources::WORKER_MEM;
        }
        let sources = Sources(source_bits);
        SampleRecord {
            sample: Sample {
                worker_load_permille: worker_load_permille(rtt_us_sum, elapsed),
                request_us_sum: saturating_u32(request_us_sum),
                request_count: saturating_u32(request_count),
                request_us_max: saturating_u32(request_us_max),
                nvr_cpu_usec,
                nvr_mem_mib,
                worker_cpu_usec,
                worker_mem_mib,
                cameras: camera_samples,
            },
            sources,
            model,
            cpu_limit_cores_permille: host.cpu_limit_cores_permille,
            mem_limit: host.mem_limit,
            worker_mem_limit,
        }
    }

    fn camera_sample(
        &mut self,
        camera: &CameraSource,
        totals: &HashMap<String, RequestTotals>,
        elapsed: Duration,
    ) -> CameraSample {
        let Some(receiver) = &camera.live else {
            return CameraSample {
                name: camera.name.clone(),
                is_live: false,
                share_permille: 0,
                fps_in_tenths: 0,
                fps_processed_tenths: 0,
                frames_dropped: 0,
            };
        };
        let status = receiver.borrow();
        let share_permille = totals.get(&camera.name).map_or(0, |camera_totals| {
            worker_load_permille(camera_totals.rtt_us_sum, elapsed)
        });
        let previous = self
            .dropped
            .insert(camera.name.clone(), status.frames_dropped)
            .unwrap_or(0);
        CameraSample {
            name: camera.name.clone(),
            is_live: true,
            share_permille,
            fps_in_tenths: status.fps_in_tenths,
            fps_processed_tenths: status.fps_processed_tenths,
            frames_dropped: dropped_since(previous, status.frames_dropped),
        }
    }
}

fn camera_sources(cameras: &Arc<Mutex<Vec<Arc<CameraSlot>>>>) -> Vec<CameraSource> {
    let slots = cameras
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slots
        .iter()
        .map(|slot| CameraSource {
            name: slot.name.clone(),
            live: match &slot_state(slot).entry {
                CameraEntry::Off => None,
                CameraEntry::Live(handle) => Some(handle.status.clone()),
            },
        })
        .collect()
}

fn worker_load_permille(rtt_us_sum: u64, elapsed: Duration) -> u32 {
    let interval_us = elapsed.as_micros().max(1);
    let permille = u128::from(rtt_us_sum) * 1000 / interval_us;
    u32::try_from(permille).unwrap_or(1000).min(1000)
}

// A counter that restarted with its camera counts the new run from zero.
fn dropped_since(previous: u64, current: u64) -> u32 {
    let delta = if current >= previous {
        current - previous
    } else {
        current
    };
    saturating_u32(delta)
}

fn saturating_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Starts the metrics sampler: one sample per [`SAMPLE_INTERVAL`] on a blocking-pool task that runs until `stop` is set or the runtime shuts down.
///
/// File reads and the health request run off the runtime threads, so a health request queued behind inference cannot stall the service socket.
pub fn spawn_sampler(
    link: SharedLink,
    cameras: Arc<Mutex<Vec<Arc<CameraSlot>>>>,
    files: HostFiles,
    performance: Performance,
    stop: Arc<AtomicBool>,
) {
    let _task = tokio::task::spawn_blocking(move || {
        let mut sampler = Sampler::default();
        let mut since_sample = Instant::now();
        while wait_for_interval(&stop) {
            let elapsed = since_sample.elapsed();
            since_sample = Instant::now();
            let record = sampler.sample(&link, &camera_sources(&cameras), &files, elapsed);
            performance.record(record);
        }
    });
}

// Slices keep a stop responsive within a slice instead of the whole sample gap.
fn wait_for_interval(stop: &AtomicBool) -> bool {
    let until = Instant::now() + SAMPLE_INTERVAL;
    while Instant::now() < until {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        thread::sleep(SLEEP_SLICE);
    }
    !stop.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::mpsc;

    use corvette_detect_proto::{HEADER_LEN, Reply, Request, TENSOR_BYTES, parse_header};

    use crate::detect::backoff::DEFAULT_POLICY;
    use crate::detect::camera_runner::{CameraState, CameraStatus};
    use crate::detect::candidate_stage::Infer;
    use crate::detect::engine::WorkerHealth;
    use crate::detect::live_pipeline::PipelineCounters;
    use crate::detect::worker_link::WorkerLink;

    use super::*;

    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "perf-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn dead_link() -> SharedLink {
        let dir = temp_dir("dead");
        SharedLink::new(WorkerLink::new(
            dir.join("absent.sock"),
            Duration::from_secs(5),
            DEFAULT_POLICY,
        ))
    }

    fn missing_files() -> HostFiles {
        let dir = temp_dir("missing");
        HostFiles::with_paths(dir.clone(), dir.join("absent_proc_stat"))
    }

    fn read_frame(stream: &mut UnixStream) -> Option<Vec<u8>> {
        let mut header_bytes = [0u8; HEADER_LEN];
        stream.read_exact(&mut header_bytes).ok()?;
        let header = parse_header(&header_bytes).expect("header decodes");
        let mut body = vec![0u8; header.body_len];
        stream.read_exact(&mut body).ok()?;
        let mut frame = header_bytes.to_vec();
        frame.extend_from_slice(&body);
        Some(frame)
    }

    // Each connection is answered on its own thread; an inference waits on `release` before replying, so an out-of-band health request arrives early.
    fn spawn_stub_worker(
        listener: UnixListener,
        release: mpsc::Receiver<()>,
        seen: mpsc::SyncSender<String>,
    ) {
        thread::spawn(move || {
            let release = Arc::new(Mutex::new(release));
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let release = Arc::clone(&release);
                let seen = seen.clone();
                thread::spawn(move || {
                    while let Some(frame) = read_frame(&mut stream) {
                        match Request::decode(&frame).expect("request decodes") {
                            Request::InferRequest { id, .. } => {
                                let _ = seen.try_send("infer".to_owned());
                                let _ = release.lock().expect("release lock").recv();
                                answer(
                                    &mut stream,
                                    &Reply::Rows {
                                        id,
                                        worker_us: 40,
                                        rows: Vec::new(),
                                    },
                                );
                                let _ = seen.try_send("infer-replied".to_owned());
                            }
                            Request::HealthRequest { id, .. } => {
                                let _ = seen.try_send("health".to_owned());
                                answer(
                                    &mut stream,
                                    &Reply::Health {
                                        id,
                                        cpu_usec: 500,
                                        mem_current: 2 << 20,
                                        mem_max: u64::MAX,
                                        model: "yolov9t-640".to_owned(),
                                    },
                                );
                            }
                            Request::InferRawRequest { .. } => {}
                        }
                    }
                });
            }
        });
    }

    fn answer(stream: &mut UnixStream, reply: &Reply) {
        let bytes = reply.encode().expect("reply encodes");
        let _ = stream.write_all(&bytes);
    }

    fn stub_link() -> (SharedLink, mpsc::SyncSender<()>, mpsc::Receiver<String>) {
        let dir = temp_dir("stub");
        let socket = dir.join("worker.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(8);
        let (seen_tx, seen_rx) = mpsc::sync_channel::<String>(16);
        spawn_stub_worker(listener, release_rx, seen_tx);
        let shared = SharedLink::new(WorkerLink::new(
            socket,
            Duration::from_secs(5),
            DEFAULT_POLICY,
        ));
        (shared, release_tx, seen_rx)
    }

    fn tensor_bytes() -> Vec<u8> {
        vec![0u8; TENSOR_BYTES]
    }

    fn make_sample(marker: u32) -> SampleRecord {
        SampleRecord {
            sample: Sample {
                worker_load_permille: marker,
                request_us_sum: 0,
                request_count: marker,
                request_us_max: 0,
                nvr_cpu_usec: None,
                nvr_mem_mib: None,
                worker_cpu_usec: None,
                worker_mem_mib: None,
                cameras: Vec::new(),
            },
            sources: Sources::default(),
            model: None,
            cpu_limit_cores_permille: None,
            mem_limit: None,
            worker_mem_limit: None,
        }
    }

    #[test]
    fn ring_holds_one_hundred_eighty_samples_and_wraps() {
        let performance = Performance::new();
        let last_marker = u32::try_from(RING_SAMPLES).expect("ring size fits a u32");
        for marker in 0..=last_marker {
            performance.record(make_sample(marker));
        }
        let snapshot = performance.snapshot();
        assert_eq!(snapshot.samples.len(), 180);
        assert_eq!(snapshot.samples.first().expect("oldest").request_count, 1);
        assert_eq!(snapshot.latest.expect("latest").request_count, 180);
        assert_eq!(snapshot.interval_secs, 10);
    }

    #[test]
    fn worker_load_sums_round_trips_and_caps_at_full() {
        assert_eq!(worker_load_permille(3_800_000, SAMPLE_INTERVAL), 380);
        assert_eq!(worker_load_permille(10_000_000, SAMPLE_INTERVAL), 1000);
        assert_eq!(worker_load_permille(25_000_000, SAMPLE_INTERVAL), 1000);
    }

    #[test]
    fn dropped_frames_counter_that_went_back_to_zero_counts_from_zero() {
        assert_eq!(dropped_since(12, 20), 8);
        assert_eq!(dropped_since(12, 4), 4);
        assert_eq!(dropped_since(0, 0), 0);
    }

    #[test]
    fn sample_missing_source_marks_sources_not_a_figure() {
        let link = dead_link();
        let files = missing_files();
        let mut sampler = Sampler::default();
        let first = sampler.sample(&link, &[], &files, SAMPLE_INTERVAL);
        assert_eq!(first.sources, Sources::default());
        let second = sampler.sample(&link, &[], &files, SAMPLE_INTERVAL);
        assert_eq!(second.sources, Sources::default());
        assert_eq!(second.sample.nvr_cpu_usec, None);
        assert_eq!(second.sample.nvr_mem_mib, None);
        assert_eq!(second.sample.worker_cpu_usec, None);
        assert_eq!(second.sample.worker_mem_mib, None);

        let dir = temp_dir("present");
        std::fs::write(dir.join("cpu.stat"), "usage_usec 100\n").expect("write cpu.stat");
        std::fs::write(dir.join("cpu.max"), "max 100000\n").expect("write cpu.max");
        std::fs::write(dir.join("memory.current"), "1048576\n").expect("write memory.current");
        std::fs::write(dir.join("memory.stat"), "inactive_file 0\n").expect("write memory.stat");
        std::fs::write(dir.join("memory.max"), "max\n").expect("write memory.max");
        let present = HostFiles::with_paths(dir.clone(), dir.join("absent_proc_stat"));
        let _third = sampler.sample(&link, &[], &present, SAMPLE_INTERVAL);
        let fourth = sampler.sample(&link, &[], &present, SAMPLE_INTERVAL);
        assert!(fourth.sources.nvr_cpu());
        assert!(fourth.sources.nvr_mem());
        assert_eq!(fourth.sample.nvr_mem_mib, Some(1));
        assert_eq!(fourth.mem_limit, Some(MemLimit::Unlimited));

        let performance = Performance::new();
        performance.record(fourth);
        let latest = performance.snapshot().latest.expect("latest sample");
        assert_eq!(latest.worker_cpu_usec, None);
        assert_eq!(latest.worker_mem_mib, None);
    }

    #[test]
    fn health_request_waits_for_the_inference_lock() {
        let (shared, release_tx, seen_rx) = stub_link();
        let infer_link = shared.clone();
        let tensor = tensor_bytes();
        let infer_thread = thread::spawn(move || {
            let tensor: &[u8; TENSOR_BYTES] = tensor.as_slice().try_into().expect("tensor length");
            infer_link.infer_handle("front").infer(tensor)
        });
        assert_eq!(
            seen_rx.recv_timeout(Duration::from_secs(5)),
            Ok("infer".to_owned())
        );
        let health_thread = thread::spawn(move || shared.health());
        // A short pause lets the health thread reach the lock while the inference still holds it.
        thread::sleep(Duration::from_millis(100));
        release_tx.send(()).expect("release");
        let health = health_thread
            .join()
            .expect("health thread")
            .expect("health reply");
        infer_thread
            .join()
            .expect("infer thread")
            .expect("rows reply");
        let mut order = Vec::new();
        while let Ok(word) = seen_rx.try_recv() {
            order.push(word);
        }
        // The `recv_timeout` above already consumed the `infer` marker, so the drain holds everything after it.
        assert_eq!(order, vec!["infer-replied", "health"]);
        assert_eq!(
            health,
            WorkerHealth {
                cpu_usec: 500,
                mem_current: 2 << 20,
                mem_max: u64::MAX,
                model: "yolov9t-640".to_owned(),
            }
        );
    }

    #[test]
    fn request_figures_sum_across_cameras_and_reset_after_a_sample() {
        let (shared, release_tx, _seen_rx) = stub_link();
        for _ in 0..3 {
            release_tx.send(()).expect("queue release");
        }
        let tensor = tensor_bytes();
        let tensor: &[u8; TENSOR_BYTES] = tensor.as_slice().try_into().expect("tensor length");
        {
            let mut front = shared.infer_handle("front");
            front.infer(tensor).expect("front first");
            front.infer(tensor).expect("front second");
        }
        shared
            .infer_handle("yard")
            .infer(tensor)
            .expect("yard first");
        let mut sampler = Sampler::default();
        let record = sampler.sample(&shared, &[], &missing_files(), SAMPLE_INTERVAL);
        assert_eq!(record.sample.request_count, 3);
        assert_eq!(record.sample.request_us_sum, 120);
        assert_eq!(record.sample.request_us_max, 40);
        let after = sampler.sample(&shared, &[], &missing_files(), SAMPLE_INTERVAL);
        assert_eq!(after.sample.request_count, 0);
        assert_eq!(after.sample.request_us_sum, 0);
    }

    fn live_status(frames_dropped: u64, fps_in_tenths: u32) -> CameraStatus {
        CameraStatus {
            state: CameraState::Running,
            counters: PipelineCounters::default(),
            source_gaps: 0,
            frames_dropped,
            runner_restarts: 0,
            fps_in_tenths,
            fps_processed_tenths: fps_in_tenths.saturating_sub(5),
            worker_us: 0,
            roundtrip_ms: 0,
            lock_wait_ms: 0,
        }
    }

    #[test]
    fn camera_figures_follow_the_status_watch_and_the_dropped_reset() {
        let (status_tx, status_rx) = watch::channel(live_status(12, 250));
        let cameras = [CameraSource {
            name: "front".to_owned(),
            live: Some(status_rx),
        }];
        let link = dead_link();
        let files = missing_files();
        let mut sampler = Sampler::default();
        let first = sampler.sample(&link, &cameras, &files, SAMPLE_INTERVAL);
        let camera = &first.sample.cameras[0];
        assert!(camera.is_live);
        assert_eq!(camera.fps_in_tenths, 250);
        assert_eq!(camera.frames_dropped, 12);
        status_tx.send_modify(|status| {
            status.frames_dropped = 4;
            status.fps_in_tenths = 100;
        });
        let second = sampler.sample(&link, &cameras, &files, SAMPLE_INTERVAL);
        let camera = &second.sample.cameras[0];
        assert_eq!(camera.fps_in_tenths, 100);
        assert_eq!(camera.frames_dropped, 4);
    }
}
