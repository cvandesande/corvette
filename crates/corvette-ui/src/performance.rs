//! The performance page: the worker verdict, request times, cameras and host
//! figures over the last half hour, read from `GET /corvette/api/v1/performance`.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::Rc;

use leptos::prelude::*;
use serde::Deserialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

const POLL_SECONDS: u32 = 10;
const TIGHT_LOAD_PERCENT: f64 = 50.0;
const FALLS_BEHIND_LOAD_PERCENT: f64 = 85.0;
const DROPPED_RUN: usize = 3;
const CHART_WIDTH: f64 = 1000.0;
const CHART_HEIGHT: f64 = 180.0;
/// Slots in the fixed 30-minute axis; a 10 s sample fits one slot.
const WINDOW_SLOTS: usize = 180;
const SPARK_WIDTH: f64 = 100.0;
const SPARK_HEIGHT: f64 = 24.0;
const NO_DATA_TEXT: &str = "-";
const COLLECTING_NOTE: &str = "Collecting readings; the chart fills as the service runs.";
const MISSING_SOURCE_TEXT: &str = "Not available on this host";
const OFF_CAMERA_TEXT: &str = "Off by choice";
const X_TICK_LABELS: [&str; 4] = ["30 min ago", "20", "10", "now"];
const DETECTOR_LOAD_TITLE: &str = "Detector load";
const LOAD_HISTORY_TITLE: &str = "Detector load, last 30 minutes";
const LOAD_AXIS_TICKS: [f64; 5] = [0.0, 25.0, 50.0, 75.0, 100.0];
const REFERENCE_LINES: [(f64, &str); 2] = [
    (TIGHT_LOAD_PERCENT, "tight"),
    (FALLS_BEHIND_LOAD_PERCENT, "falls behind"),
];
const NO_REQUESTS_TEXT: &str = "No requests in the last 30 minutes";

/// The whole reply of `GET /corvette/api/v1/performance`, decoded once here.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub(crate) struct PerformanceReply {
    #[serde(default)]
    now: NowPart,
    #[serde(default)]
    series: SeriesPart,
    #[serde(default)]
    sources: BTreeMap<String, bool>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct NowPart {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    sample: Option<Sample>,
}

/// One sample of the ring: the figures a 10-second interval measured.
#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Sample {
    #[serde(default)]
    worker_load_tenths: Option<f64>,
    #[serde(default)]
    request_mean_us: Option<f64>,
    #[serde(default)]
    request_max_us: Option<f64>,
    #[serde(default)]
    frames_dropped: Option<f64>,
    #[serde(default)]
    heap_in_use_mib: Option<f64>,
    #[serde(default)]
    heap_free_mib: Option<f64>,
    #[serde(default)]
    gpu: Option<GpuNow>,
    #[serde(default)]
    containers: Vec<ContainerNow>,
    #[serde(default)]
    cameras: Vec<CameraNow>,
}

/// The whole card's latest figures, as the host's driver files report them.
#[derive(Clone, Debug, Deserialize, PartialEq)]
struct GpuNow {
    #[serde(default)]
    load_percent: Option<f64>,
    #[serde(default)]
    memory_mib: Option<f64>,
    #[serde(default)]
    memory_limit_mib: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct ContainerNow {
    name: String,
    #[serde(default)]
    cpu_usec: Option<f64>,
    #[serde(default)]
    memory_mib: Option<f64>,
    #[serde(default)]
    cpu_limit_cores: Option<f64>,
    #[serde(default)]
    memory_limit_mib: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct CameraNow {
    name: String,
    #[serde(default)]
    display_name: Option<String>,
    state: String,
    #[serde(default)]
    load_tenths: Option<f64>,
    #[serde(default)]
    frames_in_per_s: Option<f64>,
    #[serde(default)]
    frames_done_per_s: Option<f64>,
    #[serde(default)]
    frames_dropped: Option<f64>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct SeriesPart {
    #[serde(default)]
    interval_seconds: u32,
    #[serde(default)]
    worker_load_tenths: Vec<Option<f64>>,
    #[serde(default)]
    request_mean_us: Vec<Option<f64>>,
    #[serde(default)]
    request_max_us: Vec<Option<f64>>,
    #[serde(default)]
    frames_dropped: Vec<Option<f64>>,
    #[serde(default)]
    heap_in_use_mib: Vec<Option<f64>>,
    #[serde(default)]
    heap_free_mib: Vec<Option<f64>>,
    #[serde(default)]
    gpu_load_percent: Vec<Option<f64>>,
    #[serde(default)]
    gpu_memory_mib: Vec<Option<f64>>,
    #[serde(default)]
    containers: Vec<ContainerSeries>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct ContainerSeries {
    name: String,
    #[serde(default)]
    cpu_usec: Vec<Option<f64>>,
    #[serde(default)]
    memory_mib: Vec<Option<f64>>,
}

/// The verdict word the page leads with, from detector load and dropped frames.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    Collecting,
    KeepsUp,
    Tight,
    FallsBehind,
}

impl Verdict {
    const fn word(self) -> &'static str {
        match self {
            Self::Collecting => "Collecting",
            Self::KeepsUp => "Keeps up",
            Self::Tight => "Tight",
            Self::FallsBehind => "Falls behind",
        }
    }

    const fn status_class(self) -> &'static str {
        match self {
            Self::Collecting => "status-neutral",
            Self::KeepsUp => "status-good",
            Self::Tight => "status-warning",
            Self::FallsBehind => "status-alarm",
        }
    }
}

/// Whether the machine provides the named host source; an absent key reads as available.
fn source_available(sources: &BTreeMap<String, bool>, key: &str) -> bool {
    sources.get(key).is_none_or(|provided| *provided)
}

/// Detector load in percent, from the latest sample and falling back to the ring.
fn load_percent(sample: Option<&Sample>, series: &SeriesPart) -> Option<f64> {
    let tenths = sample
        .and_then(|sample| sample.worker_load_tenths)
        .or_else(|| {
            series
                .worker_load_tenths
                .iter()
                .rev()
                .find_map(|value| *value)
        });
    tenths.map(|tenths| tenths / 10.0)
}

/// Whether the last samples are all dropped-frame samples.
fn last_dropped_run(drops: &[Option<f64>]) -> bool {
    let mut tail = drops.iter().rev();
    (0..DROPPED_RUN).all(|_| matches!(tail.next(), Some(Some(frames)) if *frames > 0.0))
}

fn verdict_of(load: Option<f64>, drops: &[Option<f64>]) -> Verdict {
    let Some(load) = load else {
        return Verdict::Collecting;
    };
    if load > FALLS_BEHIND_LOAD_PERCENT {
        return Verdict::FallsBehind;
    }
    if load > TIGHT_LOAD_PERCENT && last_dropped_run(drops) {
        return Verdict::FallsBehind;
    }
    if load >= TIGHT_LOAD_PERCENT {
        Verdict::Tight
    } else {
        Verdict::KeepsUp
    }
}

fn verdict_sentence(model: Option<&str>, load: f64) -> String {
    format!(
        "{} is busy {} % of the time",
        model.unwrap_or("The detection model"),
        load.round()
    )
}

/// The line naming the detector under the verdict: the parts present, joined by a middle dot.
fn detector_line(device: Option<&str>, model: Option<&str>) -> Option<String> {
    let parts: Vec<&str> = device.into_iter().chain(model).collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Detector load percent per sample for the history chart, from the ring's tenths.
fn load_percent_history(series: &SeriesPart) -> Vec<Option<f64>> {
    series
        .worker_load_tenths
        .iter()
        .map(|tenths| tenths.map(|tenths| tenths / 10.0))
        .collect()
}

/// A collection size as a coordinate denominator, losslessly through `u32`.
fn count_as_f64(count: usize) -> f64 {
    u32::try_from(count).map_or(f64::MAX, f64::from)
}

fn chart_top(ticks: &[f64]) -> f64 {
    ticks.last().copied().unwrap_or(1.0)
}

/// Place a sample by its age on the fixed axis: newest at the right edge, the
/// oldest present one at slot `WINDOW_SLOTS - count`, the left part empty.
fn point_x(index: usize, count: usize, width: f64) -> f64 {
    let slot = (WINDOW_SLOTS.saturating_sub(count) + index).min(WINDOW_SLOTS - 1);
    count_as_f64(slot) * width / count_as_f64(WINDOW_SLOTS - 1)
}

fn point_y(value: f64, top: f64) -> f64 {
    CHART_HEIGHT * (1.0 - (value / top).clamp(0.0, 1.0))
}

/// One SVG path per uninterrupted run; a sample without a request splits the line.
fn line_segments(values: &[Option<f64>], top: f64) -> Vec<String> {
    let count = values.len();
    let mut segments = Vec::new();
    let mut run: Vec<String> = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if let Some(value) = value {
            run.push(format!(
                "{} {:.1} {:.1}",
                if run.is_empty() { "M" } else { "L" },
                point_x(index, count, CHART_WIDTH),
                point_y(*value, top)
            ));
        } else if !run.is_empty() {
            segments.push(run.join(" "));
            run.clear();
        }
    }
    if !run.is_empty() {
        segments.push(run.join(" "));
    }
    segments
}

/// Sparkline paths in a flat-normalised box plus the latest value's dot position.
fn spark_layout(values: &[Option<f64>]) -> (Vec<String>, Option<(f64, f64)>) {
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for value in values.iter().flatten() {
        low = low.min(*value);
        high = high.max(*value);
    }
    let y = |value: f64| {
        if high <= low {
            SPARK_HEIGHT / 2.0
        } else {
            SPARK_HEIGHT * (1.0 - (value - low) / (high - low))
        }
    };
    let x = |index: usize| point_x(index, values.len(), SPARK_WIDTH);
    let mut segments = Vec::new();
    let mut run: Vec<String> = Vec::new();
    let mut dot = None;
    for (index, value) in values.iter().enumerate() {
        if let Some(value) = value {
            run.push(format!(
                "{} {:.1} {:.1}",
                if run.is_empty() { "M" } else { "L" },
                x(index),
                y(*value)
            ));
            dot = Some((x(index), y(*value)));
        } else if !run.is_empty() {
            segments.push(run.join(" "));
            run.clear();
        }
    }
    if !run.is_empty() {
        segments.push(run.join(" "));
    }
    (segments, dot)
}

/// Request time as text: whole ms above ten, one decimal below.
fn ms_text(micros: Option<f64>) -> String {
    let Some(micros) = micros else {
        return NO_DATA_TEXT.to_owned();
    };
    let ms = micros / 1000.0;
    if ms >= 10.0 {
        format!("{} ms", ms.round())
    } else {
        format!("{ms:.1} ms")
    }
}

/// The typical request time: the median of the per-sample means present in the series.
fn typical_request_us(means: &[Option<f64>]) -> Option<f64> {
    let mut values: Vec<f64> = means.iter().copied().flatten().collect();
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        values.get(middle).copied()
    } else {
        Some(f64::midpoint(
            *values.get(middle - 1)?,
            *values.get(middle)?,
        ))
    }
}

/// The largest per-sample request maximum in the series.
fn slowest_request_us(maxes: &[Option<f64>]) -> Option<f64> {
    maxes.iter().copied().flatten().reduce(f64::max)
}

/// A request figure in whole milliseconds; under one millisecond reads plainly.
fn request_figure_text(micros: f64) -> String {
    let ms = (micros / 1000.0).round();
    if ms < 1.0 {
        "under 1 ms".to_owned()
    } else {
        format!("{ms} ms")
    }
}

/// The verdict card's request-time figure: typical and slowest over the whole series.
fn request_time_line(means: &[Option<f64>], maxes: &[Option<f64>]) -> Option<String> {
    let typical = typical_request_us(means).map(request_figure_text)?;
    let slowest = slowest_request_us(maxes).map(request_figure_text)?;
    Some(format!(
        "Request time: typical {typical}, slowest {slowest}, last 30 minutes"
    ))
}

/// A sample's distance from now as reader words.
fn ago_text(seconds: f64) -> String {
    if seconds < 45.0 {
        return "now".to_owned();
    }
    let minutes = (seconds / 60.0).round();
    if minutes < 2.0 {
        "1 minute ago".to_owned()
    } else {
        format!("{minutes:.0} minutes ago")
    }
}

fn seconds_ago(index: usize, count: usize, interval_seconds: u32) -> f64 {
    let samples_behind = count.saturating_sub(1).saturating_sub(index);
    f64::from(u32::try_from(samples_behind).unwrap_or(u32::MAX)) * f64::from(interval_seconds)
}

fn series_len(series: &SeriesPart) -> usize {
    [
        series.worker_load_tenths.len(),
        series.request_mean_us.len(),
        series.request_max_us.len(),
        series.frames_dropped.len(),
    ]
    .into_iter()
    .max()
    .unwrap_or(0)
}

struct HoverInfo {
    label: String,
    values: String,
    x_percent: f64,
}

/// What the crosshair shows for a sample column; the index clamps into the ring.
fn hover_info(series: &SeriesPart, index: usize) -> HoverInfo {
    let count = series_len(series);
    let index = index.min(count.saturating_sub(1));
    let interval = series.interval_seconds.max(1);
    HoverInfo {
        label: ago_text(seconds_ago(index, count, interval)),
        values: series
            .worker_load_tenths
            .get(index)
            .copied()
            .flatten()
            .map_or_else(
                || NO_DATA_TEXT.to_owned(),
                |tenths| format!("{} %", (tenths / 10.0).round()),
            ),
        x_percent: point_x(index, count, CHART_WIDTH) / CHART_WIDTH * 100.0,
    }
}

/// A camera row as drawn: an off camera keeps its place with name and state only.
#[derive(Debug, PartialEq)]
enum CameraRowView {
    On {
        label: String,
        meter_percent: f64,
        rate_text: String,
        dropped_text: String,
    },
    Off {
        label: String,
    },
}

fn camera_rows(cameras: &[CameraNow]) -> Vec<CameraRowView> {
    cameras
        .iter()
        .map(|camera| {
            let label = camera
                .display_name
                .clone()
                .unwrap_or_else(|| camera.name.clone());
            if camera.state == "off" {
                return CameraRowView::Off { label };
            }
            CameraRowView::On {
                label,
                meter_percent: camera.load_tenths.map_or(0.0, |tenths| tenths / 10.0),
                rate_text: format!(
                    "in {:.1} / done {:.1} per second",
                    camera.frames_in_per_s.unwrap_or(0.0),
                    camera.frames_done_per_s.unwrap_or(0.0)
                ),
                dropped_text: format!("{:.0} dropped", camera.frames_dropped.unwrap_or(0.0)),
            }
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct HostRowView {
    label: String,
    figure: String,
    meter_percent: Option<f64>,
    spark: Vec<String>,
    spark_dot: Option<(f64, f64)>,
    note: Option<&'static str>,
    missing: bool,
}

fn missing_host_row(label: &'static str) -> HostRowView {
    HostRowView {
        label: label.to_owned(),
        figure: MISSING_SOURCE_TEXT.to_owned(),
        meter_percent: None,
        spark: Vec::new(),
        spark_dot: None,
        note: None,
        missing: true,
    }
}

/// Which figure feeds one host row, with the wording the page shows for it.
struct HostRowSpec {
    label: &'static str,
    source: &'static str,
    note: Option<&'static str>,
    shows_limit: bool,
}

const CONTAINER_CPU_ROW: HostRowSpec = HostRowSpec {
    label: "Container CPU",
    source: "nvr_cpu",
    note: None,
    shows_limit: true,
};
const WORKER_CPU_ROW: HostRowSpec = HostRowSpec {
    label: "Worker CPU",
    source: "worker_cpu",
    note: Some("part of the container's CPU"),
    shows_limit: false,
};
const CONTAINER_MEMORY_ROW: HostRowSpec = HostRowSpec {
    label: "Container memory",
    source: "nvr_memory",
    note: None,
    shows_limit: false,
};
const HEAP_IN_USE_ROW: HostRowSpec = HostRowSpec {
    label: "Heap in use",
    source: "nvr_heap",
    note: Some("memory the program is using"),
    shows_limit: false,
};
const HEAP_HELD_ROW: HostRowSpec = HostRowSpec {
    label: "Heap freed, still held",
    source: "nvr_heap",
    note: Some("freed memory the allocator has not returned to the system"),
    shows_limit: false,
};
const GPU_ROW_NOTE: &str = "whole card, including video work";
const GPU_LOAD_ROW: HostRowSpec = HostRowSpec {
    label: "GPU load",
    source: "gpu_load",
    note: Some(GPU_ROW_NOTE),
    shows_limit: false,
};
const GPU_MEMORY_ROW: HostRowSpec = HostRowSpec {
    label: "GPU memory",
    source: "gpu_memory",
    note: Some(GPU_ROW_NOTE),
    shows_limit: false,
};

/// The Host card's rows in their fixed order. The worker runs inside the NVR's
/// container, so its memory is the container's counter and gets no row of its own.
fn host_rows(
    sample: Option<&Sample>,
    series: &SeriesPart,
    sources: &BTreeMap<String, bool>,
) -> Vec<HostRowView> {
    let Some(sample) = sample else {
        return Vec::new();
    };
    let interval_micros = f64::from(series.interval_seconds.max(1)) * 1_000_000.0;
    let entry = |wanted: &str| {
        sample
            .containers
            .iter()
            .find(|container| container.name == wanted)
    };
    let history = |wanted: &str| {
        series
            .containers
            .iter()
            .find(|container| container.name == wanted)
    };
    let mut rows = Vec::new();
    if let Some(container) = entry("nvr") {
        rows.push(cpu_row(
            &CONTAINER_CPU_ROW,
            container,
            history("nvr"),
            sources,
            interval_micros,
        ));
    }
    if let Some(container) = entry("worker") {
        rows.push(cpu_row(
            &WORKER_CPU_ROW,
            container,
            history("worker"),
            sources,
            interval_micros,
        ));
    }
    if let Some(container) = entry("nvr") {
        rows.push(memory_row(
            &CONTAINER_MEMORY_ROW,
            container,
            history("nvr"),
            sources,
        ));
    }
    rows.extend(heap_row(
        &HEAP_IN_USE_ROW,
        sample.heap_in_use_mib,
        &series.heap_in_use_mib,
        sources,
    ));
    rows.extend(heap_row(
        &HEAP_HELD_ROW,
        sample.heap_free_mib,
        &series.heap_free_mib,
        sources,
    ));
    rows.push(gpu_load_row(sample.gpu.as_ref(), series, sources));
    rows.push(gpu_memory_row(sample.gpu.as_ref(), series, sources));
    rows
}

fn cpu_row(
    spec: &HostRowSpec,
    container: &ContainerNow,
    history: Option<&ContainerSeries>,
    sources: &BTreeMap<String, bool>,
    interval_micros: f64,
) -> HostRowView {
    if !source_available(sources, spec.source) {
        return missing_host_row(spec.label);
    }
    let cores = container.cpu_usec.map(|usec| usec / interval_micros);
    let limit = spec
        .shows_limit
        .then_some(container.cpu_limit_cores)
        .flatten();
    let figure = match (cores, limit) {
        (Some(cores), Some(limit)) => format!("{cores:.1} cores of {limit:.0}"),
        (Some(cores), None) if spec.shows_limit => format!("{cores:.1} cores, no limit set"),
        (Some(cores), None) => format!("{cores:.1} cores"),
        (None, _) => NO_DATA_TEXT.to_owned(),
    };
    let meter_percent = match (cores, container.cpu_limit_cores) {
        (Some(cores), Some(limit)) if limit > 0.0 => {
            Some((cores / limit * 100.0).clamp(0.0, 100.0))
        }
        _ => None,
    };
    let (spark, spark_dot) = history.map_or((Vec::new(), None), |history| {
        spark_layout(&history.cpu_usec)
    });
    HostRowView {
        label: spec.label.to_owned(),
        figure,
        meter_percent,
        spark,
        spark_dot,
        note: spec.note,
        missing: false,
    }
}

fn memory_row(
    spec: &HostRowSpec,
    container: &ContainerNow,
    history: Option<&ContainerSeries>,
    sources: &BTreeMap<String, bool>,
) -> HostRowView {
    if !source_available(sources, spec.source) {
        return missing_host_row(spec.label);
    }
    let (spark, spark_dot) = history.map_or((Vec::new(), None), |history| {
        spark_layout(&history.memory_mib)
    });
    HostRowView {
        label: spec.label.to_owned(),
        figure: mib_figure(container.memory_mib, container.memory_limit_mib),
        meter_percent: mib_meter_percent(container.memory_mib, container.memory_limit_mib),
        spark,
        spark_dot,
        note: spec.note,
        missing: false,
    }
}

/// Memory text: used against its limit when the host reports one.
fn mib_figure(used: Option<f64>, limit: Option<f64>) -> String {
    match (used, limit) {
        (Some(used), Some(limit)) => format!("{used:.0} of {limit:.0} MiB"),
        (Some(used), None) => format!("{used:.0} MiB"),
        (None, _) => NO_DATA_TEXT.to_owned(),
    }
}

fn mib_meter_percent(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    match (used, limit) {
        (Some(used), Some(limit)) if limit > 0.0 => Some((used / limit * 100.0).clamp(0.0, 100.0)),
        _ => None,
    }
}

/// One heap row; when the allocator source is off the row is left out of the card rather than shown as missing.
fn heap_row(
    spec: &HostRowSpec,
    figure: Option<f64>,
    history: &[Option<f64>],
    sources: &BTreeMap<String, bool>,
) -> Option<HostRowView> {
    if !source_available(sources, spec.source) {
        return None;
    }
    let (spark, spark_dot) = spark_layout(history);
    Some(HostRowView {
        label: spec.label.to_owned(),
        figure: mib_figure(figure, None),
        meter_percent: None,
        spark,
        spark_dot,
        note: spec.note,
        missing: false,
    })
}

fn gpu_load_row(
    gpu: Option<&GpuNow>,
    series: &SeriesPart,
    sources: &BTreeMap<String, bool>,
) -> HostRowView {
    if !source_available(sources, GPU_LOAD_ROW.source) {
        return missing_host_row(GPU_LOAD_ROW.label);
    }
    let percent = gpu.and_then(|gpu| gpu.load_percent);
    let (spark, spark_dot) = spark_layout(&series.gpu_load_percent);
    HostRowView {
        label: GPU_LOAD_ROW.label.to_owned(),
        figure: percent.map_or_else(
            || NO_DATA_TEXT.to_owned(),
            |percent| format!("{} %", percent.round()),
        ),
        meter_percent: percent.map(|percent| percent.clamp(0.0, 100.0)),
        spark,
        spark_dot,
        note: GPU_LOAD_ROW.note,
        missing: false,
    }
}

fn gpu_memory_row(
    gpu: Option<&GpuNow>,
    series: &SeriesPart,
    sources: &BTreeMap<String, bool>,
) -> HostRowView {
    if !source_available(sources, GPU_MEMORY_ROW.source) {
        return missing_host_row(GPU_MEMORY_ROW.label);
    }
    let used = gpu.and_then(|gpu| gpu.memory_mib);
    let limit = gpu.and_then(|gpu| gpu.memory_limit_mib);
    let (spark, spark_dot) = spark_layout(&series.gpu_memory_mib);
    HostRowView {
        label: GPU_MEMORY_ROW.label.to_owned(),
        figure: mib_figure(used, limit),
        meter_percent: mib_meter_percent(used, limit),
        spark,
        spark_dot,
        note: GPU_MEMORY_ROW.note,
        missing: false,
    }
}

const fn meter_width(percent: f64) -> f64 {
    percent.clamp(0.0, 100.0)
}

#[derive(Debug, PartialEq)]
struct HostCell {
    cpu_text: String,
    memory_text: Option<String>,
}

#[derive(Debug, PartialEq)]
struct TableRowView {
    time_text: String,
    load_text: String,
    mean_text: String,
    slowest_text: String,
    dropped_text: String,
    hosts: Vec<HostCell>,
    gpu_load_text: String,
    gpu_memory_text: String,
}

/// Whether a container entry gets its own memory column. The worker runs inside
/// the NVR's container, so its memory is the container's counter, as on the Host card.
fn has_own_memory_column(name: &str) -> bool {
    name != "worker"
}

fn cell_text(value: Option<f64>, format: impl Fn(f64) -> String) -> String {
    value.map_or_else(|| NO_DATA_TEXT.to_owned(), format)
}

/// One table row per sample, newest first: every plotted number as text.
fn table_rows(series: &SeriesPart) -> Vec<TableRowView> {
    let from_ring = series_len(series);
    let from_containers = series
        .containers
        .iter()
        .map(|container| container.cpu_usec.len().max(container.memory_mib.len()))
        .max()
        .unwrap_or(0);
    let count = from_ring
        .max(from_containers)
        .max(series.gpu_load_percent.len())
        .max(series.gpu_memory_mib.len());
    let interval = series.interval_seconds.max(1);
    let per_sample_cores = 1_000_000.0 * f64::from(interval);
    (0..count)
        .rev()
        .map(|index| TableRowView {
            time_text: ago_text(seconds_ago(index, count, interval)),
            load_text: cell_text(
                series.worker_load_tenths.get(index).copied().flatten(),
                |tenths| format!("{:.1} %", tenths / 10.0),
            ),
            mean_text: ms_text(series.request_mean_us.get(index).copied().flatten()),
            slowest_text: ms_text(series.request_max_us.get(index).copied().flatten()),
            dropped_text: cell_text(
                series.frames_dropped.get(index).copied().flatten(),
                |frames| format!("{frames:.0}"),
            ),
            hosts: series
                .containers
                .iter()
                .map(|container| HostCell {
                    cpu_text: cell_text(container.cpu_usec.get(index).copied().flatten(), |usec| {
                        format!("{:.1}", usec / per_sample_cores)
                    }),
                    memory_text: has_own_memory_column(&container.name).then(|| {
                        cell_text(container.memory_mib.get(index).copied().flatten(), |mib| {
                            format!("{mib:.0}")
                        })
                    }),
                })
                .collect(),
            gpu_load_text: cell_text(
                series.gpu_load_percent.get(index).copied().flatten(),
                |percent| format!("{} %", percent.round()),
            ),
            gpu_memory_text: cell_text(
                series.gpu_memory_mib.get(index).copied().flatten(),
                |mib| format!("{mib:.0}"),
            ),
        })
        .collect()
}

fn retry_line(clock: Option<&str>) -> String {
    clock.map_or_else(
        || "No readings yet. Retrying.".to_owned(),
        |clock| format!("Last updated {clock}. Retrying."),
    )
}

#[derive(Clone, Default)]
struct Reading {
    reply: Option<PerformanceReply>,
    updated: Option<f64>,
    failed: bool,
}

struct PollState {
    reading: RwSignal<Reading>,
    timer: Option<i32>,
    visibility_handler: Option<Closure<dyn FnMut()>>,
}

impl PollState {
    fn stop(&mut self) {
        if let Some(window) = web_sys::window()
            && let Some(timer) = self.timer.take()
        {
            window.clear_timeout_with_handle(timer);
        }
        if let Some(handler) = self.visibility_handler.take()
            && let Some(document) = web_sys::window().and_then(|window| window.document())
        {
            let _ = document.remove_event_listener_with_callback(
                "visibilitychange",
                handler.as_ref().unchecked_ref(),
            );
        }
    }
}

fn page_visible() -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .is_none_or(|document| document.visibility_state() == web_sys::VisibilityState::Visible)
}

fn poll_now(poller: &Rc<RefCell<PollState>>) {
    // This poll replaces the pending tick, so exactly one chain stays scheduled.
    if let Some(window) = web_sys::window()
        && let Some(timer) = poller.borrow_mut().timer.take()
    {
        window.clear_timeout_with_handle(timer);
    }
    let weak = Rc::downgrade(poller);
    leptos::task::spawn_local(async move {
        let outcome = crate::api::fetch_performance().await;
        let Some(alive) = weak.upgrade() else {
            return;
        };
        alive.borrow().reading.update(|reading| match outcome {
            Ok(reply) => {
                *reading = Reading {
                    reply: Some(reply),
                    updated: Some(js_sys::Date::now() / 1_000.0),
                    failed: false,
                };
            }
            Err(_) => reading.failed = true,
        });
        schedule_next(&alive);
    });
}

fn schedule_next(poller: &Rc<RefCell<PollState>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let weak = Rc::downgrade(poller);
    let fired = Closure::once_into_js(move || {
        if let Some(alive) = weak.upgrade() {
            // Hidden tabs skip their fetch; the visibility handler polls on return.
            if page_visible() {
                poll_now(&alive);
            } else {
                schedule_next(&alive);
            }
        }
    });
    let delay_ms = i32::try_from(POLL_SECONDS.saturating_mul(1_000)).unwrap_or(i32::MAX);
    if let Ok(timer) = window
        .set_timeout_with_callback_and_timeout_and_arguments_0(fired.unchecked_ref(), delay_ms)
    {
        poller.borrow_mut().timer = Some(timer);
    }
}

fn install_visibility_handler(poller: &Rc<RefCell<PollState>>) {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    let weak = Rc::downgrade(poller);
    let handler = Closure::wrap(Box::new(move || {
        if page_visible()
            && let Some(alive) = weak.upgrade()
        {
            poll_now(&alive);
        }
    }) as Box<dyn FnMut()>);
    if document
        .add_event_listener_with_callback("visibilitychange", handler.as_ref().unchecked_ref())
        .is_ok()
    {
        poller.borrow_mut().visibility_handler = Some(handler);
    }
}

/// The page's poll: every 10 s while visible, stopped when the route unmounts.
fn start_performance_poll() -> RwSignal<Reading> {
    let reading = RwSignal::new(Reading::default());
    let poller = StoredValue::new_local(None::<Rc<RefCell<PollState>>>);
    Effect::new(move |_| {
        let started = Rc::new(RefCell::new(PollState {
            reading,
            timer: None,
            visibility_handler: None,
        }));
        install_visibility_handler(&started);
        poller.set_value(Some(Rc::clone(&started)));
        poll_now(&started);
    });
    on_cleanup(move || {
        if let Some(Some(finished)) = poller.try_update_value(Option::take) {
            finished.borrow_mut().stop();
        }
    });
    reading
}

#[component]
pub(crate) fn PerformancePage() -> impl IntoView {
    let reading = start_performance_poll();
    let table_view = RwSignal::new(false);
    view! {
        <crate::shell::PageShell active_path="/performance">
            <section class="page-section metrics-page">
                <p class="eyebrow">"Performance"</p>
                <div class="metrics-title-row">
                    <h1>"Detection performance"</h1>
                    <button
                        class="metrics-table-switch"
                        type="button"
                        aria-pressed=move || if table_view.get() { "true" } else { "false" }
                        on:click=move |_| table_view.update(|on| *on = !*on)
                    >
                        "Show as table"
                    </button>
                </div>
                {move || {
                    let state = reading.get();
                    state.failed.then(move || {
                        view! { <p class="metrics-retry">
                            <span class="metrics-status-dot status-warning" aria-hidden="true"></span>
                            {retry_line(
                                state.updated.map(crate::local_time::format_clock_time).as_deref(),
                            )}
                        </p> }
                    })
                }}
                <div class="metrics-content" class:metrics-dimmed=move || reading.get().failed>
                    {move || match (reading.get().reply, table_view.get()) {
                        (None, _) => view! { <crate::shell::Status
                            heading="Loading performance"
                            detail="Asking Corvette for the last half hour of readings."
                            glyph=crate::shell::StatusGlyph::Camera
                        /> }.into_any(),
                        (Some(reply), true) => view! { <MetricsTable reply=reply/> }.into_any(),
                        (Some(reply), false) => view! { <MetricsCharts reply=reply/> }.into_any(),
                    }}
                </div>
            </section>
        </crate::shell::PageShell>
    }
}

#[component]
fn MetricsCharts(reply: PerformanceReply) -> impl IntoView {
    let load = load_percent(reply.now.sample.as_ref(), &reply.series);
    let verdict = verdict_of(load, &reply.series.frames_dropped);
    let request_line =
        request_time_line(&reply.series.request_mean_us, &reply.series.request_max_us)
            .unwrap_or_else(|| NO_REQUESTS_TEXT.to_owned());
    view! {
        <div class="metrics-layout">
            <VerdictCard
                verdict=verdict
                load=load
                device=reply.now.device.clone()
                model=reply.now.model.clone()
                request_line=request_line
            />
            <LoadHistoryCard series=reply.series.clone()/>
            <CamerasCard sample=reply.now.sample.clone()/>
            <HostCard
                sample=reply.now.sample.clone()
                series=reply.series.clone()
                sources=reply.sources
            />
        </div>
    }
}

#[component]
fn VerdictCard(
    verdict: Verdict,
    load: Option<f64>,
    device: Option<String>,
    model: Option<String>,
    request_line: String,
) -> impl IntoView {
    // The sentence names the model when it renders; until then the detector line carries it.
    let detector = detector_line(
        device.as_deref(),
        load.is_none().then_some(model.as_deref()).flatten(),
    );
    view! {
        <section class="metrics-card metrics-verdict">
            <p class="metrics-card-title">{DETECTOR_LOAD_TITLE}</p>
            <div class="metrics-hero-row">
                <span class="metrics-hero">
                    {load.map_or_else(|| verdict.word().to_owned(), |load| format!("{} %", load.round()))}
                </span>
                <span class="metrics-status">
                    <span
                        class=format!("metrics-status-dot {}", verdict.status_class())
                        aria-hidden="true"
                    ></span>
                    <span class="metrics-status-word">{verdict.word()}</span>
                </span>
            </div>
            {load.map(|load| view! { <p class="metrics-sentence">{verdict_sentence(model.as_deref(), load)}</p> })}
            {detector.map(|detector| view! { <p class="metrics-sentence">{detector}</p> })}
            <p class="metrics-sentence metrics-request-line">{request_line}</p>
            {load.map(|load| view! {
                <div class="metrics-meter metrics-hero-meter"
                    role="meter"
                    aria-valuemin="0"
                    aria-valuemax="100"
                    aria-valuenow=format!("{}", load.round())
                    aria-label=format!("detector load {} percent", load.round())
                >
                    <span
                        class=format!("metrics-meter-fill {}", verdict.status_class())
                        style=format!("width: {:.1}%", meter_width(load))
                    ></span>
                    <span class="metrics-meter-tick" style="left: 50%"></span>
                    <span class="metrics-meter-tick" style="left: 85%"></span>
                </div>
            })}
        </section>
    }
}

#[component]
fn LoadHistoryCard(series: SeriesPart) -> impl IntoView {
    let loads = load_percent_history(&series);
    let has_data = loads.iter().any(Option::is_some);
    let top = chart_top(&LOAD_AXIS_TICKS);
    let lines = line_segments(&loads, top);
    let count = series_len(&series);
    let last_index = loads.iter().rposition(Option::is_some);
    let last_load = loads.iter().rev().find_map(|value| *value);
    let end_x = last_index.map_or(0.0, |index| point_x(index, loads.len(), CHART_WIDTH));
    let end_y = last_load.map_or(0.0, |load| point_y(load, top));
    let hover = RwSignal::new(None::<usize>);
    view! {
        <section class="metrics-card metrics-load-history">
            <p class="metrics-card-title">{LOAD_HISTORY_TITLE}</p>
            <div class="metrics-chart-grid">
                <div class="metrics-y-axis">
                    {LOAD_AXIS_TICKS.iter().map(|tick| view! {
                        <span style=format!("top: {:.1}%", point_y(*tick, top) / CHART_HEIGHT * 100.0)>
                            {format!("{:.0}", *tick)}
                        </span>
                    }).collect_view()}
                </div>
                <div class="metrics-plot">
                    <svg
                        class="metrics-chart"
                        viewBox=format!("0 0 {CHART_WIDTH} {CHART_HEIGHT}")
                        preserveAspectRatio="none"
                        width="100%"
                        height="180"
                        tabindex="0"
                        role="img"
                        aria-label="Detector load percent over the last 30 minutes with the verdict threshold lines"
                        on:pointermove=move |event: leptos::ev::PointerEvent| {
                            if count == 0 {
                                return;
                            }
                            let Some(rect) = event
                                .current_target()
                                .and_then(|target| target.dyn_ref::<web_sys::Element>().cloned())
                                .map(|element| element.get_bounding_client_rect())
                            else {
                                return;
                            };
                            if rect.width() <= 0.0 {
                                return;
                            }
                            let fraction = ((f64::from(event.client_x()) - rect.left()) / rect.width()).clamp(0.0, 1.0);
                            let last = count.saturating_sub(1);
                            let nearest = (0..=last).min_by(|a, b| {
                                let distance = |index: &usize| {
                                    (point_x(*index, count, 1.0) - fraction).abs()
                                };
                                distance(a).partial_cmp(&distance(b)).unwrap_or(Ordering::Equal)
                            });
                            hover.set(nearest);
                        }
                        on:pointerleave=move |_| hover.set(None)
                        on:keydown=move |event: leptos::ev::KeyboardEvent| {
                            let key = event.key();
                            match key.as_str() {
                                "ArrowLeft" | "ArrowRight" => {
                                    event.prevent_default();
                                    let last = count.saturating_sub(1);
                                    hover.update(|current| {
                                        let next = match *current {
                                            Some(index) if key == "ArrowLeft" => index.saturating_sub(1),
                                            Some(index) => (index + 1).min(last),
                                            None if key == "ArrowLeft" => last,
                                            None => 0,
                                        };
                                        *current = Some(next);
                                    });
                                }
                                "Escape" => hover.set(None),
                                _ => {}
                            }
                        }
                    >
                        {REFERENCE_LINES.iter().map(|(percent, _)| view! {
                            <line
                                x1="0"
                                x2=format!("{CHART_WIDTH}")
                                y1=format!("{:.1}", point_y(*percent, top))
                                y2=format!("{:.1}", point_y(*percent, top))
                                class="metrics-ref"
                            />
                        }).collect_view()}
                        {LOAD_AXIS_TICKS.iter().map(|tick| view! {
                            <line
                                x1="0"
                                x2=format!("{CHART_WIDTH}")
                                y1=format!("{:.1}", point_y(*tick, top))
                                y2=format!("{:.1}", point_y(*tick, top))
                                class="metrics-grid"
                            />
                        }).collect_view()}
                        {lines.into_iter().map(|line| view! { <path d=line class="metrics-line"/> }).collect_view()}
                        {last_load.map(|_| view! {
                            <circle
                                cx=format!("{end_x:.1}")
                                cy=format!("{end_y:.1}")
                                r="4"
                                class="metrics-endpoint"
                            />
                        })}
                        {{
                            let crosshair_series = series.clone();
                            move || hover.get().map(|index| {
                                let info = hover_info(&crosshair_series, index);
                                view! {
                                <line
                                x1=format!("{:.1}", info.x_percent * CHART_WIDTH / 100.0)
                                x2=format!("{:.1}", info.x_percent * CHART_WIDTH / 100.0)
                                    y1="0"
                                    y2=format!("{CHART_HEIGHT}")
                                    class="metrics-crosshair"
                                />
                                }
                            })
                        }}
                    </svg>
                    {REFERENCE_LINES.iter().map(|(percent, label)| view! {
                        <span
                            class="metrics-ref-label"
                            style=format!("top: {:.1}%", point_y(*percent, top) / CHART_HEIGHT * 100.0)
                        >
                            {*label}
                        </span>
                    }).collect_view()}
                    {{
                        let tooltip_series = series;
                        move || hover.get().map(|index| {
                            let info = hover_info(&tooltip_series, index);
                            view! {
                                <span class="metrics-tooltip" aria-live="off" style=format!("left: {:.1}%", info.x_percent)>
                                    {format!("{}: {}", info.label, info.values)}
                                </span>
                            }
                        })
                    }}
                    {(!has_data).then(|| view! { <p class="metrics-collecting">{COLLECTING_NOTE}</p> })}
                </div>
            </div>
            <div class="metrics-x-axis">
                {X_TICK_LABELS.iter().map(|label| view! { <span>{*label}</span> }).collect_view()}
            </div>
        </section>
    }
}

#[component]
fn CamerasCard(sample: Option<Sample>) -> impl IntoView {
    let rows = sample.map_or_else(Vec::new, |sample| camera_rows(&sample.cameras));
    view! {
        <section class="metrics-card metrics-cameras">
            <p class="metrics-card-title">"Cameras"</p>
            {rows.is_empty().then(|| view! { <p class="metrics-collecting">{COLLECTING_NOTE}</p> })}
            <div class="metrics-camera-list">
                {rows.into_iter().map(|row| match row {
                    CameraRowView::Off { label } => view! {
                        <div class="metrics-camera-row metrics-camera-off">
                            <span class="metrics-camera-name">{label}</span>
                            <span class="metrics-off-text">{OFF_CAMERA_TEXT}</span>
                        </div>
                    }.into_any(),
                    CameraRowView::On { label, meter_percent, rate_text, dropped_text } => view! {
                        <div class="metrics-camera-row">
                            <span class="metrics-camera-name">{label.clone()}</span>
                            <span class="metrics-meter"
                                role="meter"
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow=format!("{}", meter_percent.round())
                                aria-label=format!("{} uses {} percent of worker time", label, meter_percent.round())
                            >
                                <span class="metrics-meter-fill" style=format!("width: {:.1}%", meter_width(meter_percent))></span>
                            </span>
                            <span class="metrics-camera-figures">{format!("{rate_text} · {dropped_text}")}</span>
                        </div>
                    }.into_any(),
                }).collect_view()}
            </div>
        </section>
    }
}

#[component]
fn HostCard(
    sample: Option<Sample>,
    series: SeriesPart,
    sources: BTreeMap<String, bool>,
) -> impl IntoView {
    let rows = host_rows(sample.as_ref(), &series, &sources);
    view! {
        <section class="metrics-card metrics-host">
            <p class="metrics-card-title">"Host"</p>
            {rows.is_empty().then(|| view! { <p class="metrics-collecting">{COLLECTING_NOTE}</p> })}
            {rows.into_iter().map(|row| view! {
                <div class="metrics-host-row">
                    <span class="metrics-host-label">{row.label.clone()}</span>
                    <span class=if row.missing { "metrics-host-figure metrics-missing" } else { "metrics-host-figure" }>{row.figure.clone()}</span>
                    {row.meter_percent.map(|percent| view! {
                        <span class="metrics-meter"
                            role="meter"
                            aria-valuemin="0"
                            aria-valuemax="100"
                            aria-valuenow=format!("{}", percent.round())
                            aria-label=format!("{} {}", row.label, row.figure)
                        >
                            <span class="metrics-meter-fill" style=format!("width: {:.1}%", meter_width(percent))></span>
                        </span>
                    })}
                    {(!row.spark.is_empty()).then(|| view! {
                        <svg class="metrics-spark"
                            viewBox=format!("0 0 {SPARK_WIDTH} {SPARK_HEIGHT}")
                            preserveAspectRatio="none"
                            width="100"
                            height="24"
                            aria-hidden="true"
                        >
                            {row.spark.iter().map(|path| view! { <path d=path.clone() class="metrics-spark-line"/> }).collect_view()}
                            {row.spark_dot.map(|(x, y)| view! {
                                <circle cx=format!("{x:.1}") cy=format!("{y:.1}") r="1.5" class="metrics-spark-dot"/>
                            })}
                        </svg>
                    })}
                    {row.note.map(|note| view! { <span class="metrics-host-note">{note}</span> })}
                </div>
            }).collect_view()}
        </section>
    }
}

#[component]
fn MetricsTable(reply: PerformanceReply) -> impl IntoView {
    let rows = table_rows(&reply.series);
    let headers = reply.series.containers.iter().flat_map(|container| {
        let mut columns = vec![format!("{} CPU, cores", container.name)];
        if has_own_memory_column(&container.name) {
            columns.push(format!("{} memory, MiB", container.name));
        }
        columns.into_iter()
    });
    let headers = headers.chain(["GPU load, %".to_owned(), "GPU memory, MiB".to_owned()]);
    view! {
        <table class="metrics-table">
            <caption>"Every plotted figure, newest sample first."</caption>
            <thead>
                <tr>
                    <th>"Time"</th>
                    <th>{DETECTOR_LOAD_TITLE}</th>
                    <th>"Mean request"</th>
                    <th>"Slowest request"</th>
                    <th>"Dropped"</th>
                    {headers.map(|header| view! { <th>{header}</th> }).collect_view()}
                </tr>
            </thead>
            <tbody>
                {rows.into_iter().map(|row| view! {
                    <tr>
                        <td>{row.time_text}</td>
                        <td>{row.load_text}</td>
                        <td>{row.mean_text}</td>
                        <td>{row.slowest_text}</td>
                        <td>{row.dropped_text}</td>
                        {row.hosts.into_iter().flat_map(|cell| {
                            let mut figures = vec![cell.cpu_text];
                            figures.extend(cell.memory_text);
                            figures
                        })
                            .chain([row.gpu_load_text, row.gpu_memory_text])
                            .map(|figure| view! { <td>{figure}</td> }).collect_view()}
                    </tr>
                }).collect_view()}
            </tbody>
        </table>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(json: &str) -> PerformanceReply {
        serde_json::from_str(json).expect("fixture parses")
    }

    #[test]
    fn verdict_words_follow_the_thresholds() {
        let no_drops: Vec<Option<f64>> = Vec::new();
        assert_eq!(verdict_of(Some(49.9), &no_drops), Verdict::KeepsUp);
        assert_eq!(verdict_of(Some(50.0), &no_drops), Verdict::Tight);
        assert_eq!(verdict_of(Some(85.0), &no_drops), Verdict::Tight);
        assert_eq!(verdict_of(Some(85.1), &no_drops), Verdict::FallsBehind);
        assert_eq!(Verdict::FallsBehind.word(), "Falls behind");
    }

    #[test]
    fn dropped_samples_in_a_row_set_the_override() {
        let a_run = vec![Some(0.0), Some(2.0), Some(1.0), Some(5.0)];
        let broken = vec![Some(2.0), Some(0.0), Some(1.0), Some(5.0)];
        let short = vec![Some(2.0), Some(1.0)];
        assert_eq!(verdict_of(Some(60.0), &a_run), Verdict::FallsBehind);
        assert_eq!(verdict_of(Some(60.0), &broken), Verdict::Tight);
        assert_eq!(verdict_of(Some(60.0), &short), Verdict::Tight);
        assert_eq!(verdict_of(Some(40.0), &a_run), Verdict::KeepsUp);
        assert_eq!(verdict_of(Some(50.0), &a_run), Verdict::Tight);
        assert_eq!(verdict_of(Some(50.1), &a_run), Verdict::FallsBehind);
    }

    #[test]
    fn off_camera_keeps_its_place_with_name_and_state() {
        let answer = reply(
            r#"{"now":{"sample":{"cameras":[
                {"name":"front","display_name":"Front","state":"live","load_tenths":250,
                 "frames_in_per_s":5.0,"frames_done_per_s":4.8,"frames_dropped":0},
                {"name":"living","state":"off"},
                {"name":"back","state":"live","load_tenths":10,"frames_in_per_s":15.0,
                 "frames_done_per_s":15.0,"frames_dropped":0}]}},
             "series":{"interval_seconds":10}}"#,
        );
        let rows = camera_rows(&reply_to_sample(&answer).cameras);
        assert_eq!(rows.len(), 3);
        assert!(matches!(&rows[1], CameraRowView::Off { label } if label == "living"));
        assert!(matches!(
            &rows[0],
            CameraRowView::On { label, meter_percent, .. }
                if label == "Front" && (*meter_percent - 25.0).abs() < f64::EPSILON
        ));
    }

    fn reply_to_sample(answer: &PerformanceReply) -> &Sample {
        answer.now.sample.as_ref().expect("fixture has a sample")
    }

    #[test]
    fn a_sample_without_a_load_reading_leaves_a_gap_not_a_zero() {
        let segments = line_segments(&[Some(10.0), None, Some(20.0)], 20.0);
        assert_eq!(segments.len(), 2);
        assert!(segments[1].starts_with('M'));
        assert!(
            !segments.concat().contains(" 180.0"),
            "a gap must not touch the zero line"
        );
    }

    #[test]
    fn a_flat_sparkline_sits_in_the_middle() {
        let (segments, dot) = spark_layout(&[Some(5.0), Some(5.0), Some(5.0)]);
        assert_eq!(segments.len(), 1);
        assert!(
            segments[0].contains("12.0"),
            "flat series rests mid-height: {}",
            segments[0]
        );
        assert_eq!(dot.map(|(_, y)| y), Some(12.0));
    }

    #[test]
    fn request_times_read_as_ms_whole_above_ten_and_one_decimal_below() {
        assert_eq!(ms_text(Some(12_400.0)), "12 ms");
        assert_eq!(ms_text(Some(400.0)), "0.4 ms");
        assert_eq!(ms_text(None), NO_DATA_TEXT);
    }

    #[test]
    fn a_sample_distance_reads_as_time_ago() {
        assert_eq!(ago_text(30.0), "now");
        assert_eq!(ago_text(60.0), "1 minute ago");
        assert_eq!(ago_text(240.0), "4 minutes ago");
    }

    #[test]
    fn table_rows_are_newest_first_with_every_plotted_number() {
        let answer = reply(
            r#"{"now":{"sample":{}},
             "series":{"interval_seconds":60,
                "worker_load_tenths":[100,200,300,400,500],
                "request_mean_us":[12000,12000,12000,12000,12000],
                "request_max_us":[30000,30000,30000,30000,30000],
                "frames_dropped":[0,0,0,0,2],
                "containers":[{"name":"nvr","cpu_usec":[1000000,1000000,1000000,1000000,1000000],
                               "memory_mib":[240,240,240,240,240]}]},
             "sources":{}}"#,
        );
        let rows = table_rows(&answer.series);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].time_text, "now");
        assert_eq!(rows[0].load_text, "50.0 %");
        assert_eq!(rows[0].dropped_text, "2");
        assert_eq!(rows[0].mean_text, "12 ms");
        assert_eq!(rows[4].time_text, "4 minutes ago");
        assert_eq!(rows[4].hosts[0].cpu_text, "0.0");
        assert_eq!(rows[4].hosts[0].memory_text, Some("240".to_owned()));
    }

    #[test]
    fn the_table_tabulates_the_gpu_series_and_the_worker_gets_no_memory_cell() {
        let answer = reply(
            r#"{"now":{"sample":{}},
             "series":{"interval_seconds":60,
                "worker_load_tenths":[100,200,300,400,500],
                "request_mean_us":[12000,12000,12000,12000,12000],
                "request_max_us":[30000,30000,30000,30000,30000],
                "frames_dropped":[0,0,0,0,2],
                "gpu_load_percent":[31,33,null,37,38,40],
                "gpu_memory_mib":[140,141,141,null,142,143],
                "containers":[{"name":"nvr","cpu_usec":[1000000,1000000,1000000,1000000,1000000],
                               "memory_mib":[240,240,240,240,240]},
                              {"name":"worker","cpu_usec":[100000,100000,100000,100000,100000],
                               "memory_mib":[80,80,80,80,80]}]},
             "sources":{}}"#,
        );
        let rows = table_rows(&answer.series);
        assert_eq!(rows.len(), 6, "the gpu arrays set the row count");
        assert_eq!(rows[0].time_text, "now");
        assert_eq!(rows[0].load_text, NO_DATA_TEXT);
        assert_eq!(rows[0].gpu_load_text, "40 %");
        assert_eq!(rows[0].gpu_memory_text, "143");
        assert_eq!(rows[1].gpu_load_text, "38 %");
        assert_eq!(rows[1].gpu_memory_text, "142");
        assert_eq!(rows[2].gpu_memory_text, NO_DATA_TEXT);
        assert_eq!(rows[3].gpu_load_text, NO_DATA_TEXT);
        assert_eq!(rows[0].hosts[0].memory_text, Some(NO_DATA_TEXT.to_owned()));
        assert_eq!(rows[0].hosts[1].memory_text, None);
    }

    #[test]
    fn a_missing_host_source_reads_unavailable_in_its_row() {
        let answer = reply(
            r#"{"now":{"sample":{"containers":[{"name":"nvr","cpu_usec":10000000,
                 "memory_mib":240,"cpu_limit_cores":2,"memory_limit_mib":2048}]}},
             "series":{"interval_seconds":10},
             "sources":{"nvr_cpu":false}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        assert_eq!(rows[0].label, "Container CPU");
        assert_eq!(rows[0].figure, MISSING_SOURCE_TEXT);
        assert_eq!(rows[0].meter_percent, None);
        assert!(rows[0].spark.is_empty());
        assert_eq!(rows[1].label, "Container memory");
        assert_eq!(rows[1].figure, "240 of 2048 MiB");
        assert_eq!(rows[1].meter_percent, Some(240.0 / 2048.0 * 100.0));
    }

    #[test]
    fn host_figures_read_as_a_share_of_their_limit() {
        let answer = reply(
            r#"{"now":{"sample":{"containers":[{"name":"nvr","cpu_usec":12000000,
                 "memory_mib":240,"cpu_limit_cores":2}]}},
             "series":{"interval_seconds":10},
             "sources":{}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        assert_eq!(rows[0].label, "Container CPU");
        assert_eq!(rows[0].figure, "1.2 cores of 2");
        assert_eq!(rows[0].meter_percent, Some(60.0));
        assert_eq!(rows[1].label, "Container memory");
        assert_eq!(rows[1].figure, "240 MiB");
    }

    #[test]
    fn host_rows_carry_the_fixed_labels_figures_and_notes() {
        let answer = reply(
            r#"{"now":{"sample":{"gpu":{"load_percent":38,"memory_mib":142,"memory_limit_mib":4096},
                "heap_in_use_mib":1800,"heap_free_mib":260,
                "containers":[{"name":"nvr","cpu_usec":3000000,"memory_mib":468,
                               "cpu_limit_cores":2,"memory_limit_mib":3072},
                              {"name":"worker","cpu_usec":1000000}]}},
             "series":{"interval_seconds":10,"gpu_load_percent":[30,38],"gpu_memory_mib":[140,142],
                       "heap_in_use_mib":[1790,1800],"heap_free_mib":[250,260]},
             "sources":{}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Container CPU",
                "Worker CPU",
                "Container memory",
                "Heap in use",
                "Heap freed, still held",
                "GPU load",
                "GPU memory",
            ]
        );
        assert_eq!(rows[0].figure, "0.3 cores of 2");
        assert_eq!(rows[1].figure, "0.1 cores");
        assert_eq!(rows[1].note, Some("part of the container's CPU"));
        assert_eq!(rows[1].meter_percent, None);
        assert_eq!(rows[2].figure, "468 of 3072 MiB");
        assert_eq!(rows[3].figure, "1800 MiB");
        assert_eq!(rows[3].note, Some("memory the program is using"));
        assert!(!rows[3].spark.is_empty());
        assert_eq!(rows[4].figure, "260 MiB");
        assert_eq!(
            rows[4].note,
            Some("freed memory the allocator has not returned to the system")
        );
        assert!(!rows[4].spark.is_empty());
        assert_eq!(rows[5].figure, "38 %");
        assert_eq!(rows[5].note, Some("whole card, including video work"));
        assert_eq!(rows[6].figure, "142 of 4096 MiB");
        assert_eq!(rows[6].note, Some("whole card, including video work"));
        assert_eq!(rows[6].meter_percent, Some(142.0 / 4096.0 * 100.0));
        assert!(!rows[5].spark.is_empty());
        assert!(!rows[6].spark.is_empty());
    }

    #[test]
    fn heap_rows_hide_when_the_allocator_source_is_off() {
        let answer = reply(
            r#"{"now":{"sample":{"containers":[{"name":"nvr","memory_mib":240}],
                 "heap_in_use_mib":1800,"heap_free_mib":260}},
             "series":{"interval_seconds":10},
             "sources":{"nvr_heap":false}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "Container CPU",
                "Container memory",
                "GPU load",
                "GPU memory"
            ]
        );
    }

    #[test]
    fn a_reply_without_a_cpu_limit_says_no_limit_set() {
        let answer = reply(
            r#"{"now":{"sample":{"containers":[{"name":"nvr","cpu_usec":12000000,
                 "memory_mib":240}]}},
             "series":{"interval_seconds":10},
             "sources":{}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        assert_eq!(rows[0].figure, "1.2 cores, no limit set");
        assert_eq!(rows[0].meter_percent, None);
    }

    #[test]
    fn the_worker_cpu_row_reads_plain_cores_with_or_without_a_limit_entry() {
        let with_limit = reply(
            r#"{"now":{"sample":{"containers":[
                 {"name":"nvr","cpu_usec":3000000,"cpu_limit_cores":2},
                 {"name":"worker","cpu_usec":1000000,"cpu_limit_cores":4}]}},
             "series":{"interval_seconds":10},"sources":{}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&with_limit).into(),
            &with_limit.series,
            &with_limit.sources,
        );
        assert_eq!(rows[0].figure, "0.3 cores of 2");
        assert_eq!(rows[1].figure, "0.1 cores");
        assert!(!rows[1].figure.contains("no limit set"));
        assert!(!rows[1].figure.contains(" of "));
        let without_limit = reply(
            r#"{"now":{"sample":{"containers":[{"name":"worker","cpu_usec":1000000}]}},
             "series":{"interval_seconds":10},"sources":{}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&without_limit).into(),
            &without_limit.series,
            &without_limit.sources,
        );
        assert_eq!(rows[0].label, "Worker CPU");
        assert_eq!(rows[0].figure, "0.1 cores");
    }

    #[test]
    fn gpu_rows_read_unavailable_on_a_host_without_the_card() {
        let answer = reply(
            r#"{"now":{"sample":{"containers":[]}},"series":{"interval_seconds":10},
             "sources":{"nvr_heap":false,"gpu_load":false,"gpu_memory":false}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "GPU load");
        assert_eq!(rows[0].figure, MISSING_SOURCE_TEXT);
        assert!(rows[0].missing);
        assert_eq!(rows[0].meter_percent, None);
        assert!(rows[0].spark.is_empty());
        assert_eq!(rows[1].label, "GPU memory");
        assert_eq!(rows[1].figure, MISSING_SOURCE_TEXT);
        assert_eq!(rows[1].note, None);
    }

    #[test]
    fn the_gpu_object_decodes_and_its_absence_reads_as_nothing_known() {
        let known = reply(
            r#"{"now":{"sample":{"gpu":{"load_percent":38,"memory_mib":142,"memory_limit_mib":4096}}},
             "series":{"gpu_load_percent":[30,null,38],"gpu_memory_mib":[140,null,142]},
             "sources":{}}"#,
        );
        let gpu = reply_to_sample(&known)
            .gpu
            .clone()
            .expect("the card figures decode");
        assert_eq!(gpu.load_percent, Some(38.0));
        assert_eq!(gpu.memory_mib, Some(142.0));
        assert_eq!(gpu.memory_limit_mib, Some(4096.0));
        assert_eq!(
            known.series.gpu_load_percent,
            vec![Some(30.0), None, Some(38.0)]
        );
        assert_eq!(
            known.series.gpu_memory_mib,
            vec![Some(140.0), None, Some(142.0)]
        );
        let part =
            reply(r#"{"now":{"sample":{"gpu":{"load_percent":20}}},"series":{},"sources":{}}"#);
        let gpu = reply_to_sample(&part)
            .gpu
            .clone()
            .expect("the part decodes");
        assert_eq!(gpu.load_percent, Some(20.0));
        assert_eq!(gpu.memory_mib, None);
        let unknown = reply(r#"{"now":{"sample":{}},"series":{},"sources":{}}"#);
        assert!(reply_to_sample(&unknown).gpu.is_none());
    }

    #[test]
    fn a_gpu_object_with_only_the_load_key_leaves_the_memory_row_empty() {
        let answer = reply(
            r#"{"now":{"sample":{"gpu":{"load_percent":20}}},
             "series":{"interval_seconds":10},"sources":{"nvr_heap":false}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        assert_eq!(rows[0].label, "GPU load");
        assert_eq!(rows[0].figure, "20 %");
        assert_eq!(rows[0].meter_percent, Some(20.0));
        assert_eq!(rows[1].label, "GPU memory");
        assert_eq!(rows[1].figure, NO_DATA_TEXT);
        assert_eq!(rows[1].meter_percent, None);
        assert!(!rows[1].missing);
    }

    #[test]
    fn empty_after_a_restart_verdicts_collecting_and_draws_no_axis() {
        let answer = reply(r#"{"now":{},"series":{}}"#);
        let load = load_percent(answer.now.sample.as_ref(), &answer.series);
        assert_eq!(
            verdict_of(load, &answer.series.frames_dropped),
            Verdict::Collecting
        );
        assert_eq!(Verdict::Collecting.word(), "Collecting");
        assert_eq!(
            host_rows(answer.now.sample.as_ref(), &answer.series, &answer.sources),
            Vec::new()
        );
    }

    #[test]
    fn a_host_row_sparks_from_its_own_series_without_its_latest_figure() {
        let answer = reply(
            r#"{"now":{"sample":{"containers":[{"name":"nvr","memory_limit_mib":2048}]}},
             "series":{"interval_seconds":10,
                "containers":[{"name":"nvr","cpu_usec":[30,10],"memory_mib":[100,200]}]},
             "sources":{}}"#,
        );
        let rows = host_rows(
            reply_to_sample(&answer).into(),
            &answer.series,
            &answer.sources,
        );
        assert_eq!(rows[0].label, "Container CPU");
        assert_eq!(rows[0].figure, NO_DATA_TEXT);
        assert_eq!(rows[1].label, "Container memory");
        assert_eq!(rows[1].figure, NO_DATA_TEXT);
        assert_eq!(rows[0].spark, vec!["M 99.4 0.0 L 100.0 24.0".to_owned()]);
        assert_eq!(rows[1].spark, vec!["M 99.4 24.0 L 100.0 0.0".to_owned()]);
    }

    #[test]
    fn a_single_sample_point_sits_at_the_right_edge() {
        assert!((point_x(0, 1, CHART_WIDTH) - CHART_WIDTH).abs() < f64::EPSILON);
    }

    #[test]
    fn sixty_samples_occupy_only_the_right_third() {
        let first = point_x(0, 60, CHART_WIDTH);
        assert!((first - CHART_WIDTH * 120.0 / 179.0).abs() < f64::EPSILON);
        assert!(first > CHART_WIDTH / 3.0);
        assert!((point_x(59, 60, CHART_WIDTH) - CHART_WIDTH).abs() < f64::EPSILON);
        let segments = line_segments(&vec![Some(10.0); 60], 20.0);
        assert!(segments[0].starts_with("M 670.4 90.0"));
    }

    #[test]
    fn a_full_window_spans_the_plot_from_edge_to_edge() {
        assert!(point_x(0, WINDOW_SLOTS, CHART_WIDTH).abs() < f64::EPSILON);
        assert!(
            (point_x(WINDOW_SLOTS - 1, WINDOW_SLOTS, CHART_WIDTH) - CHART_WIDTH).abs()
                < f64::EPSILON
        );
    }

    #[test]
    fn the_retry_line_names_the_last_update_or_its_absence() {
        assert_eq!(
            retry_line(Some("10:42:10")),
            "Last updated 10:42:10. Retrying."
        );
        assert_eq!(retry_line(None), "No readings yet. Retrying.");
    }

    #[test]
    fn the_verdict_sentence_names_the_model_and_the_busy_share() {
        assert_eq!(
            verdict_sentence(Some("yolov9t-640"), 38.4),
            "yolov9t-640 is busy 38 % of the time"
        );
    }

    #[test]
    fn the_detector_line_names_each_part_it_has() {
        assert_eq!(
            detector_line(Some("AMD Radeon RX 560 Series"), Some("yolov9t-640")).as_deref(),
            Some("AMD Radeon RX 560 Series · yolov9t-640")
        );
        assert_eq!(
            detector_line(Some("AMD Radeon RX 560 Series"), None).as_deref(),
            Some("AMD Radeon RX 560 Series")
        );
        assert_eq!(
            detector_line(None, Some("yolov9t-640")).as_deref(),
            Some("yolov9t-640")
        );
        assert_eq!(detector_line(None, None), None);
    }

    #[test]
    fn the_load_figure_is_labelled_detector_load() {
        assert_eq!(DETECTOR_LOAD_TITLE, "Detector load");
    }

    #[test]
    fn the_crosshair_names_the_sample_and_its_load() {
        let answer = reply(
            r#"{"now":{"sample":{}},"series":{"interval_seconds":60,
                "worker_load_tenths":[null,null,360,null,null]},"sources":{}}"#,
        );
        let info = hover_info(&answer.series, 2);
        assert_eq!(info.label, "2 minutes ago");
        assert_eq!(info.values, "36 %");
        let clamped = hover_info(&answer.series, 99);
        assert_eq!(clamped.label, "now");
        assert_eq!(clamped.values, NO_DATA_TEXT);
    }

    #[test]
    fn the_history_reads_tenths_as_percent_on_a_fixed_axis() {
        let answer = reply(r#"{"series":{"worker_load_tenths":[384,null,1000]}}"#);
        assert_eq!(
            load_percent_history(&answer.series),
            vec![Some(38.4), None, Some(100.0)]
        );
        assert!((chart_top(&LOAD_AXIS_TICKS) - 100.0).abs() < f64::EPSILON);
        assert_eq!(LOAD_HISTORY_TITLE, "Detector load, last 30 minutes");
    }

    #[test]
    fn the_typical_request_time_is_the_median_of_the_means_present() {
        let odd = [Some(10_000.0), None, Some(12_000.0), Some(50_000.0)];
        assert_eq!(typical_request_us(&odd), Some(12_000.0));
        let even = [
            Some(37_000.0),
            Some(120_000.0),
            None,
            Some(38_000.0),
            Some(5_000.0),
        ];
        assert_eq!(typical_request_us(&even), Some(37_500.0));
        assert_eq!(typical_request_us(&[]), None);
        assert_eq!(typical_request_us(&[None, None]), None);
    }

    #[test]
    fn the_slowest_request_time_is_the_largest_maximum_in_the_series() {
        let maxes = [Some(28_000.0), None, Some(52_000.0), Some(15_000.0)];
        assert_eq!(slowest_request_us(&maxes), Some(52_000.0));
        assert_eq!(slowest_request_us(&[None, None]), None);
    }

    #[test]
    fn the_request_line_reads_typical_and_slowest_in_whole_milliseconds() {
        let means = [
            Some(11_000.0),
            Some(11_500.0),
            None,
            Some(11_800.0),
            Some(12_000.0),
        ];
        let maxes = [Some(28_000.0), None, Some(52_000.0)];
        assert_eq!(
            request_time_line(&means, &maxes).as_deref(),
            Some("Request time: typical 12 ms, slowest 52 ms, last 30 minutes")
        );
    }

    #[test]
    fn a_sub_millisecond_request_figure_reads_under_one_millisecond() {
        let means = [Some(400.0), None, Some(300.0)];
        let maxes = [Some(400.0)];
        assert_eq!(
            request_time_line(&means, &maxes).as_deref(),
            Some("Request time: typical under 1 ms, slowest under 1 ms, last 30 minutes")
        );
    }

    #[test]
    fn a_series_without_requests_has_no_request_line() {
        assert_eq!(request_time_line(&[], &[None, None]), None);
        assert_eq!(NO_REQUESTS_TEXT, "No requests in the last 30 minutes");
    }

    #[test]
    fn the_service_fixture_decodes_into_the_page_types() {
        // The nvr side pins these bytes in crates/corvette-nvr/src/detect/performance.rs.
        let answer = reply(include_str!(
            "../../corvette-nvr/tests/fixtures/performance_reply.json"
        ));
        assert_eq!(answer.now.model.as_deref(), Some("yolov9t-640"));
        assert_eq!(
            answer.now.device.as_deref(),
            Some("AMD Radeon RX 560 Series")
        );
        let sample = reply_to_sample(&answer);
        assert_eq!(sample.worker_load_tenths, Some(380.0));
        assert_eq!(sample.cameras[1].name, "living");
        assert_eq!(sample.cameras[1].state, "off");
        let gpu = sample
            .gpu
            .as_ref()
            .expect("fixture carries the card figures");
        assert_eq!(gpu.load_percent, Some(38.0));
        assert_eq!(gpu.memory_mib, Some(142.0));
        assert_eq!(gpu.memory_limit_mib, Some(4096.0));
        assert_eq!(
            answer.series.request_mean_us,
            vec![Some(220.0), None, Some(240.0), Some(250.0)]
        );
        assert_eq!(
            answer.series.gpu_load_percent,
            vec![Some(30.0), None, Some(35.0), Some(38.0)]
        );
        assert_eq!(
            answer.series.gpu_memory_mib,
            vec![Some(140.0), None, Some(141.0), Some(142.0)]
        );
        assert_eq!(sample.heap_in_use_mib, Some(1820.0));
        assert_eq!(sample.heap_free_mib, Some(160.0));
        assert_eq!(
            answer.series.heap_in_use_mib,
            vec![Some(1800.0), Some(1810.0), Some(1805.0), Some(1820.0)]
        );
        assert_eq!(
            answer.series.heap_free_mib,
            vec![Some(150.0), Some(155.0), Some(140.0), Some(160.0)]
        );
        assert_eq!(answer.sources.get("worker_cpu"), Some(&false));
        assert_eq!(answer.sources.get("nvr_heap"), Some(&true));
        assert_eq!(answer.sources.get("gpu_load"), Some(&true));
        assert_eq!(answer.sources.get("gpu_memory"), Some(&true));
    }
}
