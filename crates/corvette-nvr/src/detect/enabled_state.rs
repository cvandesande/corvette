//! The runtime switch state file beside the recording index, with the camera file as the operator's intent underneath it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const ENABLED_STATE_FILE: &str = "enabled-state.json";

#[derive(Debug)]
pub enum EnabledState {
    Missing,
    States(BTreeMap<String, bool>),
    Unreadable(String),
}

#[must_use]
pub fn state_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join(ENABLED_STATE_FILE)
}

#[must_use]
pub fn read_enabled_state(path: &Path) -> EnabledState {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return EnabledState::Missing,
        Err(error) => return EnabledState::Unreadable(format!("{}: {error}", path.display())),
    };
    match serde_json::from_slice::<BTreeMap<String, bool>>(&bytes) {
        Ok(states) => EnabledState::States(states),
        Err(error) => EnabledState::Unreadable(format!(
            "{}: not a camera switch map ({error})",
            path.display()
        )),
    }
}
