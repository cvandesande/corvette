//! Reads whole RTSP messages (text requests and `$` interleaved frames) off one
//! connection, retrying the incremental `rtsp_types` parser until one completes.

use rtsp_types::{Message, ParseError};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Bounds read syscalls per burst; single messages are far smaller.
const READ_CHUNK: usize = 4096;

pub(super) struct MessageStream<R> {
    reader: R,
    buffer: Vec<u8>,
}

#[derive(Debug)]
pub(super) enum StreamError {
    ConnectionClosed,
    Malformed,
    Io(std::io::Error),
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectionClosed => {
                write!(f, "RTSP connection closed before a full message arrived")
            }
            Self::Malformed => write!(f, "malformed RTSP message"),
            Self::Io(err) => write!(f, "RTSP connection I/O error: {err}"),
        }
    }
}

impl std::error::Error for StreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::ConnectionClosed | Self::Malformed => None,
        }
    }
}

impl From<std::io::Error> for StreamError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl<R: AsyncRead + Unpin> MessageStream<R> {
    pub(super) const fn new(reader: R) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
        }
    }

    pub(super) async fn read_message(&mut self) -> Result<Message<Vec<u8>>, StreamError> {
        loop {
            match Message::<Vec<u8>>::parse(&self.buffer) {
                Ok((message, consumed)) => {
                    self.buffer.drain(0..consumed);
                    return Ok(message);
                }
                Err(ParseError::Incomplete(_)) => {
                    let mut chunk = [0_u8; READ_CHUNK];
                    let read = self.reader.read(&mut chunk).await?;
                    if read == 0 {
                        return Err(StreamError::ConnectionClosed);
                    }
                    // read() returns at most chunk.len(), so get is always Some.
                    self.buffer
                        .extend_from_slice(chunk.get(..read).unwrap_or_default());
                }
                Err(ParseError::Error) => return Err(StreamError::Malformed),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtsp_types::Message as RtspMessage;
    use std::io::Cursor;

    #[tokio::test]
    async fn reads_a_text_request_delivered_in_one_chunk() {
        let request = b"OPTIONS rtsp://127.0.0.1/cam RTSP/1.0\r\nCSeq: 1\r\n\r\n".to_vec();
        let mut stream = MessageStream::new(Cursor::new(request));

        let message = stream.read_message().await.expect("reads one message");
        assert!(matches!(message, RtspMessage::Request(_)));
    }

    #[tokio::test]
    async fn reads_a_binary_data_frame_delivered_in_one_chunk() {
        let mut framed = vec![b'$', 0, 0, 4];
        framed.extend_from_slice(&[1, 2, 3, 4]);
        let mut stream = MessageStream::new(Cursor::new(framed));

        let message = stream.read_message().await.expect("reads one message");
        match message {
            RtspMessage::Data(data) => assert_eq!(data.as_slice(), &[1, 2, 3, 4]),
            other => panic!("expected a Data frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn accumulates_a_message_split_across_many_small_reads() {
        struct OneByteAtATime(std::vec::IntoIter<u8>);

        impl AsyncRead for OneByteAtATime {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if let Some(byte) = self.0.next() {
                    buf.put_slice(&[byte]);
                }
                std::task::Poll::Ready(Ok(()))
            }
        }

        let request = b"OPTIONS rtsp://127.0.0.1/cam RTSP/1.0\r\nCSeq: 1\r\n\r\n".to_vec();
        let mut stream = MessageStream::new(OneByteAtATime(request.into_iter()));

        let message = stream.read_message().await.expect("reads one message");
        assert!(matches!(message, RtspMessage::Request(_)));
    }

    #[tokio::test]
    async fn reports_connection_closed_on_a_clean_eof_before_any_message() {
        let mut stream = MessageStream::new(Cursor::new(Vec::new()));

        let err = stream.read_message().await.expect_err("no bytes at all");
        assert!(matches!(err, StreamError::ConnectionClosed));
    }

    #[tokio::test]
    async fn every_prefix_of_a_valid_request_ends_in_a_declared_error_not_a_panic() {
        let valid = b"OPTIONS rtsp://127.0.0.1/cam RTSP/1.0\r\nCSeq: 1\r\n\r\n".to_vec();
        for len in 0..valid.len() {
            let mut stream = MessageStream::new(Cursor::new(valid[..len].to_vec()));
            let err = stream
                .read_message()
                .await
                .expect_err("a prefix cannot complete a message");
            assert!(
                matches!(err, StreamError::ConnectionClosed | StreamError::Malformed),
                "prefix of {len}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn an_interleaved_frame_header_claiming_more_bytes_than_arrive_is_an_error() {
        let mut framed = vec![b'$', 0, 255, 255]; // declares 65535 payload bytes
        framed.extend_from_slice(&[1, 2, 3]); // only 3 arrive
        let mut stream = MessageStream::new(Cursor::new(framed));

        let err = stream
            .read_message()
            .await
            .expect_err("the declared frame never completes");
        assert!(matches!(err, StreamError::ConnectionClosed), "{err}");
    }
}
