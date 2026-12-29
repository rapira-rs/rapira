//! Local `h3::quic` adapter over `quinn` that tracks `SendStream::stopped()` for cancellation and drain ACKs.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes};
use h3::error::Code;
use h3::quic::{self, ConnectionErrorIncoming, StreamErrorIncoming, StreamId, WriteBuf};
use quinn::{ConnectionError, ReadError, StoppedError, VarInt, WriteError};
use tokio_util::sync::ReusableBoxFuture;

/// Future resolving when the peer stops a stream, ACKs all sent data and FIN, or drops the connection.
pub(super) type StoppedFut =
    Pin<Box<dyn Future<Output = Result<Option<VarInt>, StoppedError>> + Send + Sync + 'static>>;

pub(super) type StoppedMap = Rc<RefCell<HashMap<u64, StoppedFut>>>;

/// Upper cap for a single `quinn::RecvStream::read_chunk` call so body budgets apply incrementally.
const H3_READ_CHUNK_LIMIT: usize = 64 << 10;

type BidiStreamResult = Result<(quinn::SendStream, quinn::RecvStream), ConnectionError>;
type RecvStreamResult = Result<quinn::RecvStream, ConnectionError>;
type SendStreamResult = Result<quinn::SendStream, ConnectionError>;

struct PendingOp<T> {
    fut: Option<ReusableBoxFuture<'static, T>>,
    in_flight: bool,
}

impl<T: 'static> PendingOp<T> {
    fn new() -> Self {
        Self {
            fut: None,
            in_flight: false,
        }
    }

    fn poll<F>(&mut self, cx: &mut Context<'_>, make: impl FnOnce() -> F) -> Poll<T>
    where
        F: Future<Output = T> + Send + 'static,
    {
        if !self.in_flight {
            let future = make();
            match &mut self.fut {
                Some(slot) => slot.set(future),
                None => self.fut = Some(ReusableBoxFuture::new(future)),
            }
            self.in_flight = true;
        }
        let out = ready!(
            self.fut
                .as_mut()
                .expect("in-flight future present")
                .poll(cx)
        );
        self.in_flight = false;
        Poll::Ready(out)
    }
}

pub(super) struct QuicConnection {
    conn: quinn::Connection,
    accept_bi: PendingOp<BidiStreamResult>,
    accept_uni: PendingOp<RecvStreamResult>,
    opener: QuicOpenStreams,
    stopped_map: StoppedMap,
    draining: Rc<Cell<bool>>,
}

impl QuicConnection {
    pub(super) fn new(
        conn: quinn::Connection,
        stopped_map: StoppedMap,
        draining: Rc<Cell<bool>>,
    ) -> Self {
        let opener = QuicOpenStreams {
            conn: conn.clone(),
            open_bi: PendingOp::new(),
            open_uni: PendingOp::new(),
        };
        Self {
            conn,
            accept_bi: PendingOp::new(),
            accept_uni: PendingOp::new(),
            opener,
            stopped_map,
            draining,
        }
    }
}

pub(super) struct QuicOpenStreams {
    conn: quinn::Connection,
    open_bi: PendingOp<BidiStreamResult>,
    open_uni: PendingOp<SendStreamResult>,
}

impl Clone for QuicOpenStreams {
    fn clone(&self) -> Self {
        Self {
            conn: self.conn.clone(),
            open_bi: PendingOp::new(),
            open_uni: PendingOp::new(),
        }
    }
}

impl quic::OpenStreams<Bytes> for QuicConnection {
    type BidiStream = QuicBidiStream;
    type SendStream = QuicSendStream;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        self.opener.poll_open_bidi(cx)
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        self.opener.poll_open_send(cx)
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        self.opener.close(code, reason);
    }
}

impl quic::Connection<Bytes> for QuicConnection {
    type RecvStream = QuicRecvStream;
    type OpenStreams = QuicOpenStreams;

    fn poll_accept_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
        let conn = self.conn.clone();
        let res = ready!(
            self.accept_uni
                .poll(cx, move || async move { conn.accept_uni().await })
        );
        Poll::Ready(
            res.map(QuicRecvStream::new)
                .map_err(convert_connection_error),
        )
    }

    fn poll_accept_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
        let conn = self.conn.clone();
        let res = ready!(
            self.accept_bi
                .poll(cx, move || async move { conn.accept_bi().await })
        );
        Poll::Ready(
            res.map(|(send, recv)| {
                let sid: u64 = send.id().into();
                self.stopped_map
                    .borrow_mut()
                    .insert(sid, Box::pin(send.stopped()));
                QuicBidiStream::new(
                    send,
                    recv,
                    Some(StoppedGuard::new(sid, &self.stopped_map, &self.draining)),
                )
            })
            .map_err(convert_connection_error),
        )
    }

    fn opener(&self) -> Self::OpenStreams {
        self.opener.clone()
    }
}

impl quic::OpenStreams<Bytes> for QuicOpenStreams {
    type BidiStream = QuicBidiStream;
    type SendStream = QuicSendStream;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        let conn = self.conn.clone();
        let res = ready!(
            self.open_bi
                .poll(cx, move || async move { conn.open_bi().await })
        );
        Poll::Ready(
            res.map(|(send, recv)| QuicBidiStream::new(send, recv, None))
                .map_err(|e| StreamErrorIncoming::ConnectionErrorIncoming {
                    connection_error: convert_connection_error(e),
                }),
        )
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        let conn = self.conn.clone();
        let res = ready!(
            self.open_uni
                .poll(cx, move || async move { conn.open_uni().await })
        );
        Poll::Ready(
            res.map(|send| QuicSendStream::new(send, None))
                .map_err(|e| StreamErrorIncoming::ConnectionErrorIncoming {
                    connection_error: convert_connection_error(e),
                }),
        )
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        self.conn.close(
            VarInt::from_u64(code.value()).expect("H3 error code fits in QUIC VarInt"),
            reason,
        );
    }
}

struct StoppedGuard {
    sid: u64,
    map: StoppedMap,
    draining: Rc<Cell<bool>>,
}

impl StoppedGuard {
    fn new(sid: u64, map: &StoppedMap, draining: &Rc<Cell<bool>>) -> Self {
        Self {
            sid,
            map: Rc::clone(map),
            draining: Rc::clone(draining),
        }
    }
}

impl Drop for StoppedGuard {
    fn drop(&mut self) {
        self.map.borrow_mut().remove(&self.sid);
    }
}

pub(super) struct QuicBidiStream {
    send: QuicSendStream,
    recv: QuicRecvStream,
}

impl QuicBidiStream {
    fn new(send: quinn::SendStream, recv: quinn::RecvStream, guard: Option<StoppedGuard>) -> Self {
        Self {
            send: QuicSendStream::new(send, guard),
            recv: QuicRecvStream::new(recv),
        }
    }
}

impl quic::BidiStream<Bytes> for QuicBidiStream {
    type SendStream = QuicSendStream;
    type RecvStream = QuicRecvStream;

    fn split(self) -> (Self::SendStream, Self::RecvStream) {
        (self.send, self.recv)
    }
}

impl quic::RecvStream for QuicBidiStream {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        self.recv.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.recv.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.recv.recv_id()
    }
}

impl quic::SendStream<Bytes> for QuicBidiStream {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_ready(cx)
    }

    fn send_data<D: Into<WriteBuf<Bytes>>>(&mut self, data: D) -> Result<(), StreamErrorIncoming> {
        self.send.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.send.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.send.send_id()
    }
}

pub(super) struct QuicRecvStream {
    stream: quinn::RecvStream,
    stream_id: StreamId,
}

impl QuicRecvStream {
    fn new(stream: quinn::RecvStream) -> Self {
        let num: u64 = stream.id().into();
        let stream_id = num.try_into().expect("QUIC stream id fits in H3 StreamId");
        Self { stream, stream_id }
    }
}

impl quic::RecvStream for QuicRecvStream {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        // quinn::RecvStream::read_chunk is cancel-safe with no Drop impl, keeping `self.stream` available to stop_sending().
        let fut = std::pin::pin!(self.stream.read_chunk(H3_READ_CHUNK_LIMIT, true));
        match ready!(fut.poll(cx)) {
            Ok(Some(chunk)) => Poll::Ready(Ok(Some(chunk.bytes))),
            Ok(None) => Poll::Ready(Ok(None)),
            Err(err) => Poll::Ready(Err(convert_read_error(err))),
        }
    }

    fn stop_sending(&mut self, error_code: u64) {
        let code = VarInt::from_u64(error_code).unwrap_or(VarInt::MAX);
        let _ = self.stream.stop(code);
    }

    fn recv_id(&self) -> StreamId {
        self.stream_id
    }
}

pub(super) struct QuicSendStream {
    stream: quinn::SendStream,
    writing: Option<WriteBuf<Bytes>>,
    sent_bytes: bool,
    closed: bool,
    // Removes the entry from stopped_map if h3 drops the stream before handle_stream takes ownership.
    stopped_guard: Option<StoppedGuard>,
}

impl QuicSendStream {
    fn new(stream: quinn::SendStream, stopped_guard: Option<StoppedGuard>) -> Self {
        Self {
            stream,
            writing: None,
            sent_bytes: false,
            closed: false,
            stopped_guard,
        }
    }
}

impl Drop for QuicSendStream {
    fn drop(&mut self) {
        // h3-0.0.9 sends 431 on HeaderTooBig and relies on Drop to FIN; preserve FIN only for that path.
        if !self.closed
            && let Some(guard) = &self.stopped_guard
        {
            let pre_dispatch = guard.map.borrow().contains_key(&guard.sid);
            if self.sent_bytes && self.writing.is_none() && pre_dispatch {
                return;
            }
            let code = if self.sent_bytes {
                Code::H3_INTERNAL_ERROR
            } else if guard.draining.get() && pre_dispatch {
                Code::H3_REQUEST_REJECTED
            } else {
                Code::H3_REQUEST_CANCELLED
            };
            let _ = self
                .stream
                .reset(VarInt::from_u64(code.value()).unwrap_or(VarInt::MAX));
        }
    }
}

impl quic::SendStream<Bytes> for QuicSendStream {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        if let Some(ref mut data) = self.writing {
            while data.has_remaining() {
                let written = ready!(Pin::new(&mut self.stream).poll_write(cx, data.chunk()))
                    .map_err(convert_write_error)?;
                data.advance(written);
            }
            self.writing = None;
        }
        Poll::Ready(Ok(()))
    }

    fn send_data<D: Into<WriteBuf<Bytes>>>(&mut self, data: D) -> Result<(), StreamErrorIncoming> {
        if self.writing.is_some() {
            return Err(StreamErrorIncoming::ConnectionErrorIncoming {
                connection_error: ConnectionErrorIncoming::InternalError(
                    "send_data called while send stream is not ready".to_owned(),
                ),
            });
        }
        self.sent_bytes = true;
        self.writing = Some(data.into());
        Ok(())
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        // Drain any buffered WriteBuf before sending FIN so the tail of the last frame is not lost.
        ready!(self.poll_ready(cx))?;
        let res = self
            .stream
            .finish()
            .map_err(|e| StreamErrorIncoming::Unknown(Box::new(e)));
        if res.is_ok() {
            self.closed = true;
        }
        Poll::Ready(res)
    }

    fn reset(&mut self, reset_code: u64) {
        self.closed = true;
        let _ = self
            .stream
            .reset(VarInt::from_u64(reset_code).unwrap_or(VarInt::MAX));
    }

    fn send_id(&self) -> StreamId {
        let num: u64 = self.stream.id().into();
        num.try_into().expect("QUIC stream id fits in H3 StreamId")
    }
}

fn convert_connection_error(err: ConnectionError) -> ConnectionErrorIncoming {
    match err {
        ConnectionError::ApplicationClosed(c) => ConnectionErrorIncoming::ApplicationClose {
            error_code: c.error_code.into(),
        },
        ConnectionError::ConnectionClosed(c) => ConnectionErrorIncoming::ConnectionClosed {
            error_code: c.error_code.into(),
        },
        ConnectionError::TimedOut => ConnectionErrorIncoming::Timeout,
        other => ConnectionErrorIncoming::Undefined(Arc::new(other)),
    }
}

fn convert_read_error(err: ReadError) -> StreamErrorIncoming {
    match err {
        ReadError::Reset(code) => StreamErrorIncoming::StreamTerminated {
            error_code: code.into_inner(),
        },
        ReadError::ConnectionLost(ce) => StreamErrorIncoming::ConnectionErrorIncoming {
            connection_error: convert_connection_error(ce),
        },
        other @ (ReadError::ClosedStream | ReadError::ZeroRttRejected) => {
            StreamErrorIncoming::Unknown(Box::new(other))
        }
        ReadError::IllegalOrderedRead => unreachable!("HTTP/3 driver uses ordered reads only"),
    }
}

fn convert_write_error(err: WriteError) -> StreamErrorIncoming {
    match err {
        WriteError::Stopped(code) => StreamErrorIncoming::StreamTerminated {
            error_code: code.into_inner(),
        },
        WriteError::ConnectionLost(ce) => StreamErrorIncoming::ConnectionErrorIncoming {
            connection_error: convert_connection_error(ce),
        },
        other @ (WriteError::ClosedStream | WriteError::ZeroRttRejected) => {
            StreamErrorIncoming::Unknown(Box::new(other))
        }
    }
}
