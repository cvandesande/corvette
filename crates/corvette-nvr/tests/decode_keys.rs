use corvette_media_bridge::record_config;
use corvette_nvr::detect::{Config, DEFAULT_RENDER_NODE, Decode};

const BASE: &str = r#"worker_socket = "/run/detect.sock"
labels = "labels.txt"
deadline_ms = 10000

[[cameras]]
name = "front"
width = 640
height = 480
fps = 2
enabled = false
"#;

fn camera(text: &str) -> corvette_nvr::detect::CameraConfig {
    Config::from_toml(&format!("{BASE}{text}"))
        .expect("the detection parser accepts the file")
        .cameras
        .remove(0)
}

#[test]
fn one_toml_with_both_decode_keys_loads_in_both_parsers() {
    let text = "decode = \"vaapi\"\nrender_node = \"/dev/dri/renderD129\"\n";
    record_config::parse(&format!("{BASE}{text}")).expect("the record parser accepts the new keys");
    let front = camera(text);
    assert_eq!(front.decode, Decode::Vaapi);
    assert_eq!(front.render_node, "/dev/dri/renderD129");
}

#[test]
fn absent_decode_keys_stay_cpu_at_the_default_render_node() {
    record_config::parse(BASE).expect("defaults parse in the record parser");
    assert_eq!(DEFAULT_RENDER_NODE, "/dev/dri/renderD128");
    let front = camera("");
    assert_eq!(front.decode, Decode::Cpu);
    assert_eq!(front.render_node, DEFAULT_RENDER_NODE);
}

#[test]
fn a_bad_decode_key_value_is_refused_with_the_key_named() {
    let error = Config::from_toml(&format!("{BASE}decode = \"gpu\"\n"))
        .expect_err("decode takes only its two words");
    let text = error.to_string();
    assert!(
        text.contains("cameras[0].decode"),
        "{text} must name the key"
    );
    assert!(
        text.contains("\"cpu\"") && text.contains("\"vaapi\""),
        "{text} must list the options"
    );
    for (tail, needle) in [
        ("decode = 12\n", "cameras[0].decode: expected a string"),
        (
            "render_node = 12\n",
            "cameras[0].render_node: expected a string",
        ),
        ("render_node = \"  \"\n", "cameras[0].render_node: empty"),
    ] {
        let error =
            Config::from_toml(&format!("{BASE}{tail}")).expect_err("the parser refuses the value");
        assert!(error.to_string().contains(needle), "{error}");
    }
}
