//! Process startup lines: the first line that names the process, each step's single end line, and the ready line.

use corvette_log::{Component, Level};
use std::time::{Duration, Instant};

pub const API_BIND_DOING: &str =
    "opening the events database and binding the API socket nginx forwards to";
pub const BRIDGE_DOING: &str = "starting the camera feeds and binding the media serving sockets";
pub const DETECTION_DOING: &str =
    "starting the detection worker and loading the detection model; the model load takes seconds";
pub const MQTT_DOING: &str = "starting the mqtt service that serves Home Assistant";
pub const READY_SERVING: &str = "now serving the API socket, camera streams and detection";

const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn classify(unit: &str, event: &str, detail: &str) -> (Level, Component, String) {
    if event == "starting" {
        return (Level::Info, Component::Nvr, format!("starting {detail}"));
    }
    if event == "cameras" {
        return (Level::Info, Component::Cameras, detail.to_owned());
    }
    if event == "startup-ready" || event.ends_with("-end") {
        return (Level::Info, Component::Nvr, format!("{event} {detail}"));
    }
    // An untabled word warns, so a new event string carries its unit, event and detail.
    (
        Level::Warn,
        Component::Nvr,
        format!("{unit}: {event} {detail}"),
    )
}

fn entry_point(level: Level) -> fn(Component, String) {
    match level {
        Level::Error => corvette_log::error,
        Level::Warn => corvette_log::warn,
        Level::Info => corvette_log::info,
        Level::Debug => corvette_log::debug,
        Level::Trace => corvette_log::trace,
    }
}

/// One startup line through the crate; every word this file writes has its family row.
fn log_line(unit: &str, event: &str, detail: impl std::fmt::Display) {
    let (level, component, sentence) = classify(unit, event, &detail.to_string());
    entry_point(level)(component, sentence);
}

pub fn announce_start() {
    PROCESS_START.get_or_init(Instant::now);
    let when = corvette_log::utc_time(corvette_log::now_epoch_seconds());
    log_line(
        "startup",
        "starting",
        format_args!(
            "{:04}-{:02}-{:02}: corvette-nvr {} commit {}",
            when.year,
            when.month,
            when.day,
            env!("CARGO_PKG_VERSION"),
            env!("CORVETTE_BUILD_COMMIT")
        ),
    );
}

/// The startup line naming which cameras start on and which start off, each side in camera file order.
pub fn announce_cameras(on: &[String], off: &[String]) {
    log_line("startup", "cameras", cameras_detail(on, off));
}

fn cameras_detail(on: &[String], off: &[String]) -> String {
    let names = |list: &[String]| {
        if list.is_empty() {
            "none".to_owned()
        } else {
            list.join(", ")
        }
    };
    format!("on: {}   off: {}", names(on), names(off))
}

pub fn announce_ready(serving: impl std::fmt::Display) {
    log_line(
        "startup",
        "startup-ready",
        format_args!(
            "elapsed_ms={} serving={serving}",
            elapsed_since_start().as_millis()
        ),
    );
}

pub fn elapsed_since_start() -> Duration {
    PROCESS_START.get_or_init(Instant::now).elapsed()
}

/// Applies the levels the config file resolved; the start line went out earlier at the default level.
pub fn apply_levels(config: &crate::detect::LogConfig) {
    for (component, level) in &config.levels {
        corvette_log::set_level(*component, *level);
    }
}

/// One startup step around a step body; its single end line carries the counts and the elapsed time.
///
/// While the step runs past five seconds a progress line follows every five seconds.
#[derive(Debug)]
pub struct Step {
    unit: &'static str,
    phase: &'static str,
    started: Instant,
    pacer: Option<tokio::task::JoinHandle<()>>,
}

impl Step {
    #[must_use]
    pub fn begin(unit: &'static str, step: &'static str, _doing: &'static str) -> Self {
        let started = Instant::now();
        let pacer = tokio::runtime::Handle::try_current()
            .ok()
            .map(|handle| handle.spawn(pace_progress(step, started)));
        Self {
            unit,
            phase: step,
            started,
            pacer,
        }
    }

    pub fn end(&self, counts: impl std::fmt::Display) {
        self.stop();
        let counts = counts.to_string();
        let detail = if counts.is_empty() {
            format!("elapsed_ms={}", self.started.elapsed().as_millis())
        } else {
            format!("elapsed_ms={} {counts}", self.started.elapsed().as_millis())
        };
        log_line(self.unit, &format!("{}-end", self.phase), detail);
    }

    #[must_use]
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub(crate) fn stop(&self) {
        if let Some(pacer) = &self.pacer {
            pacer.abort();
        }
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn pace_progress(step: &'static str, started: Instant) {
    loop {
        tokio::time::sleep(PROGRESS_INTERVAL).await;
        emit_progress(step, started.elapsed());
    }
}

fn emit_progress(step: &str, elapsed: Duration) {
    corvette_log::info(
        Component::Nvr,
        format_args!("{step} in progress: {} s", elapsed.as_secs()),
    );
}

// Async capture tests hold this across an await, so the lock is the async-aware mutex; sync tests reach it with `blocking_lock` outside any runtime.
#[cfg(test)]
static CAPTURE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Runs `work` with the crate capture installed and returns its outcome with the triples captured meanwhile.
#[cfg(test)]
pub(crate) fn captured_during<T>(work: impl FnOnce() -> T) -> (T, Vec<corvette_log::Triple>) {
    let guard = CAPTURE_LOCK.blocking_lock();
    corvette_log::install_capture();
    let outcome = work();
    let triples = corvette_log::captured();
    drop(guard);
    (outcome, triples)
}

/// Runs the future `work` with the crate capture installed and returns its outcome with the triples captured meanwhile.
#[cfg(test)]
pub(crate) async fn captured_while<T>(
    work: impl std::future::Future<Output = T>,
) -> (T, Vec<corvette_log::Triple>) {
    let guard = CAPTURE_LOCK.lock().await;
    corvette_log::install_capture();
    let outcome = work.await;
    let triples = corvette_log::captured();
    drop(guard);
    (outcome, triples)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    fn sentences(
        captured: &[corvette_log::Triple],
        component: Component,
        prefix: &str,
    ) -> Vec<String> {
        captured
            .iter()
            .filter(|(_, seen, sentence)| *seen == component && sentence.starts_with(prefix))
            .map(|(_, _, sentence)| sentence.clone())
            .collect()
    }

    #[test]
    fn the_camera_line_with_every_camera_on_lists_only_the_on_names() {
        assert_eq!(
            cameras_detail(&names(&["front", "back"]), &[]),
            "on: front, back   off: none"
        );
    }

    #[test]
    fn the_camera_line_with_some_cameras_off_lists_both_sides() {
        assert_eq!(
            cameras_detail(&names(&["front", "back"]), &names(&["living"])),
            "on: front, back   off: living"
        );
    }

    #[test]
    fn the_camera_line_with_every_camera_off_lists_only_the_off_names() {
        assert_eq!(
            cameras_detail(&[], &names(&["front", "back"])),
            "on: none   off: front, back"
        );
    }

    #[test]
    fn the_camera_line_with_no_cameras_reads_both_sides_none() {
        assert_eq!(cameras_detail(&[], &[]), "on: none   off: none");
    }

    #[test]
    fn the_camera_announce_is_one_info_line_under_the_cameras_component() {
        let on = names(&["front", "back"]);
        let off = names(&["living"]);
        let ((), captured) = captured_during(|| announce_cameras(&on, &off));
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let lines = sentences(&captured, Component::Cameras, "on: ");
        assert_eq!(lines, ["on: front, back   off: living"]);
        assert!(
            captured
                .iter()
                .any(|(level, component, sentence)| *level == Level::Info
                    && *component == Component::Cameras
                    && sentence == "on: front, back   off: living")
        );
    }

    #[test]
    fn the_starting_line_names_the_process_version_and_build() {
        let ((), captured) = captured_during(announce_start);
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let lines = sentences(&captured, Component::Nvr, "starting ");
        assert_eq!(lines.len(), 1, "one starting line");
        let sentence = &lines[0];
        assert!(sentence.contains("corvette-nvr"), "{sentence}");
        assert!(sentence.contains(env!("CARGO_PKG_VERSION")), "{sentence}");
        assert!(
            sentence.contains(&format!("commit {}", env!("CORVETTE_BUILD_COMMIT"))),
            "{sentence}"
        );
        let date = sentence["starting ".len()..]
            .split(':')
            .next()
            .expect("the date opens the starting sentence");
        let date: Vec<char> = date.chars().collect();
        assert_eq!(date.len(), 10, "{sentence}");
        assert_eq!(date[4], '-', "{sentence}");
        assert_eq!(date[7], '-', "{sentence}");
    }

    #[test]
    fn the_ready_line_carries_elapsed_time_and_serving() {
        let ((), captured) = captured_during(|| announce_ready("api socket"));
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let lines = sentences(&captured, Component::Nvr, "startup-ready ");
        assert_eq!(lines.len(), 1, "one ready line");
        assert!(lines[0].contains("elapsed_ms="), "{}", lines[0]);
        assert!(lines[0].contains("serving=api socket"), "{}", lines[0]);
    }

    #[tokio::test]
    async fn one_step_emits_only_its_end_line_with_the_elapsed_time() {
        let ((), captured) = captured_while(async {
            let step = Step::begin("probe", "probe-step", "doing something slow");
            step.end("ready=true");
        })
        .await;
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let lines = sentences(&captured, Component::Nvr, "probe-step-end ");
        assert_eq!(lines.len(), 1, "one end line for the step");
        assert!(lines[0].contains("elapsed_ms="), "{}", lines[0]);
        assert!(lines[0].contains("ready=true"), "{}", lines[0]);
        assert!(
            !captured.iter().any(|(_, _, s)| s.contains("-begin")),
            "a step logs no begin line"
        );
    }

    #[test]
    fn the_progress_line_names_the_step_and_the_seconds_run() {
        let ((), captured) =
            captured_during(|| emit_progress("probe-step", Duration::from_secs(8)));
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        let lines = sentences(&captured, Component::Nvr, "probe-step in progress");
        assert_eq!(lines, ["probe-step in progress: 8 s"]);
    }

    #[test]
    fn a_word_no_family_tabled_warns_with_unit_event_and_detail() {
        let ((), captured) =
            captured_during(|| log_line("startup", "no-family-word", "not in any table"));
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertion below would be vacuous"
        );
        assert!(
            captured.contains(&(
                Level::Warn,
                Component::Nvr,
                "startup: no-family-word not in any table".to_string(),
            )),
            "a future event string warns rather than slipping out as info: {captured:?}"
        );
    }
}
