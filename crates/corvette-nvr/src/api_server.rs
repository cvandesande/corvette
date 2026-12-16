//! The identity-gated, read-only API over a Unix socket nginx alone can reach,
//! so `Remote-User`/`Remote-Role` cannot be spoofed from outside it.

use corvette_api::{ClipLinkAnswer, ErrorBody, Health};
use corvette_media_bridge::review_picture;
use serde_json::json;
use std::borrow::Cow;
use std::future::Future;
use std::io::{Read as _, Seek as _};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

pub mod activity;
pub mod auth;
pub mod camera_enabled;
pub mod clip_link;
pub mod config;
pub mod database;
mod decoder_pipe;
pub mod detection;
pub mod detection_config;
pub mod download;
pub mod events;
pub mod pictures;
pub mod playlist;
pub mod range_still;
pub mod rebase;
pub mod recordings;
pub mod saved;
pub mod scrub;
pub mod status;
pub mod still;
pub mod window_still;

use crate::api_server::activity::ActivityQuery;
use crate::api_server::config::ConfigSource;
use crate::api_server::status::StatusState;

const API_PREFIX: &str = "/corvette/api/v1/";

pub const SOCKET_PATH_ENV: &str = "CORVETTE_API_SOCKET";

const MAX_REQUEST_HEADER_BYTES: usize = 8192;

pub const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);

/// Whole-connection timeout for the camera-enabled POST route, whose relay budgets 20 s.
pub(crate) const TOGGLE_CONNECTION_TIMEOUT: Duration = Duration::from_secs(25);

/// Seconds since the Unix epoch, the unit of every stored `start` and `end`.
type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

fn system_clock() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

enum Word {
    Sentence(corvette_log::Level, corvette_log::Component, String),
    /// A repeating fault: the first occurrence warns, the shared window closes counted.
    CountedFault(String),
}

/// Every unit this helper serves is an api route, so every tabled word is component api.
fn classify_word(unit: &str, event: &str, detail: &str) -> Word {
    use corvette_log::{Component::Api, Level};
    let level = match event {
        // A route fault that answers 503 is warn; a failed database read is the broken dependency itself.
        "clip-link-read-error" | "clip-link-task-error" | "probe-error" => Level::Error,
        "recording-index-readable" | "startup-sweep" => Level::Info,
        "chunk-built" => Level::Debug,
        "accept-error"
        | "request-incomplete"
        | "connection-timeout"
        | "response-write-error"
        | "request-read-error" => {
            return Word::CountedFault(format!("{unit}: {event} {detail}"));
        }
        // Warn answers the family's fault rows and any word no row tabled.
        _ => Level::Warn,
    };
    let sentence = if detail.is_empty() {
        format!("{unit}: {event}")
    } else {
        format!("{unit}: {event} {detail}")
    };
    Word::Sentence(level, Api, sentence)
}

/// The one shared fault window: no camera is in scope at these sites, so the key is the component alone.
static API_FAULTS: std::sync::OnceLock<std::sync::Mutex<corvette_log::RateWindow>> =
    std::sync::OnceLock::new();

fn api_faults() -> &'static std::sync::Mutex<corvette_log::RateWindow> {
    API_FAULTS.get_or_init(std::sync::Mutex::default)
}

/// Closes every open fault window as the clock would at `now`, so a burst's summary line arrives inside a test.
#[cfg(test)]
pub(crate) fn close_api_faults_at(now: u64) {
    api_faults()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .close_expired(now);
}

fn entry_point(level: corvette_log::Level) -> fn(corvette_log::Component, String) {
    match level {
        corvette_log::Level::Error => corvette_log::error,
        corvette_log::Level::Warn => corvette_log::warn,
        corvette_log::Level::Info => corvette_log::info,
        corvette_log::Level::Debug => corvette_log::debug,
        corvette_log::Level::Trace => corvette_log::trace,
    }
}

/// One structured log line: every word goes out in the one line format, at its family's level.
pub(crate) fn log_event(unit: &str, event: &str, detail: impl std::fmt::Display) {
    let detail = detail.to_string();
    match classify_word(unit, event, &detail) {
        Word::Sentence(level, component, sentence) => entry_point(level)(component, sentence),
        Word::CountedFault(sentence) => {
            let now = corvette_log::now_epoch_seconds();
            let first = api_faults()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe(now, corvette_log::Component::Api, None, event)
                == corvette_log::Occurrence::First;
            if first {
                corvette_log::warn(corvette_log::Component::Api, sentence);
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Request {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
    body_len: Option<usize>,
    if_match: Option<String>,
    content_type: Option<String>,
    range: Option<String>,
    remote_user: Option<String>,
    remote_role: String,
    authorization: Option<String>,
    cookie: Option<String>,
    // One entry per `X-Forwarded-For` line in the order they arrived on the wire.
    x_forwarded_for: Vec<String>,
    x_forwarded_proto: Option<String>,
    // The store-fed role→camera table this request's identity was verified against.
    roles_override: Option<Arc<std::collections::BTreeMap<String, Vec<String>>>>,
}

impl Request {
    fn camera_access(&self) -> config::CameraAccess<'_> {
        config::CameraAccess {
            role: &self.remote_role,
            grants: self.roles_override.as_deref(),
        }
    }
}

pub(crate) struct Response {
    status: Cow<'static, str>,
    body: Vec<u8>,
    content_type: Cow<'static, str>,
    cache_control: Cow<'static, str>,
    extra: Vec<(Cow<'static, str>, String)>,
    stream: Option<ResponseStream>,
}

pub(crate) enum ResponseStream {
    Download(download::StreamBody),
    File(FileRange),
}

/// An open file and the byte range its body answers, streamed at write time.
pub(crate) struct FileRange {
    file: std::fs::File,
    start: u64,
    length: u64,
}

impl Response {
    const fn json(status: &'static str, body: Vec<u8>) -> Self {
        Self {
            status: Cow::Borrowed(status),
            body,
            content_type: Cow::Borrowed("application/json"),
            cache_control: Cow::Borrowed("no-store"),
            extra: Vec::new(),
            stream: None,
        }
    }

    // A browser keeps the last session cookie it is given, so a refresh must not follow
    // the cookie a handler set for this very request.
    fn carries_session_cookie(&self) -> bool {
        let prefix = format!("{}=", auth::identity::COOKIE_NAME);
        self.extra
            .iter()
            .any(|(header, value)| header == "Set-Cookie" && value.starts_with(&prefix))
    }

    const fn jpeg(body: Vec<u8>) -> Self {
        Self {
            status: Cow::Borrowed("200 OK"),
            body,
            content_type: Cow::Borrowed("image/jpeg"),
            cache_control: Cow::Borrowed("no-store"),
            extra: Vec::new(),
            stream: None,
        }
    }
}

enum Ready {
    ClosedEarly,
    Answer {
        response: Box<Response>,
        drain_after_write: bool,
    },
}

/// Per-connection settings handed to every request the connection carries.
#[derive(Clone)]
pub(crate) struct ConnectionContext {
    timeout: Duration,
    detection: detection::Relay,
    config: Arc<ConfigSource>,
    index_path: PathBuf,
    media_root: PathBuf,
    clock: Clock,
    status_state: Arc<StatusState>,
    range_stills: Arc<range_still::RangeStills>,
    window_stills: Arc<window_still::WindowStills>,
    scrub_chunks: Arc<scrub::ScrubChunks>,
    identity: Arc<auth::identity::IdentityState>,
    login_limiter: Arc<auth::rate_limit::RateLimiter>,
    proxy_depth: usize,
    saved: Arc<saved::Store>,
}

pub struct ApiServer {
    listener: UnixListener,
    socket_path: PathBuf,
    connection_timeout: Duration,
    config: Arc<ConfigSource>,
    db_path: PathBuf,
    index_path: PathBuf,
    media_root: Option<PathBuf>,
    clock: Clock,
    status_state: Arc<StatusState>,
    detection: detection::Relay,
    ffmpeg_program: PathBuf,
    window_stills: Arc<window_still::WindowStills>,
    identity: Arc<auth::identity::IdentityState>,
    login_limiter: Arc<auth::rate_limit::RateLimiter>,
    proxy_depth: usize,
    saved_max_percent: u64,
    saved_warn_percent: u64,
}

impl std::fmt::Debug for ApiServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiServer")
            .field("socket_path", &self.socket_path)
            .field("connection_timeout", &self.connection_timeout)
            .field("db_path", &self.db_path)
            .field("index_path", &self.index_path)
            .field("media_root", &self.media_root)
            .finish_non_exhaustive()
    }
}

impl ApiServer {
    /// Binds the socket at `socket_path`, removing a stale file first; accepts
    /// nothing until [`Self::serve_until`].
    ///
    /// # Errors
    ///
    /// Returns an error if removing a stale file, binding, or setting permissions fails.
    pub fn bind(
        socket_path: &Path,
        connection_timeout: Duration,
        config: Arc<ConfigSource>,
        db_path: &Path,
    ) -> std::io::Result<Self> {
        let step = crate::startup::Step::begin("api", "api-bind", crate::startup::API_BIND_DOING);
        // A crashed run can leave the socket file here; bind would fail on it.
        if socket_path.exists() {
            std::fs::remove_file(socket_path)?;
        }
        let listener = UnixListener::bind(socket_path)?;
        // nginx lacks CAP_DAC_OVERRIDE, so it needs write access to the socket
        // file itself; the socket's directory is the access boundary.
        std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o666))?;
        let server = Self {
            listener,
            socket_path: socket_path.to_path_buf(),
            connection_timeout,
            config,
            db_path: db_path.to_path_buf(),
            index_path: PathBuf::from(recordings::DEFAULT_INDEX_PATH),
            media_root: None,
            clock: Arc::new(system_clock),
            status_state: Arc::new(StatusState::default()),
            detection: detection::Relay::default(),
            ffmpeg_program: PathBuf::from(range_still::DEFAULT_PROGRAM),
            window_stills: Arc::new(window_still::WindowStills::new(
                Path::new(range_still::DEFAULT_PROGRAM),
                window_still::FRESH_WINDOW,
                window_still::DECODE_DEADLINE,
                std::collections::HashMap::new(),
                Arc::new(|_camera| None),
            )),
            identity: Arc::new(auth::identity::IdentityState::headers()),
            login_limiter: Arc::new(auth::rate_limit::RateLimiter::new()),
            proxy_depth: auth::rate_limit::DEFAULT_PROXY_DEPTH,
            saved_max_percent: saved::SHARE_MAX_PERCENT,
            saved_warn_percent: saved::SHARE_WARN_PERCENT,
        };
        let bound_ms = step.elapsed().as_millis();
        step.stop();
        corvette_log::info(
            corvette_log::Component::Api,
            format_args!("socket {} bound in {bound_ms} ms", socket_path.display()),
        );
        Ok(server)
    }

    #[must_use]
    pub fn with_ffmpeg_program(mut self, program: &Path) -> Self {
        self.ffmpeg_program = program.to_path_buf();
        self
    }

    /// The media directory holding `saved/`, `reviews/`, `recordings/` and strips; unset, the index path's parent.
    #[must_use]
    pub fn with_media_root(mut self, media_root: &Path) -> Self {
        self.media_root = Some(media_root.to_path_buf());
        self
    }

    #[must_use]
    pub fn with_index_path(mut self, index_path: &Path) -> Self {
        self.index_path = index_path.to_path_buf();
        self
    }

    /// The live-window source behind the still route and the review publisher's snapshots.
    #[must_use]
    pub fn with_window_stills(mut self, stills: Arc<window_still::WindowStills>) -> Self {
        self.window_stills = stills;
        self
    }

    #[must_use]
    pub fn with_detection_socket(mut self, path: PathBuf) -> Self {
        self.detection.socket = Some(path);
        self
    }

    #[must_use]
    pub const fn with_detection_timeouts(mut self, connect: Duration, total: Duration) -> Self {
        self.detection.timeouts = Some((connect, total));
        self
    }

    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    #[must_use]
    pub fn with_identity(mut self, identity: auth::identity::IdentityState) -> Self {
        self.identity = Arc::new(identity);
        self
    }

    #[must_use]
    pub const fn with_proxy_depth(mut self, proxy_depth: usize) -> Self {
        self.proxy_depth = proxy_depth;
        self
    }

    /// The disk shares the saved routes answer with, from the camera file's `[saved]` keys.
    #[must_use]
    pub const fn with_saved_shares(mut self, max_percent: u64, warn_percent: u64) -> Self {
        self.saved_max_percent = max_percent;
        self.saved_warn_percent = warn_percent;
        self
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Serves connections on the bound socket until `shutdown` resolves, then drops the listener and unlinks the socket path.
    pub async fn serve_until(self, shutdown: impl Future<Output = ()> + Send) {
        let Self {
            listener,
            socket_path,
            connection_timeout,
            config,
            db_path: _,
            index_path,
            media_root,
            clock,
            status_state,
            detection,
            ffmpeg_program,
            window_stills,
            identity,
            login_limiter,
            proxy_depth,
            saved_max_percent,
            saved_warn_percent,
        } = self;
        let media_root = media_root.unwrap_or_else(|| {
            index_path
                .parent()
                .map_or_else(PathBuf::new, Path::to_path_buf)
        });
        let saved = Arc::new(saved::Store::new(
            &media_root,
            saved_max_percent,
            saved_warn_percent,
        ));
        saved.sweep_at_startup();
        let context = ConnectionContext {
            timeout: connection_timeout,
            detection,
            config,
            index_path,
            media_root,
            clock,
            status_state,
            range_stills: Arc::new(range_still::RangeStills::new(&ffmpeg_program)),
            window_stills,
            scrub_chunks: Arc::new(scrub::ScrubChunks::default()),
            identity,
            login_limiter,
            proxy_depth,
            saved,
        };
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _peer)) => {
                        let context = context.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, &context).await;
                        });
                    }
                    Err(err) => log_event("listener", "accept-error", err),
                },
            }
        }
        drop(listener);
        if let Err(err) = std::fs::remove_file(&socket_path) {
            log_event("listener", "socket-unlink-failed", err);
        }
    }
}

async fn handle_connection(mut stream: UnixStream, context: &ConnectionContext) {
    // The connection deadline covers everything up to the answer being ready to write.
    // A streamed body then continues under the per-write inactivity bound in `download`.
    let start = tokio::time::Instant::now();
    // The head read keeps the default bound for every route; a route may lengthen the
    // connection only once its parsed head names it, counted from the same instant.
    let head = match tokio::time::timeout(context.timeout, read_head(&mut stream)).await {
        Err(_elapsed) => {
            connection_timeout_log(context.timeout);
            return;
        }
        Ok(head) => head,
    };
    let (timeout, ready) = match head {
        Head::Done(ready) => (context.timeout, ready),
        Head::Parsed {
            request,
            body_prefix,
        } => {
            let timeout = route_connection_timeout(&request, context.timeout);
            let relayed = read_body_and_route(&mut stream, context, *request, body_prefix);
            let left = timeout.saturating_sub(start.elapsed());
            match tokio::time::timeout(left, relayed).await {
                Err(_elapsed) => {
                    connection_timeout_log(timeout);
                    return;
                }
                Ok(ready) => (timeout, ready),
            }
        }
    };
    match ready {
        Ready::ClosedEarly => log_event(
            "http",
            "request-incomplete",
            "peer closed before a complete request header block arrived",
        ),
        Ready::Answer {
            mut response,
            drain_after_write,
        } => {
            if response.stream.is_some() {
                if let Err(err) = write_response(&mut stream, &mut response).await {
                    log_event("http", "response-write-error", err);
                }
            } else {
                let write = write_response(&mut stream, &mut response);
                let left = timeout.saturating_sub(start.elapsed());
                match tokio::time::timeout(left, write).await {
                    Err(_elapsed) => connection_timeout_log(timeout),
                    Ok(Err(err)) => log_event("http", "response-write-error", err),
                    Ok(Ok(())) => {}
                }
            }
            if drain_after_write {
                drain_buffered(&stream);
            }
        }
    }
}

/// The whole-connection timeout for a parsed request. The camera-enabled POST route
/// outlasts the 20 s its relay budgets for the service's camera join.
fn route_connection_timeout(request: &Request, default: Duration) -> Duration {
    if request.method == "POST" && camera_enabled::serves(&request.path) {
        TOGGLE_CONNECTION_TIMEOUT
    } else {
        default
    }
}

fn connection_timeout_log(timeout: Duration) {
    log_event(
        "http",
        "connection-timeout",
        format!(
            "peer did not complete a request within {timeout:?}; closed to avoid leaking the connection"
        ),
    );
}

enum Head {
    Done(Ready),
    Parsed {
        request: Box<Request>,
        body_prefix: Vec<u8>,
    },
}

async fn read_head(stream: &mut UnixStream) -> Head {
    let (block, body_prefix) = match read_header_block(stream).await {
        HeaderRead::Complete(block, prefix) => (block, prefix),
        HeaderRead::TooLarge => {
            return Head::Done(Ready::Answer {
                response: Box::new(bad_request("request header block exceeded the size limit")),
                drain_after_write: true,
            });
        }
        HeaderRead::Closed => return Head::Done(Ready::ClosedEarly),
    };
    match parse_request(&block) {
        Ok(request) => Head::Parsed {
            request: Box::new(request),
            body_prefix,
        },
        Err(reason) => Head::Done(Ready::Answer {
            response: Box::new(bad_request(&reason)),
            drain_after_write: false,
        }),
    }
}

async fn read_body_and_route(
    stream: &mut UnixStream,
    context: &ConnectionContext,
    mut request: Request,
    body_prefix: Vec<u8>,
) -> Ready {
    if let Some(length) = request
        .body_len
        .filter(|length| *length > 0 && *length <= detection_config::MAX_BODY_BYTES)
    {
        let mut body = body_prefix;
        body.truncate(length);
        let missing = length.saturating_sub(body.len());
        if missing > 0 {
            let mut tail = vec![0_u8; missing];
            match stream.read_exact(&mut tail).await {
                Ok(_read) => body.extend_from_slice(&tail),
                Err(err) => {
                    log_event("http", "request-read-error", err);
                    return Ready::ClosedEarly;
                }
            }
        }
        request.body = body;
    }
    let drain_after_write = request
        .body_len
        .is_some_and(|len| len > detection_config::MAX_BODY_BYTES);
    let response = route(&request, context).await;
    Ready::Answer {
        response: Box::new(response),
        drain_after_write,
    }
}

enum HeaderRead {
    Complete(Vec<u8>, Vec<u8>),
    TooLarge,
    Closed,
}

async fn read_header_block(stream: &mut UnixStream) -> HeaderRead {
    let mut buffer = Vec::new();
    loop {
        if let Some(end) = find_header_end(&buffer) {
            // Body bytes can already sit in the buffer after the terminator.
            let prefix = buffer.split_off(end.saturating_add(4));
            buffer.truncate(end);
            return HeaderRead::Complete(buffer, prefix);
        }
        // Reads are sized to the room left, so a terminator past the limit is never seen.
        let remaining = MAX_REQUEST_HEADER_BYTES.saturating_sub(buffer.len());
        if remaining == 0 {
            return HeaderRead::TooLarge;
        }
        let mut chunk = vec![0_u8; remaining];
        match stream.read(&mut chunk).await {
            Ok(0) => return HeaderRead::Closed,
            Ok(read) => {
                chunk.truncate(read);
                buffer.append(&mut chunk);
            }
            Err(err) => {
                log_event("http", "request-read-error", err);
                return HeaderRead::Closed;
            }
        }
    }
}

pub(crate) fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

pub(crate) fn split_http_head(buffer: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = find_header_end(buffer)?;
    Some((buffer.get(..end)?, buffer.get(end.saturating_add(4)..)?))
}

fn split_at_crlf(block: &[u8]) -> Option<(&[u8], &[u8])> {
    let index = block.windows(2).position(|window| window == b"\r\n")?;
    Some((block.get(..index)?, block.get(index.saturating_add(2)..)?))
}

pub(crate) fn split_header_lines(block: &[u8]) -> (&[u8], Vec<&[u8]>) {
    let Some((first, mut rest)) = split_at_crlf(block) else {
        return (block, Vec::new());
    };
    let mut lines = Vec::new();
    while let Some((line, tail)) = split_at_crlf(rest) {
        lines.push(line);
        rest = tail;
    }
    lines.push(rest);
    (first, lines)
}

/// The body length one `Content-Length` line announces; overflow counts as over the bound.
fn declared_body_length(value: &[u8]) -> Result<usize, String> {
    let digits = utf8(value)
        .ok_or_else(|| "Content-Length is not valid UTF-8".to_owned())?
        .trim_matches(' ');
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("Content-Length must be a plain number for a request with a body".to_owned());
    }
    Ok(digits.parse::<usize>().unwrap_or(usize::MAX))
}

/// Stores a single-occurrence header value; the second line of the same name is an error.
fn capture_once(seen: &mut Option<String>, value: &[u8], label: &str) -> Result<(), String> {
    if seen.is_some() {
        return Err(format!("more than one {label} header"));
    }
    let text = utf8(value)
        .ok_or_else(|| format!("{label} value is not valid UTF-8"))?
        .trim_matches(' ');
    *seen = Some(text.to_owned());
    Ok(())
}

fn capture_body_length(
    body_method: bool,
    body_len: &mut Option<usize>,
    value: &[u8],
) -> Result<(), String> {
    if body_method {
        if body_len.is_some() {
            return Err("more than one Content-Length header".to_owned());
        }
        *body_len = Some(declared_body_length(value)?);
    } else if utf8(value).is_none_or(|text| text.trim_matches(' ') != "0") {
        return Err("Content-Length other than 0 is not accepted".to_owned());
    }
    Ok(())
}

fn parse_request(block: &[u8]) -> Result<Request, String> {
    let (request_line, lines) = split_header_lines(block);
    if request_line.is_empty() {
        return Err("missing request line".to_owned());
    }
    let (method, path, query) = parse_request_line(request_line)?;
    let body_method = matches!(method, "PUT" | "POST");

    let mut remote_user: Option<String> = None;
    let mut remote_role: Option<String> = None;
    let mut user_count = 0_u32;
    let mut role_count = 0_u32;
    let mut body_len: Option<usize> = None;
    let mut if_match: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut range: Option<String> = None;
    let mut authorization: Option<String> = None;
    let mut cookie: Option<String> = None;
    let mut x_forwarded_for: Vec<String> = Vec::new();
    let mut x_forwarded_proto: Option<String> = None;

    for line in lines {
        // A leading space or tab is an obs-fold continuation; never accepted.
        if line
            .first()
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            return Err("obs-fold header continuation is not accepted".to_owned());
        }
        let (name, value) =
            split_at_byte(line, b':').ok_or_else(|| "header line without a colon".to_owned())?;
        if !is_valid_header_name(name) {
            return Err("malformed header name".to_owned());
        }
        match name.to_ascii_lowercase().as_slice() {
            b"transfer-encoding" => {
                return Err("Transfer-Encoding is not accepted".to_owned());
            }
            b"content-length" => capture_body_length(body_method, &mut body_len, value)?,
            b"if-match" => capture_once(&mut if_match, value, "If-Match")?,
            b"content-type" => capture_once(&mut content_type, value, "Content-Type")?,
            b"range" => capture_once(&mut range, value, "Range")?,
            b"authorization" if authorization.is_none() => {
                authorization = utf8(value).map(|text| text.trim_matches(' ').to_owned());
            }
            b"cookie" if cookie.is_none() => {
                cookie = utf8(value).map(|text| text.trim_matches(' ').to_owned());
            }
            b"x-forwarded-for" => {
                if let Some(text) = utf8(value) {
                    x_forwarded_for.push(text.trim_matches(' ').to_owned());
                }
            }
            b"x-forwarded-proto" if x_forwarded_proto.is_none() => {
                x_forwarded_proto = utf8(value).map(|text| text.trim_matches(' ').to_owned());
            }
            b"remote-user" => {
                user_count = user_count.saturating_add(1);
                if remote_user.is_none() {
                    let user = utf8(value)
                        .ok_or_else(|| "Remote-User value is not valid UTF-8".to_owned())?
                        .trim_matches(' ');
                    remote_user = Some(user.to_owned());
                }
            }
            b"remote-role" => {
                role_count = role_count.saturating_add(1);
                if remote_role.is_none() {
                    let role = utf8(value)
                        .ok_or_else(|| "Remote-Role value is not valid UTF-8".to_owned())?
                        .trim_matches(' ');
                    remote_role = Some(role.to_owned());
                }
            }
            _ => {}
        }
    }

    if user_count > 1 {
        return Err("more than one Remote-User header".to_owned());
    }
    if role_count > 1 {
        return Err("more than one Remote-Role header".to_owned());
    }
    Ok(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        body: Vec::new(),
        body_len,
        if_match,
        content_type,
        range,
        remote_user,
        remote_role: remote_role.unwrap_or_default(),
        authorization,
        cookie,
        x_forwarded_for,
        x_forwarded_proto,
        roles_override: None,
    })
}

fn parse_request_line(line: &[u8]) -> Result<(&str, &str, &str), String> {
    let line =
        std::str::from_utf8(line).map_err(|_| "request line is not valid UTF-8".to_owned())?;
    let parts: Vec<&str> = line.split(' ').collect();
    let [method, target, version] = parts.as_slice() else {
        return Err("request line is not `GET <target> HTTP/1.0`".to_owned());
    };
    let (method, target, version) = (*method, *target, *version);
    let target_ok = target.starts_with('/');
    let body_method = matches!(method, "PUT" | "POST");
    let relayed_write_route = detection_config::serves(target) || camera_enabled::serves(target);
    // The auth routes reach the router with their own methods; every other path keeps GET-only.
    let auth_route = auth::routes::serves(target) || auth::users::serves(target);
    let saved_route = saved::method_served(method, target);
    if !(method == "GET"
        || (body_method && target_ok && relayed_write_route)
        || auth_route
        || saved_route)
    {
        return Err(format!("method {method} is not GET"));
    }
    if version != "HTTP/1.0" && version != "HTTP/1.1" {
        return Err(format!("version {version} is not HTTP/1.0 or HTTP/1.1"));
    }
    if !target.starts_with('/') {
        return Err("request target does not start with /".to_owned());
    }
    let path_and_query = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    Ok((method, path_and_query.0, path_and_query.1))
}

pub(crate) fn split_at_byte(bytes: &[u8], byte: u8) -> Option<(&[u8], &[u8])> {
    let index = bytes.iter().position(|candidate| *candidate == byte)?;
    Some((bytes.get(..index)?, bytes.get(index.saturating_add(1)..)?))
}

fn is_valid_header_name(name: &[u8]) -> bool {
    !name.is_empty()
        && !name
            .iter()
            .any(|byte| *byte < 0x20 || *byte == 0x7F || *byte == b' ')
}

pub(crate) fn utf8(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes).ok()
}

/// Every route the service serves; the router matches nothing else.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    Activity,
    CameraStatus,
    Cameras,
    ClipLink,
    DetectionStatus,
    Events,
    Health,
    Performance,
    Recordings,
}

impl Route {
    pub const ALL: [Self; 9] = [
        Self::Activity,
        Self::CameraStatus,
        Self::Cameras,
        Self::ClipLink,
        Self::DetectionStatus,
        Self::Events,
        Self::Health,
        Self::Performance,
        Self::Recordings,
    ];

    #[must_use]
    pub fn path(self) -> String {
        match self {
            Self::Activity => format!("{API_PREFIX}activity"),
            Self::CameraStatus => format!("{API_PREFIX}cameras/status"),
            Self::Cameras => format!("{API_PREFIX}cameras"),
            Self::ClipLink => format!("{API_PREFIX}clip-link"),
            Self::DetectionStatus => format!("{API_PREFIX}detection/status"),
            Self::Events => format!("{API_PREFIX}events"),
            Self::Health => format!("{API_PREFIX}health"),
            Self::Performance => format!("{API_PREFIX}performance"),
            Self::Recordings => format!("{API_PREFIX}recordings"),
        }
    }
}

enum Resolved {
    Headered(String),
    Tokened {
        user: String,
        role: String,
        reissued: Option<String>,
        grants: Arc<std::collections::BTreeMap<String, Vec<String>>>,
    },
    Anonymous,
}

async fn route(request: &Request, context: &ConnectionContext) -> Response {
    if let Some(response) = auth::routes::handle_open(request, context).await {
        return response;
    }
    if let Some(response) = auth::users::handle_open(request, context).await {
        return response;
    }
    match resolve_identity(request, context) {
        Resolved::Anonymous => unauthorized(),
        Resolved::Headered(user) => dispatch(request, &user, context).await,
        Resolved::Tokened {
            user,
            role,
            reissued,
            grants,
        } => {
            let mut request = request.clone();
            request.remote_role = role;
            request.roles_override = Some(grants);
            let mut response = dispatch(&request, &user, context).await;
            if let Some(token) = reissued
                && !response.carries_session_cookie()
            {
                response.extra.push((
                    Cow::Borrowed("Set-Cookie"),
                    auth::identity::session_cookie_text(
                        &token,
                        auth::routes::forwarded_https(&request),
                    ),
                ));
            }
            response
        }
    }
}

/// Headers mode trusts the forwarded identity alone. In the parallel window a valid
/// forwarded identity wins and otherwise the store-backed token is checked; in
/// cookie mode the forwarded headers are ignored and only the token counts.
fn resolve_identity(request: &Request, context: &ConnectionContext) -> Resolved {
    let mode = context.identity.mode();
    if mode == auth::identity::IdentityMode::Headers {
        return auth::identity::header_identity(request)
            .map_or(Resolved::Anonymous, Resolved::Headered);
    }
    if mode == auth::identity::IdentityMode::HeadersCookie
        && let Some(user) = auth::identity::header_identity(request)
    {
        return Resolved::Headered(user);
    }
    resolve_token(request, context)
}

fn resolve_token(request: &Request, context: &ConnectionContext) -> Resolved {
    let Some(token) = auth::identity::session_token(request) else {
        return Resolved::Anonymous;
    };
    let Ok(users) = context.identity.users() else {
        return Resolved::Anonymous;
    };
    let Ok(grants) = context.identity.camera_grants() else {
        return Resolved::Anonymous;
    };
    let now = Duration::from_secs_f64((context.clock)().max(0.0)).as_secs();
    match auth::session::verify(&token, &users, context.identity.keys(), now) {
        auth::session::Verdict::Valid { user, reissued } => {
            let Some(found) = users.iter().find(|candidate| candidate.name == user) else {
                return Resolved::Anonymous;
            };
            Resolved::Tokened {
                user,
                role: found.role.clone(),
                reissued,
                grants,
            }
        }
        _ => Resolved::Anonymous,
    }
}

fn relayed_state_change(request: &Request) -> bool {
    let writes = matches!(request.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE");
    writes && (detection_config::is_apply(request) || camera_enabled::serves(&request.path))
}

async fn dispatch(request: &Request, user: &str, context: &ConnectionContext) -> Response {
    if let Some(response) = auth::routes::session_response(request, user, context) {
        return response;
    }
    if let Some(response) = auth::users::handle(request, user, context).await {
        return response;
    }
    let ConnectionContext {
        detection,
        config,
        index_path: index,
        media_root,
        clock,
        status_state: state,
        window_stills: stills,
        scrub_chunks: chunks,
        ..
    } = context;
    if context.identity.mode() != auth::identity::IdentityMode::Headers
        && relayed_state_change(request)
        && !auth::routes::content_is_json(request)
    {
        return error_response(
            "415 Unsupported Media Type",
            "unsupported_media_type",
            "relayed writes need Content-Type: application/json",
        );
    }
    if detection_config::serves(&request.path) {
        return detection_config::forward(request, user, detection).await;
    }
    if let Some(segment) = camera_enabled::enabled_segment(&request.path) {
        return camera_enabled::forward(request, segment, user, detection).await;
    }
    if let Some(segment) = still::camera_segment(&request.path) {
        return still_picture(request, config, segment, detection, clock, state, stills).await;
    }
    if let Some(segment) = detection::objects_segment(&request.path) {
        return detection::objects(request, config, segment, detection).await;
    }
    if let Some(still_range) = range_still::still_parts(&request.path) {
        return range_still::handle(request, still_range, context).await;
    }
    if let Some(media) = playlist::media_parts(&request.path) {
        return playlist::handle(request, config, index, media_root, media).await;
    }
    if let Some(address) = scrub::chunk_parts(&request.path) {
        return scrub::handle(request, config, detection, media_root, address, chunks).await;
    }
    if let Some(address) = pictures::picture_parts(&request.path) {
        return pictures::handle(request, config, detection, media_root, address).await;
    }
    if let Some(segment) = events::picture_id_segment(&request.path) {
        return event_picture(request, config, index, media_root, segment).await;
    }
    if let Some(segment) = events::review_id_segment(&request.path) {
        return event_detail(request, config, index, media_root, segment, clock).await;
    }
    if let Some(target) = saved::route_parts(&request.path) {
        return saved::handle(request, target, user, context).await;
    }
    let Some(route) = Route::ALL
        .into_iter()
        .find(|candidate| candidate.path() == request.path)
    else {
        return not_found();
    };
    match route {
        Route::Activity => activity(request, config, index, media_root, clock).await,
        Route::CameraStatus => {
            camera_status(
                config,
                state,
                index,
                request.camera_access(),
                detection,
                clock,
            )
            .await
        }
        Route::Cameras => cameras(config, request.camera_access(), detection).await,
        Route::ClipLink => clip_link(request, config, index, media_root, clock).await,
        Route::DetectionStatus => {
            detection::status(config, request.camera_access(), detection).await
        }
        Route::Events => events_list(request, config, index, media_root, clock).await,
        Route::Health => health(config, index).await,
        Route::Performance => {
            detection::performance(request, config, request.camera_access(), detection).await
        }
        Route::Recordings => recordings(request, config, index).await,
    }
}

async fn cameras(
    config: &ConfigSource,
    access: config::CameraAccess<'_>,
    detection: &detection::Relay,
) -> Response {
    match config
        .camera_list_json(access, camera_enabled::camera_flags(detection).await)
        .await
    {
        Ok(body) => Response::json("200 OK", body),
        Err(err) => config_unavailable(&err),
    }
}

async fn camera_status(
    config: &ConfigSource,
    status_state: &StatusState,
    index_path: &Path,
    access: config::CameraAccess<'_>,
    detection: &detection::Relay,
    clock: &Clock,
) -> Response {
    let mut entries = match config.camera_entries_for_role(access).await {
        Ok(entries) => entries,
        Err(err) => return config_unavailable(&err),
    };
    // No usable measurement leaves every frame rate unknown; the route still serves.
    let (fps, flags) = match status::measured_fps(detection).await {
        Ok(read) => read,
        Err(reason) => {
            log_event("status", "fetch-error", &reason);
            (None, camera_enabled::StatusFlags::Unreadable)
        }
    };
    camera_enabled::apply_flags(&mut entries, &flags);
    let now = clock();
    // rusqlite is synchronous: the recording-index read moves off the async worker.
    let camera_names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
    let index_path = index_path.to_path_buf();
    let read = tokio::task::spawn_blocking(move || {
        recordings::recording_states(&index_path, &camera_names, now)
    })
    .await;
    let recording = if let Ok(Ok(flags)) = read {
        if status_state.note_index_success() {
            log_event("status", "recording-index-readable", "");
        }
        flags
    } else {
        if status_state.note_index_failure() {
            log_event("status", "recording-index-unreadable", "");
        }
        vec![false; entries.len()]
    };
    Response::json(
        "200 OK",
        status::status_body(&entries, fps.as_ref(), status_state, &recording, now),
    )
}

async fn recordings(request: &Request, config: &ConfigSource, index_path: &Path) -> Response {
    let query = match recordings::RecordingsQuery::parse(&request.query) {
        Ok(query) => query,
        Err(reason) => return bad_request(&reason),
    };
    let allowed = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    let cameras = match &query.camera {
        Some(camera) if allowed.contains(camera) => vec![camera.clone()],
        Some(_) => return no_footage(),
        // A requested name the role may not see drops without a hint it exists.
        None => {
            let mut cameras = allowed;
            if let Some(requested) = &query.cameras {
                cameras.retain(|name| requested.contains(name));
            }
            cameras
        }
    };
    if cameras.is_empty() {
        return Response::json(
            "200 OK",
            recordings::ranges_body(&recordings::CameraRanges::new()),
        );
    }
    let index_path = index_path.to_path_buf();
    let start_ms = recordings::to_millis(query.start);
    let end_ms = recordings::to_millis(query.end);
    let read = tokio::task::spawn_blocking(
        move || -> Result<recordings::CameraRanges, recordings::IndexError> {
            let connection = database::open_read_only(&index_path)?;
            cameras
                .iter()
                .map(|camera| {
                    recordings::overlapping_ranges(&connection, camera, start_ms, end_ms)
                        .map(|ranges| (camera.clone(), ranges))
                })
                .collect()
        },
    )
    .await;
    match read {
        Ok(Ok(per_camera)) => Response::json("200 OK", recordings::ranges_body(&per_camera)),
        Ok(Err(_)) | Err(_) => recording_unavailable(),
    }
}

async fn events_list(
    request: &Request,
    config: &ConfigSource,
    index_path: &Path,
    media_root: &Path,
    clock: &Clock,
) -> Response {
    let query = match events::EventsQuery::parse(&request.query) {
        Ok(query) => query,
        Err(reason) => return bad_request(&reason),
    };
    let mut cameras = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    if let Some(requested) = &query.cameras {
        cameras.retain(|name| requested.contains(name));
    }
    if cameras.is_empty() {
        return Response::json("200 OK", events::empty_list_body());
    }
    let now = clock();
    let index_path = index_path.to_path_buf();
    let media_root = media_root.to_path_buf();
    let read = tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<u8>> {
        let connection = database::open_read_only(&index_path)?;
        events::list_body(&connection, &media_root, &query, &cameras, now)
    })
    .await;
    match read {
        Ok(Ok(body)) => Response::json("200 OK", body),
        Ok(Err(_)) | Err(_) => recording_unavailable(),
    }
}

async fn event_detail(
    request: &Request,
    config: &ConfigSource,
    index_path: &Path,
    media_root: &Path,
    segment: &str,
    clock: &Clock,
) -> Response {
    if let Err(reason) = activity::parse_parameters(&request.query, &[]) {
        return bad_request(&reason);
    }
    let Ok(id) = segment.parse::<i64>() else {
        return review_not_found();
    };
    let cameras = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    let now = clock();
    let index_path = index_path.to_path_buf();
    let media_root = media_root.to_path_buf();
    let read = tokio::task::spawn_blocking(move || -> rusqlite::Result<Option<Vec<u8>>> {
        let connection = database::open_read_only(&index_path)?;
        events::detail_body(&connection, &media_root, id, &cameras, now)
    })
    .await;
    match read {
        Ok(Ok(Some(body))) => Response::json("200 OK", body),
        Ok(Ok(None)) => review_not_found(),
        Ok(Err(_)) | Err(_) => recording_unavailable(),
    }
}

enum PictureAnswer {
    Picture(Vec<u8>),
    ReviewNotFound,
    NoPicture,
    Unreadable,
}

/// `GET /corvette/api/v1/events/<id>/picture.jpg`: the stored bytes for a review the
/// caller may see; a missing file and an invisible review answer different 404 texts.
async fn event_picture(
    request: &Request,
    config: &ConfigSource,
    index_path: &Path,
    media_root: &Path,
    segment: &str,
) -> Response {
    if let Err(reason) = activity::parse_parameters(&request.query, &[]) {
        return bad_request(&reason);
    }
    let Ok(id) = segment.parse::<i64>() else {
        return review_not_found();
    };
    let cameras = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    let index_path = index_path.to_path_buf();
    let media_root = media_root.to_path_buf();
    let answer = tokio::task::spawn_blocking(move || -> PictureAnswer {
        let Ok(connection) = database::open_read_only(&index_path) else {
            return PictureAnswer::Unreadable;
        };
        let Ok(row) = events::picture_row(&connection, id) else {
            return PictureAnswer::Unreadable;
        };
        let Some((camera, start_ms)) = row.filter(|(camera, _)| cameras.contains(camera)) else {
            return PictureAnswer::ReviewNotFound;
        };
        match review_picture::read(&media_root, &camera, start_ms, id) {
            Ok(Some(bytes)) => PictureAnswer::Picture(bytes),
            Ok(None) => PictureAnswer::NoPicture,
            Err(_reason) => PictureAnswer::Unreadable,
        }
    })
    .await;
    match answer {
        Ok(PictureAnswer::Picture(bytes)) => Response::jpeg(bytes),
        Ok(PictureAnswer::ReviewNotFound) => review_not_found(),
        Ok(PictureAnswer::NoPicture) => review_picture_missing(),
        Ok(PictureAnswer::Unreadable) | Err(_) => recording_unavailable(),
    }
}

async fn still_picture(
    request: &Request,
    config: &ConfigSource,
    segment: &str,
    detection: &detection::Relay,
    clock: &Clock,
    status_state: &StatusState,
    window_stills: &window_still::WindowStills,
) -> Response {
    let camera = match activity::percent_decode(segment) {
        Ok(camera) => camera,
        Err(reason) => return bad_request(&reason),
    };
    let height = match still::parse_height(&request.query) {
        Ok(height) => height,
        Err(reason) => return bad_request(&reason),
    };
    let mut entry = match config
        .camera_for_role(request.camera_access(), &camera)
        .await
    {
        Ok(Some(entry)) => entry,
        Ok(None) => return camera_not_found(),
        Err(err) => return config_unavailable(&err),
    };
    let flags = camera_enabled::cached_flags(detection).await;
    camera_enabled::apply_flags(std::slice::from_mut(&mut entry), &flags);
    if !entry.enabled {
        return no_picture();
    }
    match window_stills.picture(&camera, height).await {
        Ok(bytes) => {
            status_state.still_delivered(&entry.name);
            Response::jpeg(bytes)
        }
        Err(detail) => {
            status_state.still_failed(&entry.name, clock());
            log_event("still", "fetch-error", &detail);
            picture_unavailable()
        }
    }
}

async fn activity(
    request: &Request,
    config: &ConfigSource,
    index_path: &Path,
    media_root: &Path,
    clock: &Clock,
) -> Response {
    let now = clock();
    let query = match ActivityQuery::parse(&request.query) {
        Ok(query) => query,
        Err(reason) => return bad_request(&reason),
    };
    let mut cameras = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    if let Some(requested) = &query.cameras {
        cameras.retain(|name| requested.contains(name));
    }
    let body = if cameras.is_empty() {
        activity::empty_body(&query)
    } else {
        let index_path = index_path.to_path_buf();
        let media_root = media_root.to_path_buf();
        let read = tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<u8>> {
            let connection = database::open_read_only(&index_path)?;
            activity::corvette_body(&connection, &media_root, &query, &cameras, now)
        })
        .await;
        match read {
            Ok(Ok(body)) => body,
            Ok(Err(_)) | Err(_) => return recording_unavailable(),
        }
    };
    Response::json("200 OK", body)
}

async fn clip_link(
    request: &Request,
    config: &ConfigSource,
    index_path: &Path,
    media_root: &Path,
    clock: &Clock,
) -> Response {
    let query = match clip_link::ClipLinkQuery::parse(&request.query) {
        Ok(query) => query,
        Err(reason) => return bad_request(&reason),
    };
    let allowed = match config.allowed_camera_names(request.camera_access()).await {
        Ok(cameras) => cameras,
        Err(err) => return config_unavailable(&err),
    };
    if !allowed.contains(&query.camera) {
        return no_footage();
    }
    let index_path = index_path.to_path_buf();
    let store_root = media_root.to_path_buf();
    let camera = query.camera.clone();
    let (start, end) = (query.start, query.end);
    let read = tokio::task::spawn_blocking(move || -> rusqlite::Result<(bool, Option<String>)> {
        let connection = database::open_read_only(&index_path)?;
        let has_footage = clip_link::has_recorded_footage(&connection, &camera, start, end)?;
        let still = has_footage
            .then(|| clip_link::window_still(&connection, &store_root, &camera, start, end))
            .transpose()?
            .flatten();
        Ok((has_footage, still))
    })
    .await;
    let (has_footage, still) = match read {
        Ok(Ok(read)) => read,
        Ok(Err(err)) => {
            log_event("database", "clip-link-read-error", err);
            return database_unavailable();
        }
        Err(err) => {
            log_event("database", "clip-link-task-error", err);
            return database_unavailable();
        }
    };
    if !has_footage {
        return no_footage();
    }
    let answer = ClipLinkAnswer {
        url: activity::playlist_link(
            &query.camera,
            activity::padded_clip_start(query.start),
            activity::padded_clip_end(query.end, clock()),
        )
        .url,
        still,
    };
    Response::json("200 OK", serde_json::to_vec(&answer).unwrap_or_default())
}

async fn health(config: &ConfigSource, index_path: &Path) -> Response {
    let mut failing = Vec::new();
    if let Err(err) = probe_index(index_path).await {
        log_event("database", "probe-error", err);
        failing.push("database unreadable");
    }
    if config.available().await.is_err() {
        failing.push("config unavailable");
    }
    if !failing.is_empty() {
        return error_response("503 Service Unavailable", "unhealthy", &failing.join("; "));
    }
    let body = Health {
        database: "ok".to_owned(),
        config: "ok".to_owned(),
    };
    Response::json("200 OK", serde_json::to_vec(&body).unwrap_or_default())
}

/// One short read proving Corvette's event index opens and answers: its
/// `events` table is queryable. An empty table is healthy; a missing table is not.
const INDEX_PROBE_QUERY: &str = "SELECT 1 FROM events LIMIT 1";

async fn probe_index(index_path: &Path) -> Result<(), String> {
    let index_path = index_path.to_path_buf();
    let probe = move || -> Result<(), String> {
        let connection =
            database::open_read_only(&index_path).map_err(|err| format!("open failed: {err}"))?;
        let mut statement = connection
            .prepare(INDEX_PROBE_QUERY)
            .map_err(|err| format!("probe query failed: {err}"))?;
        statement
            .query([])
            .map(|_| ())
            .map_err(|err| format!("probe query failed: {err}"))
    };
    match tokio::task::spawn_blocking(probe).await {
        Ok(result) => result,
        Err(err) => Err(format!("the index probe task failed: {err}")),
    }
}

fn error_response(status: &'static str, code: &str, message: &str) -> Response {
    let body = ErrorBody {
        code: code.to_owned(),
        message: message.to_owned(),
    };
    // Two String fields; the derived field order code, message matches the Value map order.
    Response::json(status, json!(body).to_string().into_bytes())
}

fn bad_request(message: &str) -> Response {
    error_response("400 Bad Request", "bad_request", message)
}

fn config_unavailable(err: &impl std::fmt::Display) -> Response {
    error_response(
        "503 Service Unavailable",
        "config_unavailable",
        &format!("Frigate configuration is unavailable: {err}"),
    )
}

fn database_unavailable() -> Response {
    error_response(
        "503 Service Unavailable",
        "database_unavailable",
        "Frigate's database could not be read.",
    )
}

fn recording_unavailable() -> Response {
    error_response(
        "503 Service Unavailable",
        "recording_unavailable",
        "The recording index could not be read.",
    )
}

fn unauthorized() -> Response {
    error_response(
        "401 Unauthorized",
        "unauthorized",
        "no identity was supplied",
    )
}

fn not_found() -> Response {
    error_response("404 Not Found", "not_found", "no such route")
}

fn no_footage() -> Response {
    error_response(
        "404 Not Found",
        "not_found",
        "No recorded footage is available for this camera and range.",
    )
}

fn camera_not_found() -> Response {
    error_response("404 Not Found", "not_found", "No such camera.")
}

fn review_not_found() -> Response {
    error_response("404 Not Found", "not_found", "No such review.")
}

fn review_picture_missing() -> Response {
    error_response("404 Not Found", "not_found", "The review has no picture.")
}

fn no_picture() -> Response {
    error_response(
        "404 Not Found",
        "no_picture",
        "The camera is off and has no picture.",
    )
}

fn picture_unavailable() -> Response {
    error_response(
        "503 Service Unavailable",
        "picture_unavailable",
        "The camera's picture could not be fetched.",
    )
}

/// Drains buffered bytes so the close sends a FIN, not an RST that drops the response.
fn drain_buffered(stream: &UnixStream) {
    let mut scratch = [0_u8; 4096];
    while stream.try_read(&mut scratch).is_ok_and(|read| read > 0) {}
}

async fn write_response(stream: &mut UnixStream, response: &mut Response) -> std::io::Result<()> {
    if let Some(body) = response.stream.take() {
        return match body {
            ResponseStream::Download(body) => {
                download::write_streamed(stream, response, body, download::WRITE_INACTIVITY).await
            }
            ResponseStream::File(range) => write_file_range(stream, response, range).await,
        };
    }
    let header = response_header(response, response.body.len());
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&response.body).await?;
    stream.shutdown().await
}

/// The one header block: status line, four fixed lines, the extra headers, and the close line.
fn response_header(response: &Response, content_length: impl std::fmt::Display) -> String {
    let mut header = format!(
        "HTTP/1.0 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\n",
        response.status, response.content_type, content_length, response.cache_control
    );
    for (name, value) in &response.extra {
        header.push_str(name);
        header.push_str(": ");
        header.push_str(value);
        header.push_str("\r\n");
    }
    header.push_str("Connection: close\r\n\r\n");
    header
}

const FILE_CHUNK_BYTES: usize = 64 * 1024;

async fn write_file_range(
    socket: &mut UnixStream,
    response: &Response,
    range: FileRange,
) -> std::io::Result<()> {
    let header = response_header(response, range.length);
    bounded_socket_write(socket, header.as_bytes()).await?;
    let mut file = range.file;
    file.seek(std::io::SeekFrom::Start(range.start))?;
    let mut remaining = range.length;
    let mut chunk = vec![0_u8; FILE_CHUNK_BYTES];
    while remaining > 0 {
        let want = usize::try_from(remaining)
            .unwrap_or(FILE_CHUNK_BYTES)
            .min(FILE_CHUNK_BYTES);
        let (room, _) = chunk.split_at_mut(want);
        let read = file.read(room)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the streamed file ended before its announced length",
            ));
        }
        let (filled, _) = chunk.split_at(read);
        bounded_socket_write(socket, filled).await?;
        remaining = remaining.saturating_sub(read as u64);
    }
    socket.shutdown().await
}

async fn bounded_socket_write(socket: &mut UnixStream, bytes: &[u8]) -> std::io::Result<()> {
    tokio::time::timeout(download::WRITE_INACTIVITY, socket.write_all(bytes))
        .await
        .unwrap_or_else(|_elapsed| Err(std::io::Error::from(std::io::ErrorKind::TimedOut)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(request_line: &str, headers: &[&str]) -> Result<Request, String> {
        let mut block = request_line.as_bytes().to_vec();
        for header in headers {
            block.extend_from_slice(b"\r\n");
            block.extend_from_slice(header.as_bytes());
        }
        parse_request(&block)
    }

    #[test]
    fn tabled_words_go_out_as_the_component_level_and_sentence_their_families_chose() {
        // The debug row needs the level the `[log] api = "debug"` key would resolve to.
        corvette_log::set_level(corvette_log::Component::Api, corvette_log::Level::Debug);
        let ((), captured) = crate::startup::captured_during(|| {
            log_event("status", "fetch-error", "detection socket closed");
            log_event("status", "recording-index-unreadable", "");
            log_event("status", "recording-index-readable", "");
            log_event("scrub", "chunk-built", "camera=front pictures=2");
            log_event("database", "probe-error", "index unreadable");
        });
        corvette_log::set_level(corvette_log::Component::Api, corvette_log::Level::Info);
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertions below would be vacuous"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Api,
                "status: fetch-error detection socket closed".to_string(),
            )),
            "a route fault that keeps serving answers warn: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Api,
                "status: recording-index-unreadable".to_string(),
            )),
            "the unreadable streak warns, with no empty detail hanging behind it: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Info,
                corvette_log::Component::Api,
                "status: recording-index-readable".to_string(),
            )),
            "the index answering again is a state change at info: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Debug,
                corvette_log::Component::Api,
                "scrub: chunk-built camera=front pictures=2".to_string(),
            )),
            "the routine per-request chunk line sits at debug: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Error,
                corvette_log::Component::Api,
                "database: probe-error index unreadable".to_string(),
            )),
            "a failed database read is the broken dependency and errors: {captured:?}"
        );
    }

    #[test]
    fn a_word_no_family_tabled_warns_with_unit_event_and_detail() {
        let ((), captured) = crate::startup::captured_during(|| {
            log_event("status", "no-family-word", "not in any table");
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the assertion below would be vacuous"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Api,
                "status: no-family-word not in any table".to_string(),
            )),
            "a word absent from the table warns instead of vanishing: {captured:?}"
        );
    }

    #[test]
    fn an_api_fault_burst_warns_once_then_closes_with_one_count() {
        let ((), captured) = crate::startup::captured_during(|| {
            close_api_faults_at(corvette_log::now_epoch_seconds() + 61);
            for _ in 0..412 {
                log_event(
                    "http",
                    "connection-timeout",
                    "peer did not complete a request",
                );
            }
            close_api_faults_at(corvette_log::now_epoch_seconds() + 61);
        });
        assert!(
            !captured.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let immediate = captured
            .iter()
            .filter(|(level, component, sentence)| {
                *level == corvette_log::Level::Warn
                    && *component == corvette_log::Component::Api
                    && sentence.starts_with("http: connection-timeout")
                    && !sentence.contains("lines rejected")
            })
            .count();
        assert_eq!(
            immediate, 1,
            "the first faulty connection warns at once and the rest stay quiet: {captured:?}"
        );
        assert!(
            captured.contains(&(
                corvette_log::Level::Warn,
                corvette_log::Component::Api,
                "connection-timeout 412 lines rejected in 60 s".to_string(),
            )),
            "the closed window counts the burst without naming a camera: {captured:?}"
        );
    }

    #[test]
    fn request_line_accepts_get_with_a_leading_slash_target() {
        let request = parse("GET /corvette/api/v1/cameras HTTP/1.0", &[]).expect("valid");
        assert_eq!(request.path, "/corvette/api/v1/cameras");
        assert_eq!(request.query, "");
        assert_eq!(request.remote_user, None);
        assert_eq!(request.remote_role, "");
    }

    #[test]
    fn request_line_splits_the_path_from_the_query() {
        let request = parse("GET /corvette/api/v1/cameras?a=b HTTP/1.1", &[]).expect("valid");
        assert_eq!(request.path, "/corvette/api/v1/cameras");
        assert_eq!(request.query, "a=b");
    }

    #[test]
    fn request_line_rejects_extra_spaces_short_forms_and_bad_versions() {
        assert!(parse("GET  /x HTTP/1.0", &[]).is_err());
        assert!(parse("GET /x", &[]).is_err());
        assert!(parse("GET /x HTTP/2.0", &[]).is_err());
        assert!(parse("POST /x HTTP/1.0", &[]).is_err());
        assert!(parse("GET x HTTP/1.0", &[]).is_err());
    }

    #[test]
    fn identity_headers_are_read_case_insensitively_and_trimmed() {
        let request = parse(
            "GET /x HTTP/1.0",
            &["remote-user: alice ", "Remote-Role:  viewer"],
        )
        .expect("valid");
        assert_eq!(request.remote_user.as_deref(), Some("alice"));
        assert_eq!(request.remote_role, "viewer");
    }

    #[test]
    fn duplicate_identity_headers_are_rejected() {
        assert!(parse("GET /x HTTP/1.0", &["Remote-User: a", "Remote-User: b"]).is_err());
        assert!(parse("GET /x HTTP/1.0", &["Remote-Role: a", "Remote-Role: b"]).is_err());
    }

    #[test]
    fn malformed_headers_and_rejected_headers_are_errors() {
        assert!(parse("GET /x HTTP/1.0", &["no-coline-here"]).is_err());
        assert!(parse("GET /x HTTP/1.0", &[" folded continuation"]).is_err());
        assert!(parse("GET /x HTTP/1.0", &["Transfer-Encoding: chunked"]).is_err());
        assert!(parse("GET /x HTTP/1.0", &["Content-Length: 5"]).is_err());
        assert!(parse("GET /x HTTP/1.0", &["Content-Length: 0"]).is_ok());
    }
}
