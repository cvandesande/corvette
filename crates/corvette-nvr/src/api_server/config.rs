//! Only a plain `200` whose body matches its `Content-Length` is a
//! trustworthy configuration; chunked, encoded or truncated responses are not.

use crate::api_server::camera_enabled::{self, StatusFlags};
use crate::api_server::{
    find_header_end, log_event, split_at_byte, split_header_lines, trim_spaces, utf8,
};
use corvette_api::{CameraEntry, FrigateConfig};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::detect::{EnabledState, read_enabled_state};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const CONFIG_ADDR_ENV: &str = "CORVETTE_API_CONFIG_ADDR";

pub const DEFAULT_CONFIG_ADDR: &str = "127.0.0.1:5000";

pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(10);

const FETCH_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_CONFIG_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct CameraAccess<'a> {
    pub role: &'a str,
    pub grants: Option<&'a BTreeMap<String, Vec<String>>>,
}

/// The same text serves the log line and the caller's error body.
#[derive(Debug)]
pub(crate) struct ConfigFetchError(String);

impl std::fmt::Display for ConfigFetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug)]
struct CachedConfig {
    config: FrigateConfig,
    fetched_at: Instant,
}

#[derive(Debug)]
enum Source {
    Fetched {
        ttl: Duration,
        /// Held across a fetch, so concurrent stale requests share one fetch.
        cache: tokio::sync::Mutex<Option<CachedConfig>>,
    },
    Static(FrigateConfig),
}

#[derive(Debug)]
pub struct ConfigSource {
    addr: String,
    source: Source,
    enabled_state_path: Option<PathBuf>,
}

impl ConfigSource {
    #[must_use]
    pub fn new(addr: String, ttl: Duration) -> Self {
        Self {
            addr,
            source: Source::Fetched {
                ttl,
                cache: tokio::sync::Mutex::new(None),
            },
            enabled_state_path: None,
        }
    }

    /// Answers from `config` already built, never from the network.
    #[must_use]
    pub const fn with_config(config: FrigateConfig, addr: String) -> Self {
        Self {
            addr,
            source: Source::Static(config),
            enabled_state_path: None,
        }
    }

    /// Sets the file whose entry is each camera's boot value when the detection status cannot be read.
    #[must_use]
    pub fn with_enabled_state_path(self, enabled_state_path: PathBuf) -> Self {
        Self {
            enabled_state_path: Some(enabled_state_path),
            ..self
        }
    }

    /// Cameras the status names take its answer; an unreadable status shows every camera off.
    pub(crate) async fn camera_list_json(
        &self,
        access: CameraAccess<'_>,
        status: StatusFlags,
    ) -> Result<Vec<u8>, ConfigFetchError> {
        let mut cameras = self.role_entries(access).await?;
        if matches!(status, StatusFlags::Unreadable) {
            for entry in &mut cameras {
                entry.enabled = false;
            }
        }
        camera_enabled::apply_flags(&mut cameras, &status);
        let list = corvette_api::CameraList { cameras };
        // CameraList is only strings and integers; its derived serializer cannot fail.
        Ok(serde_json::to_vec(&list).expect("camera list serializes"))
    }

    pub(crate) async fn camera_for_role(
        &self,
        access: CameraAccess<'_>,
        name: &str,
    ) -> Result<Option<CameraEntry>, ConfigFetchError> {
        Ok(self
            .role_entries(access)
            .await?
            .into_iter()
            .find(|entry| entry.name == name))
    }

    pub(crate) async fn available(&self) -> Result<(), ConfigFetchError> {
        self.config().await.map(|_config| ())
    }

    pub(crate) async fn allowed_camera_names(
        &self,
        access: CameraAccess<'_>,
    ) -> Result<Vec<String>, ConfigFetchError> {
        Ok(self
            .role_entries(access)
            .await?
            .into_iter()
            .map(|entry| entry.name)
            .collect())
    }

    pub(crate) async fn camera_entries_for_role(
        &self,
        access: CameraAccess<'_>,
    ) -> Result<Vec<CameraEntry>, ConfigFetchError> {
        self.role_entries(access).await
    }

    async fn role_entries(
        &self,
        access: CameraAccess<'_>,
    ) -> Result<Vec<CameraEntry>, ConfigFetchError> {
        let config = self.config().await?;
        let mut entries = match access.grants {
            Some(table) => config.camera_entries_for_role_with_grants(access.role, table),
            None => config.camera_entries_for_role_including_off(access.role),
        };
        apply_boot_values(&mut entries, self.enabled_state_path.as_deref());
        Ok(entries)
    }

    async fn config(&self) -> Result<FrigateConfig, ConfigFetchError> {
        match &self.source {
            Source::Static(config) => Ok(config.clone()),
            Source::Fetched { ttl, cache } => fetch_cached(&self.addr, *ttl, cache).await,
        }
    }
}

/// The boot value every switch-reading route falls back to: the state file's entry, else the camera file's value already in the entry; an unreadable state file is a fail-closed start, so every camera reads off.
fn apply_boot_values(entries: &mut [CameraEntry], path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    match read_enabled_state(path) {
        EnabledState::Missing => {}
        EnabledState::States(states) => {
            for entry in entries {
                if let Some(enabled) = states.get(&entry.name) {
                    entry.enabled = *enabled;
                }
            }
        }
        EnabledState::Unreadable(_) => {
            for entry in entries {
                entry.enabled = false;
            }
        }
    }
}

async fn fetch_cached(
    addr: &str,
    ttl: Duration,
    cache: &tokio::sync::Mutex<Option<CachedConfig>>,
) -> Result<FrigateConfig, ConfigFetchError> {
    let mut cache = cache.lock().await;
    if let Some(cached) = cache.as_ref()
        && cached.fetched_at.elapsed() < ttl
    {
        return Ok(cached.config.clone());
    }
    let config = match fetch(addr).await {
        Ok(config) => config,
        Err(err) => {
            log_event("config", "fetch-error", &err);
            return Err(err);
        }
    };
    *cache = Some(CachedConfig {
        config: config.clone(),
        fetched_at: Instant::now(),
    });
    drop(cache);
    Ok(config)
}

async fn fetch(addr: &str) -> Result<FrigateConfig, ConfigFetchError> {
    let body = get_body(addr, "/api/config", MAX_CONFIG_BYTES, "config").await?;
    serde_json::from_slice(&body)
        .map_err(|err| ConfigFetchError(format!("response body is not a config: {err}")))
}

pub(crate) async fn get_body(
    addr: &str,
    path: &str,
    limit: usize,
    what: &str,
) -> Result<Vec<u8>, ConfigFetchError> {
    tokio::time::timeout(FETCH_TIMEOUT, get_body_from(addr, path, limit, what))
        .await
        .map_err(|_elapsed| {
            ConfigFetchError(format!(
                "no complete response from {addr} within {FETCH_TIMEOUT:?}"
            ))
        })?
}

async fn get_body_from(
    addr: &str,
    path: &str,
    limit: usize,
    what: &str,
) -> Result<Vec<u8>, ConfigFetchError> {
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|err| ConfigFetchError(format!("could not connect to {addr}: {err}")))?;
    // Frigate's nginx serves `/api/` from cache unless the request sends `X-Cache-Bypass`.
    let request = format!(
        "GET {path} HTTP/1.0\r\nHost: {addr}\r\nX-Cache-Bypass: 1\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.map_err(|err| {
        ConfigFetchError(format!(
            "could not send the {what} request to {addr}: {err}"
        ))
    })?;
    let mut response = Vec::new();
    stream
        .take(limit as u64 + 1)
        .read_to_end(&mut response)
        .await
        .map_err(|err| {
            ConfigFetchError(format!(
                "could not read the {what} response from {addr}: {err}"
            ))
        })?;
    if response.len() > limit {
        return Err(ConfigFetchError(format!(
            "{what} response from {addr} exceeded the {} MiB limit",
            limit / (1024 * 1024)
        )));
    }
    parse_response(&response)
}

fn parse_response(response: &[u8]) -> Result<Vec<u8>, ConfigFetchError> {
    let Some(head_end) = find_header_end(response) else {
        return Err(ConfigFetchError(
            "response ended before its header block did".to_owned(),
        ));
    };
    let mut lines = split_header_lines(&response[..head_end]).into_iter();
    let status_line = lines
        .next()
        .expect("split_header_lines always yields the first line");
    let status_line = utf8(status_line)
        .ok_or_else(|| ConfigFetchError("status line is not valid UTF-8".to_owned()))?;
    let mut fields = status_line.split(' ');
    let version = fields.next().unwrap_or_default();
    if (version != "HTTP/1.0" && version != "HTTP/1.1") || fields.next() != Some("200") {
        return Err(ConfigFetchError(format!(
            "status line {status_line:?} is not an HTTP/1.0 or HTTP/1.1 200"
        )));
    }

    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = split_at_byte(line, b':') else {
            return Err(ConfigFetchError(
                "response header line without a colon".to_owned(),
            ));
        };
        match utf8(name).map(str::to_ascii_lowercase).as_deref() {
            Some("transfer-encoding") => {
                return Err(ConfigFetchError(
                    "response uses a transfer encoding this reader does not decode".to_owned(),
                ));
            }
            Some("content-encoding") => {
                return Err(ConfigFetchError(
                    "response body carries a content encoding".to_owned(),
                ));
            }
            Some("content-length") => {
                let declared = std::str::from_utf8(trim_spaces(value))
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
                    .ok_or_else(|| ConfigFetchError("Content-Length is not a number".to_owned()))?;
                content_length = Some(declared);
            }
            _ => {}
        }
    }

    let body = &response[head_end + 4..];
    if let Some(length) = content_length
        && body.len() != length
    {
        return Err(ConfigFetchError(format!(
            "response body is {} bytes but Content-Length said {length}",
            body.len()
        )));
    }
    Ok(body.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_static_source_is_available_without_a_backing_server() {
        let config = FrigateConfig::from_camera_entries([], std::collections::BTreeMap::new());
        let source = ConfigSource::with_config(config, "127.0.0.1:1".to_owned());
        source
            .available()
            .await
            .expect("a static config answers with nothing behind it");
    }
}
