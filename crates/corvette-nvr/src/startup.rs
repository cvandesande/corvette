//! Process startup lines: the first line that names the process, each step's begin and end, and the ready line.

use std::time::{Duration, Instant};

pub const API_BIND_DOING: &str =
    "opening the events database and binding the API socket nginx forwards to";
pub const BRIDGE_DOING: &str = "starting the camera feeds and binding the media serving sockets";
pub const DETECTION_DOING: &str =
    "starting the detection worker and loading the detection model; the model load takes seconds";
pub const MQTT_DOING: &str = "starting the mqtt service that serves Home Assistant";
pub const READY_SERVING: &str = "now serving the API socket, camera streams and detection";

static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) static TEST_LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn captured_logs() -> Vec<String> {
    TEST_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn log_line(unit: &str, event: &str, detail: impl std::fmt::Display) {
    let line = format!("corvette-nvr unit=\"{unit}\" event={event} detail=\"{detail}\"");
    eprintln!("{line}");
    #[cfg(test)]
    TEST_LOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(line);
}

pub fn announce_start() {
    PROCESS_START.get_or_init(Instant::now);
    log_line(
        "startup",
        "starting",
        format_args!(
            "name=corvette-nvr version={} commit={}",
            env!("CARGO_PKG_VERSION"),
            env!("CORVETTE_BUILD_COMMIT")
        ),
    );
}

/// The startup line naming which cameras start on and which start off, each side in camera file order.
pub fn announce_cameras(on: &[String], off: &[String]) {
    log_line("startup", "cameras", cameras_detail(on, off));
}

/// The camera line's detail: `on=` and `off=` name lists; a side with no cameras reads `none`.
fn cameras_detail(on: &[String], off: &[String]) -> String {
    let names = |list: &[String]| {
        if list.is_empty() {
            "none".to_owned()
        } else {
            list.join(",")
        }
    };
    format!("on={} off={}", names(on), names(off))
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

/// One startup step's begin and end lines around a step body.
#[derive(Debug)]
pub struct Step {
    unit: &'static str,
    phase: &'static str,
    started: Instant,
}

impl Step {
    #[must_use]
    pub fn begin(unit: &'static str, step: &'static str, doing: &'static str) -> Self {
        log_line(unit, &format!("{step}-begin"), doing);
        Self {
            unit,
            phase: step,
            started: Instant::now(),
        }
    }

    pub fn end(&self, counts: impl std::fmt::Display) {
        let counts = counts.to_string();
        let detail = if counts.is_empty() {
            format!("elapsed_ms={}", self.started.elapsed().as_millis())
        } else {
            format!("elapsed_ms={} {counts}", self.started.elapsed().as_millis())
        };
        log_line(self.unit, &format!("{}-end", self.phase), detail);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_camera_line_with_every_camera_on_lists_only_the_on_names() {
        assert_eq!(
            cameras_detail(&names(&["front", "back"]), &[]),
            "on=front,back off=none"
        );
    }

    #[test]
    fn the_camera_line_with_some_cameras_off_lists_both_sides() {
        assert_eq!(
            cameras_detail(&names(&["front", "back"]), &names(&["living"])),
            "on=front,back off=living"
        );
    }

    #[test]
    fn the_camera_line_with_every_camera_off_lists_only_the_off_names() {
        assert_eq!(
            cameras_detail(&[], &names(&["front", "back"])),
            "on=none off=front,back"
        );
    }

    #[test]
    fn the_camera_line_with_no_cameras_reads_both_sides_none() {
        assert_eq!(cameras_detail(&[], &[]), "on=none off=none");
    }

    #[test]
    fn the_starting_line_names_the_process_version_and_build() {
        announce_start();
        let line = captured_logs()
            .into_iter()
            .find(|line| line.contains("event=starting"))
            .expect("the starting line was logged");
        assert!(line.contains("name=corvette-nvr"), "{line}");
        assert!(
            line.contains(&format!("version={}", env!("CARGO_PKG_VERSION"))),
            "{line}"
        );
        assert!(line.contains("commit="), "{line}");
    }
}
