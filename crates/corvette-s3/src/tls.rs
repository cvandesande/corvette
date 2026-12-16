//! Hand-written glue driving a `rustls` connection over a tokio TCP socket.

use std::fmt;
use std::future::Future;
use std::io::{self, Read, Write};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, Connection};
#[cfg(test)]
use rustls::{ServerConfig, ServerConnection};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

// One poll_write hands rustls at most this much plaintext, so queued bytes stay bounded.
const WRITE_CHUNK: usize = 16 * 1024;
const READ_CHUNK: usize = 16 * 1024;

pub struct RustlsStream {
    io: TcpStream,
    conn: Connection,
    peer_eof: bool,
    close_sent: bool,
}

impl fmt::Debug for RustlsStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustlsStream").finish_non_exhaustive()
    }
}

impl RustlsStream {
    pub(crate) fn client(
        io: TcpStream,
        config: Arc<ClientConfig>,
        name: ServerName<'static>,
    ) -> Result<Self, rustls::Error> {
        Ok(Self::wrap(io, ClientConnection::new(config, name)?.into()))
    }

    #[cfg(test)]
    pub(crate) fn server(io: TcpStream, config: Arc<ServerConfig>) -> Result<Self, rustls::Error> {
        Ok(Self::wrap(io, ServerConnection::new(config)?.into()))
    }

    const fn wrap(io: TcpStream, conn: Connection) -> Self {
        Self {
            io,
            conn,
            peer_eof: false,
            close_sent: false,
        }
    }

    /// Drives the TLS handshake to completion; errors carry no secret.
    pub(crate) async fn handshake(&mut self) -> io::Result<()> {
        poll_fn(|cx| self.poll_handshake(cx)).await
    }

    fn poll_handshake(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if !self.conn.is_handshaking() {
                return Poll::Ready(Ok(()));
            }
            let mut progressed = false;
            match self.pump_writes(cx) {
                Poll::Ready(Ok(moved)) => progressed |= moved,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
            match self.pump_reads(cx) {
                Poll::Ready(Ok(moved)) => progressed |= moved,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            }
            if !progressed {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tls peer made no handshake progress",
                )));
            }
        }
    }

    /// Emits every queued TLS byte; `Pending` means the socket is busy and the waker is registered.
    fn pump_writes(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        let mut moved = false;
        loop {
            if !self.conn.wants_write() {
                return Poll::Ready(Ok(moved));
            }
            let would_block = match self.conn.write_tls(&mut SocketWrite(&self.io)) {
                Ok(0) => true,
                Ok(_) => {
                    moved = true;
                    false
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => true,
                Err(err) => return Poll::Ready(Err(err)),
            };
            if would_block {
                match self.io.poll_write_ready(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(())) => {}
                }
            }
        }
    }

    /// Reads socket bytes into rustls until a message completes or the socket would block.
    fn pump_reads(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        loop {
            match self.conn.read_tls(&mut SocketRead(&self.io)) {
                Ok(0) => {
                    // A repeated EOF reports no progress so the handshake guard can still fire.
                    let first = !self.peer_eof;
                    self.peer_eof = true;
                    self.process_new_packets()?;
                    return Poll::Ready(Ok(first));
                }
                Ok(n) => {
                    self.process_new_packets()?;
                    return Poll::Ready(Ok(n > 0));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    match self.io.poll_read_ready(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        // Bytes may have landed between the WouldBlock and this poll; read again.
                        Poll::Ready(Ok(())) => {}
                    }
                }
                Err(err) => return Poll::Ready(Err(err)),
            }
        }
    }

    fn process_new_packets(&mut self) -> io::Result<()> {
        self.conn
            .process_new_packets()
            .map(|_bound| ())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

impl AsyncRead for RustlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        loop {
            let mut chunk = [0u8; READ_CHUNK];
            let want = buf.remaining().min(READ_CHUNK);
            match me
                .conn
                .reader()
                .read(chunk.get_mut(..want).unwrap_or(&mut []))
            {
                Ok(0) => return Poll::Ready(Ok(())),
                Ok(n) => {
                    buf.put_slice(chunk.get(..n).unwrap_or_default());
                    return Poll::Ready(Ok(()));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => return Poll::Ready(Err(err)),
            }
            if me.peer_eof {
                return Poll::Ready(Ok(()));
            }
            match me.pump_writes(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(_moved)) => {}
            }
            match me.pump_reads(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(_moved)) => {}
            }
        }
    }
}

impl AsyncWrite for RustlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        if me.conn.wants_write() {
            match me.pump_writes(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(_moved)) => {}
            }
        }
        let take = data.len().min(WRITE_CHUNK);
        // rustls's plaintext writer copies into its own queue and never blocks here.
        match me.conn.writer().write(data.get(..take).unwrap_or_default()) {
            Ok(n) => {
                if let Poll::Ready(Err(err)) = me.pump_writes(cx) {
                    return Poll::Ready(Err(err));
                }
                Poll::Ready(Ok(n))
            }
            Err(err) => Poll::Ready(Err(err)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .pump_writes(cx)
            .map(|result| result.map(|_moved| ()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if !me.close_sent {
            me.conn.send_close_notify();
            me.close_sent = true;
        }
        me.pump_writes(cx).map(|result| result.map(|_moved| ()))
    }
}

struct SocketRead<'a>(&'a TcpStream);

impl Read for SocketRead<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.try_read(buf)
    }
}

struct SocketWrite<'a>(&'a TcpStream);

impl Write for SocketWrite<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.try_write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

const fn poll_fn<F, T>(f: F) -> PollFn<F>
where
    F: FnMut(&mut Context<'_>) -> Poll<T>,
{
    PollFn { f }
}

struct PollFn<F> {
    f: F,
}

impl<F, T> Future for PollFn<F>
where
    F: FnMut(&mut Context<'_>) -> Poll<T> + Unpin,
{
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let f = &mut self.get_mut().f;
        f(cx)
    }
}
