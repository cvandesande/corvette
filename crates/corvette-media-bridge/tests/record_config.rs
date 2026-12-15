use corvette_media_bridge::record_config::{
    self, CAMERA_TOML_PATH_ENV_VAR, RecordConfigError, RecordKeep, RecordMode, WhenDetectionDown,
};
use std::path::PathBuf;

#[test]
fn valid_file_gives_records_defaults_and_one_missing_main_warning() {
    let text = r#"
[[cameras]]
name = "front"
enabled = false

[cameras.record]
enabled = true
piece_seconds = 8
motion_retention_days = 14
detection_retention_days = 40
alert_retention_days = 45

[cameras.source.main]
host = "127.0.0.1"

[[cameras]]
name = "living"

[cameras.source.sub]
host = "127.0.0.1"

[storage]
retention_enforce = true

[storage.block]
path = "/srv/corvette"
"#;
    let config = record_config::parse(text).expect("valid file parses");

    assert_eq!(config.cameras.len(), 2);
    let front = &config.cameras[0];
    assert_eq!(front.name, "front");
    assert!(!front.enabled);
    assert!(front.record_enabled);
    assert_eq!(front.piece_seconds, 8);
    assert_eq!(front.motion_retention_days, 14);
    assert_eq!(front.detection_retention_days, 40);
    assert_eq!(front.alert_retention_days, 45);
    assert!(front.streams.main);
    assert!(!front.streams.sub);
    assert!(!front.records());
    let living = &config.cameras[1];
    assert_eq!(living.name, "living");
    assert!(living.enabled);
    assert!(living.record_enabled);
    assert_eq!(living.piece_seconds, 4);
    assert_eq!(living.motion_retention_days, 7);
    assert_eq!(living.detection_retention_days, 30);
    assert_eq!(living.alert_retention_days, 30);
    assert!(!living.streams.main);
    assert!(living.streams.sub);
    assert!(!living.records());
    assert_eq!(
        config.warnings,
        vec!["camera living has no main stream; recording stays off".to_owned()]
    );
    assert_eq!(
        config.storage.block_path,
        Some(PathBuf::from("/srv/corvette"))
    );
    assert!(config.storage.retention_enforce);
}

#[test]
fn camera_without_record_table_uses_defaults_and_retention_defaults_to_dry_run() {
    let text = r#"
[[cameras]]
name = "front"

[cameras.source.main]
host = "127.0.0.1"

[storage.block]
path = "/srv/corvette"
"#;
    let config = record_config::parse(text).expect("defaults parse");

    let front = &config.cameras[0];
    assert!(front.enabled);
    assert!(front.record_enabled);
    assert_eq!(front.piece_seconds, 4);
    assert_eq!(front.motion_retention_days, 7);
    assert_eq!(front.detection_retention_days, 30);
    assert_eq!(front.alert_retention_days, 30);
    assert!(front.records());
    assert!(config.warnings.is_empty());
    assert_eq!(
        config.storage.block_path,
        Some(PathBuf::from("/srv/corvette"))
    );
    assert!(!config.storage.retention_enforce);
}

#[test]
fn each_bad_setting_is_refused_naming_camera_and_key() {
    let refusals: &[(&str, &str, &str)] = &[
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\npiece_seconds = 0\n",
            "front",
            "record.piece_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\npiece_seconds = 61\n",
            "front",
            "record.piece_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nmotion_retention_days = -1\n",
            "front",
            "record.motion_retention_days",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nmotion_retention_days = 3651\n",
            "front",
            "record.motion_retention_days",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\ndetection_retention_days = -1\n",
            "front",
            "record.detection_retention_days",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nalert_retention_days = 3651\n",
            "front",
            "record.alert_retention_days",
        ),
        ("[[cameras]]\nname = \"\"\n", "file", "cameras[0].name"),
        (
            "[[cameras]]\nname = \"living room\"\n",
            "file",
            "cameras[0].name",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[[cameras]]\nname = \"front\"\n",
            "front",
            "name",
        ),
        (
            "[[cameras]]\nname = \"front\"\nenabled = \"yes\"\n",
            "front",
            "enabled",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n",
            "file",
            "storage.block.path",
        ),
    ];
    for (text, camera, key) in refusals {
        let error = record_config::parse(text)
            .err()
            .unwrap_or_else(|| panic!("expected a refusal, got Ok, for: {text}"))
            .to_string();
        assert!(error.contains(camera), "{error} must name {camera}");
        assert!(error.contains(key), "{error} must name {key}");
    }
}

#[test]
fn each_bad_new_setting_is_refused_naming_camera_and_key() {
    let refusals: &[(&str, &str, &str)] = &[
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nmode = \"motion\"\n",
            "front",
            "record.mode",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nmode = 2\n",
            "front",
            "record.mode",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nkeep = \"motion\"\n",
            "front",
            "record.keep",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nkeep_motion = \"yes\"\n",
            "front",
            "record.keep_motion",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\npre_roll_seconds = 61\n",
            "front",
            "record.pre_roll_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\npre_roll_seconds = -1\n",
            "front",
            "record.pre_roll_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\nwhen_detection_down = \"maybe\"\n",
            "front",
            "record.when_detection_down",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.record]\ngate_enforce = 1\n",
            "front",
            "record.gate_enforce",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[storage.staging]\npath = \"cache\"\n",
            "file",
            "storage.staging.path",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[storage.staging]\npath = \"\"\n",
            "file",
            "storage.staging.path",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[storage.staging]\nmax_mb = 15\n",
            "file",
            "storage.staging.max_mb",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[storage.staging]\nmax_mb = 65537\n",
            "file",
            "storage.staging.max_mb",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[storage.staging]\nmax_mb = \"640\"\n",
            "file",
            "storage.staging.max_mb",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[storage.index]\ndir = \"cache\"\n",
            "file",
            "storage.index.dir",
        ),
        (
            "[[cameras]]\nname = \"front\"\n\n[storage.index]\ndir = \"\"\n",
            "file",
            "storage.index.dir",
        ),
    ];
    for (text, camera, key) in refusals {
        let error = record_config::parse(text)
            .err()
            .unwrap_or_else(|| panic!("expected a refusal, got Ok, for: {text}"))
            .to_string();
        assert!(error.contains(camera), "{error} must name {camera}");
        assert!(error.contains(key), "{error} must name {key}");
    }
}

#[test]
fn the_index_path_follows_the_index_dir_key_and_otherwise_the_media_directory() {
    let media_only = record_config::parse(
        "[[cameras]]\nname = \"front\"\n[storage.block]\npath = \"/media/corvette\"\n",
    )
    .expect("a media directory alone parses");
    assert_eq!(
        media_only.storage.index_db_path(),
        Some(PathBuf::from("/media/corvette/index.sqlite"))
    );
    let with_index_dir = record_config::parse(
        "[[cameras]]\nname = \"front\"\n[storage.block]\npath = \"/media/corvette\"\n[storage.index]\ndir = \"/srv/index\"\n",
    )
    .expect("an absolute index directory parses");
    assert_eq!(
        with_index_dir.storage.index_db_path(),
        Some(PathBuf::from("/srv/index/index.sqlite"))
    );
}

#[test]
fn record_config_is_absent_when_the_env_var_is_unset() {
    if std::env::var_os(CAMERA_TOML_PATH_ENV_VAR).is_none() {
        assert!(
            record_config::load_from_env()
                .expect("an unset env var is not an error")
                .is_none()
        );
    }
}

#[test]
fn load_from_path_reads_a_file_and_names_it_when_missing() {
    let path = std::env::temp_dir().join(format!(
        "corvette-record-config-test-{}",
        std::process::id()
    ));
    let text = "[[cameras]]\nname = \"front\"\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n\n[storage.block]\npath = \"/srv/corvette\"\n";
    std::fs::write(&path, text).expect("write fixture");
    let config = record_config::load_from_path(&path).expect("fixture parses");
    std::fs::remove_file(&path).ok();

    assert!(config.cameras[0].records());

    let missing = std::env::temp_dir().join("corvette-record-config-missing-file");
    let error = record_config::load_from_path(&missing)
        .expect_err("a missing file is an error")
        .to_string();
    assert!(error.contains(&missing.display().to_string()));
}

#[test]
fn a_camera_without_a_review_section_gets_the_default_alert_labels() {
    let text = "[[cameras]]\nname = \"front\"\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n\n[storage.block]\npath = \"/srv/corvette\"\n";
    let config = record_config::parse(text).expect("defaults parse");

    let front = &config.cameras[0];
    assert_eq!(
        front.review.alert_labels,
        vec!["person".to_owned(), "car".to_owned()]
    );
    assert!(
        front.review.detection_labels.is_none(),
        "an absent detection_labels means every label opens events"
    );
}

#[test]
fn review_lists_parse_and_an_absent_detection_list_stays_absent() {
    let text = r#"
[[cameras]]
name = "front"

[cameras.source.main]
host = "127.0.0.1"

[cameras.review]
alert_labels = ["person", "dog"]

[[cameras]]
name = "back"

[cameras.review]
detection_labels = ["cat"]

[storage.block]
path = "/srv/corvette"
"#;
    let config = record_config::parse(text).expect("review sections parse");

    let front = &config.cameras[0];
    assert_eq!(
        front.review.alert_labels,
        vec!["person".to_owned(), "dog".to_owned()]
    );
    assert!(front.review.detection_labels.is_none());
    let back = &config.cameras[1];
    assert_eq!(
        back.review.alert_labels,
        vec!["person".to_owned(), "car".to_owned()],
        "the camera with only detection_labels keeps the alert defaults"
    );
    assert_eq!(back.review.detection_labels, Some(vec!["cat".to_owned()]));
}

#[test]
fn bad_review_lists_are_refused_naming_camera_and_key() {
    let refusals: &[(&str, &str, &str)] = &[
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nalert_labels = \"person\"\n",
            "front",
            "review.alert_labels",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nalert_labels = [\"person\", 3]\n",
            "front",
            "review.alert_labels",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nalert_labels = [\"\", \"person\"]\n",
            "front",
            "review.alert_labels",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\ndetection_labels = [4]\n",
            "front",
            "review.detection_labels",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\ndetection_labels = [\"\"]\n",
            "front",
            "review.detection_labels",
        ),
    ];
    for (text, camera, key) in refusals {
        let error = record_config::parse(text).expect_err("expected a refusal");
        let RecordConfigError::Field {
            camera: named_camera,
            key: named_key,
            ..
        } = error
        else {
            panic!("expected a field refusal for {text}, got {error}");
        };
        assert_eq!(named_camera, *camera);
        assert_eq!(named_key, *key);
    }
}

#[test]
fn every_new_record_and_staging_key_loads_with_its_value() {
    let text = r#"
[[cameras]]
name = "front"

[cameras.source.main]
host = "127.0.0.1"

[cameras.record]
mode = "events"
keep = "alerts"
keep_motion = true
pre_roll_seconds = 10
when_detection_down = "drop"
gate_enforce = true

[storage.block]
path = "/srv/corvette"

[storage.staging]
path = "/mnt/staging"
max_mb = 1024
"#;
    let config = record_config::parse(text).expect("the new keys parse");

    let front = &config.cameras[0];
    assert_eq!(front.gating.mode, RecordMode::Events);
    assert_eq!(front.gating.keep, RecordKeep::Alerts);
    assert!(front.gating.keep_motion);
    assert_eq!(front.gating.pre_roll_seconds, 10);
    assert_eq!(front.gating.when_detection_down, WhenDetectionDown::Drop);
    assert!(front.gating.gate_enforce);
    assert_eq!(
        config.storage.staging_path,
        Some(PathBuf::from("/mnt/staging"))
    );
    assert_eq!(config.storage.staging_max_mb, 1024);
}

#[test]
fn absent_new_record_and_staging_keys_use_their_defaults() {
    let text = r#"
[[cameras]]
name = "front"

[cameras.source.main]
host = "127.0.0.1"

[storage.block]
path = "/srv/corvette"
"#;
    let config = record_config::parse(text).expect("defaults parse");

    let front = &config.cameras[0];
    assert_eq!(front.gating.mode, RecordMode::All);
    assert_eq!(front.gating.keep, RecordKeep::Detections);
    assert!(!front.gating.keep_motion);
    assert_eq!(front.gating.pre_roll_seconds, 5);
    assert_eq!(front.gating.when_detection_down, WhenDetectionDown::Keep);
    assert!(!front.gating.gate_enforce);
    assert_eq!(config.storage.staging_max_mb, 640);
    assert_eq!(config.storage.staging_path, None);
}

#[test]
fn events_without_a_staging_path_is_refused_naming_both_keys() {
    let text = "[[cameras]]\nname = \"front\"\n\n[cameras.record]\nmode = \"events\"\n";
    let error = record_config::parse(text)
        .expect_err("events needs a staging path")
        .to_string();
    assert!(error.contains("front"), "{error} must name the camera");
    assert!(
        error.contains("record.mode"),
        "{error} must name record.mode"
    );
    assert!(
        error.contains("storage.staging.path"),
        "{error} must name storage.staging.path"
    );
}

#[test]
fn absent_scrub_keys_default_to_enabled() {
    let text = "[[cameras]]\nname = \"front\"\n\n[cameras.source.main]\nhost = \"127.0.0.1\"\n\n[storage.block]\npath = \"/srv/corvette\"\n";
    let config = record_config::parse(text).expect("scrub defaults parse");

    let scrub = &config.cameras[0].scrub;
    assert!(scrub.enabled);
}

#[test]
fn a_picture_rate_key_is_refused_naming_activity_pacing() {
    let text = "[[cameras]]\nname = \"front\"\n[cameras.scrub]\npictures_per_second = 5\n";
    let error = record_config::parse(text)
        .expect_err("the retired picture-rate key is refused")
        .to_string();
    assert!(
        error.contains("activity pacing"),
        "{error} must name activity pacing"
    );
    assert!(
        error.contains("scrub.pictures_per_second"),
        "{error} must name the key"
    );
}

#[test]
fn explicit_scrub_keys_load_with_their_values() {
    let text = r#"
[[cameras]]
name = "front"

[cameras.scrub]
enabled = false

[storage.block]
path = "/srv/corvette"
"#;
    let config = record_config::parse(text).expect("explicit scrub keys parse");

    let scrub = &config.cameras[0].scrub;
    assert!(!scrub.enabled);
}

#[test]
fn each_bad_scrub_setting_is_refused_naming_camera_and_key() {
    let refusals: &[(&str, &str, &str)] = &[(
        "[[cameras]]\nname = \"front\"\n[cameras.scrub]\nenabled = \"yes\"\n",
        "front",
        "scrub.enabled",
    )];
    for (text, camera, key) in refusals {
        let error = record_config::parse(text)
            .err()
            .unwrap_or_else(|| panic!("expected a refusal, got Ok, for: {text}"))
            .to_string();
        assert!(error.contains(camera), "{error} must name {camera}");
        assert!(error.contains(key), "{error} must name {key}");
    }
}

#[test]
fn review_cutoff_defaults_are_forty_thirty_and_sixty() {
    let text = "[[cameras]]\nname = \"front\"\n\n[storage.block]\npath = \"/srv/corvette\"\n";
    let config = record_config::parse(text).expect("defaults parse");
    let review = &config.cameras[0].review;
    assert_eq!(review.alert_seconds, 40);
    assert_eq!(review.detection_seconds, 30);
    assert_eq!(review.stationary_seconds, 60);
}

#[test]
fn review_cutoff_keys_parse_per_camera_and_absent_keys_use_their_defaults() {
    let text = r#"
[[cameras]]
name = "front"

[cameras.review]
alert_seconds = 10
detection_seconds = 12
stationary_seconds = 20

[[cameras]]
name = "back"

[cameras.review]
alert_seconds = 3600

[storage.block]
path = "/srv/corvette"
"#;
    let config = record_config::parse(text).expect("review cutoff keys parse");
    let front = &config.cameras[0];
    assert_eq!(front.review.alert_seconds, 10);
    assert_eq!(front.review.detection_seconds, 12);
    assert_eq!(front.review.stationary_seconds, 20);
    let back = &config.cameras[1];
    assert_eq!(back.review.alert_seconds, 3600);
    assert_eq!(
        back.review.detection_seconds, 30,
        "an absent key uses its default, not the other camera's value"
    );
    assert_eq!(back.review.stationary_seconds, 60);
}

#[test]
fn bad_review_cutoff_values_are_refused_naming_camera_and_key() {
    let refusals: &[(&str, &str, &str)] = &[
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nalert_seconds = 0\n",
            "front",
            "review.alert_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\ndetection_seconds = 0\n",
            "front",
            "review.detection_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nalert_seconds = 3601\n",
            "front",
            "review.alert_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nstationary_seconds = 3601\n",
            "front",
            "review.stationary_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nalert_seconds = 10.5\n",
            "front",
            "review.alert_seconds",
        ),
        (
            "[[cameras]]\nname = \"front\"\n[cameras.review]\nstationary_seconds = \"20\"\n",
            "front",
            "review.stationary_seconds",
        ),
    ];
    for (text, camera, key) in refusals {
        let error = record_config::parse(text)
            .err()
            .unwrap_or_else(|| panic!("expected a refusal, got Ok, for: {text}"))
            .to_string();
        assert!(error.contains(camera), "{error} must name {camera}");
        assert!(error.contains(key), "{error} must name {key}");
    }
}

#[test]
fn class_windows_accept_zero_and_the_max_window() {
    let text = "[[cameras]]\nname = \"front\"\n\n[cameras.record]\nmotion_retention_days = 0\ndetection_retention_days = 3650\nalert_retention_days = 3650\n\n[storage.block]\npath = \"/srv/corvette\"\n";
    let config = record_config::parse(text).expect("zero and the maximum parse");

    let front = &config.cameras[0];
    assert_eq!(front.motion_retention_days, 0);
    assert_eq!(front.detection_retention_days, 3650);
    assert_eq!(front.alert_retention_days, 3650);
}

#[test]
fn each_retired_retention_key_is_refused_naming_the_class_keys() {
    let refusals: &[(&str, &str, &str)] = &[
        (
            "[cameras.record]\nretention_days = 14\n",
            "record.retention_days",
            "14",
        ),
        (
            "[cameras.record]\nevent_retention_days = 45\n",
            "record.event_retention_days",
            "45",
        ),
        (
            "[cameras.scrub]\nretention_days = 21\n",
            "scrub.retention_days",
            "21",
        ),
    ];
    let class_keys = [
        "record.motion_retention_days",
        "record.detection_retention_days",
        "record.alert_retention_days",
    ];
    for (section, key, value) in refusals {
        let text = format!(
            "[[cameras]]\nname = \"front\"\n\n{section}\n[storage.block]\npath = \"/srv/corvette\"\n"
        );
        let error = record_config::parse(&text)
            .err()
            .unwrap_or_else(|| panic!("{key} must be refused"))
            .to_string();
        assert!(error.contains(key), "{error} must name {key}");
        for class_key in class_keys {
            assert!(error.contains(class_key), "{error} must name {class_key}");
        }
        assert!(
            !error.contains(&format!("= {value}")),
            "{error} must not echo the value"
        );
    }
}
