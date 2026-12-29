//! HTTP/2 prior-knowledge detection (`h2c`), replay buffer, and connection-level IO timeouts.

use std::cell::Cell;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

use crate::serve::ShardDrain;

/// RFC 9113 §3.4 HTTP/2 client connection preface.
pub(super) const H2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Replays bytes already read during `h2c` detection before reading from `inner`.
pub(crate) struct PrefixedIo<S> {
    buf: [u8; H2_PREFACE.len()],
    pos: u8,
    len: u8,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedIo<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        dst: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pos < this.len {
            let start = usize::from(this.pos);
            let end = usize::from(this.len);
            let take = (end - start).min(dst.remaining());
            dst.put_slice(&this.buf[start..start + take]);
            this.pos += take as u8;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, dst)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

/// Outcome of sniffing a plaintext connection for the HTTP/2 prior-knowledge preface.
pub(crate) enum Detected<S> {
    H2(PrefixedIo<S>),
    H1(PrefixedIo<S>),
    Closed,
}

/// Reads incrementally until the bytes match all 24 preface bytes or diverge on the first mismatch.
pub(crate) async fn detect_h2c<S: AsyncRead + Unpin>(
    mut stream: S,
    timeout: Duration,
    drain: &ShardDrain,
) -> Detected<S> {
    let mut buf = [0u8; H2_PREFACE.len()];
    let mut filled = 0usize;
    let deadline = Instant::now() + timeout;

    while filled < H2_PREFACE.len() {
        let read = tokio::select! {
            biased;
            () = drain.wait() => return Detected::Closed,
            res = tokio::time::timeout_at(deadline, stream.read(&mut buf[filled..])) => res,
        };
        match read {
            Ok(Ok(0)) => return Detected::Closed,
            Ok(Ok(n)) => {
                filled += n;
                if !H2_PREFACE.starts_with(&buf[..filled]) {
                    return Detected::H1(PrefixedIo {
                        buf,
                        pos: 0,
                        len: filled as u8,
                        inner: stream,
                    });
                }
            }
            Ok(Err(_)) | Err(_) => return Detected::Closed,
        }
    }

    Detected::H2(PrefixedIo {
        buf,
        pos: 0,
        len: H2_PREFACE.len() as u8,
        inner: stream,
    })
}

/// Records the time of the last received byte for keepalive PINGs and enforces `write_timeout` on stalled socket writes.
pub(super) struct H2Io<S> {
    inner: S,
    last_rx: Rc<Cell<Instant>>,
    write_timeout: Duration,
    write_sleep: Option<Pin<Box<Sleep>>>,
    write_armed: bool,
}

impl<S> H2Io<S> {
    pub(super) fn new(inner: S, last_rx: Rc<Cell<Instant>>, write_timeout: Duration) -> Self {
        Self {
            inner,
            last_rx,
            write_timeout,
            write_sleep: None,
            write_armed: false,
        }
    }

    fn poll_write_stall(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.write_armed {
            let deadline = Instant::now() + self.write_timeout;
            match &mut self.write_sleep {
                Some(s) => s.as_mut().reset(deadline),
                None => self.write_sleep = Some(Box::pin(tokio::time::sleep_until(deadline))),
            }
            self.write_armed = true;
        }
        if let Some(sleep) = &mut self.write_sleep
            && sleep.as_mut().poll(cx).is_ready()
        {
            self.write_armed = false;
            tracing::warn!(target: "http", "HTTP/2 connection write timed out");
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "response write timed out",
            )));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for H2Io<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if matches!(poll, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            this.last_rx.set(Instant::now());
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for H2Io<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(res) => {
                this.write_armed = false;
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx).map(|r| r.map(|()| 0)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(res) => {
                this.write_armed = false;
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_shutdown(cx) {
            Poll::Ready(res) => {
                this.write_armed = false;
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx),
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(res) => {
                this.write_armed = false;
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx).map(|r| r.map(|()| 0)),
        }
    }
}
