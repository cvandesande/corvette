//! Assembles one camera stream's `rtsp` address from its source table and its named secret.

use std::fmt;
use std::path::Path;

use crate::detect::config::{MqttConfig, StreamSource};

const HEX_DIGITS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'A', 'B', 'C', 'D', 'E', 'F',
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Main,
    Sub,
}

impl StreamKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Sub => "sub",
        }
    }
}

impl fmt::Display for StreamKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamAddressError {
    pub camera: String,
    pub kind: StreamKind,
    pub key: &'static str,
    pub rule: String,
}

impl StreamAddressError {
    fn secret_refusal(camera: &str, kind: StreamKind, key: &'static str, rule: String) -> Self {
        Self {
            camera: camera.to_owned(),
            kind,
            key,
            rule,
        }
    }
}

impl fmt::Display for StreamAddressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "camera {}: source {}: {}: {}",
            self.camera, self.kind, self.key, self.rule
        )
    }
}

impl std::error::Error for StreamAddressError {}

/// # Errors
/// `StreamAddressError` when the stream names a secret that cannot be answered.
pub fn resolve_stream_url(
    camera: &str,
    kind: StreamKind,
    stream: &StreamSource,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, StreamAddressError> {
    let password = resolve_secret(stream, camera, kind, &lookup)?;
    let mut address = String::from("rtsp://");
    let has_username = !stream.username.is_empty();
    if has_username || password.is_some() {
        if has_username {
            address.push_str(&percent_encode(stream.username.as_bytes()));
        }
        if let Some(secret) = &password {
            address.push(':');
            address.push_str(&percent_encode(secret.as_bytes()));
        }
        address.push('@');
    }
    address.push_str(&stream.host);
    address.push(':');
    address.push_str(&stream.port.to_string());
    address.push_str(&stream.path);
    Ok(address)
}

/// Resolves a stream's credential pair `(username, password)`, each `None` when the stream gives none.
///
/// # Errors
/// `StreamAddressError` when the stream names a secret that cannot be answered.
pub fn resolve_stream_credentials(
    camera: &str,
    kind: StreamKind,
    stream: &StreamSource,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Option<String>, Option<String>), StreamAddressError> {
    let password = resolve_secret(stream, camera, kind, env)?;
    let username = (!stream.username.is_empty()).then(|| stream.username.clone());
    Ok((username, password))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MqttSecretError {
    pub key: &'static str,
    pub rule: String,
}

impl MqttSecretError {
    fn refusal(key: &'static str, rule: impl Into<String>) -> Self {
        Self {
            key,
            rule: rule.into(),
        }
    }
}

impl fmt::Display for MqttSecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "mqtt: {}: {}", self.key, self.rule)
    }
}

impl std::error::Error for MqttSecretError {}

/// Resolves the `[mqtt]` password: inline `password`, `secret_env` or `secret_file`, one at most.
/// # Errors
/// `MqttSecretError` when the table names a secret that cannot be answered.
pub fn resolve_mqtt_password(
    mqtt: &MqttConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, MqttSecretError> {
    if let Some(password) = &mqtt.password {
        return Ok(Some(password.clone()));
    }
    if let Some(variable) = &mqtt.secret_env {
        let secret = env(variable)
            .ok_or_else(|| MqttSecretError::refusal("secret_env", "variable is not set"))?;
        if secret.is_empty() {
            return Err(MqttSecretError::refusal("secret_env", "variable is empty"));
        }
        return Ok(Some(secret));
    }
    if let Some(reference) = &mqtt.secret_file {
        return read_secret_file(reference)
            .map(Some)
            .map_err(|rule| MqttSecretError::refusal("secret_file", rule));
    }
    Ok(None)
}

/// True when the mode bits make the file accessible to group or others.
#[must_use]
pub const fn mode_readable_beyond_owner(mode_bits: u32) -> bool {
    mode_bits & 0o077 != 0
}

fn resolve_secret(
    stream: &StreamSource,
    camera: &str,
    kind: StreamKind,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, StreamAddressError> {
    if let Some(password) = &stream.password {
        return Ok(Some(password.clone()));
    }
    if let Some(variable) = &stream.secret_env {
        let secret = lookup(variable).ok_or_else(|| {
            StreamAddressError::secret_refusal(
                camera,
                kind,
                "secret_env",
                "variable is not set".to_owned(),
            )
        })?;
        if secret.is_empty() {
            return Err(StreamAddressError::secret_refusal(
                camera,
                kind,
                "secret_env",
                "variable is empty".to_owned(),
            ));
        }
        return Ok(Some(secret));
    }
    if let Some(reference) = &stream.secret_file {
        let secret = read_secret_file(reference).map_err(|rule| {
            StreamAddressError::secret_refusal(camera, kind, "secret_file", rule)
        })?;
        return Ok(Some(secret));
    }
    Ok(None)
}

fn read_secret_file(reference: &str) -> Result<String, String> {
    let path = Path::new(reference);
    let bytes = std::fs::read(path)
        .map_err(|error| format!("{} cannot be read: {error}", path.display()))?;
    let trimmed = bytes
        .strip_suffix(b"\n".as_slice())
        .unwrap_or(bytes.as_slice());
    let secret = String::from_utf8(trimmed.to_vec())
        .map_err(|_| format!("{} is not valid UTF-8", path.display()))?;
    if secret.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    Ok(secret)
}

fn percent_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len());
    for byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(*byte));
            }
            _ => {
                encoded.push('%');
                encoded.push(HEX_DIGITS[usize::from(byte >> 4)]);
                encoded.push(HEX_DIGITS[usize::from(byte & 0x0F)]);
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::{
        StreamAddressError, StreamKind, resolve_mqtt_password, resolve_stream_credentials,
    };
    use crate::detect::config::{MqttConfig, StreamSource};
    use std::os::unix::fs::PermissionsExt as _;

    const CANARY: &str = "p@ss:wor/d 1";
    const VARIABLE: &str = "CAM_FRONT_SECRET";

    fn source(secret_env: Option<&str>) -> StreamSource {
        StreamSource {
            host: "cam.example".to_owned(),
            port: 554,
            path: "/live".to_owned(),
            username: String::new(),
            password: None,
            secret_env: secret_env.map(str::to_owned),
            secret_file: None,
        }
    }

    fn credentials(
        stream: &StreamSource,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<(Option<String>, Option<String>), StreamAddressError> {
        resolve_stream_credentials("front", StreamKind::Sub, stream, &lookup)
    }

    fn secret_file(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rsc-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join(format!("secret-{tag}"));
        std::fs::write(&path, bytes).expect("write secret");
        path
    }

    #[test]
    fn inline_form_returns_the_username_and_password_as_given() {
        let stream = StreamSource {
            username: "admin".to_owned(),
            password: Some(CANARY.to_owned()),
            ..source(None)
        };
        assert_eq!(
            credentials(&stream, |_| None).expect("inline resolves"),
            (Some("admin".to_owned()), Some(CANARY.to_owned()))
        );
    }

    #[test]
    fn env_form_resolves_through_the_lookup_and_refuses_without_it() {
        let stream = source(Some(VARIABLE));
        let resolved = credentials(&stream, |name| {
            (name == VARIABLE).then(|| CANARY.to_owned())
        });
        assert_eq!(
            resolved.expect("variable resolves"),
            (None, Some(CANARY.to_owned()))
        );
        let error = credentials(&stream, |_| None).expect_err("unset variable refuses");
        assert!(error.to_string().contains("camera front: source sub"));
        assert!(!error.to_string().contains(CANARY));
        assert!(!format!("{error:?}").contains(CANARY));
    }

    #[test]
    fn file_form_returns_the_content_with_one_trailing_newline_trimmed() {
        let path = secret_file("trim", format!("{CANARY}\n").as_bytes());
        let stream = StreamSource {
            secret_file: Some(path.display().to_string()),
            ..source(None)
        };
        assert_eq!(
            credentials(&stream, |_| None).expect("file resolves"),
            (None, Some(CANARY.to_owned()))
        );
    }

    #[test]
    fn a_stream_without_credentials_resolves_to_none_and_keeps_a_given_username() {
        assert_eq!(
            credentials(&source(None), |_| None).expect("no credential resolves"),
            (None, None)
        );
        let stream = StreamSource {
            username: "admin".to_owned(),
            ..source(None)
        };
        assert_eq!(
            credentials(&stream, |_| None).expect("username resolves"),
            (Some("admin".to_owned()), None)
        );
    }

    #[test]
    fn a_refused_secret_never_prints_its_value() {
        let path = secret_file("leak", CANARY.as_bytes());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let stream = StreamSource {
            secret_file: Some(path.display().to_string()),
            ..source(None)
        };
        let error = credentials(&stream, |_| None).expect_err("unreadable file refuses");
        assert!(
            !error.to_string().contains(CANARY),
            "Display leaks the value"
        );
        assert!(
            !format!("{error:?}").contains(CANARY),
            "Debug leaks the value"
        );
        assert!(
            !format!("{stream:?}").contains(CANARY),
            "stream Debug leaks the value"
        );
    }

    fn mqtt(
        password: Option<&str>,
        secret_env: Option<&str>,
        secret_file: Option<&str>,
    ) -> MqttConfig {
        MqttConfig {
            enabled: true,
            host: Some("broker.test".to_owned()),
            port: 1883,
            prefix: "corvette".to_owned(),
            client_id: "corvette".to_owned(),
            username: Some("ops".to_owned()),
            password: password.map(str::to_owned),
            secret_env: secret_env.map(str::to_owned),
            secret_file: secret_file.map(str::to_owned),
            commands: false,
            discovery_prefix: "homeassistant".to_owned(),
            stats_interval: 60,
            event_qos: 0,
            max_snapshot_bytes: 1_048_576,
            still_interval_seconds: 10,
            tls: None,
        }
    }

    #[test]
    fn the_inline_mqtt_password_resolves_as_given() {
        let resolved = resolve_mqtt_password(&mqtt(Some(CANARY), None, None), &|_| None);
        assert_eq!(resolved.expect("inline resolves").as_deref(), Some(CANARY));
    }

    #[test]
    fn the_env_mqtt_password_resolves_and_refuses_unset_or_empty() {
        let table = mqtt(None, Some(VARIABLE), None);
        let resolved = resolve_mqtt_password(&table, &|name| {
            (name == VARIABLE).then(|| CANARY.to_owned())
        });
        assert_eq!(
            resolved.expect("variable resolves").as_deref(),
            Some(CANARY)
        );
        let error = resolve_mqtt_password(&table, &|_| None).expect_err("unset refuses");
        assert_eq!(error.to_string(), "mqtt: secret_env: variable is not set");
        let error =
            resolve_mqtt_password(&table, &|_| Some(String::new())).expect_err("empty refuses");
        assert_eq!(error.to_string(), "mqtt: secret_env: variable is empty");
    }

    #[test]
    fn the_file_mqtt_password_trims_one_trailing_newline() {
        let path = secret_file("mqtt-trim", format!("{CANARY}\n").as_bytes());
        let table = mqtt(None, None, Some(&path.display().to_string()));
        let resolved = resolve_mqtt_password(&table, &|_| None);
        assert_eq!(resolved.expect("file resolves").as_deref(), Some(CANARY));
    }

    #[test]
    fn an_mqtt_table_without_a_credential_resolves_to_none() {
        let resolved = resolve_mqtt_password(&mqtt(None, None, None), &|_| None);
        assert_eq!(resolved.expect("no credential"), None);
    }

    #[test]
    fn a_refused_mqtt_secret_never_prints_its_value() {
        let path = secret_file("mqtt-leak", CANARY.as_bytes());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let table = mqtt(None, None, Some(&path.display().to_string()));
        let error = resolve_mqtt_password(&table, &|_| None).expect_err("unreadable refuses");
        assert!(
            !error.to_string().contains(CANARY),
            "Display leaks the value"
        );
        assert!(
            !format!("{error:?}").contains(CANARY),
            "Debug leaks the value"
        );
    }
}
