//! Writes every Corvette log line in one grammar: `HH:MM:SS LEVEL component sentence`.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::missing_asserts_for_indexing,
    clippy::let_underscore_must_use
)]

use std::fmt::{self, Display};
use std::io::Write as _;
use std::sync::atomic::{AtomicU8, Ordering};
#[cfg(feature = "capture")]
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Component {
    Nvr,
    Cameras,
    Api,
    Detect,
    Worker,
    Mqtt,
    Rtsp,
    Recorder,
    Gate,
    Staging,
    Storage,
    Scrub,
    Index,
    Events,
    Serve,
}

impl Component {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nvr => "nvr",
            Self::Cameras => "cameras",
            Self::Api => "api",
            Self::Detect => "detect",
            Self::Worker => "worker",
            Self::Mqtt => "mqtt",
            Self::Rtsp => "rtsp",
            Self::Recorder => "recorder",
            Self::Gate => "gate",
            Self::Staging => "staging",
            Self::Storage => "storage",
            Self::Scrub => "scrub",
            Self::Index => "index",
            Self::Events => "events",
            Self::Serve => "serve",
        }
    }

    const fn slot(self) -> usize {
        self as usize
    }

    /// Resolves a `[log]` key or `--log-level` value to a component.
    /// # Errors
    pub fn from_key(key: &str) -> Result<Self, String> {
        for component in ALL_COMPONENTS {
            if component.name() == key {
                return Ok(component);
            }
        }
        Err(format!("unknown log component key: {key}"))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    const fn byte(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// Resolves a `[log]` value or `--log-level` value to a level.
    /// # Errors
    pub fn from_key(key: &str) -> Result<Self, String> {
        for level in ALL_LEVELS {
            if level.name() == key {
                return Ok(level);
            }
        }
        Err(format!("unknown log level name: {key}"))
    }

    const fn column(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN ",
            Self::Info => "INFO ",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

const COMPONENT_NAME_COLUMNS: usize = 9;
const COMPONENT_COUNT: usize = Component::Serve as usize + 1;
const PREFIX_BYTES: usize = 8 + 1 + 5 + 1 + COMPONENT_NAME_COLUMNS + 1;
const MAX_SENTENCE_BYTES: usize = 300;
const CUT_LAST_WORD_AT: usize = 280;
const LINE_CAPACITY: usize = PREFIX_BYTES + MAX_SENTENCE_BYTES + 32;
const DIGITS: [u8; 10] = *b"0123456789";
const WINDOW_SECONDS: u64 = 60;
const ALL_COMPONENTS: [Component; COMPONENT_COUNT] = [
    Component::Nvr,
    Component::Cameras,
    Component::Api,
    Component::Detect,
    Component::Worker,
    Component::Mqtt,
    Component::Rtsp,
    Component::Recorder,
    Component::Gate,
    Component::Staging,
    Component::Storage,
    Component::Scrub,
    Component::Index,
    Component::Events,
    Component::Serve,
];
const ALL_LEVELS: [Level; 5] = [
    Level::Error,
    Level::Warn,
    Level::Info,
    Level::Debug,
    Level::Trace,
];

// Relaxed: one byte carries one level, so a racing read is at worst one wrong line.
static EFFECTIVE: [AtomicU8; COMPONENT_COUNT] =
    [const { AtomicU8::new(Level::Info.byte()) }; COMPONENT_COUNT];

pub fn set_level(component: Component, level: Level) {
    if let Some(cell) = EFFECTIVE.get(component.slot()) {
        cell.store(level.byte(), Ordering::Relaxed);
    }
}

pub fn set_all_levels(level: Level) {
    for slot in &EFFECTIVE {
        slot.store(level.byte(), Ordering::Relaxed);
    }
}

pub fn error(component: Component, message: impl Display) {
    emit(Level::Error, component, message);
}

pub fn warn(component: Component, message: impl Display) {
    emit(Level::Warn, component, message);
}

pub fn info(component: Component, message: impl Display) {
    emit(Level::Info, component, message);
}

pub fn debug(component: Component, message: impl Display) {
    emit(Level::Debug, component, message);
}

pub fn trace(component: Component, message: impl Display) {
    emit(Level::Trace, component, message);
}

#[cfg(feature = "capture")]
pub type Triple = (Level, Component, String);

#[cfg(feature = "capture")]
pub fn install_capture() {
    *capture_guard() = Some(Vec::new());
}

#[cfg(feature = "capture")]
#[must_use]
pub fn captured() -> Vec<Triple> {
    capture_guard().clone().unwrap_or_default()
}

#[cfg(feature = "capture")]
static CAPTURE: Mutex<Option<Vec<Triple>>> = Mutex::new(None);

#[cfg(feature = "capture")]
fn capture_guard() -> MutexGuard<'static, Option<Vec<Triple>>> {
    CAPTURE.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Occurrence {
    First,
    Repeat,
}

#[derive(Debug, Default)]
pub struct RateWindow {
    entries: Vec<WindowEntry>,
}

#[derive(Debug)]
struct WindowEntry {
    component: Component,
    camera: Option<String>,
    word: String,
    started_at: u64,
    count: u64,
}

impl RateWindow {
    /// Records one occurrence at `now` (epoch seconds), keyed on component plus camera.
    /// The caller writes its warn line on [`Occurrence::First`]; a finished window closes
    /// here with its count line, silent when nothing repeated.
    pub fn observe(
        &mut self,
        now: u64,
        component: Component,
        camera: Option<&str>,
        word: &str,
    ) -> Occurrence {
        self.close_expired(now);
        for entry in &mut self.entries {
            if entry.component != component || entry.camera.as_deref() != camera {
                continue;
            }
            entry.count += 1;
            entry.word = word.to_string();
            return Occurrence::Repeat;
        }
        self.entries.push(WindowEntry {
            component,
            camera: camera.map(str::to_string),
            word: word.to_string(),
            started_at: now,
            count: 1,
        });
        Occurrence::First
    }

    /// Writes the count line of every window ended at `now` (epoch seconds) and
    /// removes it; a window closes on an occurrence or on this call.
    pub fn close_expired(&mut self, now: u64) {
        self.entries.retain(|entry| {
            if now.saturating_sub(entry.started_at) >= WINDOW_SECONDS {
                close_window(entry);
                false
            } else {
                true
            }
        });
    }
}

fn close_window(entry: &WindowEntry) {
    if entry.count < 2 {
        return;
    }
    let mut subject = String::new();
    if let Some(camera) = &entry.camera {
        subject.push_str(camera);
        subject.push_str(": ");
    }
    subject.push_str(&entry.word);
    warn(
        entry.component,
        format!(
            "{subject} {} lines rejected in {WINDOW_SECONDS} s",
            entry.count
        ),
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UtcTime {
    pub year: u64,
    pub month: u64,
    pub day: u64,
    pub hour: u64,
    pub minute: u64,
    pub second: u64,
}

/// Splits epoch seconds since 1970-01-01T00:00:00Z into UTC calendar and clock fields.
#[must_use]
pub const fn utc_time(epoch_seconds: u64) -> UtcTime {
    let (year, month, day) = civil_from_days(epoch_seconds / 86_400);
    UtcTime {
        year,
        month,
        day,
        hour: epoch_seconds / 3_600 % 24,
        minute: epoch_seconds / 60 % 60,
        second: epoch_seconds % 60,
    }
}

const fn civil_from_days(days: u64) -> (u64, u64, u64) {
    // Howard Hinnant's days-to-civil: years start 1 March, so the leap day is last.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = era * 400 + year_of_era;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[must_use]
pub fn now_epoch_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct Line {
    bytes: [u8; LINE_CAPACITY],
    held: usize,
    written: usize,
}

impl Line {
    const fn new() -> Self {
        Self {
            bytes: [0; LINE_CAPACITY],
            held: 0,
            written: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.held) {
            *slot = byte;
            self.held += 1;
        }
        self.written += 1;
    }

    fn push_str(&mut self, text: &str) {
        for byte in text.bytes() {
            self.push(byte);
        }
    }

    fn push_pair(&mut self, value: u64) {
        self.push_digit(value / 10);
        self.push_digit(value % 10);
    }

    fn push_digit(&mut self, digit: u64) {
        if let Some(byte) = usize::try_from(digit)
            .ok()
            .and_then(|slot| DIGITS.get(slot))
        {
            self.push(*byte);
        }
    }

    fn push_amount(&mut self, value: usize) {
        let mut digits = [0_u8; 20];
        let mut first = digits.len();
        let mut rest = value;
        loop {
            first -= 1;
            if let (Some(slot), Some(byte)) = (digits.get_mut(first), DIGITS.get(rest % 10)) {
                *slot = *byte;
            }
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        for digit in digits.get(first..).unwrap_or(&[]) {
            self.push(*digit);
        }
    }

    fn finish_sentence(&mut self, start: usize) {
        let sentence = self.written - start;
        if sentence <= MAX_SENTENCE_BYTES {
            return;
        }
        let probe = start + CUT_LAST_WORD_AT;
        let mut cut = probe;
        while cut > start && self.bytes.get(cut) != Some(&b' ') {
            cut -= 1;
        }
        let kept = if self.bytes.get(cut) == Some(&b' ') {
            cut - start
        } else {
            // One word spans byte 280: keep it whole, only when it ends at or before byte 280.
            let mut edge = probe;
            while edge > start && self.bytes.get(edge).is_some_and(|byte| byte & 0xC0 == 0x80) {
                edge -= 1;
            }
            let char_bytes = utf8_char_bytes(self.bytes.get(edge).copied().unwrap_or(0));
            if edge + char_bytes <= probe + 1 {
                edge - start + char_bytes
            } else {
                edge - start
            }
        };
        self.held = start + kept;
        self.written = start + kept;
        self.push_str(" \u{2026} (cut ");
        self.push_amount(sentence - kept);
        self.push_str(" bytes)");
    }

    fn filled(&self) -> &[u8] {
        self.bytes.get(..self.held).unwrap_or(&[])
    }

    #[cfg(feature = "capture")]
    fn sentence(&self, start: usize) -> String {
        String::from_utf8_lossy(self.bytes.get(start..self.held).unwrap_or(&[])).into_owned()
    }
}

const fn utf8_char_bytes(lead: u8) -> usize {
    match lead {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

impl fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            self.push(if byte == b'\n' { b' ' } else { byte });
        }
        Ok(())
    }
}

fn emit(level: Level, component: Component, message: impl Display) {
    if EFFECTIVE
        .get(component.slot())
        .is_none_or(|cell| level.byte() > cell.load(Ordering::Relaxed))
    {
        return;
    }
    let when = utc_time(now_epoch_seconds());
    let mut line = Line::new();
    line.push_pair(when.hour);
    line.push(b':');
    line.push_pair(when.minute);
    line.push(b':');
    line.push_pair(when.second);
    line.push(b' ');
    line.push_str(level.column());
    line.push(b' ');
    let name = component.name();
    line.push_str(name);
    for _ in name.len()..COMPONENT_NAME_COLUMNS {
        line.push(b' ');
    }
    line.push(b' ');
    let outcome = fmt::Write::write_fmt(&mut line, format_args!("{message}"));
    debug_assert!(outcome.is_ok(), "the buffer accepts every byte it is given");
    line.finish_sentence(PREFIX_BYTES);
    #[cfg(feature = "capture")]
    {
        let mut stored = capture_guard();
        if let Some(triples) = stored.as_mut() {
            triples.push((level, component, line.sentence(PREFIX_BYTES)));
            return;
        }
    }
    line.push(b'\n');
    if std::io::stderr().write_all(line.filled()).is_err() {
        // One whole write keeps threads from interleaving; a failed write has nowhere to go.
    }
}

#[cfg(test)]
mod tests {
    use super::{Component, Level};

    #[test]
    fn component_names_are_the_fifteen_fixed_words() {
        assert_eq!(Component::Nvr.name(), "nvr");
        assert_eq!(Component::Cameras.name(), "cameras");
        assert_eq!(Component::Api.name(), "api");
        assert_eq!(Component::Detect.name(), "detect");
        assert_eq!(Component::Worker.name(), "worker");
        assert_eq!(Component::Mqtt.name(), "mqtt");
        assert_eq!(Component::Rtsp.name(), "rtsp");
        assert_eq!(Component::Recorder.name(), "recorder");
        assert_eq!(Component::Gate.name(), "gate");
        assert_eq!(Component::Staging.name(), "staging");
        assert_eq!(Component::Storage.name(), "storage");
        assert_eq!(Component::Scrub.name(), "scrub");
        assert_eq!(Component::Index.name(), "index");
        assert_eq!(Component::Events.name(), "events");
        assert_eq!(Component::Serve.name(), "serve");
        assert_eq!(Component::Serve.slot(), 14);
    }

    #[test]
    fn level_columns_are_five_fixed_words() {
        assert_eq!(Level::Error.column(), "ERROR");
        assert_eq!(Level::Warn.column(), "WARN ");
        assert_eq!(Level::Info.column(), "INFO ");
        assert_eq!(Level::Debug.column(), "DEBUG");
        assert_eq!(Level::Trace.column(), "TRACE");
        assert!(Level::Error.byte() < Level::Warn.byte());
        assert!(Level::Warn.byte() < Level::Info.byte());
        assert!(Level::Info.byte() < Level::Debug.byte());
        assert!(Level::Debug.byte() < Level::Trace.byte());
    }
}
