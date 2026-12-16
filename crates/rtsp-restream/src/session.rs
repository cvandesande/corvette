//! The server-side RTSP state machine: `OPTIONS`, `DESCRIBE`, `SETUP`, `PLAY`, `TEARDOWN`
//! against a [`StreamProvider`], messages only; socket I/O lives in `server.rs`.

use crate::provider::{StreamInfo, StreamProvider};
use crate::sdp::build_sdp;
use rtsp_types::headers::{
    CONTENT_BASE, CONTENT_TYPE, CSEQ, RtpLowerTransport, RtpProfile, SESSION, Transport,
};
use rtsp_types::{Method, Request, Response, ResponseBuilder, StatusCode, headers};

use std::sync::atomic::{AtomicU64, Ordering};

const IMPLEMENTED_METHODS: [Method; 5] = [
    Method::Options,
    Method::Describe,
    Method::Setup,
    Method::Play,
    Method::Teardown,
];

/// One RTSP session's state, scoped to a single client connection; a
/// `SETUP` is accepted only after a `DESCRIBE` on this connection.
#[derive(Debug, Default)]
pub struct RtspSession {
    state: State,
}

#[derive(Debug, Default, Clone)]
enum State {
    #[default]
    Init,
    Described {
        stream_name: String,
        stream: StreamInfo,
    },
    Ready {
        session_id: String,
        stream_name: String,
        stream: StreamInfo,
        track_index: usize,
        rtp_channel: u8,
    },
    Playing {
        session_id: String,
        stream_name: String,
        stream: StreamInfo,
        track_index: usize,
        rtp_channel: u8,
    },
}

/// The stream, track, and interleaved channel a successful `SETUP`
/// selected; returned by [`RtspSession::setup_track`].
#[derive(Debug, Clone, Copy)]
pub struct SetupTrack<'a> {
    pub stream_name: &'a str,
    pub stream: &'a StreamInfo,
    pub track_index: usize,
    pub rtp_channel: u8,
}

/// A plain counter: a session id only has to be unique, not unguessable.
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

fn allocate_session_id() -> String {
    format!("{:08x}", NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed))
}

impl RtspSession {
    /// Starts a new session in its initial state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Handles one parsed RTSP request against `provider`, returning the response to send back.
    ///
    /// Never panics on request content: malformed or out-of-state requests get an error response.
    pub fn handle_request(
        &mut self,
        provider: &dyn StreamProvider,
        request: &Request<Vec<u8>>,
    ) -> Response<Vec<u8>> {
        match request.method() {
            Method::Options => handle_options(request),
            Method::Describe => self.handle_describe(provider, request),
            Method::Setup => self.handle_setup(request),
            Method::Play => self.handle_play(request),
            Method::Teardown => self.handle_teardown(request),
            _ => respond_empty(request, StatusCode::NotImplemented),
        }
    }

    fn handle_describe(
        &mut self,
        provider: &dyn StreamProvider,
        request: &Request<Vec<u8>>,
    ) -> Response<Vec<u8>> {
        let Some(stream_name) = stream_name_from_uri(request) else {
            return respond_empty(request, StatusCode::BadRequest);
        };

        let Some(stream) = provider.describe(&stream_name) else {
            return respond_empty(request, StatusCode::NotFound);
        };

        let body = build_sdp(&stream);
        self.state = State::Described {
            stream_name,
            stream,
        };

        let content_base = request
            .request_uri()
            .map(std::string::ToString::to_string)
            .unwrap_or_default();

        response_builder(request, StatusCode::Ok)
            .header(CONTENT_TYPE, "application/sdp")
            .header(CONTENT_BASE, content_base)
            .build(body)
    }

    fn handle_setup(&mut self, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
        let State::Described {
            stream_name,
            stream,
        } = &self.state
        else {
            return respond_empty(request, StatusCode::MethodNotValidInThisState);
        };

        let Some(track_index) = parse_track_index(request) else {
            return respond_empty(request, StatusCode::BadRequest);
        };
        if track_index >= stream.tracks.len() {
            return respond_empty(request, StatusCode::BadRequest);
        }

        if !requests_tcp_interleaved_transport(request) {
            return respond_empty(request, StatusCode::UnsupportedTransport);
        }

        let session_id = allocate_session_id();
        // track_index < tracks.len() (checked above): the doubling is exact.
        let interleaved_low = u8::try_from(track_index.saturating_mul(2)).unwrap_or(u8::MAX);
        let interleaved_high = interleaved_low.saturating_add(1);
        let transport =
            format!("RTP/AVP/TCP;unicast;interleaved={interleaved_low}-{interleaved_high}");

        self.state = State::Ready {
            session_id: session_id.clone(),
            stream_name: stream_name.clone(),
            stream: stream.clone(),
            track_index,
            rtp_channel: interleaved_low,
        };

        response_builder(request, StatusCode::Ok)
            .header(SESSION, session_id)
            .header(headers::TRANSPORT, transport)
            .build(Vec::new())
    }

    fn handle_play(&mut self, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
        let (session_id, stream_name, stream, track_index, rtp_channel) = match &self.state {
            State::Ready {
                session_id,
                stream_name,
                stream,
                track_index,
                rtp_channel,
            }
            | State::Playing {
                session_id,
                stream_name,
                stream,
                track_index,
                rtp_channel,
            } => (
                session_id.clone(),
                stream_name.clone(),
                stream.clone(),
                *track_index,
                *rtp_channel,
            ),
            State::Init | State::Described { .. } => {
                return respond_empty(request, StatusCode::MethodNotValidInThisState);
            }
        };

        self.state = State::Playing {
            session_id: session_id.clone(),
            stream_name,
            stream,
            track_index,
            rtp_channel,
        };

        response_builder(request, StatusCode::Ok)
            .header(SESSION, session_id)
            .build(Vec::new())
    }

    fn handle_teardown(&mut self, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
        self.state = State::Init;
        respond_empty(request, StatusCode::Ok)
    }

    /// The set-up stream/track/channel once `SETUP` succeeded; `None` before.
    #[must_use]
    pub fn setup_track(&self) -> Option<SetupTrack<'_>> {
        match &self.state {
            State::Ready {
                stream_name,
                stream,
                track_index,
                rtp_channel,
                ..
            }
            | State::Playing {
                stream_name,
                stream,
                track_index,
                rtp_channel,
                ..
            } => Some(SetupTrack {
                stream_name,
                stream,
                track_index: *track_index,
                rtp_channel: *rtp_channel,
            }),
            State::Init | State::Described { .. } => None,
        }
    }
}

fn handle_options(request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let mut public = headers::Public::builder();
    for method in IMPLEMENTED_METHODS {
        public = public.method(method);
    }
    let public = public.build();

    response_builder(request, StatusCode::Ok)
        .typed_header(&public)
        .build(Vec::new())
}

fn respond_empty(request: &Request<Vec<u8>>, status: StatusCode) -> Response<Vec<u8>> {
    response_builder(request, status).build(Vec::new())
}

/// Echoes the request's version and `CSeq`, required by RFC 7826 §18.20.
fn response_builder(request: &Request<Vec<u8>>, status: StatusCode) -> ResponseBuilder {
    let mut builder = Response::builder(request.version(), status);
    if let Some(cseq) = request.header(&CSEQ) {
        builder = builder.header(CSEQ, cseq.as_str());
    }
    builder
}

/// The stream name a request names: its URI's last non-empty path segment.
fn stream_name_from_uri(request: &Request<Vec<u8>>) -> Option<String> {
    let uri = request.request_uri()?;
    uri.path_segments()?
        .rfind(|segment| !segment.is_empty())
        .map(std::string::ToString::to_string)
}

/// Parses `trackID=<index>` from the query string, falling back to the path.
fn parse_track_index(request: &Request<Vec<u8>>) -> Option<usize> {
    let uri = request.request_uri()?;
    let source = uri.query().map_or_else(|| uri.path(), |query| query);
    let (_, digits) = source.rsplit_once('=')?;
    digits.parse().ok()
}

/// Accepts only `RTP/AVP/TCP`, matched as a profile/lower-transport prefix.
fn requests_tcp_interleaved_transport(request: &Request<Vec<u8>>) -> bool {
    let Ok(Some(transports)) = request.typed_header::<headers::Transports>() else {
        return false;
    };
    transports.iter().any(|transport| {
        matches!(
            transport,
            Transport::Rtp(rtp)
                if rtp.profile == RtpProfile::Avp
                    && rtp.lower_transport == Some(RtpLowerTransport::Tcp)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Frame, FrameReceiver, TrackInfo};
    use rtsp_types::{Url, Version};
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeProvider {
        streams: HashMap<String, StreamInfo>,
        subscribe_calls: Mutex<Vec<String>>,
    }

    struct ExhaustedReceiver;

    impl FrameReceiver for ExhaustedReceiver {
        fn recv(&mut self) -> Option<Frame> {
            None
        }
    }

    impl FakeProvider {
        fn with_one_h264_stream(name: &str) -> Self {
            let mut streams = HashMap::new();
            streams.insert(
                name.to_string(),
                StreamInfo {
                    name: name.to_string(),
                    tracks: vec![TrackInfo::H264 {
                        sps: vec![0x67, 0x42, 0x00, 0x1f],
                        pps: vec![0x68, 0xce],
                    }],
                },
            );
            Self {
                streams,
                subscribe_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl StreamProvider for FakeProvider {
        fn describe(&self, name: &str) -> Option<StreamInfo> {
            self.streams.get(name).cloned()
        }

        fn subscribe(&self, name: &str) -> Option<Box<dyn FrameReceiver>> {
            self.subscribe_calls
                .lock()
                .expect("test-only mutex is never poisoned")
                .push(name.to_string());
            self.streams
                .contains_key(name)
                .then(|| Box::new(ExhaustedReceiver) as Box<dyn FrameReceiver>)
        }
    }

    fn request(method: Method, uri: &str) -> Request<Vec<u8>> {
        Request::builder(method, Version::V1_0)
            .request_uri(Url::parse(uri).expect("valid test URI"))
            .header(CSEQ, "1")
            .build(Vec::new())
    }

    fn request_with_transport(method: Method, uri: &str, transport: &str) -> Request<Vec<u8>> {
        Request::builder(method, Version::V1_0)
            .request_uri(Url::parse(uri).expect("valid test URI"))
            .header(CSEQ, "1")
            .header(headers::TRANSPORT, transport)
            .build(Vec::new())
    }

    #[test]
    fn options_advertises_exactly_the_five_implemented_methods() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();
        let response = session.handle_request(
            &provider,
            &request(Method::Options, "rtsp://127.0.0.1:8554/camera1"),
        );

        assert_eq!(response.status(), StatusCode::Ok);
        let public = response
            .typed_header::<headers::Public>()
            .expect("Public header parses")
            .expect("OPTIONS response carries a Public header");
        assert_eq!(
            public.as_ref(),
            &vec![
                Method::Options,
                Method::Describe,
                Method::Setup,
                Method::Play,
                Method::Teardown,
            ]
        );
        assert!(
            !public.contains(&Method::Pause),
            "must not advertise PAUSE, which this crate does not implement"
        );
    }

    #[test]
    fn describe_returns_sdp_for_a_known_stream() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();
        let response = session.handle_request(
            &provider,
            &request(Method::Describe, "rtsp://127.0.0.1:8554/camera1"),
        );

        assert_eq!(response.status(), StatusCode::Ok);
        assert_eq!(
            response
                .header(&CONTENT_TYPE)
                .map(rtsp_types::HeaderValue::as_str),
            Some("application/sdp")
        );
        let body = String::from_utf8(response.into_body()).expect("SDP body is ASCII");
        assert!(body.contains("m=video 0 RTP/AVP 96\r\n"), "body:\n{body}");
    }

    #[test]
    fn describe_returns_404_for_an_unknown_stream() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();
        let response = session.handle_request(
            &provider,
            &request(Method::Describe, "rtsp://127.0.0.1:8554/no-such-camera"),
        );

        assert_eq!(response.status(), StatusCode::NotFound);
    }

    #[test]
    fn setup_after_describe_accepts_tcp_interleaved_transport() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();
        session.handle_request(
            &provider,
            &request(Method::Describe, "rtsp://127.0.0.1:8554/camera1"),
        );

        let response = session.handle_request(
            &provider,
            &request_with_transport(
                Method::Setup,
                "rtsp://127.0.0.1:8554/camera1/trackID=0",
                "RTP/AVP/TCP;unicast;interleaved=0-1",
            ),
        );

        assert_eq!(response.status(), StatusCode::Ok);
        assert!(
            response.header(&SESSION).is_some(),
            "SETUP must allocate a session id"
        );
        assert_eq!(
            response
                .header(&headers::TRANSPORT)
                .map(rtsp_types::HeaderValue::as_str),
            Some("RTP/AVP/TCP;unicast;interleaved=0-1")
        );
    }

    #[test]
    fn setup_rejects_a_udp_transport_request_with_461() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();
        session.handle_request(
            &provider,
            &request(Method::Describe, "rtsp://127.0.0.1:8554/camera1"),
        );

        let response = session.handle_request(
            &provider,
            &request_with_transport(
                Method::Setup,
                "rtsp://127.0.0.1:8554/camera1/trackID=0",
                "RTP/AVP/UDP;unicast;client_port=4000-4001",
            ),
        );

        assert_eq!(response.status(), StatusCode::UnsupportedTransport);
        assert_eq!(u16::from(response.status()), 461);
        assert!(
            response.header(&SESSION).is_none(),
            "a rejected SETUP must not allocate a session"
        );
    }

    #[test]
    fn unknown_method_gets_a_clean_error_response_not_a_panic() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();

        let response = session.handle_request(
            &provider,
            &request(Method::Pause, "rtsp://127.0.0.1:8554/camera1"),
        );

        assert_eq!(response.status(), StatusCode::NotImplemented);
    }

    #[test]
    fn setup_without_a_prior_describe_is_rejected() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();

        let response = session.handle_request(
            &provider,
            &request_with_transport(
                Method::Setup,
                "rtsp://127.0.0.1:8554/camera1/trackID=0",
                "RTP/AVP/TCP;unicast;interleaved=0-1",
            ),
        );

        assert_eq!(response.status(), StatusCode::MethodNotValidInThisState);
    }

    #[test]
    fn setup_rejects_track_ids_out_of_range_or_without_parseable_digits() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        for uri in [
            "rtsp://127.0.0.1:8554/camera1/trackID=7",
            "rtsp://127.0.0.1:8554/camera1/trackID=",
            "rtsp://127.0.0.1:8554/camera1/trackID=999999999999999999999999999999",
        ] {
            let mut session = RtspSession::new();
            session.handle_request(
                &provider,
                &request(Method::Describe, "rtsp://127.0.0.1:8554/camera1"),
            );
            let response = session.handle_request(
                &provider,
                &request_with_transport(Method::Setup, uri, "RTP/AVP/TCP;unicast;interleaved=0-1"),
            );
            assert_eq!(response.status(), StatusCode::BadRequest, "uri {uri}");
        }
    }

    #[test]
    fn full_play_teardown_sequence_succeeds_in_order() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();
        session.handle_request(
            &provider,
            &request(Method::Describe, "rtsp://127.0.0.1:8554/camera1"),
        );
        session.handle_request(
            &provider,
            &request_with_transport(
                Method::Setup,
                "rtsp://127.0.0.1:8554/camera1/trackID=0",
                "RTP/AVP/TCP;unicast;interleaved=0-1",
            ),
        );

        let play_response = session.handle_request(
            &provider,
            &request(Method::Play, "rtsp://127.0.0.1:8554/camera1"),
        );
        assert_eq!(play_response.status(), StatusCode::Ok);

        let teardown_response = session.handle_request(
            &provider,
            &request(Method::Teardown, "rtsp://127.0.0.1:8554/camera1"),
        );
        assert_eq!(teardown_response.status(), StatusCode::Ok);
    }

    #[test]
    fn play_before_setup_is_rejected() {
        let provider = FakeProvider::with_one_h264_stream("camera1");
        let mut session = RtspSession::new();

        let response = session.handle_request(
            &provider,
            &request(Method::Play, "rtsp://127.0.0.1:8554/camera1"),
        );

        assert_eq!(response.status(), StatusCode::MethodNotValidInThisState);
    }
}
