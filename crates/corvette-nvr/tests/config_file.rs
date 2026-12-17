use corvette_nvr::detect::{Area, Config, ConfigError, DEFAULT_PAD_PIXELS, render};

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

[cameras.source.main]
host = "cam.test"
"#;

const COMMENTED: &str = r#"# Detection settings for the house, edited by hand.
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
# confirm level
confirm_threshold = 0.7
enabled = false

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

[cameras.source.main]
host = "cam.test"
"#;

const NO_DEFAULTS: &str = r#"worker_socket = "/s"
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

[cameras.source.main]
host = "cam.test"
"#;

const KEY_ORDER: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100
[[cameras]]
fps = 5
enabled = false
# above name
name = "a"
height = 480
width = 640
"#;

const FILE_ONLY_TABLES: &str = r#"# house file, edited by hand
worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[access]
roles = { admin = [] }

# the front door camera
[[cameras]]
name = "front"
width = 640
height = 480
fps = 5

[cameras.source.main]
host = "front.test"
password = "sekret-front"

# the back yard camera
[[cameras]]
name = "back"
width = 704
height = 576
fps = 5
enabled = false

[cameras.area]
name = "Back-Detection-Area"
polygon = [[0.04, 0.43], [0.53, 0.25], [0.85, 0.38]]

[cameras.source]
[cameras.source.main]
host = "back.test"
[cameras.source.sub]
host = "back-sub.test"

[media]
hls_bind = "0.0.0.0:8891"
"#;

#[test]
fn reordering_keeps_each_camera_source_area_comment_and_credential() {
    let mut config = Config::from_toml(FILE_ONLY_TABLES).expect("loads");
    config.cameras.swap(0, 1);
    let out = render(Some(FILE_ONLY_TABLES), &config).expect("renders");
    assert!(
        out.contains("password = \"sekret-front\""),
        "inline password rewritten:\n{out}"
    );
    for comment in [
        "# house file, edited by hand",
        "# the front door camera",
        "# the back yard camera",
    ] {
        assert!(out.contains(comment), "comment lost: {comment}\n{out}");
    }
    assert!(out.contains("[access]"), "access table lost:\n{out}");
    assert!(out.contains("[media]"), "media table lost:\n{out}");
    let reloaded = Config::from_toml(&out).expect("reloads");
    assert_eq!(reloaded.to_value(), config.to_value());
    let by_name = |name: &str| {
        reloaded
            .cameras
            .iter()
            .find(|camera| camera.name == name)
            .expect("camera present")
    };
    let front = by_name("front");
    assert_eq!(
        front
            .source
            .as_ref()
            .expect("front source")
            .main
            .as_ref()
            .expect("main source")
            .host,
        "front.test"
    );
    assert_eq!(
        front
            .source
            .as_ref()
            .expect("front source")
            .main
            .as_ref()
            .expect("main source")
            .password
            .as_deref(),
        Some("sekret-front")
    );
    let back = by_name("back");
    assert_eq!(
        back.source
            .as_ref()
            .expect("back source")
            .main
            .as_ref()
            .expect("main source")
            .host,
        "back.test"
    );
    assert_eq!(
        back.source
            .as_ref()
            .expect("back source")
            .sub
            .as_ref()
            .expect("sub source")
            .host,
        "back-sub.test"
    );
    assert_eq!(
        back.area.as_ref().expect("back area").name,
        "Back-Detection-Area"
    );
    let rerendered = render(Some(&out), &config).expect("renders again");
    assert_eq!(
        rerendered, out,
        "rendering is not a fixed point:\n{out}\n{rerendered}"
    );
}

#[test]
fn fresh_render_round_trips_to_the_same_value() {
    let mut config = Config::from_toml(TWO_CAMERAS).expect("loads");
    // A fresh render cannot write stream sources; disabled cameras keep the reload file-legal.
    config
        .cameras
        .iter_mut()
        .for_each(|camera| camera.enabled = false);
    let out = render(None, &config).expect("renders");
    let again = Config::from_toml(&out).expect("reloads");
    assert_eq!(again.to_value(), config.to_value());
}

#[test]
fn unchanged_render_is_byte_identical_after_one_newline() {
    let config = Config::from_toml(TWO_CAMERAS).expect("loads");
    assert_eq!(
        render(Some(TWO_CAMERAS), &config).expect("renders"),
        TWO_CAMERAS
    );
    let stripped = TWO_CAMERAS.trim_end_matches('\n');
    assert_eq!(
        render(Some(stripped), &config).expect("renders"),
        TWO_CAMERAS
    );
    let padded = format!("{TWO_CAMERAS}\n\n\n");
    assert_eq!(
        render(Some(&padded), &config).expect("renders"),
        TWO_CAMERAS
    );
    let out = render(Some(TWO_CAMERAS), &config).expect("renders");
    assert!(
        out.contains("fps = 5 # five frames a second"),
        "unchanged trailing comment lost:\n{out}"
    );
    assert!(
        out.contains("[[0.04, 0.43]"),
        "unchanged number format changed:\n{out}"
    );
}

#[test]
fn rendering_the_output_again_changes_nothing() {
    let config = Config::from_toml(TWO_CAMERAS).expect("loads");
    for first in [
        render(None, &config),
        render(Some(TWO_CAMERAS), &config),
        render(Some(TWO_CAMERAS.trim_end_matches('\n')), &config),
        render(Some(&format!("{TWO_CAMERAS}\n\n\n")), &config),
    ] {
        let out = first.expect("renders");
        assert_eq!(render(Some(&out), &config).expect("renders"), out);
    }
}

#[test]
fn rewriting_a_camera_keeps_comments_elsewhere() {
    let mut config = Config::from_toml(COMMENTED).expect("loads");
    config.cameras[0].width = 800;
    config.cameras[0].fps = 9;
    config.cameras[0].area.as_mut().expect("has area").polygon =
        vec![(0.0, 0.0), (1.0, 0.5), (0.5, 1.0)];
    config.cameras[1].area = Some(Area {
        name: "Front-Door".to_owned(),
        polygon: vec![(0.1, 0.2), (0.3, 0.4), (0.5, 0.6)],
        pad_pixels: DEFAULT_PAD_PIXELS,
    });
    let out = render(Some(COMMENTED), &config).expect("renders");
    assert_eq!(
        Config::from_toml(&out).expect("reloads").to_value(),
        config.to_value()
    );
    for comment in [
        "# Detection settings for the house, edited by hand.",
        "# the back yard camera",
        "# the front door camera",
        "# confirm level",
        "# detect rate",
    ] {
        assert!(out.contains(comment), "comment lost: {comment}\n{out}");
    }
    assert!(out.contains("width = 800"), "changed width missing:\n{out}");
    assert!(out.contains("fps = 9"), "changed fps missing:\n{out}");
    assert!(
        out.contains("1.0, 0.5"),
        "float not written with decimal point:\n{out}"
    );
    assert!(out.contains("Front-Door"), "added area missing:\n{out}");
}

#[test]
fn removing_a_camera_keeps_the_survivor_and_its_comments() {
    let mut config = Config::from_toml(TWO_CAMERAS).expect("loads");
    config.cameras.remove(0);
    let out = render(Some(TWO_CAMERAS), &config).expect("renders");
    assert!(
        !out.contains("back"),
        "removed camera still present:\n{out}"
    );
    assert!(
        out.contains("# the front door camera"),
        "survivor comment lost:\n{out}"
    );
    assert!(out.contains("name = \"front\""), "survivor lost:\n{out}");
}

#[test]
fn cameras_follow_the_submitted_order_when_one_is_added() {
    let mut config = Config::from_toml(TWO_CAMERAS).expect("loads");
    let mut side = config.cameras[0].clone();
    side.name = "side".to_owned();
    config.cameras.push(side);
    let out = render(Some(TWO_CAMERAS), &config).expect("renders");
    let back = out.find("back").expect("back present");
    let front = out.find("front").expect("front present");
    let new = out.find("side").expect("side present");
    assert!(back < front && front < new, "submitted order lost:\n{out}");
    assert!(
        out.contains("# the back yard camera"),
        "survivor comment lost:\n{out}"
    );
    assert_eq!(
        Config::from_toml(&out).expect("reloads").to_value(),
        config.to_value()
    );
}

#[test]
fn cameras_follow_the_submitted_order_when_reordered() {
    let mut config = Config::from_toml(TWO_CAMERAS).expect("loads");
    config.cameras.swap(0, 1);
    let out = render(Some(TWO_CAMERAS), &config).expect("renders");
    let front = out.find("name = \"front\"").expect("front present");
    let back = out.find("name = \"back\"").expect("back present");
    assert!(front < back, "submitted order lost:\n{out}");
    assert!(
        out.find("# the front door camera").expect("front comment") < front,
        "comment left its camera:\n{out}"
    );
    assert!(
        out.contains("# the back yard camera"),
        "survivor comment lost:\n{out}"
    );
}

#[test]
fn defaults_omitted_by_the_file_stay_omitted() {
    let config = Config::from_toml(NO_DEFAULTS).expect("loads");
    let out = render(Some(NO_DEFAULTS), &config).expect("renders");
    assert!(
        !out.contains("confirm_threshold"),
        "default materialised:\n{out}"
    );
    assert!(!out.contains("pad_pixels"), "default materialised:\n{out}");
    assert!(!out.contains("track"), "default materialised:\n{out}");
}

#[test]
fn an_explicit_default_stays_written() {
    let config = Config::from_toml(TWO_CAMERAS).expect("loads");
    let out = render(Some(TWO_CAMERAS), &config).expect("renders");
    assert!(
        out.contains("confirm_threshold = 0.7"),
        "explicit default lost:\n{out}"
    );
    assert!(
        out.contains("pad_pixels = 16"),
        "explicit default lost:\n{out}"
    );
}

#[test]
fn camera_keys_come_out_in_declared_order_with_comments() {
    let config = Config::from_toml(KEY_ORDER).expect("loads");
    let out = render(Some(KEY_ORDER), &config).expect("renders");
    let mut last = 0;
    for key in ["name = ", "width = ", "height = ", "fps = "] {
        let found = out.find(key).expect("key present");
        assert!(found >= last, "keys not in declared order:\n{out}");
        last = found;
    }
    assert!(
        out.contains("# above name\nname = "),
        "comment lost its key:\n{out}"
    );
}

#[test]
fn unparseable_existing_text_returns_a_syntax_error() {
    let config = Config::from_toml(NO_DEFAULTS).expect("loads");
    let error = render(Some("this is = = not toml"), &config).expect_err("fails");
    assert!(
        matches!(error, ConfigError::Syntax { .. }),
        "not a syntax error: {error}"
    );
}

const ROOT_AFTER_CAMERA: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[media]
hls_bind = "0.0.0.0:8891"

# the front door camera
[[cameras]]
name = "front"
width = 640
height = 480
fps = 5

[cameras.source.main]
host = "front.test"

[access]
roles = { admin = [] }
"#;

#[test]
fn root_tables_render_ahead_of_the_camera_blocks_and_the_render_is_a_fixed_point() {
    let config = Config::from_toml(ROOT_AFTER_CAMERA).expect("loads");
    let out = render(Some(ROOT_AFTER_CAMERA), &config).expect("renders");
    let access = out.find("[access]").expect("access present");
    let media = out.find("[media]").expect("media present");
    let cameras = out.find("[[cameras]]").expect("cameras present");
    assert!(
        access < media && media < cameras,
        "root tables not ahead of the camera blocks:\n{out}"
    );
    assert_eq!(
        Config::from_toml(&out).expect("reloads").to_value(),
        config.to_value()
    );
    let again = render(Some(&out), &config).expect("renders again");
    assert_eq!(
        again, out,
        "rendering is not a fixed point:\n{out}\n{again}"
    );
}

#[test]
fn adding_a_camera_keeps_every_inline_password_byte_exact() {
    let mut config = Config::from_toml(FILE_ONLY_TABLES).expect("loads");
    let mut side = config.cameras[0].clone();
    side.name = "side".to_owned();
    side.enabled = false;
    side.source = None;
    config.cameras.push(side);
    let out = render(Some(FILE_ONLY_TABLES), &config).expect("renders");
    for verbatim in ["password = \"sekret-front\"", "host = \"back.test\""] {
        assert!(out.contains(verbatim), "value rewritten: {verbatim}\n{out}");
    }
    let reloaded = Config::from_toml(&out).expect("reloads");
    let front = reloaded
        .cameras
        .iter()
        .find(|camera| camera.name == "front")
        .expect("front present");
    assert_eq!(
        front
            .source
            .as_ref()
            .expect("front source")
            .main
            .as_ref()
            .expect("main source")
            .password
            .as_deref(),
        Some("sekret-front")
    );
}

#[test]
fn removing_a_camera_keeps_the_survivor_password_byte_exact() {
    let mut config = Config::from_toml(FILE_ONLY_TABLES).expect("loads");
    config.cameras.remove(1);
    let out = render(Some(FILE_ONLY_TABLES), &config).expect("renders");
    assert!(
        out.contains("password = \"sekret-front\""),
        "survivor password rewritten:\n{out}"
    );
    assert!(
        !out.contains("sekret-back"),
        "removed camera survived:\n{out}"
    );
    let reloaded = Config::from_toml(&out).expect("reloads");
    assert_eq!(reloaded.cameras.len(), 1);
    assert_eq!(
        reloaded.cameras[0]
            .source
            .as_ref()
            .expect("front source")
            .main
            .as_ref()
            .expect("main source")
            .password
            .as_deref(),
        Some("sekret-front")
    );
}

const URL_STREAM: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[[cameras]]
name = "front"
width = 640
height = 480
fps = 5

[cameras.source.main]
url = "rtsp://op%40x@cam.test:554/live?channel=1&subtype=1"
secret_env = "FRONT_SECRET"
"#;

#[test]
fn toggling_a_camera_keeps_the_url_line_byte_identical() {
    let mut config = Config::from_toml(URL_STREAM).expect("loads");
    config.cameras[0].enabled = false;
    let out = render(Some(URL_STREAM), &config).expect("renders");
    let verbatim = "url = \"rtsp://op%40x@cam.test:554/live?channel=1&subtype=1\"";
    assert!(out.contains(verbatim), "url line rewritten:\n{out}");
    assert!(out.contains("secret_env = \"FRONT_SECRET\""), "{out}");
    let reloaded = Config::from_toml(&out).expect("reloads");
    assert!(!reloaded.cameras[0].enabled);
}

const MQTT_FILE: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[[cameras]]
name = "front"
width = 640
height = 480
fps = 5
enabled = false

[mqtt]
# broker at home
enabled = true
host = "broker.test"
username = "ops"
password = "sekret-mqtt"
commands = true

[mqtt.tls]
ca_file = "/ca.pem"
client_cert = "/c.pem"
client_key = "/k.pem"
"#;

#[test]
fn applying_a_camera_edit_keeps_mqtt_and_its_tls_table_byte_exact() {
    let mut config = Config::from_toml(MQTT_FILE).expect("loads");
    config.cameras[0].fps = 4;
    let out = render(Some(MQTT_FILE), &config).expect("renders");
    for verbatim in [
        "[mqtt]\n# broker at home\nenabled = true\nhost = \"broker.test\"\nusername = \"ops\"\npassword = \"sekret-mqtt\"\ncommands = true\n",
        "[mqtt.tls]\nca_file = \"/ca.pem\"\nclient_cert = \"/c.pem\"\nclient_key = \"/k.pem\"\n",
        "fps = 4",
    ] {
        assert!(out.contains(verbatim), "text lost:\n{verbatim}\n{out}");
    }
    assert!(
        out.find("[mqtt]").expect("mqtt present")
            < out.find("[[cameras]]").expect("cameras present"),
        "[mqtt] did not render ahead of the camera blocks:\n{out}"
    );
    let reloaded = Config::from_toml(&out).expect("reloads");
    let mqtt = reloaded.mqtt.expect("mqtt reloads");
    assert_eq!(mqtt.password.as_deref(), Some("sekret-mqtt"));
    assert!(mqtt.commands);
    assert_eq!(
        mqtt.tls.expect("tls reloads").client_key.as_deref(),
        Some("/k.pem")
    );
    let rerendered = render(Some(&out), &config).expect("renders again");
    assert_eq!(
        rerendered, out,
        "render is not a fixed point:\n{out}\n{rerendered}"
    );
}

const MQTT_SNAPSHOT_FILE: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[mqtt]
enabled = true
host = "broker.test"
max_snapshot_bytes = 2097152

[[cameras]]
name = "front"
width = 640
height = 480
fps = 5

[cameras.source.main]
host = "cam.test"
"#;

#[test]
fn applying_a_camera_edit_keeps_max_snapshot_bytes_byte_exact() {
    let mut config = Config::from_toml(MQTT_SNAPSHOT_FILE).expect("loads");
    config.cameras[0].fps = 4;
    let out = render(Some(MQTT_SNAPSHOT_FILE), &config).expect("renders");
    assert!(
        out.contains("max_snapshot_bytes = 2097152"),
        "key rewritten:\n{out}"
    );
    let reloaded = Config::from_toml(&out).expect("reloads");
    assert_eq!(
        reloaded.mqtt.expect("mqtt reloads").max_snapshot_bytes,
        2_097_152
    );
    let rerendered = render(Some(&out), &config).expect("renders again");
    assert_eq!(
        rerendered, out,
        "render is not a fixed point:\n{out}\n{rerendered}"
    );
}

const MQTT_FIRST_FILE: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[mqtt]
# broker ahead of the cameras
enabled = true
host = "broker.test"

[mqtt.tls]
ca_file = "/ca.pem"
client_cert = "/c.pem"
client_key = "/k.pem"

[[cameras]]
name = "front"
width = 640
height = 480
fps = 5
enabled = false
"#;

const MQTT_BETWEEN_FILE: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[[cameras]]
name = "front"
width = 640
height = 480
fps = 5
enabled = false

[mqtt]
# broker between the cameras
enabled = true
host = "broker.test"

[mqtt.tls]
ca_file = "/ca.pem"

[[cameras]]
name = "back"
width = 640
height = 480
fps = 5
enabled = false
"#;

#[test]
fn a_camera_edit_keeps_mqtt_written_before_the_cameras_byte_exact() {
    let mut config = Config::from_toml(MQTT_FIRST_FILE).expect("loads");
    config.cameras[0].fps = 4;
    let out = render(Some(MQTT_FIRST_FILE), &config).expect("renders");
    for verbatim in [
        "[mqtt]\n# broker ahead of the cameras\nenabled = true\nhost = \"broker.test\"\n",
        "[mqtt.tls]\nca_file = \"/ca.pem\"\nclient_cert = \"/c.pem\"\nclient_key = \"/k.pem\"\n",
        "fps = 4",
    ] {
        assert!(out.contains(verbatim), "text lost:\n{verbatim}\n{out}");
    }
    let rerendered = render(Some(&out), &config).expect("renders again");
    assert_eq!(rerendered, out, "render is not a fixed point:\n{out}");
}

#[test]
fn a_camera_edit_keeps_mqtt_written_between_cameras_byte_exact() {
    let mut config = Config::from_toml(MQTT_BETWEEN_FILE).expect("loads");
    config.cameras[1].fps = 7;
    let out = render(Some(MQTT_BETWEEN_FILE), &config).expect("renders");
    for verbatim in [
        "[mqtt]\n# broker between the cameras\nenabled = true\nhost = \"broker.test\"\n",
        "[mqtt.tls]\nca_file = \"/ca.pem\"\n",
        "fps = 7",
    ] {
        assert!(out.contains(verbatim), "text lost:\n{verbatim}\n{out}");
    }
    let mqtt = out.find("[mqtt]").expect("mqtt present");
    let tls = out.find("[mqtt.tls]").expect("tls present");
    let cameras = out.find("[[cameras]]").expect("cameras present");
    assert!(mqtt < tls, "[mqtt.tls] must stay after [mqtt]:\n{out}");
    assert!(
        mqtt < cameras,
        "[mqtt] must render ahead of the cameras:\n{out}"
    );
    let rerendered = render(Some(&out), &config).expect("renders again");
    assert_eq!(rerendered, out, "render is not a fixed point:\n{out}");
}

const OBJECTS_FILE: &str = r#"worker_socket = "/s"
labels = "l.txt"
deadline_ms = 100

[[cameras]]
name = "front"
width = 640
height = 480
fps = 5

[cameras.source.main]
host = "cam.test"

[cameras.objects]
# who this camera watches for
track = ["person", "dog"]
"#;

#[test]
fn an_objects_table_is_written_back_byte_for_byte() {
    let config = Config::from_toml(OBJECTS_FILE).expect("loads");
    assert_eq!(config.cameras[0].track, ["person", "dog"]);
    let out = render(Some(OBJECTS_FILE), &config).expect("renders");
    assert_eq!(out, OBJECTS_FILE, "the objects table was rewritten");
    let rerendered = render(Some(&out), &config).expect("renders again");
    assert_eq!(rerendered, out, "render is not a fixed point:\n{out}");
}

#[test]
fn a_first_render_lands_the_three_root_facts_from_the_loaded_config() {
    let config = Config::from_toml(TWO_CAMERAS).expect("loads");
    let text = render(None, &config).expect("first render");
    assert!(
        text.contains("worker_socket = \"/run/detect.sock\""),
        "{text}"
    );
    assert!(text.contains("labels = \"labels.txt\""), "{text}");
    assert!(text.contains("deadline_ms = 10000"), "{text}");
}
