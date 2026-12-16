//! The shared facts of one decoder child's pipes for the two still-picture routes.

use tokio::io::{AsyncRead, AsyncReadExt};

pub(super) const DECODE_PERMITS: usize = 2;
pub(super) const MAX_DECODED_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_DECODER_DETAIL_BYTES: usize = 4096;
pub(super) const MAX_CACHED_TOTAL_BYTES: usize = 16 * 1024 * 1024;
pub(super) const JPEG_QUALITY: &str = "2";

pub(super) const fn jpeg_output_args() -> [&'static str; 7] {
    [
        "-f",
        "image2",
        "-c:v",
        "mjpeg",
        "-q:v",
        JPEG_QUALITY,
        "pipe:1",
    ]
}

pub(super) enum PipeError {
    Io(String),
    Overflow,
}

pub(super) async fn read_capped<R: AsyncRead + Unpin>(reader: R) -> Result<Vec<u8>, PipeError> {
    let mut body = Vec::new();
    // The take runs one byte past the cap so an over-cap body is seen, not truncated to it.
    reader
        .take((MAX_DECODED_BYTES as u64).saturating_add(1))
        .read_to_end(&mut body)
        .await
        .map_err(|err| PipeError::Io(err.to_string()))?;
    if body.len() > MAX_DECODED_BYTES {
        return Err(PipeError::Overflow);
    }
    Ok(body)
}

pub(super) async fn stderr_tail(stderr: Option<tokio::process::ChildStderr>) -> String {
    let Some(mut stderr) = stderr else {
        return String::new();
    };
    let mut tail = Vec::new();
    let mut chunk = vec![0_u8; 1024];
    while tail.len() < MAX_DECODER_DETAIL_BYTES {
        let Ok(read) = stderr.read(&mut chunk).await else {
            break;
        };
        if read == 0 {
            break;
        }
        tail.extend(chunk.iter().take(read).copied());
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}

pub(super) fn exit_failure(
    status: std::process::ExitStatus,
    detail: &str,
    frame: &[u8],
) -> Option<String> {
    if !status.success() {
        return Some(format!("decoder exit {status}: {detail}"));
    }
    if frame.is_empty() {
        return Some("decoder answered no bytes".to_owned());
    }
    if !frame.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("decoder answered a body that is not a JPEG".to_owned());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct SizedBody {
        bytes: Vec<u8>,
        read: usize,
    }

    impl AsyncRead for SizedBody {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf,
        ) -> Poll<std::io::Result<()>> {
            let end = self
                .read
                .saturating_add(buf.remaining())
                .min(self.bytes.len());
            buf.put_slice(&self.bytes[self.read..end]);
            self.read = end;
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_decoder_body_over_the_cap_is_refused_by_size() {
        let over = vec![0_u8; MAX_DECODED_BYTES.saturating_add(1)];
        let outcome = read_capped(SizedBody {
            bytes: over.clone(),
            read: 0,
        })
        .await;
        assert!(matches!(outcome, Err(PipeError::Overflow)));
        let exact = read_capped(SizedBody {
            bytes: over[..MAX_DECODED_BYTES].to_vec(),
            read: 0,
        })
        .await;
        assert!(exact.is_ok_and(|body| body.len() == MAX_DECODED_BYTES));
    }
}
