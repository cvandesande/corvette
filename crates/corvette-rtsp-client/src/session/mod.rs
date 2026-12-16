//! RTSP session layer for one camera.
//!
//! Digest-authenticated `DESCRIBE`/`SETUP`/`PLAY` handshake, keep-alives at a real margin against the declared timeout, and demux of interleaved RTP/RTCP from control traffic sharing the socket; callers get raw per-track RTP payloads ([`RtpPacket`]) and depacketize them themselves, per `docs/design/api-contracts.md`.

mod digest;
mod keepalive;
mod message_stream;
mod sdp;

pub use sdp::{SdpError, TrackDescription};

use digest::DigestAuth;
use keepalive::{KeepAliveMethod, KeepAliveScheduler};
use message_stream::{MessageStream, StreamError};
use rtsp_types::{Message, Method, Request, StatusCode, Url, Version, headers};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::{Interval, MissedTickBehavior};

/// `Debug` deliberately redacts `password`: callers may log a `Credentials` value.
#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .finish()
    }
}

impl Credentials {
    #[must_use]
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
        }
    }
}

/// `channel` is the interleaved frame's channel byte -- one track's RTP and RTCP occupy adjacent channels; `payload` is raw and undepacketized.
#[derive(Debug, Clone)]
pub struct RtpPacket {
    pub channel: u8,
    pub payload: bytes::Bytes,
}

#[derive(Debug)]
pub enum SessionError {
    Io(std::io::Error),
    Stream(String),
    Write(rtsp_types::WriteError),
    InvalidUrl,
    Sdp(SdpError),
    Challenge(String),
    HeaderParse(headers::HeaderParseError),
    MissingAuthChallenge,
    AuthenticationFailed,
    MissingSessionHeader,
    UnexpectedRequestFromServer,
    UnexpectedStatus {
        method: &'static str,
        status: StatusCode,
    },
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "RTSP connection I/O error: {err}"),
            Self::Stream(message) | Self::Challenge(message) => write!(f, "{message}"),
            Self::Write(err) => write!(f, "failed to serialize an RTSP request: {err}"),
            Self::InvalidUrl => write!(f, "could not build a valid RTSP URL for this camera"),
            Self::Sdp(err) => write!(f, "{err}"),
            Self::HeaderParse(_) => write!(f, "malformed RTSP header in camera response"),
            Self::MissingAuthChallenge => {
                write!(f, "camera returned 401 with no WWW-Authenticate header")
            }
            Self::AuthenticationFailed => {
                write!(
                    f,
                    "camera rejected Digest credentials computed from its own challenge"
                )
            }
            Self::MissingSessionHeader => {
                write!(f, "SETUP response carried no Session header")
            }
            Self::UnexpectedRequestFromServer => {
                write!(
                    f,
                    "camera sent an RTSP request; only responses and data frames are expected"
                )
            }
            Self::UnexpectedStatus { method, status } => {
                write!(f, "{method} failed: {status} ({})", u16::from(*status))
            }
        }
    }
}

impl std::error::Error for SessionError {}

impl From<std::io::Error> for SessionError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StreamError> for SessionError {
    fn from(err: StreamError) -> Self {
        Self::Stream(err.to_string())
    }
}

/// # Errors
///
/// TCP failure, any handshake step non-2xx, rejected Digest auth, or no resolvable video track in the SDP.
pub async fn connect(
    addr: SocketAddr,
    path: &str,
    credentials: Credentials,
) -> Result<(TrackDescription, PlayingSession), SessionError> {
    let stream_url =
        Url::parse(&format!("rtsp://{addr}{path}")).map_err(|_| SessionError::InvalidUrl)?;

    let tcp = TcpStream::connect(addr).await?;
    let (read_half, write_half) = tcp.into_split();
    let mut conn = Connection {
        reader: MessageStream::new(read_half),
        writer: write_half,
        cseq: 0,
        digest: None,
        credentials,
        pending_data: VecDeque::new(),
    };

    let describe = conn
        .request_authenticated(Method::Describe, &stream_url, None, &[])
        .await?;
    expect_ok("DESCRIBE", &describe)?;

    let content_base = describe
        .header(&headers::CONTENT_BASE)
        .and_then(|value| Url::parse(value.as_str()).ok())
        .unwrap_or_else(|| stream_url.clone());
    let track =
        sdp::resolve_video_track(describe.body(), &content_base).map_err(SessionError::Sdp)?;

    let transport_header = (
        headers::TRANSPORT,
        "RTP/AVP/TCP;unicast;interleaved=0-1".to_string(),
    );
    let setup = conn
        .request_authenticated(
            Method::Setup,
            &track.control_url,
            None,
            std::slice::from_ref(&transport_header),
        )
        .await?;
    expect_ok("SETUP", &setup)?;

    let session_header = setup
        .typed_header::<headers::Session>()
        .map_err(SessionError::HeaderParse)?
        .ok_or(SessionError::MissingSessionHeader)?;
    // timeout=0 cannot be told from an absent timeout (whole-second Session header; no camera declares instant expiry), so it takes the same default.
    let declared_timeout = session_header
        .1
        .filter(|&timeout| timeout > 0)
        .map_or(keepalive::DEFAULT_DECLARED_TIMEOUT, Duration::from_secs);
    let session_id = session_header.0.clone();

    let play = conn
        .request_authenticated(Method::Play, &stream_url, Some(&session_id), &[])
        .await?;
    expect_ok("PLAY", &play)?;

    let scheduler = KeepAliveScheduler::new(declared_timeout);
    let mut ticker = tokio::time::interval(scheduler.interval());
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let session = PlayingSession {
        conn,
        stream_url,
        session_id,
        declared_timeout,
        scheduler,
        last_keep_alive_method: KeepAliveMethod::GetParameter,
        ticker,
    };
    Ok((track, session))
}

fn expect_ok(
    method: &'static str,
    response: &rtsp_types::Response<Vec<u8>>,
) -> Result<(), SessionError> {
    if response.status() == StatusCode::Ok {
        Ok(())
    } else {
        Err(SessionError::UnexpectedStatus {
            method,
            status: response.status(),
        })
    }
}

struct Connection {
    reader: MessageStream<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    cseq: u32,
    digest: Option<DigestAuth>,
    credentials: Credentials,
    /// Data frames read while awaiting a response: some cameras stream around a handshake request; real data, buffered until `next_packet` drains them.
    pending_data: VecDeque<RtpPacket>,
}

impl Connection {
    async fn request_authenticated(
        &mut self,
        method: Method,
        uri: &Url,
        session_id: Option<&str>,
        extra_headers: &[(rtsp_types::HeaderName, String)],
    ) -> Result<rtsp_types::Response<Vec<u8>>, SessionError> {
        let response = self
            .send_and_receive(method.clone(), uri, session_id, extra_headers)
            .await?;
        if response.status() != StatusCode::Unauthorized {
            return Ok(response);
        }

        let challenge_header = response
            .header(&headers::WWW_AUTHENTICATE)
            .ok_or(SessionError::MissingAuthChallenge)?;
        let challenge = digest::parse_challenge(challenge_header.as_str())
            .map_err(|err| SessionError::Challenge(err.to_string()))?;
        match &mut self.digest {
            Some(existing) => existing.set_challenge(challenge),
            None => {
                self.digest = Some(DigestAuth::new(
                    self.credentials.username.clone(),
                    self.credentials.password.clone(),
                    challenge,
                ));
            }
        }

        let retried = self
            .send_and_receive(method, uri, session_id, extra_headers)
            .await?;
        if retried.status() == StatusCode::Unauthorized {
            return Err(SessionError::AuthenticationFailed);
        }
        Ok(retried)
    }

    async fn send_and_receive(
        &mut self,
        method: Method,
        uri: &Url,
        session_id: Option<&str>,
        extra_headers: &[(rtsp_types::HeaderName, String)],
    ) -> Result<rtsp_types::Response<Vec<u8>>, SessionError> {
        self.send(method, uri, session_id, extra_headers).await?;
        loop {
            match self.reader.read_message().await? {
                Message::Response(response) => return Ok(response),
                Message::Data(data) => self.pending_data.push_back(RtpPacket {
                    channel: data.channel_id(),
                    payload: bytes::Bytes::from(data.into_body()),
                }),
                Message::Request(_) => return Err(SessionError::UnexpectedRequestFromServer),
            }
        }
    }

    async fn send(
        &mut self,
        method: Method,
        uri: &Url,
        session_id: Option<&str>,
        extra_headers: &[(rtsp_types::HeaderName, String)],
    ) -> Result<(), SessionError> {
        self.cseq = self.cseq.wrapping_add(1);
        let method_str: &str = (&method).into();
        let auth_header = self
            .digest
            .as_ref()
            .map(|digest| digest.authorization_header(method_str, uri.as_str()));

        let mut builder = Request::builder(method, Version::V1_0)
            .request_uri(uri.clone())
            .header(headers::CSEQ, self.cseq.to_string());
        if let Some(session_id) = session_id {
            builder = builder.header(headers::SESSION, session_id.to_string());
        }
        if let Some(auth_header) = auth_header {
            builder = builder.header(headers::AUTHORIZATION, auth_header);
        }
        for (name, value) in extra_headers {
            builder = builder.header(name.clone(), value.clone());
        }

        let request = builder.empty();
        let mut bytes = Vec::new();
        request.write(&mut bytes).map_err(SessionError::Write)?;
        tokio::io::AsyncWriteExt::write_all(&mut self.writer, &bytes).await?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct PlayingSession {
    conn: Connection,
    stream_url: Url,
    session_id: String,
    declared_timeout: Duration,
    scheduler: KeepAliveScheduler,
    /// One keep-alive is in flight at a time (interval >> round trip), so the next Response read is assumed to answer it.
    last_keep_alive_method: KeepAliveMethod,
    ticker: Interval,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("cseq", &self.cseq)
            .field("authenticated", &self.digest.is_some())
            .finish_non_exhaustive()
    }
}

impl PlayingSession {
    #[must_use]
    pub const fn declared_timeout(&self) -> Duration {
        self.declared_timeout
    }

    #[must_use]
    pub const fn keep_alive_interval(&self) -> Duration {
        self.scheduler.interval()
    }

    /// # Errors
    ///
    /// Connection close, parse failure, or a request from the camera.
    pub async fn next_packet(&mut self) -> Result<RtpPacket, SessionError> {
        if let Some(packet) = self.conn.pending_data.pop_front() {
            return Ok(packet);
        }
        loop {
            tokio::select! {
                _ = self.ticker.tick() => {
                    self.send_keep_alive().await?;
                }
                message = self.conn.reader.read_message() => {
                    match message? {
                        Message::Data(data) => {
                            return Ok(RtpPacket {
                                channel: data.channel_id(),
                                payload: bytes::Bytes::from(data.into_body()),
                            });
                        }
                        Message::Response(response) => {
                            self.scheduler
                                .observe_response(self.last_keep_alive_method, response.status());
                        }
                        Message::Request(_) => return Err(SessionError::UnexpectedRequestFromServer),
                    }
                }
            }
        }
    }

    async fn send_keep_alive(&mut self) -> Result<(), SessionError> {
        let method = self.scheduler.method();
        self.last_keep_alive_method = method;
        self.conn
            .send(
                method.as_rtsp_method(),
                &self.stream_url,
                Some(&self.session_id),
                &[],
            )
            .await
    }

    /// # Errors
    ///
    /// Request send failure or a non-200 camera response.
    pub async fn teardown(mut self) -> Result<(), SessionError> {
        let response = self
            .conn
            .request_authenticated(
                Method::Teardown,
                &self.stream_url,
                Some(&self.session_id),
                &[],
            )
            .await?;
        expect_ok("TEARDOWN", &response)
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: [u8; 16] = *b"0123456789abcdef";
    let mut out = String::new();
    for byte in bytes {
        for nibble in [byte >> 4, byte & 0xF] {
            if let Some(digit) = DIGITS.get(usize::from(nibble)) {
                out.push(char::from(*digit));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_debug_never_prints_the_plaintext_password() {
        let credentials = Credentials::new("admin", "test-password-not-real");
        let debug = format!("{credentials:?}");
        assert!(debug.contains("admin"));
        assert!(
            !debug.contains("test-password-not-real"),
            "Debug output must redact the password: {debug}"
        );
    }
}
