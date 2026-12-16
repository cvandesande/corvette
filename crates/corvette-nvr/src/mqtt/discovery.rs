//! Hand-built `JSON` for `Home Assistant` discovery configs, keys sorted for byte-exact tests.

use std::fmt::Write;

use crate::mqtt::service::CameraInfo;

pub(crate) struct Config {
    pub(crate) topic: String,
    pub(crate) payload: Vec<u8>,
}

/// Quotes and escapes one string for embedding in a JSON document.
#[must_use]
pub fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\u{08}' => escaped.push_str("\\b"),
            '\u{0C}' => escaped.push_str("\\f"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => match u32::from(other) {
                code @ 0x00..=0x1F => {
                    let _written = write!(escaped, "\\u{code:04x}");
                }
                _ => escaped.push(other),
            },
        }
    }
    escaped
}

fn quoted(value: &str) -> String {
    format!("\"{}\"", escape(value))
}

fn device_object(name: &str, display: &str) -> String {
    format!(
        "{{\"identifiers\":[{id}],\"manufacturer\":\"Corvette\",\"name\":{label}}}",
        id = quoted(name),
        label = quoted(display)
    )
}

/// The four configs per camera in camera order, plus the still image entity per camera while
/// the still loop runs, then the NVR drop-counter sensor once;
/// a switch with commands off omits `command_topic`, leaving it read-only.
pub(crate) fn configs(
    prefix: &str,
    discovery_prefix: &str,
    client_id: &str,
    commands: bool,
    cameras: &[CameraInfo],
    stills: bool,
) -> Vec<Config> {
    let availability = quoted(&format!("{prefix}/available"));
    let mut configs = Vec::with_capacity(cameras.len().saturating_mul(5).saturating_add(1));
    for camera in cameras {
        let name = camera.name.as_str();
        let device = device_object(name, &format!("Corvette {}", camera.display_name));
        let command = if commands {
            format!(
                "\"command_topic\":{},",
                quoted(&format!("{prefix}/{name}/enabled/set"))
            )
        } else {
            String::new()
        };
        configs.push(Config {
            topic: format!("{discovery_prefix}/switch/{name}/enabled/config"),
            payload: format!(
                "{{\"availability_topic\":{availability},{command}\"device\":{device},\
                 \"name\":\"Camera on\",\"payload_off\":\"OFF\",\"payload_on\":\"ON\",\"state_off\":\"OFF\",\
                 \"state_on\":\"ON\",\"state_topic\":{state},\
                 \"unique_id\":\"corvette:{name}:enabled\"}}",
                state = quoted(&format!("{prefix}/{name}/enabled/state"))
            )
            .into_bytes(),
        });
        configs.push(Config {
            topic: format!("{discovery_prefix}/binary_sensor/{name}/occupancy/config"),
            payload: format!(
                "{{\"availability_topic\":{availability},\"device\":{device},\
                 \"device_class\":\"occupancy\",\"state_topic\":{state},\
                 \"unique_id\":\"corvette:{name}:occupancy\"}}",
                state = quoted(&format!("{prefix}/{name}/occupancy"))
            )
            .into_bytes(),
        });
        configs.push(Config {
            topic: format!("{discovery_prefix}/event/{name}/event/config"),
            payload: format!(
                "{{\"availability_topic\":{availability},\"device\":{device},\
                 \"event_types\":[\"alert\",\"detection\"],\"name\":\"Event\",\"state_topic\":{state},\
                 \"unique_id\":\"corvette:{name}:event\"}}",
                state = quoted(&format!("{prefix}/{name}/event"))
            )
            .into_bytes(),
        });
        configs.push(Config {
            topic: format!("{discovery_prefix}/image/{name}/snapshot/config"),
            payload: format!(
                "{{\"availability_topic\":{availability},\"device\":{device},\
                 \"image_topic\":{image},\"name\":\"Snapshot\",\"unique_id\":\"corvette:{name}:snapshot\"}}",
                image = quoted(&format!("{prefix}/{name}/snapshot"))
            )
            .into_bytes(),
        });
        if stills {
            configs.push(Config {
                topic: format!("{discovery_prefix}/image/{name}/still/config"),
                payload: format!(
                    "{{\"availability_topic\":{availability},\"device\":{device},\
                     \"image_topic\":{image},\"name\":\"Still\",\"unique_id\":\"corvette:{name}:still\"}}",
                    image = quoted(&format!("{prefix}/{name}/still"))
                )
                .into_bytes(),
            });
        }
    }
    let device = device_object(client_id, "Corvette NVR");
    configs.push(Config {
        topic: format!("{discovery_prefix}/sensor/{client_id}/dropped/config"),
        payload: format!(
            "{{\"availability_topic\":{availability},\"device\":{device},\
             \"entity_category\":\"diagnostic\",\"name\":\"Dropped messages\",\
             \"state_class\":\"total_increasing\",\"state_topic\":{stats},\
             \"unique_id\":\"corvette:nvr:dropped\",\
             \"value_template\":\"{{{{ value_json.dropped }}}}\"}}",
            stats = quoted(&format!("{prefix}/stats"))
        )
        .into_bytes(),
    });
    configs
}

#[cfg(test)]
mod tests {
    use super::configs;
    use super::escape;
    use crate::mqtt::service::CameraInfo;

    #[test]
    fn the_switch_config_names_the_switch_camera_on_and_keeps_its_identity() {
        let cameras = [CameraInfo {
            name: "front".to_string(),
            display_name: "front".to_string(),
            enabled: true,
            alert_labels: Vec::new(),
        }];
        let configs = configs(
            "corvette",
            "homeassistant",
            "corvette",
            true,
            &cameras,
            false,
        );
        let switch = configs
            .iter()
            .find(|config| config.topic.contains("/switch/"))
            .expect("a switch config");
        assert_eq!(switch.topic, "homeassistant/switch/front/enabled/config");
        let payload = String::from_utf8(switch.payload.clone()).expect("utf-8 config");
        assert!(
            payload.contains(r#""name":"Camera on""#),
            "the switch names itself Camera on: {payload}"
        );
        assert!(
            payload.contains(r#""unique_id":"corvette:front:enabled""#),
            "the unique id stays: {payload}"
        );
        assert!(
            payload.contains(r#""command_topic":"corvette/front/enabled/set""#),
            "the command topic stays: {payload}"
        );
        assert!(
            payload.contains(r#""state_topic":"corvette/front/enabled/state""#),
            "the state topic stays: {payload}"
        );
    }

    #[test]
    fn escaper_escapes_quotes_backslash_and_control_characters_and_keeps_solidus() {
        let cases = [
            ("plain", "plain"),
            ("a/b", "a/b"),
            ("say \"hi\"", "say \\\"hi\\\""),
            ("back\\slash", "back\\\\slash"),
            ("tab\tsep", "tab\\tsep"),
            ("line\nfeed", "line\\nfeed"),
            ("cr\rreturn", "cr\\rreturn"),
            ("bell\u{07}", "bell\\u0007"),
            ("nul\u{00}", "nul\\u0000"),
            ("unit\u{1f}", "unit\\u001f"),
            ("back\u{08}space", "back\\bspace"),
            ("form\u{0c}feed", "form\\ffeed"),
            ("ünïcode ok", "ünïcode ok"),
        ];
        for (input, expected) in cases {
            assert_eq!(escape(input), expected, "escape({input:?})");
        }
    }
}
