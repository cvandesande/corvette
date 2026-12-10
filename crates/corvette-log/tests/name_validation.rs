use corvette_log::{Component, Level};

#[test]
fn component_from_key_accepts_every_component_name() {
    let table = [
        ("nvr", Component::Nvr),
        ("cameras", Component::Cameras),
        ("api", Component::Api),
        ("detect", Component::Detect),
        ("worker", Component::Worker),
        ("mqtt", Component::Mqtt),
        ("rtsp", Component::Rtsp),
        ("recorder", Component::Recorder),
        ("gate", Component::Gate),
        ("staging", Component::Staging),
        ("storage", Component::Storage),
        ("scrub", Component::Scrub),
        ("index", Component::Index),
        ("events", Component::Events),
        ("serve", Component::Serve),
    ];
    for (key, want) in table {
        assert_eq!(Component::from_key(key), Ok(want));
    }
}

#[test]
fn level_from_key_accepts_every_level_name() {
    let table = [
        ("error", Level::Error),
        ("warn", Level::Warn),
        ("info", Level::Info),
        ("debug", Level::Debug),
        ("trace", Level::Trace),
    ];
    for (key, want) in table {
        assert_eq!(Level::from_key(key), Ok(want));
    }
}

#[test]
fn component_refusal_names_the_key() {
    for key in ["living", "NVR", "nvr ", "camera", "", "unknown key"] {
        assert_eq!(
            Component::from_key(key),
            Err(format!("unknown log component key: {key}"))
        );
    }
}

#[test]
fn level_refusal_names_the_key() {
    for key in ["verbose", "Info", "warning", "", "level"] {
        assert_eq!(
            Level::from_key(key),
            Err(format!("unknown log level name: {key}"))
        );
    }
}
