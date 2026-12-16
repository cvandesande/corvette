//! A `FrameReceiver::recv` that panics is logged as a `frame receive:` WARN
//! and the play task ends, closing the interleaved stream.

use corvette_log::{Component, Level, captured, install_capture, set_level};
use rtsp_restream::{Frame, FrameReceiver, RtspServer, StreamInfo, StreamProvider, TrackInfo};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

struct PanickingProvider;

struct PanickingReceiver;

impl FrameReceiver for PanickingReceiver {
    fn recv(&mut self) -> Option<Frame> {
        panic!("deliberately injected provider panic");
    }
}

impl StreamProvider for PanickingProvider {
    fn describe(&self, name: &str) -> Option<StreamInfo> {
        Some(StreamInfo {
            name: name.to_string(),
            tracks: vec![TrackInfo::H264 {
                sps: vec![0x67, 0x42, 0x00, 0x1f],
                pps: vec![0x68, 0xce],
            }],
        })
    }

    fn subscribe(&self, _name: &str) -> Option<Box<dyn FrameReceiver>> {
        Some(Box::new(PanickingReceiver))
    }
}

async fn send(stream: &mut TcpStream, request: &str) {
    stream
        .write_all(request.as_bytes())
        .await
        .expect("writes to server");
}

#[tokio::test]
async fn a_provider_panic_is_warned_through_the_fault_log_not_panicked_into_the_task() {
    install_capture();
    set_level(Component::Rtsp, Level::Trace);

    let server = RtspServer::bind("127.0.0.1:0".parse().expect("port-zero address"))
        .await
        .expect("binds to an ephemeral loopback port");
    let addr = server
        .local_addr()
        .expect("bound server has a local address");
    tokio::spawn(server.serve(Arc::new(PanickingProvider)));

    let mut client = TcpStream::connect(addr).await.expect("connects");
    send(
        &mut client,
        "DESCRIBE rtsp://127.0.0.1/cam RTSP/1.0\r\nCSeq: 1\r\n\r\n",
    )
    .await;
    send(
        &mut client,
        "SETUP rtsp://127.0.0.1/cam/trackID=0 RTSP/1.0\r\nCSeq: 1\r\n\
         Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
    )
    .await;
    send(
        &mut client,
        "PLAY rtsp://127.0.0.1/cam RTSP/1.0\r\nCSeq: 1\r\n\r\n",
    )
    .await;

    let warned = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if captured().iter().any(|(level, component, sentence)| {
                *level == Level::Warn
                    && *component == Component::Rtsp
                    && sentence.starts_with("frame receive:")
            }) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(warned.is_ok(), "no frame-receive fault line was captured");
}
