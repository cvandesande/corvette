#![cfg(feature = "capture")]

use corvette_log::{Component, Occurrence, RateWindow, captured, install_capture, warn};
use std::sync::{Mutex, MutexGuard};

static EXCLUSIVE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    EXCLUSIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn burst_warns_once_then_closes_with_one_count_line() {
    let _alone = alone();
    install_capture();
    let mut window = RateWindow::default();
    for _ in 0..412 {
        if window.observe(0, Component::Rtsp, Some("front"), "depacketize") == Occurrence::First {
            warn(Component::Rtsp, "front: depacketize line rejected");
        }
    }
    assert_eq!(
        captured(),
        vec![(
            corvette_log::Level::Warn,
            Component::Rtsp,
            "front: depacketize line rejected".to_string()
        )]
    );
    assert_eq!(
        window.observe(60, Component::Rtsp, Some("front"), "depacketize"),
        Occurrence::First
    );
    let triples = captured();
    assert_eq!(triples.len(), 2);
    assert_eq!(
        triples[1].2,
        "front: depacketize 412 lines rejected in 60 s"
    );
}

#[test]
fn camera_less_window_closes_without_a_camera_prefix() {
    let _alone = alone();
    install_capture();
    let mut window = RateWindow::default();
    for _ in 0..412 {
        if window.observe(0, Component::Serve, None, "packetize") == Occurrence::First {
            warn(Component::Serve, "packetize line rejected");
        }
    }
    window.observe(61, Component::Serve, None, "packetize");
    let triples = captured();
    assert_eq!(triples.len(), 2);
    assert_eq!(triples[0].2, "packetize line rejected");
    assert_eq!(triples[1].2, "packetize 412 lines rejected in 60 s");
}

#[test]
fn quiet_window_closes_in_silence() {
    let _alone = alone();
    install_capture();
    let mut window = RateWindow::default();
    assert_eq!(
        window.observe(0, Component::Rtsp, Some("back"), "depacketize"),
        Occurrence::First
    );
    warn(Component::Rtsp, "back: depacketize line rejected");
    assert_eq!(
        window.observe(60, Component::Rtsp, Some("back"), "depacketize"),
        Occurrence::First
    );
    assert_eq!(
        captured(),
        vec![(
            corvette_log::Level::Warn,
            Component::Rtsp,
            "back: depacketize line rejected".to_string()
        )]
    );
}

#[test]
fn a_window_left_quiet_closes_when_another_key_next_occurs() {
    let _alone = alone();
    install_capture();
    let mut window = RateWindow::default();
    for _ in 0..5 {
        if window.observe(0, Component::Rtsp, Some("front"), "depacketize") == Occurrence::First {
            warn(Component::Rtsp, "front: depacketize line rejected");
        }
    }
    assert_eq!(
        window.observe(61, Component::Rtsp, Some("back"), "depacketize"),
        Occurrence::First
    );
    let triples = captured();
    assert_eq!(triples.len(), 2);
    assert_eq!(triples[1].2, "front: depacketize 5 lines rejected in 60 s");
}

#[test]
fn close_expired_flushes_a_window_without_a_new_occurrence() {
    let _alone = alone();
    install_capture();
    let mut window = RateWindow::default();
    for _ in 0..5 {
        if window.observe(0, Component::Rtsp, Some("front"), "depacketize") == Occurrence::First {
            warn(Component::Rtsp, "front: depacketize line rejected");
        }
    }
    window.close_expired(60);
    let triples = captured();
    assert_eq!(triples.len(), 2);
    assert_eq!(triples[1].2, "front: depacketize 5 lines rejected in 60 s");
    window.close_expired(61);
    assert_eq!(
        captured().len(),
        2,
        "a closed window is gone, not re-counted"
    );
}

#[test]
fn a_quiet_window_closes_in_silence_and_is_removed() {
    let _alone = alone();
    install_capture();
    let mut window = RateWindow::default();
    assert_eq!(
        window.observe(0, Component::Serve, None, "packetize"),
        Occurrence::First
    );
    warn(Component::Serve, "packetize line rejected");
    window.close_expired(60);
    window.close_expired(120);
    assert_eq!(captured().len(), 1, "no repeats means no closing line");
}

#[test]
fn each_camera_closes_with_its_own_count() {
    let _alone = alone();
    install_capture();
    let mut window = RateWindow::default();
    for _ in 0..3 {
        if window.observe(0, Component::Rtsp, Some("front"), "depacketize") == Occurrence::First {
            warn(Component::Rtsp, "front: depacketize line rejected");
        }
    }
    for _ in 0..2 {
        if window.observe(0, Component::Rtsp, Some("back"), "depacketize") == Occurrence::First {
            warn(Component::Rtsp, "back: depacketize line rejected");
        }
    }
    window.observe(60, Component::Rtsp, Some("front"), "depacketize");
    window.observe(60, Component::Rtsp, Some("back"), "depacketize");
    let triples = captured();
    assert_eq!(triples.len(), 4);
    assert_eq!(triples[2].2, "front: depacketize 3 lines rejected in 60 s");
    assert_eq!(triples[3].2, "back: depacketize 2 lines rejected in 60 s");
}
