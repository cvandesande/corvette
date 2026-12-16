use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{
    Addressing, Client, Config, Endpoint, MAX_BODY_BYTES, Outcome, Timeouts, TransportKind, Trust,
};
use crate::request::{PutHead, put_object_head};
use crate::signer::{self, Credentials, Header, SigningInput, Timestamp};
use crate::tls::RustlsStream;

const CA: &[u8] = include_bytes!("../../tests/fixtures/ca-cert.der");
const CERT: &[u8] = include_bytes!("../../tests/fixtures/localhost-cert.der");
const KEY: &[u8] = include_bytes!("../../tests/fixtures/localhost-key.der");
const OTHER_CERT: &[u8] = include_bytes!("../../tests/fixtures/wronghost-cert.der");
const OTHER_KEY: &[u8] = include_bytes!("../../tests/fixtures/wronghost-key.der");

const AKID: &str = "AKIDTESTKEYID00000";
const SECRET: &str = "test-secret-never-sent-anywhere-but-the-stub";
const REGION: &str = "de";
const BUCKET: &str = "pieces";

fn now() -> Timestamp {
    Timestamp::new(2026, 11, 25, 10, 30, 0).expect("fixed fields are in range")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("single-thread runtime")
}

fn server_config(cert: &[u8], key: &[u8]) -> Arc<ServerConfig> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    Arc::new(
        ServerConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .expect("fixed protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert.to_vec())],
                PrivateKeyDer::Pkcs8(key.to_vec().into()),
            )
            .expect("fixture pair"),
    )
}

enum Behavior {
    Reply(Vec<u8>),
    NoTls,
    SilentAfterTls,
    PartialHead,
    ClosedAfterPartialHead,
    SlowHandshakeThenPartialHead(Duration),
    BigHead,
}

struct Stub {
    port: u16,
    accepted: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<u8>>>,
}

async fn start_stub(v6: bool, cert: &'static [u8], key: &'static [u8], behavior: Behavior) -> Stub {
    let bind: &str = if v6 { "[::1]:0" } else { "127.0.0.1:0" };
    let listener = TcpListener::bind(bind).await.expect("stub binds");
    let port = listener.local_addr().expect("stub addr").port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let counter = accepted.clone();
    let sink = captured.clone();
    let config = server_config(cert, key);
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.expect("one connection");
        counter.fetch_add(1, Ordering::SeqCst);
        if let Behavior::SlowHandshakeThenPartialHead(delay) = &behavior {
            tokio::time::sleep(*delay).await;
        }
        if matches!(behavior, Behavior::NoTls) {
            tokio::time::sleep(Duration::from_secs(30)).await;
            return;
        }
        let mut stream = match RustlsStream::server(sock, config) {
            Ok(stream) => stream,
            Err(_err) => return,
        };
        if stream.handshake().await.is_err() {
            return;
        }
        match behavior {
            Behavior::Reply(response) => {
                let request = read_request(&mut stream).await;
                *sink.lock().expect("capture") = request;
                stream.write_all(&response).await.ok();
                stream.flush().await.ok();
            }
            Behavior::SilentAfterTls => {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Behavior::PartialHead => {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n")
                    .await
                    .ok();
            }
            Behavior::ClosedAfterPartialHead => {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n")
                    .await
                    .ok();
                stream.shutdown().await.ok();
            }
            Behavior::SlowHandshakeThenPartialHead(_delay) => {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n")
                    .await
                    .ok();
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Behavior::BigHead => {
                let mut filler = b"HTTP/1.1 200 OK\r\nX-Filler: ".to_vec();
                filler.resize(20 * 1024, b'a');
                filler.extend(b"\r\n\r\n");
                stream.write_all(&filler).await.ok();
                stream.flush().await.ok();
            }
            // The early return at the top of this task already served the no-tls run.
            Behavior::NoTls => {}
        }
    });
    Stub {
        port,
        accepted,
        captured,
    }
}

async fn read_request<S: AsyncReadExt + Unpin>(stream: &mut S) -> Vec<u8> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if let Some(pos) = head_end_of(&bytes) {
            let header_end = pos.saturating_add(4);
            let need = content_length(bytes.get(..header_end).unwrap_or_default()).unwrap_or(0);
            if bytes.len() >= header_end.saturating_add(need) {
                return bytes;
            }
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return bytes,
            Ok(n) => bytes.extend_from_slice(chunk.get(..n).unwrap_or_default()),
        }
    }
}

fn head_end_of(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn content_length(head: &[u8]) -> Option<usize> {
    let text = String::from_utf8_lossy(head).to_lowercase();
    let rest = text.split_once("content-length:")?.1;
    rest.split("\r\n").next()?.trim().parse().ok()
}

fn http(status: u16, reason: &str, headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n",
        body.len()
    )
    .into_bytes();
    for (name, value) in headers {
        out.extend(format!("{name}: {value}\r\n").into_bytes());
    }
    out.extend(b"\r\n");
    out.extend(body);
    out
}

fn error_xml(code: &str) -> Vec<u8> {
    format!("<Error><Code>{code}</Code><Message>stub</Message></Error>").into_bytes()
}

fn client_at(port: u16, trust: Trust) -> Client {
    Client::new(Config {
        endpoint: Endpoint {
            host: "localhost".to_owned(),
            port: Some(port),
            region: REGION.to_owned(),
            bucket: BUCKET.to_owned(),
            addressing: Addressing::Path,
        },
        credentials: Credentials::with(AKID.to_owned(), SECRET.to_owned()),
        trust,
        timeouts: Timeouts::default(),
    })
    .expect("client config")
}

fn roots(cert: &[u8]) -> Trust {
    Trust::Roots(vec![cert.to_vec()])
}

fn with_timeouts(mut timeouts: Timeouts) -> Timeouts {
    timeouts.connect = Duration::from_secs(5);
    timeouts
}

fn expected_request(host: &str, path: &str, body: &[u8]) -> Vec<u8> {
    let ts = now();
    let sha = signer::sha256_hex(body);
    let signature = signer::sign(
        &Credentials::with(AKID.to_owned(), SECRET.to_owned()),
        REGION,
        &SigningInput {
            method: "PUT",
            path,
            query: &[],
            headers: &[
                Header {
                    name: "host",
                    value: host,
                },
                Header {
                    name: "x-amz-date",
                    value: ts.amz(),
                },
                Header {
                    name: "x-amz-content-sha256",
                    value: &sha,
                },
            ],
        },
        &sha,
        &ts,
    )
    .expect("inputs sign");
    let mut want = put_object_head(&PutHead {
        target: path,
        host,
        content_length: u64::try_from(body.len()).expect("short body"),
        x_amz_date: ts.amz(),
        x_amz_content_sha256: &sha,
        authorization: &signature.authorization,
    })
    .expect("clean fields");
    want.extend_from_slice(body);
    want
}

fn captured(stub: &Stub) -> Vec<u8> {
    stub.captured.lock().expect("capture").clone()
}

#[test]
fn stored_put_matches_the_exact_signed_request_bytes() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/night.mp4", b"stored piece bytes", now())
            .await;
        assert!(matches!(outcome, Outcome::Stored), "{outcome}");
        assert_eq!(
            captured(&stub),
            expected_request("localhost", "/pieces/cam1/night.mp4", b"stored piece bytes")
        );
    });
}

#[test]
fn empty_body_put_is_exact_and_stored() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/empty.mp4", b"", now())
            .await;
        assert!(matches!(outcome, Outcome::Stored), "{outcome}");
        assert_eq!(
            captured(&stub),
            expected_request("localhost", "/pieces/cam1/empty.mp4", b"")
        );
    });
}

#[test]
fn body_larger_than_one_tls_record_arrives_byte_exact() {
    let body: Vec<u8> = (0..300_000_u32).map(|i| (i % 251) as u8).collect();
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/big.mp4", &body, now())
            .await;
        assert!(matches!(outcome, Outcome::Stored), "{outcome}");
        assert_eq!(
            captured(&stub),
            expected_request("localhost", "/pieces/cam1/big.mp4", &body)
        );
    });
}

#[test]
fn virtual_host_addressing_puts_the_key_with_a_bucket_host_header() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(true, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
        let client = Client::new(Config {
            endpoint: Endpoint {
                host: "localhost".to_owned(),
                port: Some(stub.port),
                region: REGION.to_owned(),
                bucket: BUCKET.to_owned(),
                addressing: Addressing::VirtualHost,
            },
            credentials: Credentials::with(AKID.to_owned(), SECRET.to_owned()),
            trust: roots(CA),
            timeouts: Timeouts::default(),
        })
        .expect("client config");
        let outcome = client.put_object("night.mp4", b"one", now()).await;
        assert!(matches!(outcome, Outcome::Stored), "{outcome}");
        let request = captured(&stub);
        assert!(
            request.starts_with(b"PUT /night.mp4 HTTP/1.1\r\nHost: pieces.localhost\r\n"),
            "virtual-host request line and Host wrong: {}",
            String::from_utf8_lossy(&request[..request.len().min(120)])
        );
        assert!(
            !String::from_utf8_lossy(&request).contains("/pieces/"),
            "path-style leaked into the virtual-host target"
        );
    });
}

#[test]
fn signature_mismatch_answer_is_rejected_with_the_provider_code() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(
                403,
                "Forbidden",
                &[],
                &error_xml("SignatureDoesNotMatch"),
            )),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        match outcome {
            Outcome::Rejected { code } => {
                assert_eq!(code.as_deref(), Some("SignatureDoesNotMatch"));
            }
            other => panic!("wrong outcome: {other}"),
        }
        let _ = stub;
    });
}

#[test]
fn a_non_ascii_overlong_code_string_is_rejected_as_anonymous() {
    let hostile = "é".repeat(100);
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(403, "Forbidden", &[], &error_xml(&hostile))),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        match outcome {
            Outcome::Rejected { code } => assert_eq!(code, None),
            other => panic!("wrong outcome: {other}"),
        }
        let _ = stub;
    });
}

#[test]
fn service_unavailable_is_retryable_with_the_offer_seconds() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(
                503,
                "Slow Down",
                &[("Retry-After", "2".to_owned())],
                b"",
            )),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        match outcome {
            Outcome::Retryable { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_secs(2)));
            }
            other => panic!("wrong outcome: {other}"),
        }
        let _ = stub;
    });
}

#[test]
fn a_retry_after_above_the_cap_is_capped_at_300_seconds() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(
                503,
                "Slow Down",
                &[("Retry-After", "99999".to_owned())],
                b"",
            )),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        match outcome {
            Outcome::Retryable { retry_after } => {
                assert_eq!(retry_after, Some(Duration::from_mins(5)));
            }
            other => panic!("wrong outcome: {other}"),
        }
        let _ = stub;
    });
}

#[test]
fn rate_limited_answer_is_retryable() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(429, "Too Many Requests", &[], b"")),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Retryable { .. }),
            "wrong outcome: {outcome}"
        );
        let _ = stub;
    });
}

#[test]
fn a_redirect_is_rejected() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(301, "Moved Permanently", &[], b"")),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Rejected { .. }),
            "wrong outcome: {outcome}"
        );
        let _ = stub;
    });
}

#[test]
fn a_chunked_answer_is_refused_as_response() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(
                200,
                "OK",
                &[("Transfer-Encoding", "chunked".to_owned())],
                b"",
            )),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::ResponseRefused)),
            "wrong outcome: {outcome}"
        );
        let _ = stub;
    });
}

#[test]
fn an_oversized_response_head_is_refused() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::BigHead).await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::ResponseRefused)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_head_cut_off_by_the_peer_is_reported_as_io() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::PartialHead).await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::Io)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_stalled_peer_after_the_handshake_hits_the_request_timeout() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::SilentAfterTls).await;
        let client = Client::new(Config {
            endpoint: Endpoint {
                host: "localhost".to_owned(),
                port: Some(stub.port),
                region: REGION.to_owned(),
                bucket: BUCKET.to_owned(),
                addressing: Addressing::Path,
            },
            credentials: Credentials::with(AKID.to_owned(), SECRET.to_owned()),
            trust: roots(CA),
            timeouts: with_timeouts(Timeouts {
                handshake: Duration::from_secs(5),
                request: Duration::from_millis(250),
                connect: Duration::from_secs(5),
            }),
        })
        .expect("client config");
        let started = Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            client.put_object("cam1/1.mp4", b"x", now()),
        )
        .await
        .expect("the outer guard must never fire on the built client");
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::RequestTimeout)),
            "wrong outcome: {outcome}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout overshoot"
        );
    });
}

#[test]
fn a_request_timeout_too_large_for_the_clock_is_refused_without_panicking() {
    let rt = runtime();
    rt.block_on(async {
        let client = Client::new(Config {
            endpoint: Endpoint {
                host: "localhost".to_owned(),
                port: Some(1),
                region: REGION.to_owned(),
                bucket: BUCKET.to_owned(),
                addressing: Addressing::Path,
            },
            credentials: Credentials::with(AKID.to_owned(), SECRET.to_owned()),
            trust: roots(CA),
            timeouts: Timeouts {
                connect: Duration::from_secs(5),
                handshake: Duration::from_secs(5),
                request: Duration::MAX,
            },
        })
        .expect("client config");
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            client.put_object("cam1/1.mp4", b"x", now()),
        )
        .await
        .expect("the refusal returns without waiting for a peer");
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::Io)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_peer_that_never_answers_tls_times_out_the_handshake() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::NoTls).await;
        let client = Client::new(Config {
            endpoint: Endpoint {
                host: "localhost".to_owned(),
                port: Some(stub.port),
                region: REGION.to_owned(),
                bucket: BUCKET.to_owned(),
                addressing: Addressing::Path,
            },
            credentials: Credentials::with(AKID.to_owned(), SECRET.to_owned()),
            trust: roots(CA),
            timeouts: with_timeouts(Timeouts {
                handshake: Duration::from_millis(250),
                request: Duration::from_secs(5),
                connect: Duration::from_secs(5),
            }),
        })
        .expect("client config");
        let outcome = client.put_object("cam1/1.mp4", b"x", now()).await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::TlsTimeout)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_refused_connection_is_connect_failed() {
    let rt = runtime();
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("free port");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let outcome = client_at(port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::ConnectFailed)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_certificate_for_the_wrong_hostname_fails_the_handshake() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            OTHER_CERT,
            OTHER_KEY,
            Behavior::Reply(http(200, "OK", &[], b"")),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::TlsFailed)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_certificate_from_an_untrusted_root_fails_the_handshake() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
        let outcome = client_at(stub.port, Trust::Roots(Vec::new()))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::TlsFailed)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_body_over_the_cap_is_refused_before_connecting() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
        let body = vec![0u8; usize::try_from(MAX_BODY_BYTES + 1).expect("fits")];
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", &body, now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::Io)),
            "wrong outcome: {outcome}"
        );
        assert_eq!(
            stub.accepted.load(Ordering::SeqCst),
            0,
            "a connection reached the stub"
        );
    });
}

#[test]
fn outcome_and_client_formats_never_leak_the_secret_or_authorization() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(403, "Forbidden", &[], &error_xml("AccessDenied"))),
        )
        .await;
        let client = client_at(stub.port, roots(CA));
        let outcome = client.put_object("cam1/1.mp4", b"x", now()).await;
        let request = String::from_utf8_lossy(&captured(&stub)).to_lowercase();
        let authorization = request
            .split("authorization: ")
            .nth(1)
            .and_then(|rest| rest.split("\r\n").next())
            .expect("the stub saw an authorization header");
        let mut texts = vec![
            format!("{outcome}"),
            format!("{outcome:?}"),
            format!("{client:?}"),
        ];
        for kind in [
            TransportKind::ConnectFailed,
            TransportKind::TlsTimeout,
            TransportKind::ResponseRefused,
            TransportKind::Io,
        ] {
            texts.push(format!("{}", Outcome::Transport(kind)));
        }
        texts.push(format!("{}", Outcome::Retryable { retry_after: None }));
        texts.push(format!("{}", Outcome::Stored));
        for text in texts {
            assert!(!text.contains(SECRET), "secret leaked into: {text}");
            assert!(
                !text.contains(authorization),
                "authorization leaked into: {text}"
            );
        }
    });
}

#[test]
fn default_timeouts_are_ten_ten_and_sixty_seconds() {
    let t = Timeouts::default();
    assert_eq!(t.connect, Duration::from_secs(10));
    assert_eq!(t.handshake, Duration::from_secs(10));
    assert_eq!(t.request, Duration::from_mins(1));
}

#[test]
fn outcome_display_is_a_fixed_short_phrase() {
    let table: Vec<(Outcome, &str)> = vec![
        (Outcome::Stored, "stored"),
        (Outcome::Retryable { retry_after: None }, "retryable"),
        (
            Outcome::Retryable {
                retry_after: Some(Duration::from_secs(2)),
            },
            "retryable after 2 s",
        ),
        (Outcome::Rejected { code: None }, "rejected"),
        (
            Outcome::Rejected {
                code: Some("AccessDenied".to_owned()),
            },
            "rejected: AccessDenied",
        ),
        (
            Outcome::Transport(TransportKind::ConnectTimeout),
            "transport: connect timed out",
        ),
    ];
    for (outcome, want) in table {
        assert_eq!(format!("{outcome}"), want);
    }
}

#[test]
fn a_slowdown_code_answer_is_retryable_on_a_permanent_status() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::Reply(http(403, "Forbidden", &[], &error_xml("SlowDown"))),
        )
        .await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Retryable { .. }),
            "wrong outcome: {outcome}"
        );
        let _ = stub;
    });
}

#[test]
fn a_truncated_error_body_is_rejected_without_a_code() {
    let rt = runtime();
    rt.block_on(async {
        let mut response = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 500\r\n\r\n".to_vec();
        response.extend(b"<Error><Code>Access");
        let stub = start_stub(false, CERT, KEY, Behavior::Reply(response)).await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        match outcome {
            Outcome::Rejected { code } => assert_eq!(code, None),
            other => panic!("wrong outcome: {other}"),
        }
        let _ = stub;
    });
}

#[test]
fn a_clean_close_notify_after_a_partial_head_is_a_transport_error() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(false, CERT, KEY, Behavior::ClosedAfterPartialHead).await;
        let outcome = client_at(stub.port, roots(CA))
            .put_object("cam1/1.mp4", b"x", now())
            .await;
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::Io)),
            "wrong outcome: {outcome}"
        );
    });
}

#[test]
fn a_slow_handshake_and_a_stalled_answer_together_hit_the_total_deadline() {
    let rt = runtime();
    rt.block_on(async {
        let stub = start_stub(
            false,
            CERT,
            KEY,
            Behavior::SlowHandshakeThenPartialHead(Duration::from_millis(1500)),
        )
        .await;
        let client = Client::new(Config {
            endpoint: Endpoint {
                host: "localhost".to_owned(),
                port: Some(stub.port),
                region: REGION.to_owned(),
                bucket: BUCKET.to_owned(),
                addressing: Addressing::Path,
            },
            credentials: Credentials::with(AKID.to_owned(), SECRET.to_owned()),
            trust: roots(CA),
            timeouts: Timeouts {
                connect: Duration::from_secs(5),
                handshake: Duration::from_secs(5),
                request: Duration::from_secs(2),
            },
        })
        .expect("client config");
        let started = Instant::now();
        let outcome = client.put_object("cam1/1.mp4", b"x", now()).await;
        let elapsed = started.elapsed();
        assert!(
            matches!(outcome, Outcome::Transport(TransportKind::RequestTimeout)),
            "wrong outcome: {outcome}"
        );
        // No phase timed out inside its own bound; only the whole-call deadline covers both.
        assert!(
            elapsed >= Duration::from_millis(1900),
            "fired early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(3200),
            "per-phase sum overrun: {elapsed:?}"
        );
    });
}

#[test]
fn every_fresh_handshake_in_a_long_plain_sequence_stores() {
    let rt = runtime();
    rt.block_on(async {
        for round in 0..200 {
            let stub =
                start_stub(false, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
            let outcome = client_at(stub.port, roots(CA))
                .put_object("cam1/1.mp4", b"x", now())
                .await;
            assert!(
                matches!(outcome, Outcome::Stored),
                "round {round}: {outcome}"
            );
        }
    });
}

#[test]
fn every_fresh_handshake_among_concurrent_uploads_stores() {
    let rt = runtime();
    rt.block_on(async {
        for round in 0..50 {
            let mut tasks = Vec::new();
            for _ in 0..4 {
                let stub =
                    start_stub(false, CERT, KEY, Behavior::Reply(http(200, "OK", &[], b""))).await;
                let client = client_at(stub.port, roots(CA));
                tasks.push(tokio::spawn(async move {
                    client.put_object("cam1/1.mp4", b"x", now()).await
                }));
            }
            for task in tasks {
                let outcome = task.await.expect("upload task completes");
                assert!(
                    matches!(outcome, Outcome::Stored),
                    "round {round}: {outcome}"
                );
            }
        }
    });
}
