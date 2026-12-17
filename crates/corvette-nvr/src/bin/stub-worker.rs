//! A worker socket stub for the NVR process tests: binds the socket it is given and exits by itself at a hard ceiling.

use std::os::unix::net::UnixListener;
use std::time::Duration;

const CEILING: Duration = Duration::from_secs(20);

fn main() {
    let path = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| std::ffi::OsString::from("worker.sock"));
    // Best-effort unlink of a stale stub socket: dropped on purpose.
    std::fs::remove_file(&path).ok();
    let Ok(listener) = UnixListener::bind(&path) else {
        std::process::exit(1);
    };
    std::thread::spawn(|| {
        std::thread::sleep(CEILING);
        std::process::exit(0);
    });
    for _ in listener.incoming() {
        // connections are accepted and dropped: the stub answers nothing, the link's own back-off reacts
    }
}
