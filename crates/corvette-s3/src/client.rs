//! One-shot `https` client: connect, send one signed `PutObject`, classify the answer.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig as RustlsClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::error_body::{MAX_ERROR_BODY_BYTES, parse_error_body};
use crate::request::{PutHead, put_object_head};
use crate::response::{HeadError, ResponseHead, parse_head};
use crate::signer::{self, Credentials, Header, SigningInput, Timestamp};
use crate::tls::RustlsStream;

/// Bodies above this size are refused before any connection; `Io` reports the refusal.
pub const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

const DEFAULT_PORT: u16 = 443;
const RETRY_AFTER_CAP_SECONDS: u64 = 300;
const CODE_MAX_BYTES: usize = 64;

#[derive(Debug)]
pub enum Trust {
    System,
    Roots(Vec<Vec<u8>>),
}

#[derive(Clone, Copy, Debug)]
pub enum Addressing {
    Path,
    VirtualHost,
}

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub host: String,
    pub port: Option<u16>,
    pub region: String,
    pub bucket: String,
    pub addressing: Addressing,
}

#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub connect: Duration,
    pub handshake: Duration,
    pub request: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            handshake: Duration::from_secs(10),
            request: Duration::from_mins(1),
        }
    }
}

#[derive(Debug)]
pub struct Config {
    pub endpoint: Endpoint,
    pub credentials: Credentials,
    pub trust: Trust,
    pub timeouts: Timeouts,
}

#[derive(Clone, Copy, Debug)]
pub enum TransportKind {
    ConnectFailed,
    ConnectTimeout,
    TlsFailed,
    TlsTimeout,
    RequestTimeout,
    ResponseRefused,
    Io,
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let words = match self {
            Self::ConnectFailed => "connect failed",
            Self::ConnectTimeout => "connect timed out",
            Self::TlsFailed => "tls failed",
            Self::TlsTimeout => "tls timed out",
            Self::RequestTimeout => "request timed out",
            Self::ResponseRefused => "response refused",
            Self::Io => "transport io",
        };
        f.write_str(words)
    }
}

#[derive(Debug)]
pub enum Outcome {
    Stored,
    Retryable { retry_after: Option<Duration> },
    Rejected { code: Option<String> },
    Transport(TransportKind),
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stored => f.write_str("stored"),
            Self::Retryable {
                retry_after: Some(after),
            } => write!(f, "retryable after {} s", after.as_secs()),
            Self::Retryable { retry_after: None } => f.write_str("retryable"),
            Self::Rejected { code: Some(code) } => write!(f, "rejected: {code}"),
            Self::Rejected { code: None } => f.write_str("rejected"),
            Self::Transport(kind) => write!(f, "transport: {kind}"),
        }
    }
}

#[derive(Debug)]
pub struct Client {
    endpoint: Endpoint,
    credentials: Credentials,
    timeouts: Timeouts,
    rustls: Arc<RustlsClientConfig>,
}

impl Client {
    /// Builds one client from endpoint, credentials, trust and timeouts; verification is always on.
    /// # Errors
    /// [`rustls::Error`] when the trust material or the system verifier cannot be loaded.
    pub fn new(config: Config) -> Result<Self, rustls::Error> {
        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let builder = RustlsClientConfig::builder_with_provider(provider.clone().into())
            .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])?;
        let rustls = match config.trust {
            Trust::System => {
                let verifier = rustls_platform_verifier::Verifier::new(provider.into())?;
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(verifier))
                    .with_no_client_auth()
            }
            Trust::Roots(der_list) => {
                let mut store = RootCertStore::empty();
                for der in &der_list {
                    store.add(CertificateDer::from(der.clone()))?;
                }
                builder.with_root_certificates(store).with_no_client_auth()
            }
        };
        Ok(Self {
            endpoint: config.endpoint,
            credentials: config.credentials,
            timeouts: config.timeouts,
            rustls: Arc::new(rustls),
        })
    }

    #[must_use]
    pub async fn put_object(&self, key: &str, body: &[u8], now: Timestamp) -> Outcome {
        if u64::try_from(body.len()).unwrap_or(u64::MAX) > MAX_BODY_BYTES {
            return Outcome::Transport(TransportKind::Io);
        }
        let Ok(head) = self.request_head(key, body, &now) else {
            return Outcome::Transport(TransportKind::Io);
        };
        let tls_host = self.tls_host();
        let port = self.endpoint.port.unwrap_or(DEFAULT_PORT);
        let Some(deadline) = tokio::time::Instant::now().checked_add(self.timeouts.request) else {
            return Outcome::Transport(TransportKind::Io);
        };
        let connect = tokio::time::timeout(
            phase_bound(self.timeouts.connect, deadline),
            TcpStream::connect((tls_host.as_str(), port)),
        );
        let tcp = match connect.await {
            Err(_elapsed) => {
                return Outcome::Transport(deadline_over(TransportKind::ConnectTimeout, deadline));
            }
            Ok(Err(_err)) => return Outcome::Transport(TransportKind::ConnectFailed),
            Ok(Ok(stream)) => stream,
        };
        let name = match ServerName::try_from(tls_host.clone()) {
            Ok(name) => name,
            Err(_err) => return Outcome::Transport(TransportKind::TlsFailed),
        };
        let mut tls = match RustlsStream::client(tcp, self.rustls.clone(), name) {
            Ok(tls) => tls,
            Err(_err) => return Outcome::Transport(TransportKind::TlsFailed),
        };
        match tokio::time::timeout(
            phase_bound(self.timeouts.handshake, deadline),
            tls.handshake(),
        )
        .await
        {
            Err(_elapsed) => {
                return Outcome::Transport(deadline_over(TransportKind::TlsTimeout, deadline));
            }
            Ok(Err(_err)) => return Outcome::Transport(TransportKind::TlsFailed),
            Ok(Ok(())) => {}
        }
        let exchange_wait = phase_bound(self.timeouts.request, deadline);
        match tokio::time::timeout(exchange_wait, exchange(&mut tls, &head.0, body)).await {
            Err(_elapsed) => Outcome::Transport(TransportKind::RequestTimeout),
            Ok(outcome) => outcome,
        }
    }

    fn tls_host(&self) -> String {
        match self.endpoint.addressing {
            Addressing::Path => self.endpoint.host.clone(),
            Addressing::VirtualHost => format!("{}.{}", self.endpoint.bucket, self.endpoint.host),
        }
    }

    fn request_head(
        &self,
        key: &str,
        body: &[u8],
        now: &Timestamp,
    ) -> Result<(Vec<u8>, String), ()> {
        let host = self.tls_host();
        let target_path = match self.endpoint.addressing {
            Addressing::Path => {
                format!("/{}/{}", self.endpoint.bucket, key.trim_start_matches('/'))
            }
            Addressing::VirtualHost => format!("/{}", key.trim_start_matches('/')),
        };
        let payload_sha = signer::sha256_hex(body);
        let input = SigningInput {
            method: "PUT",
            path: &target_path,
            query: &[],
            headers: &[
                Header {
                    name: "host",
                    value: &host,
                },
                Header {
                    name: "x-amz-date",
                    value: now.amz(),
                },
                Header {
                    name: "x-amz-content-sha256",
                    value: &payload_sha,
                },
            ],
        };
        let signature = signer::sign(
            &self.credentials,
            &self.endpoint.region,
            &input,
            &payload_sha,
            now,
        )
        .map_err(|_err| ())?;
        // The wire target must be the URI the signature covered, so the signature stays true on the wire.
        let signed_uri = signature
            .canonical_request
            .lines()
            .nth(1)
            .ok_or(())?
            .to_owned();
        let head = put_object_head(&PutHead {
            target: &signed_uri,
            host: &host,
            content_length: u64::try_from(body.len()).map_err(|_err| ())?,
            x_amz_date: now.amz(),
            x_amz_content_sha256: &payload_sha,
            authorization: &signature.authorization,
        })
        .map_err(|_err| ())?;
        Ok((head, host))
    }
}

/// The most a phase may wait: its own bound, capped by what the whole-call deadline leaves.
fn phase_bound(bound: Duration, deadline: tokio::time::Instant) -> Duration {
    bound.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
}

/// An expired phase is the total request timeout once the whole-call deadline has passed.
fn deadline_over(phase: TransportKind, deadline: tokio::time::Instant) -> TransportKind {
    if tokio::time::Instant::now() >= deadline {
        TransportKind::RequestTimeout
    } else {
        phase
    }
}

async fn exchange(tls: &mut RustlsStream, head: &[u8], body: &[u8]) -> Outcome {
    if tls.write_all(head).await.is_err() || tls.write_all(body).await.is_err() {
        return Outcome::Transport(TransportKind::Io);
    }
    let (response, mut tail) = match read_head(tls).await {
        Ok(parsed) => parsed,
        Err(outcome) => return outcome,
    };
    if response.status == 200 {
        return Outcome::Stored;
    }
    let code = read_code(tls, response.content_length, &mut tail).await;
    let retryable = response.status >= 500
        || response.status == 429
        || response.status == 408
        || matches!(code.as_deref(), Some("SlowDown" | "RequestTimeout"));
    if retryable {
        let retry_after = response
            .retry_after_secs
            .map(|secs| Duration::from_secs(u64::from(secs).min(RETRY_AFTER_CAP_SECONDS)));
        return Outcome::Retryable { retry_after };
    }
    Outcome::Rejected { code }
}

async fn read_head(tls: &mut RustlsStream) -> Result<(ResponseHead, Vec<u8>), Outcome> {
    let mut head_bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match parse_head(&head_bytes) {
            Ok(response) => {
                let end = head_bytes
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .ok_or(Outcome::Transport(TransportKind::ResponseRefused))?;
                let Some(header_end) = end.checked_add(4) else {
                    return Err(Outcome::Transport(TransportKind::ResponseRefused));
                };
                return Ok((response, head_bytes.split_off(header_end)));
            }
            Err(HeadError::Incomplete) => {}
            Err(_other) => return Err(Outcome::Transport(TransportKind::ResponseRefused)),
        }
        match tls.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err(Outcome::Transport(TransportKind::Io)),
            Ok(n) => head_bytes.extend_from_slice(chunk.get(..n).unwrap_or_default()),
        }
    }
}

async fn read_code(
    tls: &mut RustlsStream,
    content_length: Option<u64>,
    tail: &mut Vec<u8>,
) -> Option<String> {
    let limit = usize::try_from(
        content_length
            .unwrap_or(MAX_ERROR_BODY_BYTES as u64)
            .min(MAX_ERROR_BODY_BYTES as u64),
    )
    .unwrap_or(MAX_ERROR_BODY_BYTES);
    let mut body = Vec::new();
    let already = tail.len().min(limit);
    body.extend_from_slice(tail.get(..already).unwrap_or_default());
    tail.clear();
    let mut chunk = [0u8; 4096];
    while body.len() < limit {
        let want = limit.saturating_sub(body.len()).min(chunk.len());
        match tls.read(chunk.get_mut(..want).unwrap_or(&mut [])).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(chunk.get(..n).unwrap_or_default()),
        }
    }
    let parsed = parse_error_body(&body).ok().and_then(|body| body.code)?;
    (parsed.len() <= CODE_MAX_BYTES && parsed.bytes().all(|b| b.is_ascii_alphabetic()))
        .then_some(parsed)
}

#[cfg(test)]
mod tests;
