use corvette_media_bridge::record_config::{self, RecordKeep, RecordMode, WhenDetectionDown};
use corvette_nvr::detect::{Config, SCHEMA_JSON};

const TWO_CAMERAS: &str = r#"# Detection settings for the house, edited by hand.
worker_socket = "/run/detect.sock"
labels = "labels.txt"
deadline_ms = 10000

# the back yard camera
[[cameras]]
name = "back"
width = 704
height = 576
# detect rate
fps = 5 # five frames a second
enabled = false
confirm_threshold = 0.7

[cameras.area]
name = "Back-Detection-Area"
polygon = [[0.04, 0.43], [0.53, 0.25], [0.85, 0.38]]
pad_pixels = 16

# the front door camera
[[cameras]]
name = "front"
width = 640
height = 480
fps = 2
enabled = false
"#;

const NEW_TABLES: &str = "
[cameras.record]
mode = \"events\"
keep = \"alerts\"
keep_motion = true
pre_roll_seconds = 10
when_detection_down = \"drop\"
gate_enforce = true

[storage.staging]
path = \"/mnt/staging\"
max_mb = 1024
";

const SERVED_BEFORE: &str = "{\"cameras\":[{\"area\":{\"name\":\"Back-Detection-Area\",\"pad_pixels\":16,\"polygon\":[[0.04,0.43],[0.53,0.25],[0.85,0.38]]},\"confirm_threshold\":0.7,\"enabled\":false,\"fps\":5,\"height\":576,\"name\":\"back\",\"objects\":{\"track\":[\"person\"]},\"width\":704},{\"confirm_threshold\":0.7,\"enabled\":false,\"fps\":2,\"height\":480,\"name\":\"front\",\"objects\":{\"track\":[\"person\"]},\"width\":640}],\"deadline_ms\":10000,\"labels\":\"labels.txt\",\"worker_socket\":\"/run/detect.sock\"}";

fn served_bytes(text: &str) -> Vec<u8> {
    let config = Config::from_toml(text).expect("the detection parser accepts the file");
    serde_json::to_vec(&config.to_value()).expect("the served value serializes")
}

#[test]
fn one_toml_with_every_new_key_loads_in_both_parsers() {
    let text = format!("{TWO_CAMERAS}{NEW_TABLES}");
    let record = record_config::parse(&text).expect("the record parser accepts the new keys");
    let front = &record.cameras[1];
    assert_eq!(front.gating.mode, RecordMode::Events);
    assert_eq!(front.gating.keep, RecordKeep::Alerts);
    assert!(front.gating.keep_motion);
    assert_eq!(front.gating.pre_roll_seconds, 10);
    assert_eq!(front.gating.when_detection_down, WhenDetectionDown::Drop);
    assert!(front.gating.gate_enforce);
    assert_eq!(
        record.storage.staging_path,
        Some(std::path::PathBuf::from("/mnt/staging"))
    );
    assert_eq!(record.storage.staging_max_mb, 1024);
    Config::from_toml(&text).expect("the detection parser accepts the same file");
}

#[test]
fn absent_new_keys_stay_at_defaults_in_both_parsers() {
    let record = record_config::parse(TWO_CAMERAS).expect("defaults parse in the record parser");
    let back = &record.cameras[0];
    assert_eq!(back.gating.mode, RecordMode::All);
    assert_eq!(back.gating.keep, RecordKeep::Detections);
    assert!(!back.gating.keep_motion);
    assert_eq!(back.gating.pre_roll_seconds, 5);
    assert_eq!(back.gating.when_detection_down, WhenDetectionDown::Keep);
    assert!(!back.gating.gate_enforce);
    assert_eq!(record.storage.staging_max_mb, 640);
    assert_eq!(record.storage.staging_path, None);
    Config::from_toml(TWO_CAMERAS).expect("defaults parse in the detection parser");
}

const BLOCK_TABLE: &str = "
[storage.block]
path = \"/media/corvette\"
";

const MERGED_WINDOW_FILE: &str = include_str!("fixtures/window1.toml");

#[test]
fn a_block_table_with_staging_parses_in_both_parsers() {
    let text = format!("{TWO_CAMERAS}{NEW_TABLES}{BLOCK_TABLE}");
    let record = record_config::parse(&text).expect("the record parser accepts the block table");
    assert_eq!(
        record.storage.block_path,
        Some(std::path::PathBuf::from("/media/corvette"))
    );
    Config::from_toml(&text).expect("the detection parser accepts the block table");
}

const INDEX_TABLE: &str = "
[storage.index]
dir = \"/srv/index\"
";

#[test]
fn an_index_table_parses_in_both_parsers_and_moves_the_resolved_index_path() {
    let text = format!("{TWO_CAMERAS}{BLOCK_TABLE}{INDEX_TABLE}");
    let record = record_config::parse(&text).expect("the record parser accepts the index table");
    assert_eq!(
        record.storage.index_db_path(),
        Some(std::path::PathBuf::from("/srv/index/index.sqlite"))
    );
    Config::from_toml(&text).expect("the detection parser accepts the index table");
    assert_eq!(served_bytes(&text), SERVED_BEFORE.as_bytes());
}

#[test]
fn a_relative_index_dir_is_refused_by_the_record_parser_only() {
    let text = format!("{TWO_CAMERAS}{BLOCK_TABLE}\n[storage.index]\ndir = \"cache\"\n");
    let error = record_config::parse(&text).expect_err("a relative index dir is refused");
    assert!(
        error
            .to_string()
            .contains("storage.index.dir: expected a non-empty absolute path"),
        "{error} must be the record parser's message"
    );
    Config::from_toml(&text).expect("the detection parser validates nothing there");
}

#[test]
fn a_misspelt_storage_key_is_still_refused() {
    let text = format!("{TWO_CAMERAS}{NEW_TABLES}{BLOCK_TABLE}")
        .replace("[storage.staging]", "[storage.staginge]");
    let error = Config::from_toml(&text).expect_err("storage takes only its own tables");
    assert!(
        error.to_string().contains("storage.staginge"),
        "{error} must name the key"
    );
}

#[test]
fn a_bad_block_value_is_refused_with_the_record_parsers_message() {
    let text = format!("{TWO_CAMERAS}{NEW_TABLES}{BLOCK_TABLE}")
        .replace("path = \"/media/corvette\"", "path = 12");
    let error = record_config::parse(&text).expect_err("the record parser validates the value");
    assert!(
        error
            .to_string()
            .contains("storage.block.path: expected a non-empty string"),
        "{error} must be the record parser's message"
    );
    let ok = format!("{TWO_CAMERAS}{NEW_TABLES}{BLOCK_TABLE}");
    Config::from_toml(&ok).expect("the detection parser validates nothing there");
}

#[test]
fn the_merged_window_file_parses_in_both_parsers() {
    Config::from_toml(MERGED_WINDOW_FILE).expect("the production loader accepts the merged file");
    let violations = Config::validate_file_text(MERGED_WINDOW_FILE);
    assert!(violations.is_ok(), "{violations:?}");
    record_config::parse(MERGED_WINDOW_FILE).expect("the record parser accepts the merged file");
}

#[test]
fn detection_accepts_values_the_record_parser_refuses() {
    let text = format!("{TWO_CAMERAS}{NEW_TABLES}")
        .replace("pre_roll_seconds = 10", "pre_roll_seconds = 500");
    record_config::parse(&text).expect_err("the record parser validates the value");
    Config::from_toml(&text).expect("the detection parser validates nothing there");
}

#[test]
fn detection_refuses_an_unknown_key_under_the_new_tables() {
    let in_staging = format!("{TWO_CAMERAS}{NEW_TABLES}")
        .replace("[storage.staging]", "[storage.staging]\nbogus = 1");
    let error = Config::from_toml(&in_staging).expect_err("staging takes only its two keys");
    assert!(
        error.to_string().contains("storage.staging.bogus"),
        "{error} must name the key"
    );
    let in_record = format!("{TWO_CAMERAS}{NEW_TABLES}")
        .replace("gate_enforce = true", "gate_enforce = true\nbogus = 1");
    let error = Config::from_toml(&in_record).expect_err("record takes only its own keys");
    assert!(
        error.to_string().contains("cameras[1].record.bogus"),
        "{error} must name the key"
    );
}

#[test]
fn the_served_view_is_byte_identical_with_the_new_tables_present() {
    assert_eq!(served_bytes(TWO_CAMERAS), SERVED_BEFORE.as_bytes());
    assert_eq!(
        served_bytes(&format!("{TWO_CAMERAS}{NEW_TABLES}")),
        SERVED_BEFORE.as_bytes()
    );
}

#[test]
fn the_served_schema_holds_no_record_or_staging_keys() {
    assert!(
        !SCHEMA_JSON.contains("record"),
        "the schema must stay as served"
    );
    assert!(
        !SCHEMA_JSON.contains("staging"),
        "the schema must stay as served"
    );
    assert!(
        !SCHEMA_JSON.contains("scrub"),
        "the schema must stay as served"
    );
}

const CLASS_TABLES: &str = "
[cameras.record]
enabled = true
piece_seconds = 8
motion_retention_days = 14
detection_retention_days = 40
alert_retention_days = 45

[cameras.scrub]
enabled = true

[storage]
retention_enforce = true

[storage.block]
path = \"/media/corvette\"
";

#[test]
fn a_camera_file_with_the_class_keys_parses_in_both_parsers() {
    let text = format!("{TWO_CAMERAS}{CLASS_TABLES}");
    let record = record_config::parse(&text).expect("the record parser accepts the class keys");
    let front = &record.cameras[1];
    assert!(front.record_enabled);
    assert_eq!(front.motion_retention_days, 14);
    assert_eq!(front.detection_retention_days, 40);
    assert_eq!(front.alert_retention_days, 45);
    assert_eq!(front.piece_seconds, 8);
    assert!(record.storage.retention_enforce);
    assert_eq!(
        record.storage.block_path,
        Some(std::path::PathBuf::from("/media/corvette"))
    );
    assert!(front.scrub.enabled);
    assert!(record.cameras[0].scrub.enabled);
    Config::from_toml(&text).expect("the detection parser accepts the class keys");
    assert_eq!(served_bytes(&text), SERVED_BEFORE.as_bytes());
}

#[test]
fn the_three_class_keys_default_when_absent_in_both_parsers() {
    let record = record_config::parse(TWO_CAMERAS).expect("the defaults parse");
    let back = &record.cameras[0];
    assert_eq!(back.motion_retention_days, 7);
    assert_eq!(back.detection_retention_days, 30);
    assert_eq!(back.alert_retention_days, 30);
    Config::from_toml(TWO_CAMERAS).expect("the detection parser accepts the absent keys");
}

#[test]
fn each_retired_retention_key_is_refused_by_both_parsers_naming_the_class_keys() {
    let class_keys = [
        "record.motion_retention_days",
        "record.detection_retention_days",
        "record.alert_retention_days",
    ];
    let refusals = [
        (
            "piece_seconds = 8",
            "retention_days = 14",
            "record.retention_days",
            "cameras[1].record.retention_days",
            "14",
        ),
        (
            "piece_seconds = 8",
            "event_retention_days = 45",
            "record.event_retention_days",
            "cameras[1].record.event_retention_days",
            "45",
        ),
        (
            "[cameras.scrub]\nenabled = true",
            "retention_days = 21",
            "scrub.retention_days",
            "cameras[1].scrub.retention_days",
            "21",
        ),
    ];
    for (anchor, line, key, path, value) in refusals {
        let text =
            format!("{TWO_CAMERAS}{CLASS_TABLES}").replace(anchor, &format!("{anchor}\n{line}"));
        let error = record_config::parse(&text)
            .err()
            .unwrap_or_else(|| panic!("{key} must be refused by the record parser"))
            .to_string();
        assert!(error.contains(key), "{error} must name {key}");
        for class_key in class_keys {
            assert!(error.contains(class_key), "{error} must name {class_key}");
        }
        assert!(
            !error.contains(&format!("= {value}")),
            "{error} must not echo the value"
        );
        let error = Config::from_toml(&text)
            .err()
            .unwrap_or_else(|| panic!("{key} must be refused by the detection parser"))
            .to_string();
        assert!(error.contains(path), "{error} must name {path}");
        for class_key in class_keys {
            assert!(error.contains(class_key), "{error} must name {class_key}");
        }
        assert!(
            !error.contains(&format!("= {value}")),
            "{error} must not echo the value"
        );
    }
}

#[test]
fn both_parsers_refuse_the_picture_rate_key_naming_activity_pacing() {
    let text = format!("{TWO_CAMERAS}{CLASS_TABLES}").replace(
        "[cameras.scrub]\nenabled = true",
        "[cameras.scrub]\nenabled = true\npictures_per_second = 2",
    );
    let record_error = record_config::parse(&text)
        .expect_err("the record parser refuses the retired key")
        .to_string();
    assert!(
        record_error.contains("pictures_per_second") && record_error.contains("activity pacing"),
        "{record_error} must name the key and activity pacing"
    );
    let detect_error = Config::from_toml(&text)
        .expect_err("the detection parser refuses the retired key")
        .to_string();
    assert!(
        detect_error.contains("pictures_per_second") && detect_error.contains("activity pacing"),
        "{detect_error} must name the key and activity pacing"
    );
}
#[test]
fn detection_refuses_an_unknown_key_under_scrub() {
    let text = format!("{TWO_CAMERAS}{CLASS_TABLES}").replace(
        "[cameras.scrub]\nenabled = true",
        "[cameras.scrub]\nenabled = true\nbogus = 1",
    );
    let error = Config::from_toml(&text).expect_err("scrub takes only its own keys");
    assert!(
        error.to_string().contains("cameras[1].scrub.bogus"),
        "{error} must name the key"
    );
}

#[test]
fn detection_refuses_the_replaced_scrub_density_key() {
    let text = format!("{TWO_CAMERAS}{CLASS_TABLES}").replace(
        "[cameras.scrub]\nenabled = true",
        "[cameras.scrub]\nenabled = true\ninterval_seconds = 2",
    );
    let error = Config::from_toml(&text)
        .err()
        .unwrap_or_else(|| panic!("the replaced key must be refused, got Ok"))
        .to_string();
    assert!(
        error.contains("cameras[1].scrub.interval_seconds"),
        "{error} must name the refused key"
    );
}

fn saved_file(max: &str, warn: &str) -> String {
    format!("{TWO_CAMERAS}\n[saved]\nmax_disk_percent = {max}\nwarn_disk_percent = {warn}\n")
}

#[test]
fn a_saved_table_parses_in_both_parsers_and_leaves_the_served_view_unchanged() {
    let text = saved_file("40", "25");
    let record = record_config::parse(&text).expect("the record parser accepts the saved keys");
    assert_eq!(record.saved.max_percent, 40);
    assert_eq!(record.saved.warn_percent, 25);
    Config::from_toml(&text).expect("the detection parser accepts the saved table");
    assert_eq!(served_bytes(&text), SERVED_BEFORE.as_bytes());
}

#[test]
fn absent_saved_keys_answer_thirty_and_twenty_in_the_record_parser() {
    let record = record_config::parse(TWO_CAMERAS).expect("the defaults parse");
    assert_eq!(record.saved.max_percent, 30);
    assert_eq!(record.saved.warn_percent, 20);
    Config::from_toml(TWO_CAMERAS).expect("the detection parser accepts the absent table");
}

#[test]
fn each_saved_share_outside_one_to_ninety_is_refused_naming_the_key() {
    for (key, value) in [
        ("max_disk_percent", "0"),
        ("max_disk_percent", "91"),
        ("warn_disk_percent", "0"),
        ("warn_disk_percent", "91"),
    ] {
        let text = if key == "max_disk_percent" {
            saved_file(value, "20")
        } else {
            saved_file("30", value)
        };
        let error = record_config::parse(&text)
            .err()
            .unwrap_or_else(|| panic!("saved.{key} = {value} must be refused"))
            .to_string();
        assert!(
            error.contains(&format!("saved.{key}"))
                && error.contains("expected an integer in 1 to 90"),
            "{error} must name saved.{key} and the bound"
        );
    }
}

#[test]
fn a_warn_share_at_or_above_the_max_share_is_refused_naming_both_keys() {
    for (max, warn) in [("30", "30"), ("30", "45")] {
        let error = record_config::parse(&saved_file(max, warn))
            .err()
            .unwrap_or_else(|| panic!("warn {warn} at or above max {max} must be refused"))
            .to_string();
        assert!(
            error.contains("saved.warn_disk_percent") && error.contains("saved.max_disk_percent"),
            "{error} must name both keys"
        );
    }
}

#[test]
fn a_saved_share_that_is_not_an_integer_is_refused_naming_the_key() {
    let error = record_config::parse(&saved_file("30", "\"25\""))
        .expect_err("text is not an integer")
        .to_string();
    assert!(
        error.contains("saved.warn_disk_percent") && error.contains("expected an integer"),
        "{error} must name the key and the rule"
    );
}

#[test]
fn detection_refuses_an_unknown_key_under_saved() {
    let text = format!("{TWO_CAMERAS}\n[saved]\nbogus = 1\n");
    let error = Config::from_toml(&text).expect_err("saved takes only its two keys");
    assert!(
        error.to_string().contains("saved.bogus"),
        "{error} must name the key"
    );
}
