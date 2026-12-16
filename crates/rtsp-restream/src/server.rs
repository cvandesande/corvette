//! The RTSP async I/O layer: an accept loop, one isolated task per connection, and a nested task delivering interleaved RTP per `PLAY`.
//!
//! Play tasks are never restarted; when one ends the session closes and the client's own RTSP stack is expected to reconnect.

mod message_stream;

use crate::packetize::{AacPacketizer, H264Packetizer, H265Packetizer, PacketizeError};
use crate::provider::{Frame, StreamProvider, TrackInfo};
use crate::sdp::payload_type_for_track;
use crate::session::RtspSession;
use corvette_log::{Component, Occurrence, RateWindow, trace, warn};
use message_stream::MessageStream;
use rtsp_types::{Message, Method, Response, StatusCode};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::AbortHandle;

#[derive(Debug)]
pub struct RtspServer {
    listener: TcpListener,
}

impl RtspServer {
    /// # Errors
    /// Whatever `TcpListener::bind` returns.
    pub async fn bind(addr: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        Ok(Self { listener })
    }

    /// # Errors
    /// Whatever the bound socket's `local_addr` query returns.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn serve(self, provider: Arc<dyn StreamProvider>) -> ! {
        loop {
            match self.listener.accept().await {
                Ok((stream, _peer_addr)) => {
                    let provider = Arc::clone(&provider);
                    tokio::spawn(async move {
                        handle_connection(stream, provider).await;
                    });
                }
                Err(err) => {
                    log_event("accept", &err);
                }
            }
        }
    }
}

/// The one shared fault window: no camera is in scope here, so the key is the component alone.
static FAULTS: OnceLock<Mutex<RateWindow>> = OnceLock::new();

fn faults() -> &'static Mutex<RateWindow> {
    FAULTS.get_or_init(Mutex::default)
}

fn log_event(context: &str, err: &dyn std::fmt::Display) {
    trace(Component::Rtsp, format_args!("{context}: {err}"));
    let now = corvette_log::now_epoch_seconds();
    let mut window = faults().lock().unwrap_or_else(PoisonError::into_inner);
    if window.observe(now, Component::Rtsp, None, context) == Occurrence::First {
        warn(Component::Rtsp, format_args!("{context}: {err}"));
    }
}

async fn handle_connection(stream: TcpStream, provider: Arc<dyn StreamProvider>) {
    let (read_half, write_half) = stream.into_split();
    let mut messages = MessageStream::new(read_half);
    let write_half = Arc::new(AsyncMutex::new(write_half));
    let mut session = RtspSession::new();
    let mut play_task: Option<AbortHandle> = None;

    loop {
        let Ok(message) = messages.read_message().await else {
            break;
        };

        let request = match message {
            Message::Request(request) => request,
            Message::Data(_) => continue,
            Message::Response(_) => break,
        };

        let method = request.method();
        let response = session.handle_request(provider.as_ref(), &request);

        if write_response(&write_half, &response).await.is_err() {
            break;
        }

        if method == Method::Teardown {
            if let Some(abort) = play_task.take() {
                abort.abort();
            }
        } else if method == Method::Play
            && response.status() == StatusCode::Ok
            && let Some(setup) = session.setup_track()
        {
            // handle_setup checked the index; the break is a safe close.
            let Some(track) = setup.stream.tracks.get(setup.track_index).cloned() else {
                break;
            };
            let new_task = spawn_play_task(
                Arc::clone(&provider),
                Arc::clone(&write_half),
                setup.stream_name.to_string(),
                track,
                setup.track_index,
                setup.rtp_channel,
            );
            if let Some(previous) = play_task.replace(new_task) {
                previous.abort();
            }
        }
    }

    if let Some(abort) = play_task {
        abort.abort();
    }
}

async fn write_response(
    write_half: &Arc<AsyncMutex<OwnedWriteHalf>>,
    response: &Response<Vec<u8>>,
) -> io::Result<()> {
    let mut buffer = Vec::new();
    response.write(&mut buffer).map_err(io::Error::other)?;
    let mut writer = write_half.lock().await;
    writer.write_all(&buffer).await
}

fn interleave(channel: u8, payload: &[u8]) -> io::Result<Vec<u8>> {
    let len = u16::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "channel {channel} carries {} payload bytes, more than the {} an RTSP \
                 interleaved frame's 16-bit length can declare",
                payload.len(),
                u16::MAX,
            ),
        )
    })?;
    let mut framed = Vec::with_capacity(payload.len().saturating_add(4));
    framed.push(b'$');
    framed.push(channel);
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(payload);
    Ok(framed)
}

static NEXT_SSRC: AtomicU32 = AtomicU32::new(1);

fn allocate_ssrc() -> u32 {
    NEXT_SSRC.fetch_add(1, Ordering::Relaxed)
}

enum Packetizer {
    H264(H264Packetizer),
    H265(H265Packetizer),
    Aac(AacPacketizer),
}

impl Packetizer {
    const fn new(track: &TrackInfo, payload_type: u8, ssrc: u32) -> Self {
        match track {
            TrackInfo::H264 { .. } => Self::H264(H264Packetizer::new(payload_type, ssrc)),
            TrackInfo::H265 { .. } => Self::H265(H265Packetizer::new(payload_type, ssrc)),
            TrackInfo::Aac { sample_rate, .. } => {
                Self::Aac(AacPacketizer::new(payload_type, ssrc, *sample_rate))
            }
        }
    }

    fn packetize(&mut self, frame: &Frame) -> Result<Vec<Vec<u8>>, PacketizeError> {
        match self {
            Self::H264(packetizer) => packetizer.packetize(frame),
            Self::H265(packetizer) => packetizer.packetize(frame),
            Self::Aac(packetizer) => packetizer.packetize(frame).map(|packet| vec![packet]),
        }
    }
}

fn spawn_play_task(
    provider: Arc<dyn StreamProvider>,
    write_half: Arc<AsyncMutex<OwnedWriteHalf>>,
    stream_name: String,
    track: TrackInfo,
    track_index: usize,
    rtp_channel: u8,
) -> AbortHandle {
    let join_handle = tokio::spawn(async move {
        let Some(mut receiver) = provider.subscribe(&stream_name) else {
            return;
        };
        let payload_type = payload_type_for_track(track_index);
        let ssrc = allocate_ssrc();
        let mut packetizer = Packetizer::new(&track, payload_type, ssrc);

        loop {
            let blocking = tokio::task::spawn_blocking(move || {
                let frame = receiver.recv();
                (frame, receiver)
            });
            let (frame, returned_receiver) = match blocking.await {
                Ok(delivered) => delivered,
                Err(err) => {
                    log_event("frame receive", &err);
                    return;
                }
            };
            receiver = returned_receiver;

            let Some(frame) = frame else {
                return;
            };
            if frame.track_index != track_index {
                continue;
            }

            let packets = match packetizer.packetize(&frame) {
                Ok(packets) => packets,
                Err(err) => {
                    log_event("packetize", &err);
                    continue;
                }
            };

            let mut writer = write_half.lock().await;
            for packet in &packets {
                let framed = match interleave(rtp_channel, packet) {
                    Ok(framed) => framed,
                    Err(err) => {
                        log_event("interleave", &err);
                        return;
                    }
                };
                if writer.write_all(&framed).await.is_err() {
                    return;
                }
            }
        }
    });
    join_handle.abort_handle()
}

#[cfg(test)]
mod tests {
    use corvette_log::{Component, Level, captured, install_capture, now_epoch_seconds, set_level};

    #[test]
    fn interleave_refuses_a_payload_too_large_for_the_16_bit_length_field() {
        let payload = vec![0_u8; usize::from(u16::MAX) + 1];
        let err = super::interleave(0, &payload).expect_err("65536 bytes cannot be framed");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("65535"), "{err}");
    }

    #[test]
    fn a_packetize_fault_burst_warns_once_then_closes_without_a_camera() {
        install_capture();
        set_level(Component::Rtsp, Level::Trace);
        let err = "frame exceeds one RTP packet";
        for _ in 0..412 {
            super::log_event("packetize", &err);
        }
        super::faults()
            .lock()
            .expect("the rate window is never poisoned")
            .close_expired(now_epoch_seconds() + 61);
        let lines = captured();
        assert!(
            !lines.is_empty(),
            "capture caught nothing; the counts below would be vacuous"
        );
        let immediate = lines
            .iter()
            .filter(|(level, component, sentence)| {
                *level == Level::Warn
                    && *component == Component::Rtsp
                    && sentence == "packetize: frame exceeds one RTP packet"
            })
            .count();
        assert_eq!(
            immediate, 1,
            "the first fault warns at once and the rest stay quiet"
        );
        let summary = (
            Level::Warn,
            Component::Rtsp,
            "packetize 412 lines rejected in 60 s".to_string(),
        );
        assert!(
            lines.contains(&summary),
            "the closed window counts once with no camera prefix: {lines:?}"
        );
        let traced = lines
            .iter()
            .filter(|(level, _, sentence)| {
                *level == Level::Trace && sentence == "packetize: frame exceeds one RTP packet"
            })
            .count();
        assert_eq!(traced, 412, "every fault is traced");
    }
}
