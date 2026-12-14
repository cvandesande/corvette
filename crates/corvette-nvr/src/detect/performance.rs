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
use crate::detect::gpu_usage::GpuFiles;
use crate::detect::host_usage::{HostFiles, MemLimit, bytes_to_mib};
use crate::detect::record::json_string;
use crate::detect::service_bodies::{OFF_STATE, fps_text};
use crate::detect::service_socket::CameraEntry;
use crate::detect::shared_link::{RequestTotals, SharedLink};

pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
// 180 x 10 s is the half hour the metrics page charts.
const RING_SAMPLES: usize = 180;
const SLEEP_SLICE: Duration = Duration::from_millis(200);
const GPU_READING_INTERVAL: Duration = Duration::from_secs(1);
const ABSENT_FIGURE: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Sources(u8);

impl Sources {
    const NVR_CPU: u8 = 0b00_0001;
    const NVR_MEM: u8 = 0b00_0010;
    const WORKER_CPU: u8 = 0b00_0100;
    const WORKER_MEM: u8 = 0b00_1000;
    const GPU_LOAD: u8 = 0b01_0000;
    const GPU_MEMORY: u8 = 0b10_0000;
    const NVR_HEAP: u8 = 0b100_0000;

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

    #[must_use]
    pub const fn gpu_load(self) -> bool {
        self.0 & Self::GPU_LOAD != 0
    }

    #[must_use]
    pub const fn gpu_memory(self) -> bool {
        self.0 & Self::GPU_MEMORY != 0
    }

    #[must_use]
    pub const fn nvr_heap(self) -> bool {
        self.0 & Self::NVR_HEAP != 0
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
    pub heap_in_use_mib: Option<u32>,
    pub heap_free_mib: Option<u32>,
    pub gpu_busy_percent: Option<u32>,
    pub gpu_memory_mib: Option<u32>,
    pub gpu_memory_limit_mib: Option<u32>,
    pub cameras: Vec<CameraSample>,
}

#[derive(Clone, Debug)]
pub struct PerformanceSnapshot {
    pub interval_secs: u64,
    pub samples: Vec<Sample>,
    pub latest: Option<Sample>,
    pub sampled_at: Option<Instant>,
    pub sources: Sources,
    pub model: Option<String>,
    pub device: Option<String>,
    pub cpu_limit_cores_permille: Option<u32>,
    pub mem_limit: Option<MemLimit>,
    pub worker_mem_limit: Option<MemLimit>,
}

struct SampleRecord {
    sample: Sample,
    sources: Sources,
    model: Option<String>,
    device: Option<String>,
    cpu_limit_cores_permille: Option<u32>,
    mem_limit: Option<MemLimit>,
    worker_mem_limit: Option<MemLimit>,
}

#[derive(Debug, Default)]
struct RingState {
    samples: std::collections::VecDeque<Sample>,
    latest_at: Option<Instant>,
    sources: Sources,
    model: Option<String>,
    device: Option<String>,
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
        state.latest_at = Some(Instant::now());
        state.sources = record.sources;
        if record.model.is_some() {
            state.model = record.model;
        }
        if record.device.is_some() {
            state.device = record.device;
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
            sampled_at: state.latest_at,
            sources: state.sources,
            model: state.model.clone(),
            device: state.device.clone(),
            cpu_limit_cores_permille: state.cpu_limit_cores_permille,
            mem_limit: state.mem_limit,
            worker_mem_limit: state.worker_mem_limit,
        }
    }
}

/// The metrics reply for one [`PerformanceSnapshot`], shaped as `docs/design/metrics-page.md` states.
pub(super) fn reply_body(snapshot: &PerformanceSnapshot) -> String {
    let now = snapshot.latest.as_ref().map_or_else(
        || "{}".to_owned(),
        |sample| {
            let model = snapshot.model.as_ref().map_or_else(String::new, |model| {
                format!("\"model\":{},", json_string(model))
            });
            let device = snapshot.device.as_ref().map_or_else(String::new, |device| {
                format!("\"device\":{},", json_string(device))
            });
            format!(
                "{{{model}{device}\"sample\":{}}}",
                sample_body(sample, snapshot)
            )
        },
    );
    let sources = snapshot.sources;
    format!(
        "{{\"now\":{now},\"series\":{},\"sources\":{{\"nvr_cpu\":{},\"nvr_memory\":{},\"nvr_heap\":{},\"worker_cpu\":{},\"worker_memory\":{},\"gpu_load\":{},\"gpu_memory\":{}}}}}",
        series_body(snapshot),
        sources.nvr_cpu(),
        sources.nvr_mem(),
        sources.nvr_heap(),
        sources.worker_cpu(),
        sources.worker_mem(),
        sources.gpu_load(),
        sources.gpu_memory(),
    )
}

fn sample_body(sample: &Sample, snapshot: &PerformanceSnapshot) -> String {
    let requests = match sample.request_count {
        0 => String::new(),
        count => format!(
            "\"request_mean_us\":{},\"request_max_us\":{},",
            mean_us(sample.request_us_sum, count),
            sample.request_us_max,
        ),
    };
    let dropped = dropped_total(sample);
    let gpu = match (
        sample.gpu_busy_percent,
        sample.gpu_memory_mib,
        sample.gpu_memory_limit_mib,
    ) {
        (None, None, None) => String::new(),
        (busy, memory, limit) => {
            let mut fields = Vec::new();
            if let Some(percent) = busy {
                fields.push(format!("\"load_percent\":{percent}"));
            }
            if let Some(mib) = memory {
                fields.push(format!("\"memory_mib\":{mib}"));
            }
            if let Some(mib) = limit {
                fields.push(format!("\"memory_limit_mib\":{mib}"));
            }
            format!("\"gpu\":{{{}}},", fields.join(","))
        }
    };
    let mut heap_fields = Vec::new();
    container_figure(&mut heap_fields, "heap_in_use_mib", sample.heap_in_use_mib);
    container_figure(&mut heap_fields, "heap_free_mib", sample.heap_free_mib);
    let heap = if heap_fields.is_empty() {
        String::new()
    } else {
        format!("{},", heap_fields.join(","))
    };
    let containers = [
        nvr_container(sample, snapshot),
        worker_container(sample, snapshot),
    ]
    .join(",");
    let cameras: Vec<String> = sample.cameras.iter().map(camera_body).collect();
    format!(
        "{{\"worker_load_tenths\":{},{requests}\"frames_dropped\":{dropped},{heap}{gpu}\"containers\":[{containers}],\"cameras\":[{}]}}",
        sample.worker_load_permille,
        cameras.join(","),
    )
}

fn container_figure(fields: &mut Vec<String>, key: &str, figure: Option<u32>) {
    if let Some(figure) = figure {
        fields.push(format!("\"{key}\":{figure}"));
    }
}

fn nvr_container(sample: &Sample, snapshot: &PerformanceSnapshot) -> String {
    let mut fields = vec![String::from("\"name\":\"nvr\"")];
    container_figure(&mut fields, "cpu_usec", sample.nvr_cpu_usec);
    container_figure(&mut fields, "memory_mib", sample.nvr_mem_mib);
    if let Some(permille) = snapshot.cpu_limit_cores_permille {
        fields.push(format!("\"cpu_limit_cores\":{}", cores_text(permille)));
    }
    if let Some(MemLimit::Mib(mib)) = snapshot.mem_limit {
        fields.push(format!("\"memory_limit_mib\":{mib}"));
    }
    format!("{{{}}}", fields.join(","))
}

fn worker_container(sample: &Sample, snapshot: &PerformanceSnapshot) -> String {
    let mut fields = vec![String::from("\"name\":\"worker\"")];
    container_figure(&mut fields, "cpu_usec", sample.worker_cpu_usec);
    container_figure(&mut fields, "memory_mib", sample.worker_mem_mib);
    if let Some(MemLimit::Mib(mib)) = snapshot.worker_mem_limit {
        fields.push(format!("\"memory_limit_mib\":{mib}"));
    }
    format!("{{{}}}", fields.join(","))
}

fn camera_body(camera: &CameraSample) -> String {
    if !camera.is_live {
        return format!(
            "{{\"name\":{},\"state\":\"{OFF_STATE}\"}}",
            json_string(&camera.name),
        );
    }
    format!(
        "{{\"name\":{},\"state\":\"live\",\"load_tenths\":{},\"frames_in_per_s\":{},\"frames_done_per_s\":{},\"frames_dropped\":{}}}",
        json_string(&camera.name),
        camera.share_permille,
        fps_text(camera.fps_in_tenths),
        fps_text(camera.fps_processed_tenths),
        camera.frames_dropped,
    )
}

fn column(samples: &[Sample], pick: impl Fn(&Sample) -> Option<u32>) -> String {
    samples
        .iter()
        .map(|sample| pick(sample).map_or_else(|| "null".to_owned(), |figure| figure.to_string()))
        .collect::<Vec<String>>()
        .join(",")
}

fn request_mean(sample: &Sample) -> Option<u32> {
    (sample.request_count > 0).then(|| mean_us(sample.request_us_sum, sample.request_count))
}

fn request_max(sample: &Sample) -> Option<u32> {
    (sample.request_count > 0).then_some(sample.request_us_max)
}

fn series_body(snapshot: &PerformanceSnapshot) -> String {
    let samples = &snapshot.samples;
    let container_series =
        |name: &str, cpu: fn(&Sample) -> Option<u32>, memory: fn(&Sample) -> Option<u32>| {
            format!(
                "{{\"name\":\"{name}\",\"cpu_usec\":[{}],\"memory_mib\":[{}]}}",
                column(samples, cpu),
                column(samples, memory),
            )
        };
    let containers = [
        container_series(
            "nvr",
            |sample| sample.nvr_cpu_usec,
            |sample| sample.nvr_mem_mib,
        ),
        container_series(
            "worker",
            |sample| sample.worker_cpu_usec,
            |sample| sample.worker_mem_mib,
        ),
    ]
    .join(",");
    format!(
        "{{\"interval_seconds\":{},\"worker_load_tenths\":[{}],\"request_mean_us\":[{}],\"request_max_us\":[{}],\"frames_dropped\":[{}],\"heap_in_use_mib\":[{}],\"heap_free_mib\":[{}],\"gpu_load_percent\":[{}],\"gpu_memory_mib\":[{}],\"containers\":[{}]}}",
        snapshot.interval_secs,
        column(samples, |sample| Some(sample.worker_load_permille)),
        column(samples, request_mean),
        column(samples, request_max),
        column(samples, |sample| Some(dropped_total(sample))),
        column(samples, |sample| sample.heap_in_use_mib),
        column(samples, |sample| sample.heap_free_mib),
        column(samples, |sample| sample.gpu_busy_percent),
        column(samples, |sample| sample.gpu_memory_mib),
        containers,
    )
}

fn dropped_total(sample: &Sample) -> u32 {
    saturating_u32(
        sample
            .cameras
            .iter()
            .map(|camera| u64::from(camera.frames_dropped))
            .sum(),
    )
}

fn mean_us(sum: u32, count: u32) -> u32 {
    mean_rounded(u64::from(sum), u64::from(count))
}

fn mean_rounded(sum: u64, count: u64) -> u32 {
    saturating_u32((2 * sum + count) / (2 * count))
}

fn cores_text(permille: u32) -> String {
    format!("{}.{digit}", permille / 1000, digit = permille % 1000 / 100)
}

const MIB_BYTES: u64 = 1 << 20;

/// The newest sample as Prometheus text exposition: one gauge per figure the performance route reports, each
/// omitted when its source is off or its value absent; `age` is the time since the newest sample was taken.
pub(super) fn metrics_body(snapshot: &PerformanceSnapshot, age: Option<Duration>) -> String {
    let Some(sample) = snapshot.latest.as_ref() else {
        return "# no sample yet\n".to_owned();
    };
    let mut body = String::new();
    container_metrics(&mut body, snapshot, sample);
    request_metrics(&mut body, sample);
    camera_metrics(&mut body, sample);
    gauge(
        &mut body,
        "corvette_sample_age_seconds",
        "Seconds since the newest sample was taken.",
        age.map(|age| {
            decimal(
                age.as_secs() * 1_000_000 + u64::from(age.subsec_micros()),
                6,
            )
        }),
    );
    body
}

fn container_metrics(body: &mut String, snapshot: &PerformanceSnapshot, sample: &Sample) {
    let sources = snapshot.sources;
    let interval_secs = snapshot.interval_secs.max(1);
    let figures: [(&str, &str, Option<String>); 12] = [
        (
            "corvette_nvr_heap_in_use_bytes",
            "Memory the NVR process allocator has handed out.",
            sample
                .heap_in_use_mib
                .filter(|_| sources.nvr_heap())
                .map(bytes_text),
        ),
        (
            "corvette_nvr_heap_free_held_bytes",
            "Memory freed into the NVR process allocator and kept from the system.",
            sample
                .heap_free_mib
                .filter(|_| sources.nvr_heap())
                .map(bytes_text),
        ),
        (
            "corvette_nvr_memory_bytes",
            "Working-set memory of the NVR container.",
            sample
                .nvr_mem_mib
                .filter(|_| sources.nvr_mem())
                .map(bytes_text),
        ),
        (
            "corvette_nvr_memory_limit_bytes",
            "Memory limit of the NVR container.",
            limit_bytes(snapshot.mem_limit),
        ),
        (
            "corvette_nvr_cpu_limit_cores",
            "CPU limit of the NVR container in cores.",
            snapshot
                .cpu_limit_cores_permille
                .map(|permille| decimal(u64::from(permille), 3)),
        ),
        (
            "corvette_nvr_cpu_cores",
            "Average CPU cores used by the NVR container over the sample interval.",
            sample
                .nvr_cpu_usec
                .filter(|_| sources.nvr_cpu())
                .map(|usec| used_cores_text(usec, interval_secs)),
        ),
        (
            "corvette_worker_cpu_cores",
            "Average CPU cores used by the worker over the sample interval.",
            sample
                .worker_cpu_usec
                .filter(|_| sources.worker_cpu())
                .map(|usec| used_cores_text(usec, interval_secs)),
        ),
        (
            "corvette_worker_memory_bytes",
            "Working-set memory of the worker.",
            sample
                .worker_mem_mib
                .filter(|_| sources.worker_mem())
                .map(bytes_text),
        ),
        (
            "corvette_worker_memory_limit_bytes",
            "Memory limit of the worker.",
            limit_bytes(snapshot.worker_mem_limit),
        ),
        (
            "corvette_gpu_load_ratio",
            "Share of the interval the card was busy.",
            sample
                .gpu_busy_percent
                .filter(|_| sources.gpu_load())
                .map(|percent| decimal(u64::from(percent), 2)),
        ),
        (
            "corvette_gpu_memory_bytes",
            "Video memory the card holds in use.",
            sample
                .gpu_memory_mib
                .filter(|_| sources.gpu_memory())
                .map(bytes_text),
        ),
        (
            "corvette_gpu_memory_total_bytes",
            "Total video memory on the card.",
            sample
                .gpu_memory_limit_mib
                .filter(|_| sources.gpu_memory())
                .map(bytes_text),
        ),
    ];
    for (name, help, value) in &figures {
        gauge(body, name, help, value.clone());
    }
}

fn request_metrics(body: &mut String, sample: &Sample) {
    gauge(
        body,
        "corvette_detector_load_ratio",
        "Share of the interval the detector spent inside requests.",
        Some(decimal(u64::from(sample.worker_load_permille), 3)),
    );
    gauge(
        body,
        "corvette_inference_request_seconds",
        "Mean worker time of one inference request in the interval.",
        request_mean(sample).map(microseconds_text),
    );
    gauge(
        body,
        "corvette_inference_request_max_seconds",
        "Worker time of the slowest inference request in the interval.",
        request_max(sample).map(microseconds_text),
    );
    gauge(
        body,
        "corvette_frames_dropped",
        "Frames dropped across all cameras in the interval.",
        Some(dropped_total(sample).to_string()),
    );
}

fn camera_metrics(body: &mut String, sample: &Sample) {
    let live: Vec<&CameraSample> = sample
        .cameras
        .iter()
        .filter(|camera| camera.is_live)
        .collect();
    camera_gauge(
        body,
        "corvette_camera_load_ratio",
        "Share of the interval this camera kept the detector busy.",
        &live,
        |camera| decimal(u64::from(camera.share_permille), 3),
    );
    camera_gauge(
        body,
        "corvette_camera_requests_per_second",
        "Frames this camera received per second.",
        &live,
        |camera| decimal(u64::from(camera.fps_in_tenths), 1),
    );
    camera_gauge(
        body,
        "corvette_camera_frames_done_per_second",
        "Frames this camera processed per second.",
        &live,
        |camera| decimal(u64::from(camera.fps_processed_tenths), 1),
    );
    camera_gauge(
        body,
        "corvette_camera_frames_dropped",
        "Frames this camera dropped in the interval.",
        &live,
        |camera| u64::from(camera.frames_dropped).to_string(),
    );
}

fn bytes_text(mib: u32) -> String {
    (u64::from(mib) * MIB_BYTES).to_string()
}

fn used_cores_text(usec: u32, interval_secs: u64) -> String {
    decimal(u64::from(usec) / interval_secs, 6)
}

fn microseconds_text(value: u32) -> String {
    decimal(u64::from(value), 6)
}

fn limit_bytes(limit: Option<MemLimit>) -> Option<String> {
    match limit {
        Some(MemLimit::Mib(mib)) => Some(bytes_text(mib)),
        Some(MemLimit::Unlimited) | None => None,
    }
}

/// Writes `value` as a decimal with `scale` places, trailing zeros trimmed.
fn decimal(value: u64, scale: usize) -> String {
    let divisor = 10_u64.pow(u32::try_from(scale).expect("a scale of at most 9 digits fits a u32"));
    let whole = value / divisor;
    let fraction = value % divisor;
    if fraction == 0 {
        return whole.to_string();
    }
    let mut text = format!("{whole}.{fraction:0scale$}");
    while text.ends_with('0') {
        text.pop();
    }
    text
}

fn gauge(body: &mut String, name: &str, help: &str, value: Option<String>) {
    let Some(value) = value else { return };
    push_metric(body, name, help, &[format!("{name} {value}")]);
}

fn camera_gauge(
    body: &mut String,
    name: &str,
    help: &str,
    cameras: &[&CameraSample],
    figure: impl Fn(&CameraSample) -> String,
) {
    if cameras.is_empty() {
        return;
    }
    let lines: Vec<String> = cameras
        .iter()
        .map(|camera| {
            format!(
                "{name}{{camera=\"{}\"}} {}",
                escape_label_value(&camera.name),
                figure(camera)
            )
        })
        .collect();
    push_metric(body, name, help, &lines);
}

fn push_metric(body: &mut String, name: &str, help: &str, lines: &[String]) {
    body.push_str("# HELP ");
    body.push_str(name);
    body.push(' ');
    body.push_str(help);
    body.push_str("\n# TYPE ");
    body.push_str(name);
    body.push_str(" gauge\n");
    for line in lines {
        body.push_str(line);
        body.push('\n');
    }
}

fn escape_label_value(name: &str) -> String {
    let mut escaped = String::with_capacity(name.len());
    for letter in name.chars() {
        match letter {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            other => escaped.push(other),
        }
    }
    escaped
}

struct CameraSource {
    name: String,
    live: Option<watch::Receiver<crate::detect::camera_runner::CameraStatus>>,
}

#[derive(Debug)]
struct Sampler {
    cpu_usec: Option<u64>,
    worker_cpu_usec: Option<u64>,
    dropped: HashMap<String, u64>,
    gpu_busy_sum: u64,
    gpu_busy_readings: u32,
    gpu_mem_used_mib: Option<u32>,
    gpu_mem_total_mib: Option<u32>,
    heap: fn() -> Option<corvette_media_bridge::heap::HeapBytes>,
}

impl Default for Sampler {
    fn default() -> Self {
        Self {
            cpu_usec: None,
            worker_cpu_usec: None,
            dropped: HashMap::new(),
            gpu_busy_sum: 0,
            gpu_busy_readings: 0,
            gpu_mem_used_mib: None,
            gpu_mem_total_mib: None,
            heap: corvette_media_bridge::heap::heap_bytes,
        }
    }
}

impl Sampler {
    /// A sampler whose CPU baseline is already read, so its first sample carries an interval delta.
    fn start(files: &HostFiles) -> Self {
        Self {
            cpu_usec: files.read().cpu_usec,
            ..Self::default()
        }
    }

    /// Takes one card reading into the interval accumulator; [`sample`] reports the interval from it.
    fn poll_gpu(&mut self, gpu: &GpuFiles) {
        let usage = gpu.read();
        if let Some(percent) = usage.busy_percent {
            self.gpu_busy_sum = self.gpu_busy_sum.saturating_add(u64::from(percent));
            self.gpu_busy_readings = self.gpu_busy_readings.saturating_add(1);
        }
        if let Some(mib) = usage.memory_used_mib {
            self.gpu_mem_used_mib = Some(mib);
        }
        if let Some(mib) = usage.memory_total_mib {
            self.gpu_mem_total_mib = Some(mib);
        }
    }

    fn take_gpu_figures(&mut self) -> (Option<u32>, Option<u32>, Option<u32>) {
        let busy = match self.gpu_busy_readings {
            0 => None,
            count => Some(mean_rounded(self.gpu_busy_sum, u64::from(count))),
        };
        self.gpu_busy_sum = 0;
        self.gpu_busy_readings = 0;
        (
            busy,
            self.gpu_mem_used_mib.take(),
            self.gpu_mem_total_mib.take(),
        )
    }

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
        let heap_figs = (self.heap)().map(|f| (bytes_to_mib(f.in_use), bytes_to_mib(f.free_held)));
        let (worker_cpu_usec, worker_mem_mib, model, device, worker_mem_limit) = match link.health()
        {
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
                    (!health.device.is_empty()).then_some(health.device),
                    worker_mem_limit,
                )
            }
            Err(_) => (None, None, None, None, None),
        };

        let (gpu_busy_percent, gpu_memory_mib, gpu_memory_limit_mib) = self.take_gpu_figures();
        let mut source_bits = u8::from(heap_figs.is_some()) * Sources::NVR_HEAP;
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
        if gpu_busy_percent.is_some() {
            source_bits |= Sources::GPU_LOAD;
        }
        if gpu_memory_mib.is_some() || gpu_memory_limit_mib.is_some() {
            source_bits |= Sources::GPU_MEMORY;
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
                heap_in_use_mib: heap_figs.map(|figures| figures.0),
                heap_free_mib: heap_figs.map(|figures| figures.1),
                gpu_busy_percent,
                gpu_memory_mib,
                gpu_memory_limit_mib,
                cameras: camera_samples,
            },
            sources,
            model,
            device,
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
/// The card's busy percent is a point reading, so the task also polls `gpu` once a second inside each interval.
pub fn spawn_sampler(
    link: SharedLink,
    cameras: Arc<Mutex<Vec<Arc<CameraSlot>>>>,
    files: HostFiles,
    gpu: GpuFiles,
    performance: Performance,
    stop: Arc<AtomicBool>,
) {
    let _task = tokio::task::spawn_blocking(move || {
        let mut sampler = Sampler::start(&files);
        let mut since_sample = Instant::now();
        let mut since_reading = Instant::now();
        while wait_for_interval(&stop, &mut || {
            if since_reading.elapsed() >= GPU_READING_INTERVAL {
                since_reading = Instant::now();
                sampler.poll_gpu(&gpu);
            }
        }) {
            let elapsed = since_sample.elapsed();
            since_sample = Instant::now();
            let record = sampler.sample(&link, &camera_sources(&cameras), &files, elapsed);
            performance.record(record);
        }
    });
}

// Slices keep a stop responsive within a slice instead of the whole sample gap.
fn wait_for_interval(stop: &AtomicBool, mut on_slice: impl FnMut()) -> bool {
    let until = Instant::now() + SAMPLE_INTERVAL;
    while Instant::now() < until {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        thread::sleep(SLEEP_SLICE);
        on_slice();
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
    use crate::detect::service_socket::{RouteAnswer, ServiceState, performance_answer, route};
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
                                        device: "AMD Radeon RX 560 Series".to_owned(),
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
                heap_in_use_mib: None,
                heap_free_mib: None,
                gpu_busy_percent: None,
                gpu_memory_mib: None,
                gpu_memory_limit_mib: None,
                cameras: Vec::new(),
            },
            sources: Sources::default(),
            model: None,
            device: None,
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
        let mut sampler = Sampler {
            heap: || None,
            ..Sampler::default()
        };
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
                device: "AMD Radeon RX 560 Series".to_owned(),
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

    #[test]
    fn the_first_sample_after_a_start_carries_a_cpu_figure() {
        let dir = temp_dir("seed");
        std::fs::write(dir.join("cpu.stat"), "usage_usec 100\n").expect("write cpu.stat");
        let files = HostFiles::with_paths(dir.clone(), dir.join("absent_proc_stat"));
        let mut sampler = Sampler::start(&files);
        let first = sampler.sample(&dead_link(), &[], &files, SAMPLE_INTERVAL);
        assert_eq!(first.sample.nvr_cpu_usec, Some(0));
        assert!(first.sources.nvr_cpu());

        let absent = missing_files();
        let mut sampler = Sampler::start(&absent);
        let first = sampler.sample(&dead_link(), &[], &absent, SAMPLE_INTERVAL);
        assert_eq!(first.sample.nvr_cpu_usec, None);
        assert!(!first.sources.nvr_cpu());
    }

    fn live_camera(dropped: u32, share: u32) -> CameraSample {
        CameraSample {
            name: "front".to_owned(),
            is_live: true,
            share_permille: share,
            fps_in_tenths: 250,
            fps_processed_tenths: 245,
            frames_dropped: dropped,
        }
    }

    fn off_camera() -> CameraSample {
        CameraSample {
            name: "living".to_owned(),
            is_live: false,
            share_permille: 0,
            fps_in_tenths: 0,
            fps_processed_tenths: 0,
            frames_dropped: 0,
        }
    }

    // The cross-crate fixture ring: one sample with no requests, the worker's CPU source absent throughout, one switched-off camera, one sample with no card figures.
    fn fixture_ring() -> Vec<SampleRecord> {
        let record = |load: u32,
                      requests: (u32, u32, u32),
                      cpu_usec: u32,
                      mem_mib: u32,
                      worker_mem: u32,
                      heap: (u32, u32),
                      gpu: (Option<u32>, Option<u32>, Option<u32>),
                      camera: CameraSample,
                      model: Option<&str>,
                      device: Option<&str>| {
            let mut bits = 0b1011 | Sources::NVR_HEAP;
            if gpu.0.is_some() {
                bits |= Sources::GPU_LOAD;
            }
            if gpu.1.is_some() || gpu.2.is_some() {
                bits |= Sources::GPU_MEMORY;
            }
            SampleRecord {
                sample: Sample {
                    worker_load_permille: load,
                    request_us_sum: requests.0,
                    request_count: requests.1,
                    request_us_max: requests.2,
                    nvr_cpu_usec: Some(cpu_usec),
                    nvr_mem_mib: Some(mem_mib),
                    worker_cpu_usec: None,
                    worker_mem_mib: Some(worker_mem),
                    heap_in_use_mib: Some(heap.0),
                    heap_free_mib: Some(heap.1),
                    gpu_busy_percent: gpu.0,
                    gpu_memory_mib: gpu.1,
                    gpu_memory_limit_mib: gpu.2,
                    cameras: vec![camera, off_camera()],
                },
                sources: Sources(bits),
                model: model.map(str::to_owned),
                device: device.map(str::to_owned),
                cpu_limit_cores_permille: Some(2000),
                mem_limit: Some(MemLimit::Mib(2048)),
                worker_mem_limit: Some(MemLimit::Mib(1024)),
            }
        };
        vec![
            record(
                300,
                (660, 3, 400),
                3_000_000,
                240,
                512,
                (1800, 150),
                (Some(30), Some(140), Some(4096)),
                live_camera(0, 300),
                None,
                None,
            ),
            record(
                40,
                (0, 0, 0),
                2_950_000,
                241,
                513,
                (1810, 155),
                (None, None, None),
                live_camera(1, 40),
                None,
                None,
            ),
            record(
                250,
                (720, 3, 400),
                3_000_001,
                242,
                512,
                (1805, 140),
                (Some(35), Some(141), Some(4096)),
                live_camera(0, 250),
                None,
                None,
            ),
            record(
                380,
                (1000, 4, 450),
                3_050_000,
                243,
                511,
                (1820, 160),
                (Some(38), Some(142), Some(4096)),
                live_camera(2, 380),
                Some("yolov9t-640"),
                Some("AMD Radeon RX 560 Series"),
            ),
        ]
    }

    fn reply_value(state: &ServiceState) -> serde_json::Value {
        let answer = performance_answer(state);
        assert!(answer.starts_with("HTTP/1.1 200 OK"));
        let body = answer.split_once("\r\n\r\n").expect("header terminator").1;
        serde_json::from_str(body).expect("reply parses")
    }

    #[test]
    fn an_empty_ring_answers_a_sampleless_reply() {
        let state = ServiceState::new(Vec::new()).with_performance(Performance::new());
        let value = reply_value(&state);
        assert_eq!(value["now"], serde_json::json!({}));
        assert_eq!(value["series"]["worker_load_tenths"], serde_json::json!([]));
        assert_eq!(value["series"]["request_mean_us"], serde_json::json!([]));
        assert_eq!(value["sources"]["worker_memory"], false);
    }

    #[test]
    fn performance_series_names_its_interval_and_omits_missing_figures() {
        let performance = Performance::new();
        for record in fixture_ring().into_iter().take(2) {
            performance.record(record);
        }
        let state = ServiceState::new(Vec::new()).with_performance(performance);
        let value = reply_value(&state);
        assert_eq!(value["series"]["interval_seconds"], 10);
        assert_eq!(
            value["series"]["request_mean_us"],
            serde_json::json!([220, null])
        );
        assert!(value["now"]["sample"].get("request_mean_us").is_none());
        assert_eq!(value["sources"]["worker_cpu"], false);
        let worker = &value["series"]["containers"][1];
        assert_eq!(worker["name"], "worker");
        assert_eq!(worker["cpu_usec"], serde_json::json!([null, null]));
        assert!(
            value["now"]["sample"]["containers"][1]
                .get("cpu_usec")
                .is_none()
        );
    }

    #[test]
    fn a_health_reply_with_an_empty_device_leaves_the_device_absent() {
        let dir = temp_dir("emptydevice");
        let socket = dir.join("worker.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                while let Some(frame) = read_frame(&mut stream) {
                    if let Request::HealthRequest { id, .. } =
                        Request::decode(&frame).expect("request decodes")
                    {
                        answer(
                            &mut stream,
                            &Reply::Health {
                                id,
                                cpu_usec: 500,
                                mem_current: 2 << 20,
                                mem_max: u64::MAX,
                                model: "yolov9t-640".to_owned(),
                                device: String::new(),
                            },
                        );
                    }
                }
            }
        });
        let shared = SharedLink::new(WorkerLink::new(
            socket,
            Duration::from_secs(5),
            DEFAULT_POLICY,
        ));
        let mut sampler = Sampler::default();
        let record = sampler.sample(&shared, &[], &missing_files(), SAMPLE_INTERVAL);
        assert_eq!(record.model.as_deref(), Some("yolov9t-640"));
        assert_eq!(record.device, None, "an empty device is treated as absent");
        let performance = Performance::new();
        performance.record(record);
        let state = ServiceState::new(Vec::new()).with_performance(performance);
        let value = reply_value(&state);
        assert_eq!(value["now"]["model"], "yolov9t-640");
        assert!(
            value["now"].get("device").is_none(),
            "the key is emitted only with a non-empty device"
        );
    }

    #[test]
    fn the_interval_mean_of_the_card_readings_skips_unparsable_ones() {
        let dir = temp_dir("gpu");
        let device = dir.join("card1").join("device");
        std::fs::create_dir_all(&device).expect("card dirs");
        std::fs::write(device.join("mem_info_vram_total"), "4294967296\n").expect("write total");
        std::fs::write(device.join("mem_info_vram_used"), "146800640\n").expect("write used");
        std::fs::write(device.join("gpu_busy_percent"), "10\n").expect("write busy");
        let gpu = GpuFiles::with_root(dir.clone());
        let mut sampler = Sampler::default();
        sampler.poll_gpu(&gpu);
        std::fs::write(device.join("gpu_busy_percent"), "30\n").expect("write busy");
        std::fs::write(device.join("mem_info_vram_used"), "314572800\n").expect("write used");
        sampler.poll_gpu(&gpu);
        std::fs::write(device.join("gpu_busy_percent"), "150\n").expect("write busy");
        sampler.poll_gpu(&gpu);
        std::fs::write(device.join("gpu_busy_percent"), "not a number\n").expect("write busy");
        sampler.poll_gpu(&gpu);
        let record = sampler.sample(&dead_link(), &[], &missing_files(), SAMPLE_INTERVAL);
        assert_eq!(record.sample.gpu_busy_percent, Some(20));
        assert_eq!(record.sample.gpu_memory_mib, Some(300));
        assert_eq!(record.sample.gpu_memory_limit_mib, Some(4096));
        assert!(record.sources.gpu_load());
        assert!(record.sources.gpu_memory());
        let next = sampler.sample(&dead_link(), &[], &missing_files(), SAMPLE_INTERVAL);
        assert_eq!(next.sample.gpu_busy_percent, None);
        assert_eq!(next.sample.gpu_memory_mib, None);
        assert_eq!(next.sample.gpu_memory_limit_mib, None);
        assert!(!next.sources.gpu_load());
        assert!(!next.sources.gpu_memory());
        std::fs::remove_dir_all(&dir).expect("remove fixture dir");
    }

    #[test]
    fn heap_figures_reach_the_reply_when_the_allocator_reports() {
        let mut sampler = Sampler {
            heap: || {
                Some(corvette_media_bridge::heap::HeapBytes {
                    in_use: 1500 << 20,
                    free_held: 400 << 20,
                })
            },
            ..Sampler::default()
        };
        let record = sampler.sample(&dead_link(), &[], &missing_files(), SAMPLE_INTERVAL);
        assert_eq!(record.sample.heap_in_use_mib, Some(1500));
        assert_eq!(record.sample.heap_free_mib, Some(400));
        assert!(record.sources.nvr_heap());
        let performance = Performance::new();
        performance.record(record);
        let value = reply_value(&ServiceState::new(Vec::new()).with_performance(performance));
        assert_eq!(value["now"]["sample"]["heap_in_use_mib"], 1500);
        assert_eq!(value["now"]["sample"]["heap_free_mib"], 400);
        assert_eq!(
            value["series"]["heap_in_use_mib"],
            serde_json::json!([1500])
        );
        assert_eq!(value["series"]["heap_free_mib"], serde_json::json!([400]));
        assert_eq!(value["sources"]["nvr_heap"], true);
    }

    #[test]
    fn heap_figures_stay_out_of_the_reply_when_the_allocator_reports_nothing() {
        let mut sampler = Sampler {
            heap: || None,
            ..Sampler::default()
        };
        let record = sampler.sample(&dead_link(), &[], &missing_files(), SAMPLE_INTERVAL);
        assert_eq!(record.sample.heap_in_use_mib, None);
        assert_eq!(record.sample.heap_free_mib, None);
        assert!(!record.sources.nvr_heap());
        let performance = Performance::new();
        performance.record(record);
        let value = reply_value(&ServiceState::new(Vec::new()).with_performance(performance));
        assert!(value["now"]["sample"].get("heap_in_use_mib").is_none());
        assert!(value["now"]["sample"].get("heap_free_mib").is_none());
        assert_eq!(value["sources"]["nvr_heap"], false);
    }

    #[test]
    fn a_sample_without_card_figures_replies_no_gpu_object_and_flags_sources_off() {
        let performance = Performance::new();
        performance.record(make_sample(0));
        let body = reply_body(&performance.snapshot());
        assert_eq!(
            body,
            "{\"now\":{\"sample\":{\"worker_load_tenths\":0,\"frames_dropped\":0,\"containers\":[{\"name\":\"nvr\"},{\"name\":\"worker\"}],\"cameras\":[]}},\"series\":{\"interval_seconds\":10,\"worker_load_tenths\":[0],\"request_mean_us\":[null],\"request_max_us\":[null],\"frames_dropped\":[0],\"heap_in_use_mib\":[null],\"heap_free_mib\":[null],\"gpu_load_percent\":[null],\"gpu_memory_mib\":[null],\"containers\":[{\"name\":\"nvr\",\"cpu_usec\":[null],\"memory_mib\":[null]},{\"name\":\"worker\",\"cpu_usec\":[null],\"memory_mib\":[null]}]},\"sources\":{\"nvr_cpu\":false,\"nvr_memory\":false,\"nvr_heap\":false,\"worker_cpu\":false,\"worker_memory\":false,\"gpu_load\":false,\"gpu_memory\":false}}"
        );
    }

    #[test]
    fn the_reply_body_matches_the_cross_crate_fixture() {
        // The page's own test in crates/corvette-ui/src/performance.rs decodes this same fixture.
        let performance = Performance::new();
        for record in fixture_ring() {
            performance.record(record);
        }
        let state = ServiceState::new(Vec::new()).with_performance(performance);
        let answer = performance_answer(&state);
        let body = answer.split_once("\r\n\r\n").expect("header terminator").1;
        assert_eq!(
            format!("{body}\n"),
            include_str!("../../tests/fixtures/performance_reply.json")
        );
    }

    fn full_snapshot() -> PerformanceSnapshot {
        let sample = Sample {
            worker_load_permille: 375,
            request_us_sum: 660,
            request_count: 3,
            request_us_max: 400,
            nvr_cpu_usec: Some(2_500_000),
            nvr_mem_mib: Some(240),
            worker_cpu_usec: Some(500_000),
            worker_mem_mib: Some(512),
            heap_in_use_mib: Some(1_800),
            heap_free_mib: Some(150),
            gpu_busy_percent: Some(30),
            gpu_memory_mib: Some(140),
            gpu_memory_limit_mib: Some(4_096),
            cameras: vec![live_camera(3, 300), off_camera()],
        };
        PerformanceSnapshot {
            interval_secs: 10,
            samples: vec![sample.clone()],
            latest: Some(sample),
            sampled_at: Some(Instant::now()),
            sources: Sources(0b111_1111),
            model: None,
            device: None,
            cpu_limit_cores_permille: Some(2_000),
            mem_limit: Some(MemLimit::Mib(2_048)),
            worker_mem_limit: Some(MemLimit::Mib(1_024)),
        }
    }

    #[test]
    fn the_metrics_body_renders_a_full_sample_byte_for_byte() {
        let body = metrics_body(&full_snapshot(), Some(Duration::from_millis(2_500)));
        assert_eq!(body, include_str!("../../tests/fixtures/metrics_body.txt"));
    }

    #[test]
    fn a_sample_without_heap_or_card_figures_omits_their_metrics() {
        let mut snapshot = full_snapshot();
        let sample = snapshot.latest.as_mut().expect("latest sample");
        sample.heap_in_use_mib = None;
        sample.heap_free_mib = None;
        sample.gpu_busy_percent = None;
        sample.gpu_memory_mib = None;
        sample.gpu_memory_limit_mib = None;
        snapshot.sources = Sources(
            Sources::NVR_CPU | Sources::NVR_MEM | Sources::WORKER_CPU | Sources::WORKER_MEM,
        );
        let body = metrics_body(&snapshot, Some(Duration::from_secs(1)));
        for family in ["heap", "gpu"] {
            assert!(
                !body.contains(family),
                "a figure with its source off stays out entirely: {body}"
            );
        }
        assert!(body.contains("corvette_nvr_memory_bytes 251658240"));
        assert!(body.contains("corvette_sample_age_seconds 1"));
    }

    #[test]
    fn an_empty_ring_metrics_body_is_one_comment_line() {
        let snapshot = Performance::new().snapshot();
        assert_eq!(metrics_body(&snapshot, None), "# no sample yet\n");
    }

    fn metrics_route_answer(state: &ServiceState, method: &str) -> String {
        let RouteAnswer::Done(answer) =
            route(state, method, "/corvette/api/v1/metrics", b"", None, None)
        else {
            panic!("the metrics route answers in one response");
        };
        answer
    }

    fn shaped_like_prometheus_sample(line: &str) -> bool {
        let Some((left, value)) = line.rsplit_once(' ') else {
            return false;
        };
        if value.is_empty()
            || !value
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | '+' | '-'))
        {
            return false;
        }
        let (name, labels_shaped) = match left.split_once('{') {
            None => (left, !left.contains('}')),
            Some((name, labels)) => (
                name,
                labels.ends_with('}') && !labels[..labels.len() - 1].contains('}'),
            ),
        };
        labels_shaped
            && !name.is_empty()
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    }

    #[test]
    fn the_status_socket_router_answers_metrics_as_prometheus_text() {
        let performance = Performance::new();
        for record in fixture_ring() {
            performance.record(record);
        }
        let state = ServiceState::new(Vec::new()).with_performance(performance);
        let answer = metrics_route_answer(&state, "GET");
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"));
        let head_end = answer.find("\r\n\r\n").expect("header terminator");
        let head = &answer[..head_end];
        assert!(
            head.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8"),
            "head: {head}"
        );
        assert!(head.contains("Cache-Control: no-store"), "head: {head}");
        let body = &answer[head_end + 4..];
        assert!(body.ends_with('\n'));
        assert!(body.contains("corvette_sample_age_seconds"));
        for line in body.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            assert!(
                shaped_like_prometheus_sample(line),
                "malformed sample line {line:?}"
            );
        }
    }

    #[test]
    fn the_metrics_route_answers_the_empty_ring_with_one_comment_line() {
        let state = ServiceState::new(Vec::new()).with_performance(Performance::new());
        let answer = metrics_route_answer(&state, "GET");
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"));
        let head_end = answer.find("\r\n\r\n").expect("header terminator");
        assert_eq!(&answer[head_end + 4..], "# no sample yet\n");
    }

    #[test]
    fn the_metrics_route_refuses_methods_beyond_get_like_the_other_status_routes() {
        let state = ServiceState::new(Vec::new()).with_performance(Performance::new());
        let answer = metrics_route_answer(&state, "POST");
        assert!(answer.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));
        assert!(answer.contains("Allow: GET"));
    }

    #[test]
    fn the_metrics_route_misses_when_no_sampler_is_attached() {
        let state = ServiceState::new(Vec::new());
        let answer = metrics_route_answer(&state, "GET");
        assert!(answer.starts_with("HTTP/1.1 404 Not Found\r\n"), "{answer}");
    }

    #[test]
    fn each_metric_name_is_documented_once_with_adjacent_samples() {
        fn name_of(line: &str) -> &str {
            line.split([' ', '{']).next().unwrap_or(line)
        }
        let mut extra = live_camera(5, 250);
        extra.name = "back".to_owned();
        let mut snapshot = full_snapshot();
        let sample = snapshot.latest.as_mut().expect("latest sample");
        sample.cameras = vec![live_camera(3, 300), extra];
        let body = metrics_body(&snapshot, Some(Duration::from_millis(2_500)));
        let docs: Vec<&str> = body.lines().filter(|line| line.starts_with('#')).collect();
        let samples: Vec<&str> = body.lines().filter(|line| !line.starts_with('#')).collect();
        let mut names: Vec<&str> = samples.iter().map(|line| name_of(line)).collect();
        names.sort_unstable();
        names.dedup();
        let mut blocks: Vec<&str> = samples.iter().map(|line| name_of(line)).collect();
        blocks.dedup();
        assert_eq!(
            blocks.len(),
            names.len(),
            "every metric name must sit in one adjacent block"
        );
        let mut camera_gauges = 0;
        for name in &names {
            for head in [format!("# HELP {name} "), format!("# TYPE {name} ")] {
                assert_eq!(
                    docs.iter()
                        .filter(|line| line.starts_with(head.as_str()))
                        .count(),
                    1,
                    "{name} must carry exactly one {head} line"
                );
            }
            let watched: Vec<&str> = samples
                .iter()
                .copied()
                .filter(|line| name_of(line) == *name && line.contains("camera=\""))
                .collect();
            if !watched.is_empty() {
                camera_gauges += 1;
                assert_eq!(watched.len(), 2, "{name} must carry both live cameras");
                assert_ne!(watched[0].contains("front"), watched[1].contains("front"));
            }
        }
        assert_eq!(camera_gauges, 4, "one gauge per live camera figure");
    }
}
