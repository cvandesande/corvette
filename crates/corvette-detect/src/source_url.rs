//! Assembles one camera stream's `rtsp` address from its source table and its named secret.

use std::fmt;
use std::path::Path;

use crate::config::StreamSource;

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

/// True when the mode bits make the file accessible to group or others.
#[must_use]
pub const fn mode_readable_beyond_owner(mode_bits: u32) -> bool {
    mode_bits & 0o077 != 0
}

fn resolve_secret(
    stream: &StreamSource,
    camera: &str,
    kind: StreamKind,
    lookup: &impl Fn(&str) -> Option<String>,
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
