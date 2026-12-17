use std::path::PathBuf;
use std::time::Duration;

use corvette_log::{Component, Level};
use corvette_nvr::detect::{
    ACCESS_KEYS, AREA_KEYS, CAMERA_KEYS, CONFIG_KEYS, CONFIRM_MAX, CONFIRM_MIN_EXCLUSIVE, Config,
    DEFAULT_CONFIRM_THRESHOLD, DEFAULT_MQTT_MAX_SNAPSHOT_BYTES, DEFAULT_MQTT_PORT,
    DEFAULT_PAD_PIXELS, DEFAULT_STREAM_PATH, DEFAULT_STREAM_PORT, LogConfig, MAX_DEADLINE_MS,
    MAX_EDGE, MAX_FPS, MAX_MQTT_MAX_SNAPSHOT_BYTES, MAX_MQTT_PORT, MAX_PAD_PIXELS,
    MAX_POLYGON_COORD, MAX_STREAM_PORT, MEDIA_KEYS, MIN_CAMERAS, MIN_DEADLINE_MS, MIN_EDGE,
    MIN_FPS, MIN_MQTT_MAX_SNAPSHOT_BYTES, MIN_MQTT_PORT, MIN_POLYGON_COORD, MIN_POLYGON_POINTS,
    MIN_STREAM_PORT, MQTT_KEYS, MQTT_TLS_KEYS, POINT_COORDINATES, REQUIRED_ACCESS_KEYS,
    REQUIRED_AREA_KEYS, REQUIRED_CAMERA_KEYS, REQUIRED_CONFIG_KEYS, REQUIRED_STREAM_KEYS,
    SOURCE_KEYS, STREAM_KEYS, StreamSource,
};
use toml_edit::DocumentMut;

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

const MINIMAL_AREA: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
name = "a"
width = 640
height = 480
fps = 5
enabled = false

[cameras.area]
name = "zone"
polygon = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]

"#;

fn camera_with(fields: &str) -> String {
    format!(
        r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
name = "a"
{fields}
[cameras.source.main]
host = "cam.test"
"#
    )
}

fn camera_with_area(area_extra: &str) -> String {
    format!(
        r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
name = "a"
width = 640
height = 480
fps = 5

[cameras.area]
name = "zone"
polygon = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]
{area_extra}
[cameras.source.main]
host = "cam.test"
"#
    )
}

fn camera_area_polygon(polygon: &str) -> String {
    format!(
        r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
name = "a"
width = 640
height = 480
fps = 5

[cameras.area]
name = "zone"
polygon = {polygon}

[cameras.source.main]
host = "cam.test"
"#
    )
}

fn doc_deadline(deadline_ms: u32) -> String {
    format!(
        r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = {deadline_ms}
[[cameras]]
name = "a"
width = 640
height = 480
fps = 5
enabled = false
"#
    )
}

#[test]
fn assigning_one_value_keeps_comments_and_camera_order() {
    let mut doc = TWO_CAMERAS.parse::<DocumentMut>().expect("fixture parses");
    doc["cameras"][0]["fps"] = toml_edit::value(6i64);
    let out = doc.to_string();
    assert!(
        out.contains("# Detection settings for the house, edited by hand."),
        "leading comment lost:\n{out}"
    );
    assert!(
        out.contains("# the back yard camera"),
        "comment above camera header lost:\n{out}"
    );
    assert!(
        out.contains("# detect rate"),
        "comment above the changed key lost:\n{out}"
    );
    assert!(
        out.contains("# the front door camera"),
        "comment on the other camera lost:\n{out}"
    );
    assert!(out.contains("fps = 6"), "changed value not written:\n{out}");
    assert!(
        !out.contains("five frames a second"),
        "trailing comment on the changed value unexpectedly kept:\n{out}"
    );
    let back = out.find("back").expect("back camera present");
    let front = out.find("front").expect("front camera present");
    assert!(back < front, "camera order changed:\n{out}");
}

#[test]
fn complete_file_loads_every_field() {
    let config = Config::from_toml(TWO_CAMERAS).expect("loads");
    assert_eq!(config.worker_socket, PathBuf::from("/run/detect.sock"));
    assert_eq!(config.labels, PathBuf::from("labels.txt"));
    assert_eq!(config.deadline, Duration::from_secs(10));
    assert_eq!(config.cameras.len(), 2);
    let back = &config.cameras[0];
    assert_eq!(back.name, "back");
    assert_eq!(back.width, 704);
    assert_eq!(back.height, 576);
    assert_eq!(back.fps, 5);
    assert_eq!(back.confirm_threshold.to_bits(), 0.7_f64.to_bits());
    let area = back.area.clone().expect("area present");
    assert_eq!(area.name, "Back-Detection-Area");
    assert_eq!(area.pad_pixels, 16);
    assert_eq!(area.polygon, vec![(0.04, 0.43), (0.53, 0.25), (0.85, 0.38)]);
    let front = &config.cameras[1];
    assert_eq!(front.name, "front");
    assert_eq!(front.fps, 2);
    assert_eq!(front.confirm_threshold.to_bits(), 0.7_f64.to_bits());
    assert!(front.area.is_none());
}

#[test]
fn absent_optional_fields_take_their_defaults() {
    let config = Config::from_toml(MINIMAL_AREA).expect("loads");
    assert_eq!(
        config.cameras[0].confirm_threshold.to_bits(),
        DEFAULT_CONFIRM_THRESHOLD.to_bits()
    );
    assert_eq!(
        config.cameras[0].area.clone().expect("area").pad_pixels,
        DEFAULT_PAD_PIXELS
    );
    assert_eq!(DEFAULT_CONFIRM_THRESHOLD.to_bits(), 0.7_f64.to_bits());
    assert_eq!(DEFAULT_PAD_PIXELS, 16);
}

#[test]
fn missing_worker_socket_is_refused() {
    let text = MINIMAL_AREA.replace("worker_socket = \"/s\"\n", "");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "worker_socket: missing");
}

#[test]
fn missing_labels_is_refused() {
    let text = MINIMAL_AREA.replace("labels = \"l.txt\"\n", "");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "labels: missing");
}

#[test]
fn missing_deadline_ms_is_refused() {
    let text = MINIMAL_AREA.replace("deadline_ms = 100\n", "");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "deadline_ms: missing");
}

#[test]
fn missing_cameras_is_refused() {
    let text = "worker_socket = \"/s\"\nlabels = \"l.txt\"\ndeadline_ms = 100\n";
    let error = Config::from_toml(text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras: missing");
}

#[test]
fn missing_camera_name_is_refused() {
    let text = camera_with("width = 640\nheight = 480\nfps = 5\n").replace("name = \"a\"\n", "");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].name: missing");
}

#[test]
fn missing_camera_width_is_refused() {
    let text = camera_with("height = 480\nfps = 5\n");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].width: missing");
}

#[test]
fn missing_camera_height_is_refused() {
    let text = camera_with("width = 640\nfps = 5\n");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].height: missing");
}

#[test]
fn missing_camera_fps_is_refused() {
    let text = camera_with("width = 640\nheight = 480\n");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].fps: missing");
}

#[test]
fn missing_area_name_is_refused() {
    let text = MINIMAL_AREA.replace("name = \"zone\"\n", "");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].area.name: missing");
}

#[test]
fn missing_area_polygon_is_refused() {
    let text = MINIMAL_AREA.replace("polygon = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]\n", "");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].area.polygon: missing");
}

#[test]
fn fps_edges_load_and_values_outside_the_bounds_are_refused() {
    for fps in [MIN_FPS, MAX_FPS] {
        let text = camera_with(&format!("width = 640\nheight = 480\nfps = {fps}\n"));
        let config = Config::from_toml(&text).expect("inside bound");
        assert_eq!(config.cameras[0].fps, fps);
    }
    let text = camera_with("width = 640\nheight = 480\nfps = 0\n");
    let error = Config::from_toml(&text).expect_err("below bound");
    assert_eq!(error.to_string(), "cameras[0].fps: 0 is below 1");
    let text = camera_with("width = 640\nheight = 480\nfps = 61\n");
    let error = Config::from_toml(&text).expect_err("above bound");
    assert_eq!(error.to_string(), "cameras[0].fps: 61 is above 60");
}

#[test]
fn pad_pixels_edges_load_and_values_outside_the_bounds_are_refused() {
    for pad in [0u32, 200] {
        let text = camera_with_area(&format!("pad_pixels = {pad}\n"));
        let config = Config::from_toml(&text).expect("inside bound");
        assert_eq!(
            config.cameras[0].area.clone().expect("area").pad_pixels,
            pad
        );
    }
    let error =
        Config::from_toml(&camera_with_area("pad_pixels = 201\n")).expect_err("above bound");
    assert_eq!(
        error.to_string(),
        "cameras[0].area.pad_pixels: 201 is above 200"
    );
}

#[test]
fn every_other_bound_accepts_edges_and_refuses_outside_values() {
    for edge in [MIN_EDGE, MAX_EDGE] {
        let text = camera_with(&format!("width = {edge}\nheight = 480\nfps = 5\n"));
        let config = Config::from_toml(&text).expect("width edge inside");
        assert_eq!(config.cameras[0].width, edge);
        let text = camera_with(&format!("width = 640\nheight = {edge}\nfps = 5\n"));
        let config = Config::from_toml(&text).expect("height edge inside");
        assert_eq!(config.cameras[0].height, edge);
    }
    for value in [MIN_DEADLINE_MS, MAX_DEADLINE_MS] {
        Config::from_toml(&doc_deadline(value)).expect("deadline edge inside");
    }
    Config::from_toml(&camera_area_polygon("[[0.0, 0.0], [1.0, 0.5], [0.0, 1.0]]"))
        .expect("polygon coordinate edges inside");
    let text = camera_with("width = 640\nheight = 480\nfps = 5\nconfirm_threshold = 1\n");
    let config = Config::from_toml(&text).expect("confirm top edge inside");
    assert_eq!(
        config.cameras[0].confirm_threshold.to_bits(),
        1.0_f64.to_bits()
    );
    let cases: &[(&str, &str)] = &[
        (
            &camera_with("width = 15\nheight = 480\nfps = 5\n"),
            "cameras[0].width: 15 is below 16",
        ),
        (
            &camera_with("width = 8193\nheight = 480\nfps = 5\n"),
            "cameras[0].width: 8193 is above 8192",
        ),
        (
            &camera_with("width = 640\nheight = 15\nfps = 5\n"),
            "cameras[0].height: 15 is below 16",
        ),
        (
            &camera_with("width = 640\nheight = 8193\nfps = 5\n"),
            "cameras[0].height: 8193 is above 8192",
        ),
        (&doc_deadline(0), "deadline_ms: 0 is below 1"),
        (
            &doc_deadline(600_001),
            "deadline_ms: 600001 is above 600000",
        ),
        (
            &camera_with("width = 640\nheight = 480\nfps = 5\nconfirm_threshold = 0\n"),
            "cameras[0].confirm_threshold: 0 is not above 0",
        ),
        (
            &camera_with("width = 640\nheight = 480\nfps = 5\nconfirm_threshold = 1.5\n"),
            "cameras[0].confirm_threshold: 1.5 is above 1",
        ),
        (
            &camera_area_polygon("[[0.0, 0.0], [1.0, 0.0]]"),
            "cameras[0].area.polygon: expected at least 3 points, found 2",
        ),
        (
            &camera_area_polygon("[[0.0, 0.0], [1.5, 0.0], [0.0, 1.0]]"),
            "cameras[0].area.polygon[1]: 1.5 is above 1",
        ),
        (
            &camera_area_polygon("[[0.0, 0.0], [-0.1, 0.0], [0.0, 1.0]]"),
            "cameras[0].area.polygon[1]: -0.1 is below 0",
        ),
        (
            &camera_area_polygon("[[0.0, 0.0], [0.5], [0.0, 1.0]]"),
            "cameras[0].area.polygon[1]: expected 2 numbers, found 1",
        ),
    ];
    for (text, want) in cases {
        let error = Config::from_toml(text).expect_err("refused");
        assert_eq!(error.to_string(), *want);
    }
}

#[test]
fn unknown_key_at_top_level_is_refused() {
    let text = MINIMAL_AREA.replace("deadline_ms = 100", "deadline_ms = 100\nextra = 1");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "extra: unknown key");
}

#[test]
fn unknown_key_inside_a_camera_is_refused() {
    let text = MINIMAL_AREA.replace("fps = 5\n", "fps = 5\nextra = 1\n");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].extra: unknown key");
}

#[test]
fn unknown_key_inside_an_area_is_refused() {
    let text = MINIMAL_AREA.replace("name = \"zone\"", "name = \"zone\"\nextra = 1");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].area.extra: unknown key");
}

#[test]
fn url_key_is_refused_as_unknown() {
    let text = MINIMAL_AREA.replace("fps = 5\n", "fps = 5\nurl = \"rtsp://cam/stream\"\n");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].url: unknown key");
}

#[test]
fn duplicate_camera_names_are_refused() {
    let text = TWO_CAMERAS.replace("name = \"front\"", "name = \"back\"");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "cameras[1].name: duplicate camera name \"back\""
    );
}

#[test]
fn camera_name_with_unallowed_character_is_refused() {
    // Each row is the camera's name as TOML basic-string text; \n and \" are TOML
    // escapes, so the parsed name holds a newline or a quote respectively.
    let cases = [
        r#"name = "a\"b""#,
        r#"name = "a\nb""#,
        r#"name = "a b""#,
        r#"name = "é""#,
        r#"name = "a.b""#,
        r#"name = "Front""#,
        r#"name = "-x""#,
        r#"name = "_x""#,
        &format!(r#"name = "{}""#, "x".repeat(65)),
    ];
    for replacement in cases {
        let text = MINIMAL_AREA.replace("name = \"a\"", replacement);
        let shown = Config::from_toml(&text).expect_err("refused").to_string();
        assert_eq!(
            shown,
            "cameras[0].name: expected a slug: lower-case letters, digits, - and _, first a letter or digit, 1 to 64 characters"
        );
        assert!(
            !shown.contains('"'),
            "a quote forged into the error: {shown}"
        );
        assert!(
            !shown.contains('\n'),
            "a newline forged into the error: {shown}"
        );
    }
}

#[test]
fn camera_name_with_allowed_characters_loads() {
    for name in ["front", "back_2", "cam-3", "a1", &"x".repeat(64)] {
        let text = MINIMAL_AREA.replace("name = \"a\"", &format!("name = \"{name}\""));
        Config::from_toml(&text).unwrap_or_else(|error| panic!("name {name}: {error}"));
    }
}

#[test]
fn zero_cameras_is_refused() {
    let text = "worker_socket = \"/s\"\nlabels = \"l.txt\"\ndeadline_ms = 100\ncameras = []\n";
    let error = Config::from_toml(text).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "cameras: expected at least 1 camera, found 0"
    );
}

#[test]
fn toml_syntax_error_names_the_line_and_column() {
    let error =
        Config::from_toml("worker_socket = \"/s\"\nlabels \"l.txt\"\n").expect_err("refused");
    let text = error.to_string();
    assert!(
        text.contains("toml line 2 column"),
        "no position in: {text}"
    );
}

#[test]
fn wrong_type_is_refused_naming_found_type() {
    let text = camera_with("width = 640\nheight = 480\nfps = \"5\"\n");
    let error = Config::from_toml(&text).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "cameras[0].fps: expected an integer, found a string"
    );
}

#[test]
fn to_value_from_value_returns_an_equal_config() {
    let original = Config::from_toml(TWO_CAMERAS).expect("loads");
    let round = Config::from_value(&original.to_value()).expect("round trip loads");
    assert_eq!(round.worker_socket, original.worker_socket);
    assert_eq!(round.labels, original.labels);
    assert_eq!(round.deadline, original.deadline);
    assert_eq!(round.cameras.len(), original.cameras.len());
    for (kept, source) in round.cameras.iter().zip(&original.cameras) {
        assert_eq!(kept.name, source.name);
        assert_eq!(kept.width, source.width);
        assert_eq!(kept.height, source.height);
        assert_eq!(kept.fps, source.fps);
        assert_eq!(
            kept.confirm_threshold.to_bits(),
            source.confirm_threshold.to_bits()
        );
        match (&kept.area, &source.area) {
            (Some(kept), Some(source)) => {
                assert_eq!(kept.name, source.name);
                assert_eq!(kept.pad_pixels, source.pad_pixels);
                assert_eq!(kept.polygon, source.polygon);
            }
            (None, None) => {}
            _ => panic!("area presence differs on camera {}", kept.name),
        }
    }
}

#[test]
fn three_errors_read_as_path_then_rule() {
    let above = TWO_CAMERAS.replace("fps = 2", "fps = 61");
    let error = Config::from_toml(&above).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[1].fps: 61 is above 60");
    let missing = camera_with("width = 640\nheight = 480\nfps = 5\n").replace("name = \"a\"\n", "");
    let error = Config::from_toml(&missing).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].name: missing");
    let url = camera_with("url = \"x\"\nwidth = 640\nheight = 480\nfps = 5\n");
    let error = Config::from_toml(&url).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].url: unknown key");
}

fn sorted<'a>(keys: &'a [&'a str]) -> Vec<&'a str> {
    let mut keys = keys.to_vec();
    keys.sort_unstable();
    keys
}

fn schema_names(object: &serde_json::Map<String, serde_json::Value>) -> Vec<&str> {
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

fn schema_strings(list: &serde_json::Value) -> Vec<&str> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str())
        .collect()
}

#[test]
fn schema_agrees_with_the_loader_bounds_and_lists() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/design/detection-config.schema.json"
    );
    let text = std::fs::read_to_string(path).expect("schema file present");
    let schema: serde_json::Value = serde_json::from_str(&text).expect("schema parses");
    let number =
        |value: &serde_json::Value| value.as_f64().expect("a number in the schema").to_bits();
    assert_eq!(
        schema_names(schema["properties"].as_object().expect("root properties")),
        sorted(CONFIG_KEYS)
    );
    assert_eq!(schema_strings(&schema["required"]), REQUIRED_CONFIG_KEYS);
    assert_eq!(
        number(&schema["properties"]["deadline_ms"]["minimum"]),
        f64::from(MIN_DEADLINE_MS).to_bits()
    );
    assert_eq!(
        number(&schema["properties"]["deadline_ms"]["maximum"]),
        f64::from(MAX_DEADLINE_MS).to_bits()
    );
    assert_eq!(
        number(&schema["properties"]["cameras"]["minItems"]),
        f64::from(u32::try_from(MIN_CAMERAS).expect("fits")).to_bits()
    );
    let camera = &schema["properties"]["cameras"]["items"];
    assert_eq!(
        schema_names(camera["properties"].as_object().expect("camera properties")),
        sorted(CAMERA_KEYS)
    );
    assert_eq!(schema_strings(&camera["required"]), REQUIRED_CAMERA_KEYS);
    for key in ["width", "height"] {
        assert_eq!(
            number(&camera["properties"][key]["minimum"]),
            f64::from(MIN_EDGE).to_bits()
        );
        assert_eq!(
            number(&camera["properties"][key]["maximum"]),
            f64::from(MAX_EDGE).to_bits()
        );
    }
    assert_eq!(
        number(&camera["properties"]["fps"]["minimum"]),
        f64::from(MIN_FPS).to_bits()
    );
    assert_eq!(
        number(&camera["properties"]["fps"]["maximum"]),
        f64::from(MAX_FPS).to_bits()
    );
    assert_eq!(
        number(&camera["properties"]["confirm_threshold"]["exclusiveMinimum"]),
        CONFIRM_MIN_EXCLUSIVE.to_bits()
    );
    assert_eq!(
        number(&camera["properties"]["confirm_threshold"]["maximum"]),
        CONFIRM_MAX.to_bits()
    );
    assert_eq!(
        number(&camera["properties"]["confirm_threshold"]["default"]),
        DEFAULT_CONFIRM_THRESHOLD.to_bits()
    );
    let area = &camera["properties"]["area"];
    assert_eq!(
        schema_names(area["properties"].as_object().expect("area properties")),
        sorted(AREA_KEYS)
    );
    assert_eq!(schema_strings(&area["required"]), REQUIRED_AREA_KEYS);
    assert_eq!(
        number(&area["properties"]["pad_pixels"]["minimum"]),
        f64::from(0).to_bits()
    );
    assert_eq!(
        number(&area["properties"]["pad_pixels"]["maximum"]),
        f64::from(MAX_PAD_PIXELS).to_bits()
    );
    assert_eq!(
        number(&area["properties"]["pad_pixels"]["default"]),
        f64::from(DEFAULT_PAD_PIXELS).to_bits()
    );
    assert_eq!(
        number(&area["properties"]["polygon"]["minItems"]),
        f64::from(u32::try_from(MIN_POLYGON_POINTS).expect("fits")).to_bits()
    );
    let point = &area["properties"]["polygon"]["items"];
    assert_eq!(
        number(&point["minItems"]),
        f64::from(u32::try_from(POINT_COORDINATES).expect("fits")).to_bits()
    );
    assert_eq!(
        number(&point["maxItems"]),
        f64::from(u32::try_from(POINT_COORDINATES).expect("fits")).to_bits()
    );
    assert_eq!(
        number(&point["items"]["minimum"]),
        MIN_POLYGON_COORD.to_bits()
    );
    assert_eq!(
        number(&point["items"]["maximum"]),
        MAX_POLYGON_COORD.to_bits()
    );
}

#[test]
fn schema_agrees_with_the_source_and_stream_keys() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/design/detection-config.schema.json"
    );
    let text = std::fs::read_to_string(path).expect("schema file present");
    let schema: serde_json::Value = serde_json::from_str(&text).expect("schema parses");
    let number =
        |value: &serde_json::Value| value.as_f64().expect("a number in the schema").to_bits();
    let camera = &schema["properties"]["cameras"]["items"];
    let source = &camera["properties"]["source"];
    assert_eq!(
        schema_names(source["properties"].as_object().expect("source properties")),
        sorted(SOURCE_KEYS)
    );
    let stream = &schema["$defs"]["stream"];
    assert_eq!(
        schema_names(stream["properties"].as_object().expect("stream properties")),
        sorted(STREAM_KEYS)
    );
    let forms: Vec<Vec<&str>> = stream["anyOf"]
        .as_array()
        .expect("stream url-or-host alternatives")
        .iter()
        .map(|form| schema_strings(&form["required"]))
        .collect();
    assert_eq!(forms, vec![vec!["url"], REQUIRED_STREAM_KEYS.to_vec()]);
    let port = &stream["properties"]["port"];
    assert_eq!(
        number(&port["minimum"]),
        f64::from(MIN_STREAM_PORT).to_bits()
    );
    assert_eq!(
        number(&port["maximum"]),
        f64::from(MAX_STREAM_PORT).to_bits()
    );
    assert_eq!(
        number(&port["default"]),
        f64::from(DEFAULT_STREAM_PORT).to_bits()
    );
    assert_eq!(
        stream["properties"]["path"]["default"].as_str(),
        Some(DEFAULT_STREAM_PATH)
    );
    let access = &schema["properties"]["access"];
    assert_eq!(
        schema_names(access["properties"].as_object().expect("access properties")),
        sorted(ACCESS_KEYS)
    );
    assert_eq!(schema_strings(&access["required"]), REQUIRED_ACCESS_KEYS);
    let media = &schema["properties"]["media"];
    assert_eq!(
        schema_names(media["properties"].as_object().expect("media properties")),
        sorted(MEDIA_KEYS)
    );
    let mqtt = &schema["properties"]["mqtt"];
    assert_eq!(
        schema_names(mqtt["properties"].as_object().expect("mqtt properties")),
        sorted(MQTT_KEYS)
    );
    assert_eq!(
        schema_names(
            mqtt["properties"]["tls"]["properties"]
                .as_object()
                .expect("mqtt tls properties")
        ),
        sorted(MQTT_TLS_KEYS)
    );
    assert_eq!(
        number(&mqtt["properties"]["port"]["minimum"]),
        f64::from(MIN_MQTT_PORT).to_bits(),
    );
    assert_eq!(
        number(&mqtt["properties"]["port"]["maximum"]),
        f64::from(MAX_MQTT_PORT).to_bits(),
    );
    assert_eq!(
        number(&mqtt["properties"]["port"]["default"]),
        f64::from(DEFAULT_MQTT_PORT).to_bits(),
    );
    let web = &schema["properties"]["web"];
    assert_eq!(
        schema_names(web["properties"].as_object().expect("web properties")),
        sorted(&["public_url"])
    );
    assert_eq!(schema_strings(&web["required"]), vec!["public_url"]);
}

const TWO_AREAS: &str = r#"[[cameras]]
[cameras.area]
name = "zone"
polygon = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]
[[cameras]]
[cameras.area]
name = "zone2"
polygon = [[0.5, 0.5], [0.8, 0.5], [0.5, 0.8]]
"#;
#[test]
fn conversion_errors_name_the_key_once_in_every_array_of_tables_position() {
    let first = TWO_AREAS.replace(
        "polygon = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]",
        "polygon = [[0.0, 0.0], [nan, 0.0], [0.0, 1.0]]",
    );
    let error = Config::from_toml(&first).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "cameras[0].area.polygon[1][0]: not a finite number"
    );
    let second = TWO_AREAS.replace(
        "polygon = [[0.5, 0.5], [0.8, 0.5], [0.5, 0.8]]",
        "polygon = [[nan, 0.0], [0.8, 0.5], [0.5, 0.8]]",
    );
    let error = Config::from_toml(&second).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "cameras[1].area.polygon[0][0]: not a finite number"
    );
    let error = Config::from_toml("[[extra]]\nwhen = 1979-05-27T07:32:00Z\n").expect_err("refused");
    assert_eq!(
        error.to_string(),
        "extra[0].when: expected a plain value, found datetime"
    );
}

#[test]
fn to_value_saturates_a_deadline_to_u64_max_milliseconds() {
    let huge = Config {
        worker_socket: PathBuf::from("/s"),
        labels: PathBuf::from("l.txt"),
        deadline: Duration::MAX,
        access: None,
        media: None,
        mqtt: None,
        web: None,
        log: LogConfig::default(),
        cameras: Vec::new(),
    };
    assert_eq!(huge.to_value()["deadline_ms"].as_u64(), Some(u64::MAX));
}

#[test]
fn syntax_error_after_a_multibyte_character_names_the_line() {
    let error = Config::from_toml("worker_socket = \"/s\"\nhéllo world\n").expect_err("refused");
    let text = error.to_string();
    assert!(
        text.contains("toml line 2 column"),
        "no position in: {text}"
    );
}

fn one_camera(extra_fields: &serde_json::Value) -> serde_json::Value {
    let mut camera = serde_json::json!({"name": "a", "width": 640, "height": 480, "fps": 5});
    if let (Some(camera), Some(extra)) = (camera.as_object_mut(), extra_fields.as_object()) {
        camera.extend(extra.clone());
    }
    serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "deadline_ms": 100,
        "cameras": [camera],
    })
}

#[test]
fn validate_all_lists_three_independent_faults_in_document_order() {
    let value = serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "deadline_ms": 0,
        "cameras": [
            {"name": "a", "width": 640, "height": 480, "fps": 5},
            {"name": "b", "width": 640, "height": 480, "fps": 100},
            {"name": "a", "width": 640, "height": 480, "fps": 5},
        ],
    });
    let violations = Config::validate_all(&value).expect_err("three faults");
    let listed: Vec<(&str, &str)> = violations
        .iter()
        .map(|violation| (violation.path.as_str(), violation.rule.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("deadline_ms", "0 is below 1"),
            ("cameras[1].fps", "100 is above 60"),
            ("cameras[2].name", "duplicate camera name \"a\""),
        ]
    );
}

#[test]
fn validate_all_lists_every_bad_field_of_one_camera() {
    let value = one_camera(&serde_json::json!({"width": 15, "height": 8193}));
    let violations = Config::validate_all(&value).expect_err("two faults");
    let listed: Vec<(&str, &str)> = violations
        .iter()
        .map(|violation| (violation.path.as_str(), violation.rule.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("cameras[0].width", "15 is below 16"),
            ("cameras[0].height", "8193 is above 8192"),
        ]
    );
}

#[test]
fn validate_all_reports_each_missing_required_key_in_key_order() {
    let value = serde_json::json!({
        "worker_socket": "/s",
        "cameras": [{"name": "a", "height": 480}],
    });
    let violations = Config::validate_all(&value).expect_err("four missing keys");
    let listed: Vec<(&str, &str)> = violations
        .iter()
        .map(|violation| (violation.path.as_str(), violation.rule.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("labels", "missing"),
            ("deadline_ms", "missing"),
            ("cameras[0].width", "missing"),
            ("cameras[0].fps", "missing"),
        ]
    );
}

#[test]
fn validate_all_fills_found_and_allowed_for_ranges_and_unknown_keys() {
    let range = Config::validate_all(&one_camera(&serde_json::json!({"fps": 100})))
        .expect_err("fps out of range");
    assert_eq!(range[0].found, Some(serde_json::json!(100)));
    assert_eq!(
        range[0].allowed,
        Some(serde_json::json!({"min": 1, "max": 60}))
    );
    let unknown = Config::validate_all(&one_camera(&serde_json::json!({"extra": 7})))
        .expect_err("unknown key");
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].rule, "unknown key");
    assert_eq!(unknown[0].found, Some(serde_json::json!(7)));
    let mut names: Vec<serde_json::Value> = CAMERA_KEYS
        .iter()
        .map(|key| serde_json::json!(*key))
        .collect();
    names.extend(["decode", "render_node", "record", "scrub"].map(|key| serde_json::json!(key)));
    assert_eq!(unknown[0].allowed, Some(serde_json::Value::Array(names)));
    let nested = Config::validate_all(&one_camera(&serde_json::json!({"extra": [7]})))
        .expect_err("unknown array value");
    assert_eq!(nested[0].rule, "unknown key");
    assert_eq!(nested[0].found, None);
    let missing = Config::validate_all(&serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "cameras": [{"name": "a", "width": 640, "height": 480, "fps": 5}],
    }))
    .expect_err("missing deadline");
    assert_eq!(missing[0].rule, "missing");
    assert_eq!(missing[0].found, None);
    assert_eq!(missing[0].allowed, None);
}

#[test]
fn validate_all_reports_a_wrong_type_cameras_as_one_violation() {
    let value = serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "deadline_ms": 100,
        "cameras": "not-an-array",
    });
    let violations = Config::validate_all(&value).expect_err("wrong type");
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].path, "cameras");
    assert_eq!(violations[0].rule, "expected an array, found a string");
}

#[test]
fn from_value_maps_the_first_violation_of_a_multi_fault_document() {
    let value = serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "deadline_ms": 0,
        "cameras": [
            {"name": "a", "width": 640, "height": 480, "fps": 5},
            {"name": "b", "width": 640, "height": 480, "fps": 100},
            {"name": "a", "width": 640, "height": 480, "fps": 5},
        ],
    });
    let error = Config::from_value(&value).expect_err("refused");
    assert_eq!(error.to_string(), "deadline_ms: 0 is below 1");
}

const MAIN_FULL: &str = r#"[cameras.source.main]
host = "cam.example"
port = 554
path = "/live"
username = "op"
secret_env = "CAM_SECRET"
"#;

const SUB_FULL: &str = r#"[cameras.source.sub]
host = "cam-sub.example"
port = 8554
path = "/sub"
username = "sub-op"
secret_env = "CAM_SUB_SECRET"
"#;

const SECRET_CANARY: &str = "p@ss:wor/d 1";
const SECRET_URL_ENCODED: &str = "p%40ss%3awor%2fd%201";

fn camera_source(streams: &str) -> String {
    format!(
        r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
name = "front"
width = 640
height = 480
fps = 5

{streams}"#
    )
}

#[test]
fn source_tables_parse_whole_partial_and_with_defaults() {
    let both = Config::from_toml(&camera_source(&format!("{MAIN_FULL}\n{SUB_FULL}")))
        .expect("a camera with both streams is accepted");
    let source = both.cameras[0].source.as_ref().expect("source parsed");
    let main = source.main.as_ref().expect("main parsed");
    assert_eq!(main.host, "cam.example");
    assert_eq!(main.port, 554);
    assert_eq!(main.path, "/live");
    assert_eq!(main.username, "op");
    assert_eq!(main.secret_env.as_deref(), Some("CAM_SECRET"));
    let sub = source.sub.as_ref().expect("sub parsed");
    assert_eq!(sub.host, "cam-sub.example");
    assert_eq!(sub.port, 8554);
    assert_eq!(sub.secret_env.as_deref(), Some("CAM_SUB_SECRET"));
    let main_only = Config::from_toml(&camera_source(MAIN_FULL)).expect("main only");
    let source = main_only.cameras[0].source.as_ref().expect("source parsed");
    assert!(source.main.is_some() && source.sub.is_none());
    let sub_only = Config::from_toml(&camera_source(SUB_FULL)).expect("sub only");
    let source = sub_only.cameras[0].source.as_ref().expect("source parsed");
    assert!(source.main.is_none() && source.sub.is_some());
    let sparse = Config::from_toml(&camera_source(
        "[cameras.source.main]\nhost = \"cam.example\"\n",
    ))
    .expect("a stream of one key is accepted");
    let main = sparse.cameras[0]
        .source
        .as_ref()
        .expect("source parsed")
        .main
        .as_ref()
        .expect("main parsed");
    assert_eq!(main.port, DEFAULT_STREAM_PORT);
    assert_eq!(main.path, DEFAULT_STREAM_PATH);
    assert_eq!(main.username, "");
    assert_eq!(main.secret_env, None);
}

#[test]
fn source_refusals_name_the_camera_key_and_rule_and_never_a_credential() {
    let with_canary = |key: &str| {
        MAIN_FULL.replace(
            "host = \"cam.example\"",
            &format!("{key} = \"{SECRET_CANARY}\"\nhost = \"cam.example\""),
        )
    };
    let cases = [
        (
            "[cameras.source]\n".to_owned(),
            "camera front: source: expected main or sub",
        ),
        (
            MAIN_FULL.replace("port = 554", "port = 0"),
            "camera front: source main: port: 0 is below 1",
        ),
        (
            MAIN_FULL.replace("port = 554", "port = 65536"),
            "camera front: source main: port: 65536 is above 65535",
        ),
        (
            MAIN_FULL.replace("path = \"/live\"", "path = \"live\""),
            "camera front: source main: path: expected a path starting with /",
        ),
        (
            MAIN_FULL.replace("host = \"cam.example\"", "host = \"cam.example/live\""),
            "camera front: source main: host: expected a host without /",
        ),
        (
            MAIN_FULL.replace("host = \"cam.example\"", "host = \"\""),
            "camera front: source main: host: empty",
        ),
        (
            with_canary("password"),
            "camera front: source main: expected at most one of password, secret_env, secret_file, found password, secret_env",
        ),
        (
            with_canary("secret_file"),
            "camera front: source main: expected at most one of password, secret_env, secret_file, found secret_env, secret_file",
        ),
    ];
    for (streams, want) in cases {
        let refusal = Config::from_toml(&camera_source(&streams)).expect_err("refused");
        assert_eq!(refusal.to_string(), want);
        assert!(
            !refusal.to_string().contains(SECRET_CANARY),
            "the refusal echoed the canary: {refusal}"
        );
    }
}

#[test]
fn a_source_refusal_without_a_usable_camera_name_names_the_indexed_path() {
    let value = serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "deadline_ms": 100,
        "cameras": [{"width": 640, "height": 480, "fps": 5, "source": {"main": {"host": ""}}}],
    });
    let violations = Config::validate_all(&value).expect_err("refused");
    let listed: Vec<(&str, &str)> = violations
        .iter()
        .map(|violation| (violation.path.as_str(), violation.rule.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("cameras[0].name", "missing"),
            ("cameras[0]: source main: host", "empty"),
        ]
    );
}

#[test]
fn the_direct_source_sample_loads_with_placeholders_only() {
    let text = include_str!("fixtures/detection-direct.toml");
    let sample = Config::from_toml(text).expect("sample accepted");
    assert_eq!(sample.cameras.len(), 2);
    let names: Vec<&str> = sample
        .cameras
        .iter()
        .map(|camera| camera.name.as_str())
        .collect();
    assert_eq!(names, ["front", "back"]);
    let front = sample.cameras[0].source.as_ref().expect("front source");
    let main = front.main.as_ref().expect("front main");
    assert_eq!(main.host, "HOST_PLACEHOLDER");
    assert_eq!(main.port, 554);
    assert_eq!(main.path, "/PATH_PLACEHOLDER");
    assert_eq!(main.username, "USERNAME_PLACEHOLDER");
    assert_eq!(main.secret_env.as_deref(), Some("CORVETTE_CAM_FRONT"));
    let back = sample.cameras[1].source.as_ref().expect("back source");
    let sub = back.sub.as_ref().expect("back sub");
    assert_eq!(sub.secret_env.as_deref(), Some("CORVETTE_CAM_BACK"));
    assert!(
        !text.contains(SECRET_CANARY),
        "no credential value belongs in the sample"
    );
}

#[test]
fn a_camera_without_the_enabled_key_defaults_to_enabled() {
    let config =
        Config::from_toml(&camera_with("width = 640\nheight = 480\nfps = 5\n")).expect("loads");
    assert!(config.cameras[0].enabled, "absent means enabled");
}

#[test]
fn a_camera_marked_disabled_in_the_file_starts_disabled() {
    let config = Config::from_toml(&camera_with(
        "width = 640\nheight = 480\nfps = 5\nenabled = false\n",
    ))
    .expect("loads");
    assert!(!config.cameras[0].enabled);
    let value = config.to_value();
    let camera = &value["cameras"].as_array().expect("cameras")[0];
    assert_eq!(
        camera["enabled"],
        serde_json::Value::Bool(false),
        "false stays in the route view"
    );
}

#[test]
fn an_enabled_flag_that_is_not_a_boolean_is_refused() {
    let error = Config::from_toml(&camera_with(
        "width = 640\nheight = 480\nfps = 5\nenabled = \"off\"\n",
    ))
    .expect_err("refused");
    assert!(format!("{error:?}").contains("enabled"), "{error:?}");
}

#[test]
fn a_stream_takes_at_most_one_credential_and_refusals_never_quote_it() {
    let inline = format!("password = \"{SECRET_CANARY}\"");
    let file = format!("secret_file = \"{SECRET_CANARY}\"");
    let env = "secret_env = \"CAM_SECRET\"";
    for credential in [&inline, env, &file] {
        let streams = MAIN_FULL.replace("secret_env = \"CAM_SECRET\"", credential);
        Config::from_toml(&camera_source(&streams))
            .unwrap_or_else(|error| panic!("one credential in a stream: {error}"));
    }
    let both = [
        (format!("{inline}\n{env}"), "password, secret_env"),
        (format!("{file}\n{env}"), "secret_env, secret_file"),
        (format!("{inline}\n{file}"), "password, secret_file"),
        (
            format!("{inline}\n{file}\n{env}"),
            "password, secret_env, secret_file",
        ),
    ];
    for (credential, found) in both {
        let streams = MAIN_FULL.replace(env, &credential);
        let refusal = Config::from_toml(&camera_source(&streams)).expect_err("refused");
        assert_eq!(
            refusal.to_string(),
            format!(
                "camera front: source main: expected at most one of password, secret_env, secret_file, found {found}"
            )
        );
        assert!(
            !refusal.to_string().contains(SECRET_CANARY),
            "the refusal echoed the credential: {refusal}"
        );
    }
}

fn main_stream(streams: &str) -> Option<StreamSource> {
    let config = Config::from_toml(&camera_source(streams)).ok()?;
    let camera = config.cameras.first()?;
    camera.source.as_ref()?.main.clone()
}

fn stream_table(keys: &str) -> String {
    format!("[cameras.source.main]\n{keys}\n")
}

#[test]
fn a_url_stream_reads_as_the_same_parts_as_the_equivalent_field_form() {
    let cases = [
        (
            "url = \"rtsp://cam.test/live\"",
            "host = \"cam.test\"\npath = \"/live\"",
        ),
        ("url = \"rtsp://cam.test\"", "host = \"cam.test\""),
        (
            "url = \"rtsp://cam.test:8554/live\"",
            "host = \"cam.test\"\nport = 8554\npath = \"/live\"",
        ),
        (
            "url = \"rtsp://op:p%40ss@cam.test/live\"",
            "host = \"cam.test\"\npath = \"/live\"\nusername = \"op\"\npassword = \"p@ss\"",
        ),
        (
            "url = \"rtsp://cam.test/cam/realmonitor?channel=1&subtype=1\"",
            "host = \"cam.test\"\npath = \"/cam/realmonitor?channel=1&subtype=1\"",
        ),
        (
            "url = \"rtsp://user%40name@cam.test/live\"",
            "host = \"cam.test\"\npath = \"/live\"\nusername = \"user@name\"",
        ),
        (
            "url = \"rtsp://user:pa@ss@cam.test/live\"",
            "host = \"cam.test\"\npath = \"/live\"\nusername = \"user\"\npassword = \"pa@ss\"",
        ),
        (
            "url = \"rtsp://user@name@cam.test/live\"",
            "host = \"cam.test\"\npath = \"/live\"\nusername = \"user@name\"",
        ),
        (
            "url = \"rtsp://[::1]:554/live\"",
            "host = \"::1\"\nport = 554\npath = \"/live\"",
        ),
        (
            "url = \"rtsp://op:@cam.test/live\"",
            "host = \"cam.test\"\npath = \"/live\"\nusername = \"op\"\npassword = \"\"",
        ),
    ];
    for (url_form, field_form) in cases {
        let from_url = main_stream(&stream_table(url_form)).expect("main stream");
        let from_fields = main_stream(&stream_table(field_form)).expect("main stream");
        assert_eq!(from_url.host, from_fields.host, "{url_form}");
        assert_eq!(from_url.port, from_fields.port, "{url_form}");
        assert_eq!(from_url.path, from_fields.path, "{url_form}");
        assert_eq!(from_url.username, from_fields.username, "{url_form}");
        assert_eq!(from_url.password, from_fields.password, "{url_form}");
    }
}

#[test]
fn a_user_in_the_url_with_secret_env_is_the_password_free_form() {
    let main = main_stream(&stream_table(
        "url = \"rtsp://admin@cam.test/live\"\nsecret_env = \"CAM_SECRET\"",
    ))
    .expect("main stream");
    assert_eq!(main.username, "admin");
    assert_eq!(main.password, None);
    assert_eq!(main.secret_env.as_deref(), Some("CAM_SECRET"));
}

#[test]
fn a_url_beside_a_field_key_is_refused_naming_the_camera_and_keys() {
    for (field, value) in [
        ("host", "host = \"cam.test\""),
        ("port", "port = 554"),
        ("path", "path = \"/live\""),
        ("username", "username = \"op\""),
    ] {
        let streams = stream_table(&format!(
            "url = \"rtsp://op:{SECRET_URL_ENCODED}@cam.test/live\"\n{value}"
        ));
        let refusal = Config::from_toml(&camera_source(&streams)).expect_err("refused");
        assert_eq!(
            refusal.to_string(),
            format!(
                "camera front: source main: expected url or the field keys host, port, path, username, found url with {field}"
            )
        );
    }
}

#[test]
fn a_url_with_another_scheme_is_refused_naming_the_scheme_only() {
    for (url, want) in [
        (
            "rtsps://op:{SECRET_CANARY}@cam.test/live",
            "only the rtsp scheme is supported, found \"rtsps\"",
        ),
        (
            "http://op:{SECRET_CANARY}@cam.test/live",
            "only the rtsp scheme is supported, found \"http\"",
        ),
        ("cam.test/live", "expected a url with scheme rtsp"),
        ("rtsp:/live", "expected a url with scheme rtsp"),
    ] {
        let url = url.replace("{SECRET_CANARY}", SECRET_CANARY);
        let refusal = Config::from_toml(&camera_source(&stream_table(&format!("url = \"{url}\""))))
            .expect_err("refused");
        assert_eq!(
            refusal.to_string(),
            format!("camera front: source main: url: {want}")
        );
    }
}

#[test]
fn a_password_in_the_url_refuses_a_credential_key_beside_it() {
    for (key, value) in [
        ("password", SECRET_CANARY),
        ("secret_env", "CAM_SECRET"),
        ("secret_file", "/run/secrets/cam"),
    ] {
        let streams = stream_table(&format!(
            "url = \"rtsp://op:{SECRET_URL_ENCODED}@cam.test/live\"\n{key} = \"{value}\""
        ));
        let refusal = Config::from_toml(&camera_source(&streams)).expect_err("refused");
        assert_eq!(
            refusal.to_string(),
            format!("camera front: source main: expected one password, found the url and {key}")
        );
    }
}

#[test]
fn a_malformed_percent_escape_refuses_without_quoting_the_value() {
    for url in [
        "rtsp://op:canary%4@cam.test/live",
        "rtsp://op:canary%4Q@cam.test/live",
        "rtsp://op:%c3%28@cam.test/live",
        "rtsp://canary%zz@cam.test/live",
        "rtsp://canary?q@cam.test/live",
        "rtsp://canary/q@cam.test/live",
    ] {
        let refusal = Config::from_toml(&camera_source(&stream_table(&format!("url = \"{url}\""))))
            .expect_err("refused");
        assert_eq!(
            refusal.to_string(),
            "camera front: source main: url: expected the user and password percent-encoded"
        );
        assert!(
            !refusal.to_string().contains("canary"),
            "the refusal echoed the value: {refusal}"
        );
    }
}

#[test]
fn a_broken_url_host_or_port_refuses_naming_the_rule() {
    for (url, want) in [
        (
            "rtsp://::1/live",
            "expected one host; write an IPv6 address in brackets",
        ),
        ("rtsp://[::1/live", "expected a bracketed IPv6 host"),
        (
            "rtsp://[fe80%25eth0]:554/live",
            "expected a bracketed IPv6 host",
        ),
        ("rtsp://[::1]x/live", "expected only :port after the host"),
        (
            "rtsp://cam.test:abc/live",
            "expected a port of digits after the host",
        ),
        ("rtsp://cam.test:0/live", "expected a port within 1-65535"),
        (
            "rtsp://cam.test:70000/live",
            "expected a port within 1-65535",
        ),
        (
            "rtsp://cam.test/live#one",
            "expected a url without a fragment",
        ),
        ("rtsp:///live", "expected a host"),
    ] {
        let refusal = Config::from_toml(&camera_source(&stream_table(&format!("url = \"{url}\""))))
            .expect_err("refused");
        assert_eq!(
            refusal.to_string(),
            format!("camera front: source main: url: {want}")
        );
    }
}

#[test]
fn a_url_password_never_reaches_a_refusal_or_the_parsed_debug() {
    let config = Config::from_toml(&camera_source(&stream_table(&format!(
        "url = \"rtsp://op:{SECRET_URL_ENCODED}@cam.test:554/live\""
    ))))
    .expect("loads");
    let main = config.cameras[0]
        .source
        .as_ref()
        .expect("source parsed")
        .main
        .as_ref()
        .expect("main parsed");
    assert_eq!(main.password.as_deref(), Some(SECRET_CANARY));
    let shown = format!("{config:?}");
    assert!(
        !shown.contains(SECRET_CANARY),
        "the parsed config Debug carries the password"
    );
    assert!(
        !shown.contains("rtsp://"),
        "the parsed config Debug carries the url"
    );
    let refusal = Config::from_toml(&camera_source(&stream_table(&format!(
        "url = \"rtsp://op:{SECRET_URL_ENCODED}@cam.test/live\"\nusername = \"op\""
    ))))
    .expect_err("refused");
    assert!(!refusal.to_string().contains(SECRET_CANARY), "{refusal}");
    assert!(!refusal.to_string().contains("rtsp://"), "{refusal}");
}

#[test]
fn an_inline_password_and_a_secret_file_path_load_as_given() {
    let inline = MAIN_FULL.replace(
        "secret_env = \"CAM_SECRET\"",
        &format!("password = \"{SECRET_CANARY}\""),
    );
    let config = Config::from_toml(&camera_source(&inline)).expect("inline loads");
    let main = config.cameras[0]
        .source
        .as_ref()
        .expect("source")
        .main
        .as_ref()
        .expect("main");
    assert_eq!(main.password.as_deref(), Some(SECRET_CANARY));
    assert_eq!(main.secret_env, None);
    let path = MAIN_FULL.replace(
        "secret_env = \"CAM_SECRET\"",
        "secret_file = \"/run/secrets/cam_front\"",
    );
    let config = Config::from_toml(&camera_source(&path)).expect("file reference loads");
    let main = config.cameras[0]
        .source
        .as_ref()
        .expect("source")
        .main
        .as_ref()
        .expect("main");
    assert_eq!(main.secret_file.as_deref(), Some("/run/secrets/cam_front"));
    assert_eq!(main.password, None);
}

#[test]
fn an_enabled_camera_without_a_source_is_refused_by_name() {
    let old = "worker_socket = \"/s\"\nlabels = \"l.txt\"\ndeadline_ms = 100\n[[cameras]]\nname = \"front\"\nwidth = 640\nheight = 480\nfps = 5\n";
    let disabled = format!("{old}enabled = false\n");
    Config::from_toml(&disabled).expect("a disabled camera needs no source");
    let enabled = format!("{old}enabled = true\n");
    let refusal = Config::from_toml(&enabled).expect_err("refused");
    assert_eq!(refusal.to_string(), "camera front: source: missing");
    let refusal = Config::from_toml(old).expect_err("absent enabled is enabled");
    assert_eq!(refusal.to_string(), "camera front: source: missing");
    let with_source = format!("{old}[cameras.source.main]\nhost = \"cam.test\"\n");
    Config::from_toml(&with_source).expect("an enabled camera with a source loads");
}

#[test]
fn display_defaults_to_the_name_and_order_defaults_to_zero() {
    let config = Config::from_toml(MINIMAL_AREA).expect("loads");
    assert_eq!(config.cameras[0].display, "a");
    assert_eq!(config.cameras[0].order, 0);
    let set = MINIMAL_AREA.replace(
        "name = \"a\"",
        "name = \"a\"\ndisplay = \"Front door\"\norder = 3",
    );
    let config = Config::from_toml(&set).expect("loads");
    assert_eq!(config.cameras[0].display, "Front door");
    assert_eq!(config.cameras[0].order, 3);
    for (field, want) in [
        (
            "order = \"first\"",
            "cameras[0].order: expected an integer, found a string",
        ),
        (
            "display = 7",
            "cameras[0].display: expected a string, found an integer",
        ),
    ] {
        let text = MINIMAL_AREA.replace("fps = 5\n", &format!("fps = 5\n{field}\n"));
        let refusal = Config::from_toml(&text).expect_err("refused");
        assert_eq!(refusal.to_string(), want);
    }
}

#[test]
fn access_holds_a_roles_table_stored_verbatim() {
    let good = MINIMAL_AREA.replace(
        "deadline_ms = 100",
        "deadline_ms = 100\n[access]\nroles = { admin = [], viewer = [\"a\"] }",
    );
    let config = Config::from_toml(&good).expect("access loads");
    assert_eq!(
        config.access.expect("access stored").roles,
        serde_json::json!({"admin": [], "viewer": ["a"]})
    );
    for (table, want) in [
        ("[access]\nextra = 1\n", "access.extra: unknown key"),
        ("[access]\n", "access.roles: missing"),
        (
            "[access]\nroles = 1\n",
            "access.roles: expected a table, found an integer",
        ),
        (
            "[access]\nroles = { admin = 1 }\n",
            "access.roles.admin: expected an array of camera names",
        ),
        (
            "[access]\nroles = { admin = [1] }\n",
            "access.roles.admin: expected an array of camera names",
        ),
    ] {
        let text =
            MINIMAL_AREA.replace("deadline_ms = 100", &format!("deadline_ms = 100\n{table}"));
        let refusal = Config::from_toml(&text).expect_err("refused");
        assert_eq!(refusal.to_string(), want);
    }
}

#[test]
fn media_holds_three_optional_socket_address_binds() {
    let full = "[media]\nrtsp_bind = \"0.0.0.0:8554\"\nfmp4_ws_bind = \"127.0.0.1:8890\"\nhls_bind = \"[::1]:8891\"\n";
    let text = MINIMAL_AREA.replace("deadline_ms = 100", &format!("deadline_ms = 100\n{full}"));
    let config = Config::from_toml(&text).expect("all three binds load");
    let media = config.media.expect("media stored");
    assert_eq!(
        media.rtsp_bind,
        Some("0.0.0.0:8554".parse().expect("parses"))
    );
    assert_eq!(
        media.fmp4_ws_bind,
        Some("127.0.0.1:8890".parse().expect("parses"))
    );
    assert_eq!(media.hls_bind, Some("[::1]:8891".parse().expect("parses")));
    let one = MINIMAL_AREA.replace(
        "deadline_ms = 100",
        "deadline_ms = 100\n[media]\nhls_bind = \"127.0.0.1:8891\"\n",
    );
    let partial = Config::from_toml(&one).expect("one bind of three is enough");
    let media = partial.media.expect("media stored");
    assert_eq!(
        media.hls_bind,
        Some("127.0.0.1:8891".parse().expect("parses"))
    );
    assert_eq!(media.rtsp_bind, None);
    for (table, want) in [
        (
            "[media]\nrtsp_bind = \"cam:8554\"\n",
            "media.rtsp_bind: expected a socket address such as 0.0.0.0:8554",
        ),
        (
            "[media]\nrtsp_bind = 8554\n",
            "media.rtsp_bind: expected a socket address string, found an integer",
        ),
        ("[media]\nextra = 1\n", "media.extra: unknown key"),
    ] {
        let text =
            MINIMAL_AREA.replace("deadline_ms = 100", &format!("deadline_ms = 100\n{table}"));
        let refusal = Config::from_toml(&text).expect_err("refused");
        assert_eq!(refusal.to_string(), want);
    }
}

fn a_reserved_camera_tls_key_is_refused(key: &str) {
    let streams = MAIN_FULL.replace(
        "host = \"cam.example\"",
        &format!("host = \"cam.example\"\n{key} = \"x\""),
    );
    let message = match Config::from_toml(&camera_source(&streams)) {
        Err(refusal) => refusal.to_string(),
        Ok(_) => String::from("accepted"),
    };
    assert_eq!(
        message,
        format!("camera front: source main: {key}: reserved for camera TLS in a later release")
    );
}

#[test]
fn tls_fingerprint_is_reserved_for_a_later_release() {
    a_reserved_camera_tls_key_is_refused("tls_fingerprint");
}

#[test]
fn tls_ca_file_is_reserved_for_a_later_release() {
    a_reserved_camera_tls_key_is_refused("tls_ca_file");
}

#[test]
fn tls_verify_is_reserved_for_a_later_release() {
    a_reserved_camera_tls_key_is_refused("tls_verify");
}

#[test]
fn each_enabled_sourceless_camera_gets_its_own_named_violation() {
    let value = serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "deadline_ms": 100,
        "cameras": [
            {"name": "front", "width": 640, "height": 480, "fps": 5},
            {"name": "yard", "width": 640, "height": 480, "fps": 5, "enabled": false},
            {"name": "back", "width": 640, "height": 480, "fps": 5},
        ],
    });
    let violations = Config::validate_file_all(&value).expect_err("refused");
    let listed: Vec<(&str, &str)> = violations
        .iter()
        .map(|violation| (violation.path.as_str(), violation.rule.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("camera front: source", "missing"),
            ("camera back: source", "missing"),
        ]
    );
}

#[test]
fn a_wrong_type_credential_key_refuses_without_carrying_its_value() {
    let value = serde_json::json!({
        "worker_socket": "/s",
        "labels": "l.txt",
        "deadline_ms": 100,
        "cameras": [{
            "name": "front", "width": 640, "height": 480, "fps": 5,
            "source": {"main": {"host": "cam.example", "password": [SECRET_CANARY]}},
        }],
    });
    let violations = Config::validate_all(&value).expect_err("refused");
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].path, "camera front: source main: password");
    assert_eq!(violations[0].rule, "expected a string, found an array");
    assert_eq!(violations[0].found, None);
    assert!(
        !format!("{violations:?}").contains(SECRET_CANARY),
        "the violation carried the value: {violations:?}"
    );
}

#[test]
fn a_debug_dump_never_prints_an_inline_password() {
    let streams = MAIN_FULL.replace(
        "secret_env = \"CAM_SECRET\"",
        &format!("password = \"{SECRET_CANARY}\""),
    );
    let config = Config::from_toml(&camera_source(&streams)).expect("loads");
    assert!(
        !format!("{config:?}").contains(SECRET_CANARY),
        "a debug line echoed the password"
    );
    assert!(
        !format!("{config:#?}").contains(SECRET_CANARY),
        "an alternate-shape debug line echoed the password"
    );
}

#[test]
fn an_empty_camera_name_is_refused() {
    let text = MINIMAL_AREA.replace("name = \"a\"", "name = \"\"");
    let refusal = Config::from_toml(&text).expect_err("refused");
    assert_eq!(refusal.to_string(), "cameras[0].name: empty");
}

const MQTT_CANARY_HOST: &str = "broker.mqtt-canary.test";

fn mqtt_file(table: &str) -> String {
    MINIMAL_AREA.replace("deadline_ms = 100", &format!("deadline_ms = 100\n{table}"))
}

#[test]
fn mqtt_absent_means_no_table() {
    let config = Config::from_toml(MINIMAL_AREA).expect("loads");
    assert!(config.mqtt.is_none(), "absent table must stay absent");
}

#[test]
fn mqtt_defaults_hold_and_keys_still_validate_when_disabled() {
    let config = Config::from_toml(&mqtt_file("[mqtt]\nenabled = false\n")).expect("loads");
    let mqtt = config.mqtt.expect("table stored");
    assert!(!mqtt.enabled);
    assert_eq!(mqtt.host, None);
    assert_eq!(mqtt.port, DEFAULT_MQTT_PORT);
    assert_eq!(mqtt.prefix, "corvette");
    assert_eq!(mqtt.client_id, "corvette");
    assert_eq!(mqtt.discovery_prefix, "homeassistant");
    assert_eq!(mqtt.stats_interval, 60);
    assert_eq!(mqtt.event_qos, 0);
    assert_eq!(mqtt.still_interval_seconds, 10);
    assert!(!mqtt.commands);
    assert_eq!(mqtt.username, None);
    assert!(mqtt.tls.is_none());
    let refusal = Config::from_toml(&mqtt_file("[mqtt]\nenabled = false\nbogus = 1\n"))
        .expect_err("unknown key refuses even when disabled");
    assert_eq!(refusal.to_string(), "mqtt.bogus: unknown key");
}

#[test]
fn mqtt_still_interval_zero_loads_and_one_and_301_are_refused() {
    let config = Config::from_toml(&mqtt_file(
        "[mqtt]\nenabled = false\nstill_interval_seconds = 0\n",
    ))
    .expect("zero switches the still loop off");
    assert_eq!(config.mqtt.expect("table").still_interval_seconds, 0);
    let one = Config::from_toml(&mqtt_file(
        "[mqtt]\nenabled = false\nstill_interval_seconds = 1\n",
    ))
    .expect_err("one second sits between off and the floor");
    assert_eq!(
        one.to_string(),
        "mqtt.still_interval_seconds: expected 0 (off) or 2-300, found 1"
    );
    let high = Config::from_toml(&mqtt_file(
        "[mqtt]\nenabled = false\nstill_interval_seconds = 301\n",
    ))
    .expect_err("301 passes the ceiling");
    assert_eq!(
        high.to_string(),
        "mqtt.still_interval_seconds: expected 0 (off) or 2-300, found 301"
    );
}

#[test]
fn mqtt_full_table_loads_with_its_tls_pair() {
    let table = format!(
        "[mqtt]\nenabled = true\nhost = \"{MQTT_CANARY_HOST}\"\nport = 8883\nprefix = \"home\"\nclient_id = \"nvr\"\nusername = \"ops\"\npassword = \"{SECRET_CANARY}\"\ncommands = true\ndiscovery_prefix = \"hass\"\nstats_interval = 30\nevent_qos = 1\n\n[mqtt.tls]\nca_file = \"/ca.pem\"\nclient_cert = \"/c.pem\"\nclient_key = \"/k.pem\"\n"
    );
    let config = Config::from_toml(&mqtt_file(&table)).expect("loads");
    let mqtt = config.mqtt.expect("stored");
    assert!(mqtt.enabled);
    assert_eq!(mqtt.host.as_deref(), Some(MQTT_CANARY_HOST));
    assert_eq!(mqtt.port, 8883);
    assert_eq!(mqtt.prefix, "home");
    assert_eq!(mqtt.client_id, "nvr");
    assert_eq!(mqtt.username.as_deref(), Some("ops"));
    assert_eq!(mqtt.password.as_deref(), Some(SECRET_CANARY));
    assert!(mqtt.commands);
    assert_eq!(mqtt.discovery_prefix, "hass");
    assert_eq!(mqtt.stats_interval, 30);
    assert_eq!(mqtt.event_qos, 1);
    let tls = mqtt.tls.expect("tls stored");
    assert_eq!(tls.ca_file.as_deref(), Some("/ca.pem"));
    assert_eq!(tls.client_cert.as_deref(), Some("/c.pem"));
    assert_eq!(tls.client_key.as_deref(), Some("/k.pem"));
}

#[test]
fn max_snapshot_bytes_defaults_and_accepts_its_bounds() {
    let config = Config::from_toml(&mqtt_file("[mqtt]\n")).expect("loads");
    assert_eq!(
        config.mqtt.expect("stored").max_snapshot_bytes,
        DEFAULT_MQTT_MAX_SNAPSHOT_BYTES
    );
    for value in [MIN_MQTT_MAX_SNAPSHOT_BYTES, MAX_MQTT_MAX_SNAPSHOT_BYTES] {
        let table = format!("[mqtt]\nmax_snapshot_bytes = {value}\n");
        let loaded = Config::from_toml(&mqtt_file(&table)).expect("in range loads");
        assert_eq!(loaded.mqtt.expect("stored").max_snapshot_bytes, value);
    }
}

#[test]
fn mqtt_refusals_name_the_key_once_and_never_a_value() {
    let canary_fill = format!(
        "enabled = true\nhost = \"{MQTT_CANARY_HOST}\"\nusername = \"ops\"\npassword = \"{SECRET_CANARY}\"\n"
    );
    let rows: [(&str, &str); 21] = [
        (
            "[mqtt]\nenabled = true\n",
            "mqtt.host: required when mqtt is enabled",
        ),
        ("[mqtt]\nhost = \"\"\n", "mqtt.host: empty"),
        (
            &format!("[mqtt]\n{canary_fill}secret_env = \"VAR\"\n"),
            "mqtt: expected at most one of password, secret_env, secret_file, found password, secret_env",
        ),
        (
            &format!("[mqtt]\nhost = \"{MQTT_CANARY_HOST}\"\npassword = \"{SECRET_CANARY}\"\n"),
            "mqtt.password: requires mqtt.username to be set",
        ),
        (
            "[mqtt]\nhost = \"broker.test\"\nsecret_env = \"VAR\"\n",
            "mqtt.secret_env: requires mqtt.username to be set",
        ),
        (
            "[mqtt]\n[mqtt.tls]\nclient_cert = \"/c.pem\"\n",
            "mqtt.tls.client_cert: expected client_key beside client_cert",
        ),
        (
            "[mqtt]\n[mqtt.tls]\nclient_key = \"/k.pem\"\n",
            "mqtt.tls.client_key: expected client_cert beside client_key",
        ),
        ("[mqtt]\nport = 0\n", "mqtt.port: 0 is below 1"),
        ("[mqtt]\nport = 65536\n", "mqtt.port: 65536 is above 65535"),
        (
            "[mqtt]\nevent_qos = 2\n",
            "mqtt.event_qos: expected 0 or 1, found 2",
        ),
        (
            "[mqtt]\nprefix = \"\"\n",
            "mqtt.prefix: expected a topic root: not empty, without + # or NUL, without a leading, trailing or doubled /",
        ),
        (
            "[mqtt]\nprefix = \"a+b\"\n",
            "mqtt.prefix: expected a topic root: not empty, without + # or NUL, without a leading, trailing or doubled /",
        ),
        (
            "[mqtt]\ndiscovery_prefix = \"ha/\"\n",
            "mqtt.discovery_prefix: expected a topic root: not empty, without + # or NUL, without a leading, trailing or doubled /",
        ),
        (
            "[mqtt]\nprefix = \"a//b\"\n",
            "mqtt.prefix: expected a topic root: not empty, without + # or NUL, without a leading, trailing or doubled /",
        ),
        (
            "[mqtt]\ndiscovery_prefix = \"a//b\"\n",
            "mqtt.discovery_prefix: expected a topic root: not empty, without + # or NUL, without a leading, trailing or doubled /",
        ),
        (
            "[mqtt]\nstats_interval = 0\n",
            "mqtt.stats_interval: 0 is below 1",
        ),
        (
            "[mqtt]\nprefix = \"/root\"\n",
            "mqtt.prefix: expected a topic root: not empty, without + # or NUL, without a leading, trailing or doubled /",
        ),
        ("mqtt = \"x\"", "mqtt: expected a table, found a string"),
        (
            "[mqtt]\nclient_id = 5\n",
            "mqtt.client_id: expected a string, found an integer",
        ),
        (
            "[mqtt]\nusername = 5\n",
            "mqtt.username: expected a string, found an integer",
        ),
        (
            "[mqtt]\ncommands = \"yes\"\n",
            "mqtt.commands: expected a boolean, found a string",
        ),
    ];
    for (table, want) in rows {
        let text = mqtt_file(table);
        let violations = Config::validate_file_text(&text).expect_err("refused");
        assert_eq!(violations.len(), 1, "{table:?} gave {violations:?}");
        let refusal = format!("{}: {}", violations[0].path, violations[0].rule);
        assert_eq!(refusal, want);
        let dumped = format!("{violations:?}");
        assert!(
            !dumped.contains(SECRET_CANARY) && !dumped.contains(MQTT_CANARY_HOST),
            "a refusal carried a value: {dumped}"
        );
    }
}

#[test]
fn max_snapshot_bytes_refusals_name_the_key_and_never_echo_a_string() {
    let rows: [(&str, &str); 6] = [
        (
            "[mqtt]\nmax_snapshot_bytes = 0\n",
            "mqtt.max_snapshot_bytes: 0 is below 1024",
        ),
        (
            "[mqtt]\nmax_snapshot_bytes = 1023\n",
            "mqtt.max_snapshot_bytes: 1023 is below 1024",
        ),
        (
            "[mqtt]\nmax_snapshot_bytes = -5\n",
            "mqtt.max_snapshot_bytes: -5 is below 1024",
        ),
        (
            "[mqtt]\nmax_snapshot_bytes = 16777217\n",
            "mqtt.max_snapshot_bytes: 16777217 is above 16777216",
        ),
        (
            "[mqtt]\nmax_snapshot_bytes = \"sekret9snapfound\"\n",
            "mqtt.max_snapshot_bytes: expected an integer, found a string",
        ),
        (
            "[mqtt]\nmax_snapshot_bytes = 1048576.5\n",
            "mqtt.max_snapshot_bytes: expected an integer, found a float",
        ),
    ];
    for (table, want) in rows {
        let refusal = Config::from_toml(&mqtt_file(table)).expect_err("refused");
        assert_eq!(refusal.to_string(), want);
        assert!(
            !refusal.to_string().contains("sekret9snapfound"),
            "the refusal echoed the string: {refusal}"
        );
    }
}

#[test]
fn mqtt_debug_never_prints_the_inline_password() {
    let table = format!(
        "[mqtt]\nenabled = true\nhost = \"{MQTT_CANARY_HOST}\"\nusername = \"ops\"\npassword = \"{SECRET_CANARY}\"\n"
    );
    let config = Config::from_toml(&mqtt_file(&table)).expect("loads");
    let mqtt = config.mqtt.as_ref().expect("stored");
    for dump in [
        format!("{config:?}"),
        format!("{config:#?}"),
        format!("{mqtt:?}"),
    ] {
        assert!(
            !dump.contains(SECRET_CANARY),
            "a debug line echoed the password: {dump}"
        );
    }
}

#[test]
fn commands_without_login_is_true_only_for_commands_and_no_login() {
    let config =
        Config::from_toml(&mqtt_file("[mqtt]\ncommands = true\nhost = \"b\"\n")).expect("loads");
    assert!(config.mqtt.expect("stored").commands_without_login());
    let config = Config::from_toml(&mqtt_file(
        "[mqtt]\ncommands = true\nhost = \"b\"\nusername = \"ops\"\n",
    ))
    .expect("loads");
    assert!(!config.mqtt.expect("stored").commands_without_login());
    let config = Config::from_toml(&mqtt_file("[mqtt]\nhost = \"b\"\n")).expect("loads");
    assert!(!config.mqtt.expect("stored").commands_without_login());
}

#[test]
fn a_camera_review_table_with_the_known_keys_validates() {
    let text = camera_with(
        "width = 640\nheight = 480\nfps = 5\n\n[cameras.review]\nalert_labels = [\"person\"]\ndetection_labels = [\"cat\"]\nalert_seconds = 10\ndetection_seconds = 12\nstationary_seconds = 20\n",
    );
    Config::from_toml(&text).expect("the review table validates");
}

#[test]
fn an_unknown_key_inside_a_camera_review_table_is_refused_by_name() {
    let text =
        camera_with("width = 640\nheight = 480\nfps = 5\n\n[cameras.review]\nalert_secondz = 10\n");
    let refusal = Config::from_toml(&text).expect_err("refused");
    assert_eq!(
        refusal.to_string(),
        "cameras[0].review.alert_secondz: unknown key"
    );
}

#[test]
fn review_alert_labels_default_and_override_parse() {
    let defaults = Config::from_toml(&camera_with("width = 640\nheight = 480\nfps = 5\n"))
        .expect("a camera without a review table loads");
    assert_eq!(
        defaults.cameras[0].alert_labels,
        vec!["person".to_owned(), "car".to_owned()],
        "the default is the same literal the bridge parser pins"
    );
    let overridden = Config::from_toml(&camera_with(
        "width = 640\nheight = 480\nfps = 5\n\n[cameras.review]\nalert_labels = [\"person\", \"dog\"]\n",
    ))
    .expect("the review override loads");
    assert_eq!(
        overridden.cameras[0].alert_labels,
        vec!["person".to_owned(), "dog".to_owned()]
    );
}

const WEB_SITE_ROOT_RULE: &str = "web.public_url: expected an absolute http or https URL with a host, no path, query, fragment or trailing slash";

fn web_file(table: &str) -> String {
    MINIMAL_AREA.replace("deadline_ms = 100", &format!("deadline_ms = 100\n{table}"))
}

#[test]
fn web_absent_means_no_table() {
    let config = Config::from_toml(MINIMAL_AREA).expect("loads");
    assert!(config.web.is_none(), "absent table must stay absent");
}

#[test]
fn web_accepts_site_root_addresses() {
    for url in [
        "https://nvr.example.com",
        "http://192.168.1.5:8080",
        "https://[::1]:8443",
    ] {
        let text = web_file(&format!("[web]\npublic_url = \"{url}\"\n"));
        let config = Config::from_toml(&text).expect("loads");
        assert_eq!(config.web.expect("table stored").public_url, url);
    }
}

#[test]
fn web_refusals_name_the_key_and_quote_no_text() {
    for value in [
        "nvr.example.com",
        "ftp://x",
        "https://",
        "https://x/",
        "https://x/path",
        "https://x?q=1",
        "https://x#f",
        "https://u@x",
        "https://x y",
        "",
    ] {
        let text = web_file(&format!("[web]\npublic_url = \"{value}\"\n"));
        let refusal = Config::from_toml(&text).expect_err("refused");
        assert_eq!(refusal.to_string(), WEB_SITE_ROOT_RULE);
        if !value.is_empty() {
            assert!(
                !refusal.to_string().contains(value),
                "the message must quote no found text: {value}"
            );
        }
    }
    let integer = Config::from_toml(&web_file("[web]\npublic_url = 42\n")).expect_err("refused");
    assert_eq!(
        integer.to_string(),
        "web.public_url: expected a string, found an integer"
    );
}

#[test]
fn web_unknown_key_and_missing_public_url_are_refused() {
    let unknown = Config::from_toml(&web_file("[web]\npublic_url = \"https://x\"\nbogus = 1\n"))
        .expect_err("refused");
    assert_eq!(unknown.to_string(), "web.bogus: unknown key");
    let missing = Config::from_toml(&web_file("[web]\n")).expect_err("refused");
    assert_eq!(missing.to_string(), "web.public_url: missing");
}

#[test]
fn web_refusal_never_quotes_a_canary_value() {
    let canary = "https://canary.example.com/path";
    let text = web_file(&format!("[web]\npublic_url = \"{canary}\"\n"));
    let refusal = Config::from_toml(&text).expect_err("refused");
    assert_eq!(refusal.to_string(), WEB_SITE_ROOT_RULE);
    assert!(
        !refusal.to_string().contains("canary"),
        "the message must carry no found text"
    );
}

fn log_file(table: &str) -> String {
    MINIMAL_AREA.replace("deadline_ms = 100", &format!("deadline_ms = 100\n{table}"))
}

fn level_of(config: &Config, wanted: Component) -> Option<Level> {
    config
        .log
        .levels
        .iter()
        .find(|(component, _)| *component == wanted)
        .map(|(_, level)| *level)
}

#[test]
fn log_absent_resolves_every_component_to_info() {
    let config = Config::from_toml(MINIMAL_AREA).expect("loads");
    assert_eq!(config.log.default_level, Level::Info);
    assert_eq!(config.log.levels.len(), 15);
    assert!(
        config
            .log
            .levels
            .iter()
            .all(|(_, level)| *level == Level::Info)
    );
}

#[test]
fn log_level_key_sets_every_component() {
    let config = Config::from_toml(&log_file("[log]\nlevel = \"error\"\n")).expect("loads");
    assert_eq!(config.log.default_level, Level::Error);
    assert_eq!(
        level_of(&config, Component::Nvr).expect("component present"),
        Level::Error
    );
    assert!(
        config
            .log
            .levels
            .iter()
            .all(|(_, level)| *level == Level::Error)
    );
}

#[test]
fn log_component_key_overrides_the_default() {
    let text = log_file("[log]\nlevel = \"error\"\nrecorder = \"debug\"\n");
    let config = Config::from_toml(&text).expect("loads");
    assert_eq!(
        level_of(&config, Component::Recorder).expect("component present"),
        Level::Debug
    );
    assert_eq!(
        level_of(&config, Component::Nvr).expect("component present"),
        Level::Error
    );
}

#[test]
fn log_refusals_name_the_key_and_echo_no_value() {
    let canary = "caNary-7f3a";
    for (table, want) in [
        (
            format!("[log]\nbogus = \"{canary}\"\n"),
            "log.bogus: unknown key",
        ),
        (
            format!("[log]\nlevel = \"{canary}\"\n"),
            "log.level: unknown log level name",
        ),
        (
            format!("[log]\nrecorder = \"{canary}\"\n"),
            "log.recorder: unknown log level name",
        ),
        (
            "[log]\nlevel = 42\n".to_owned(),
            "log.level: expected a string, found an integer",
        ),
    ] {
        let refusal = Config::from_toml(&log_file(&table)).expect_err("refused");
        assert_eq!(refusal.to_string(), want);
        assert!(
            !refusal.to_string().contains(canary),
            "the message must echo no value: {want}"
        );
    }
}

fn camera_with_objects(table: &str) -> String {
    format!(
        r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
name = "a"
width = 640
height = 480
fps = 5

{table}[cameras.source.main]
host = "cam.test"
"#
    )
}

#[test]
fn objects_track_defaults_to_person_when_the_table_is_absent() {
    let config =
        Config::from_toml(&camera_with("width = 640\nheight = 480\nfps = 5\n")).expect("loads");
    assert_eq!(config.cameras[0].track, ["person"]);
}

#[test]
fn track_lists_are_parsed_per_camera() {
    const TWO_TRACKED: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[[cameras]]
name = "back"
width = 704
height = 576
fps = 5
enabled = false

[cameras.objects]
track = ["person", "dog", "cat"]

[[cameras]]
name = "front"
width = 640
height = 480
fps = 2
enabled = false
"#;
    let config = Config::from_toml(TWO_TRACKED).expect("loads");
    assert_eq!(config.cameras[0].track, ["person", "dog", "cat"]);
    assert_eq!(config.cameras[1].track, ["person"]);
    let value = config.to_value();
    let cameras = value["cameras"].as_array().expect("cameras");
    assert_eq!(
        cameras[0]["objects"]["track"],
        serde_json::json!(["person", "dog", "cat"]),
        "the track list stays in the served view"
    );
    assert_eq!(
        cameras[1]["objects"]["track"],
        serde_json::json!(["person"]),
        "the default stays in the served view"
    );
}

#[test]
fn track_refuses_a_bare_name_an_empty_list_and_a_duplicate() {
    let cases = [
        (
            "[cameras.objects]\ntrack = \"person\"\n",
            "cameras[0].objects.track: expected an array, found a string",
        ),
        (
            "[cameras.objects]\ntrack = []\n",
            "cameras[0].objects.track: expected at least 1 class name, found 0",
        ),
        (
            "[cameras.objects]\ntrack = [\"person\", \"person\"]\n",
            "cameras[0].objects.track[1]: duplicate track name \"person\"",
        ),
    ];
    for (table, want) in cases {
        let error = Config::from_toml(&camera_with_objects(table)).expect_err("refused");
        assert_eq!(error.to_string(), want);
    }
}

#[test]
fn track_refuses_a_name_that_is_not_a_lowercase_slug() {
    let want = "cameras[0].objects.track[0]: expected a slug: lower-case letters, digits, - and _, first a letter or digit, 1 to 64 characters";
    for name in ["Person", "Big Dog", "dog!", ""] {
        let table = format!("[cameras.objects]\ntrack = [\"{name}\"]\n");
        let error = Config::from_toml(&camera_with_objects(&table)).expect_err("refused");
        assert_eq!(error.to_string(), want);
    }
}

#[test]
fn objects_requires_track_when_present() {
    let error =
        Config::from_toml(&camera_with_objects("[cameras.objects]\n")).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].objects.track: missing");
}

#[test]
fn unknown_key_inside_objects_is_refused() {
    let table = "[cameras.objects]\ntrack = [\"person\"]\nextra = 1\n";
    let error = Config::from_toml(&camera_with_objects(table)).expect_err("refused");
    assert_eq!(error.to_string(), "cameras[0].objects.extra: unknown key");
}

#[test]
fn an_objects_camera_survives_the_validate_all_path() {
    let tracked = one_camera(&serde_json::json!({"objects": {"track": ["person", "dog"]}}));
    let config = Config::validate_all(&tracked).expect("valid");
    assert_eq!(config.cameras[0].track, ["person", "dog"]);
    let bare = one_camera(&serde_json::json!({"objects": {"track": "person"}}));
    let refusal = Config::validate_all(&bare).expect_err("refused");
    assert_eq!(refusal.len(), 1);
    assert_eq!(refusal[0].path, "cameras[0].objects.track");
    assert_eq!(refusal[0].rule, "expected an array, found a string");
}

#[test]
fn an_out_of_range_a_wrong_typed_and_a_missing_stream_table_are_each_refused() {
    let out_of_range =
        Config::from_toml(&MINIMAL_AREA.replace("deadline_ms = 100", "deadline_ms = 600001"))
            .expect_err("a deadline above the bound is refused");
    assert_eq!(
        out_of_range.to_string(),
        "deadline_ms: 600001 is above 600000"
    );
    let wrong_typed =
        Config::from_toml(&MINIMAL_AREA.replace("deadline_ms = 100", "deadline_ms = \"fast\""))
            .expect_err("text where an integer belongs is refused");
    assert_eq!(
        wrong_typed.to_string(),
        "deadline_ms: expected an integer, found a string"
    );
    let missing_stream = Config::from_toml(&camera_source("[cameras.source]\n"))
        .expect_err("a source table naming no stream is refused");
    assert_eq!(
        missing_stream.to_string(),
        "camera front: source: expected main or sub"
    );
}

#[test]
fn a_syntax_error_on_a_later_line_names_that_line() {
    let text = MINIMAL_AREA.replace(
        "deadline_ms = 100",
        "deadline_ms = 100
labels = /bad",
    );
    let refusal = Config::from_toml(&text).expect_err("a bare path is a syntax error");
    assert!(
        refusal.to_string().starts_with("toml line 4 column"),
        "the syntax error names its line: {refusal}"
    );
}

#[test]
fn a_public_url_of_an_ipv6_literal_with_a_port_is_the_site_root() {
    let config = Config::from_toml(&web_file("[web]\npublic_url = \"https://[::1]:8080\"\n"))
        .expect("an ipv6 literal with a port is the site root");
    assert!(config.web.is_some());
    let refusal = Config::from_toml(&web_file("[web]\npublic_url = \"https://[::1]:8080/x\"\n"))
        .expect_err("a trailing path is not the site root");
    assert_eq!(refusal.to_string(), WEB_SITE_ROOT_RULE);
}
