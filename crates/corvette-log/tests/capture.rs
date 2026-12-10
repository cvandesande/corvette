#![cfg(feature = "capture")]

use corvette_log::{Component, Level, captured, info, install_capture, warn};
use std::sync::{Mutex, MutexGuard};

static EXCLUSIVE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    EXCLUSIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn capture_catches_production_line() {
    let _alone = alone();
    install_capture();
    info(Component::Nvr, "capture probe line");
    assert_eq!(
        captured(),
        vec![(
            Level::Info,
            Component::Nvr,
            "capture probe line".to_string()
        )]
    );
}

#[test]
fn capture_secret_scan_names_every_stored_secret() {
    let _alone = alone();
    install_capture();
    warn(Component::Api, "login password hunter2 refused");
    warn(Component::Api, "refresh token abc expired");
    warn(Component::Api, "client secret unreadable");
    warn(Component::Api, "stream url https://cam.local/live");
    warn(Component::Api, "route fault answered 503");
    let mut hits: Vec<(usize, &str)> = Vec::new();
    for (index, triple) in captured().iter().enumerate() {
        for word in secret_hits(&triple.2) {
            hits.push((index, word));
        }
    }
    assert_eq!(
        hits,
        vec![(0, "password"), (1, "token"), (2, "secret"), (3, "://"),]
    );
}

#[test]
fn capture_holds_a_cut_sentence_of_whole_characters() {
    let _alone = alone();
    install_capture();
    let acute = "é";
    info(Component::Gate, "ww".to_string() + &acute.repeat(200));
    info(Component::Gate, "w".to_string() + &acute.repeat(200));
    let triples = captured();
    assert_eq!(triples.len(), 2);
    assert_eq!(
        triples[0].2,
        "ww".to_string() + &acute.repeat(139) + " … (cut 122 bytes)"
    );
    assert_eq!(
        triples[1].2,
        "w".to_string() + &acute.repeat(140) + " … (cut 120 bytes)"
    );
    assert!(
        captured()
            .iter()
            .all(|t| !t.2.contains(char::REPLACEMENT_CHARACTER)),
        "the cut sentence reaches capture undamaged"
    );
}

fn secret_hits(sentence: &str) -> Vec<&'static str> {
    let mut found = Vec::new();
    for word in ["password", "token", "secret", "://"] {
        if sentence.contains(word) {
            found.push(word);
        }
    }
    found
}
