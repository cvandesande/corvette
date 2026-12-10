use corvette_log::{Component, Level};
use std::fmt;
use std::process::{Command, Stdio, exit};
use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED_RAN: AtomicBool = AtomicBool::new(false);
static DISABLED_RAN: AtomicBool = AtomicBool::new(false);

struct Probe(&'static AtomicBool);

impl fmt::Display for Probe {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.store(true, Ordering::Relaxed);
        formatter.write_str("formatted")
    }
}

#[test]
fn a_disabled_call_never_formats_its_message() {
    if std::env::var_os("CORVETTE_LOG_CHILD").is_some() {
        corvette_log::set_level(Component::Nvr, Level::Error);
        corvette_log::error(Component::Nvr, Probe(&ENABLED_RAN));
        corvette_log::warn(Component::Nvr, Probe(&DISABLED_RAN));
        corvette_log::info(Component::Nvr, Probe(&DISABLED_RAN));
        corvette_log::debug(Component::Nvr, Probe(&DISABLED_RAN));
        corvette_log::trace(Component::Nvr, Probe(&DISABLED_RAN));
        let ok = ENABLED_RAN.load(Ordering::Relaxed) && !DISABLED_RAN.load(Ordering::Relaxed);
        exit(if ok { 0 } else { 3 });
    }
    let output = Command::new(std::env::current_exe().expect("test binary path"))
        .arg("--exact")
        .arg("a_disabled_call_never_formats_its_message")
        .env("CORVETTE_LOG_CHILD", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn the test child");
    assert!(
        output.status.success(),
        "a disabled call formatted its message: {}",
        output.status
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(" ERROR nvr       formatted\n"),
        "the enabled line must still be written: {:?}",
        output.stderr
    );
}
