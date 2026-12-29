//! HTTP connection driver: `TimedIo<S>` timeouts, `ConnPhase` flush completion, and `TrackBody<B>`.

#[cfg(test)]
#[path = "io_tests.rs"]
mod tests;

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use http::{Response, StatusCode};
use http_body::{Body, Frame, SizeHint};
use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{Instant, Sleep};

use crate::otel::HttpSpan;
use crate::responder::{ResponseBody, ResponseSlot, Start, WireProtocol, refusal};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum IoPhase {
    #[default]
    ReadHead,
    InRequest,
}

/// A complete body can still have bytes in the hyper write buffer.
struct PendingFlush {
    slot: Option<Arc<ResponseSlot>>,
    span: Option<Box<HttpSpan>>,
}

#[derive(Clone, Copy)]
struct IoError {
    kind: &'static str,
    message: &'static str,
}

#[derive(Clone, Copy)]
struct PhaseSnapshot {
    phase: IoPhase,
    epoch: u64,
}

#[derive(Default)]
struct State {
    phase: IoPhase,
    epoch: u64,
    pending: Option<PendingFlush>,
    spare_slot: Option<Arc<ResponseSlot>>,
    error: Option<IoError>,
}

/// The socket and the response body share this state on one HTTP IO thread.
pub(super) struct ConnPhase {
    state: RefCell<State>,
    inflight: Rc<Cell<usize>>,
}

impl ConnPhase {
    pub(super) fn new(inflight: Rc<Cell<usize>>) -> Rc<Self> {
        Rc::new(Self {
            state: RefCell::default(),
            inflight,
        })
    }

    fn enter_request(&self) -> Option<Arc<ResponseSlot>> {
        let mut state = self.state.borrow_mut();
        state.phase = IoPhase::InRequest;
        state.error = None;
        self.inflight.set(self.inflight.get() + 1);
        state.spare_slot.take()
    }

    fn leave_request(&self, state: &mut State) {
        state.phase = IoPhase::ReadHead;
        state.epoch = state.epoch.wrapping_add(1);
        self.inflight.set(self.inflight.get() - 1);
    }

    fn arm_flush(&self, pending: PendingFlush) {
        let previous = self.state.borrow_mut().pending.replace(pending);
        if let Some(previous) = previous {
            self.inflight.set(self.inflight.get() - 1);
            if let Some(slot) = previous.slot {
                slot.cancel();
            }
            if let Some(span) = previous.span {
                span.abort("connection_replaced", "previous response did not flush");
            }
        }
    }

    fn on_flushed(&self) {
        let mut state = self.state.borrow_mut();
        let Some(pending) = state.pending.take() else {
            return;
        };
        self.leave_request(&mut state);
        if let Some(mut slot) = pending.slot
            && ResponseSlot::try_reset(&mut slot)
        {
            state.spare_slot = Some(slot);
        }
        drop(state);
        if let Some(span) = pending.span {
            span.finish();
        }
    }

    fn cancel_pending(&self, error_type: &'static str, message: &'static str) {
        let mut state = self.state.borrow_mut();
        let Some(pending) = state.pending.take() else {
            // The body still owns the span. It records this error when it drops.
            state.error.get_or_insert(IoError {
                kind: error_type,
                message,
            });
            return;
        };
        self.leave_request(&mut state);
        drop(state);
        if let Some(slot) = pending.slot {
            slot.cancel();
        }
        if let Some(span) = pending.span {
            span.abort(error_type, message);
        }
    }

    fn current(&self) -> PhaseSnapshot {
        let state = self.state.borrow();
        PhaseSnapshot {
            phase: state.phase,
            epoch: state.epoch,
        }
    }
}

impl Drop for ConnPhase {
    fn drop(&mut self) {
        self.cancel_pending("connection_closed", "connection closed");
    }
}

/// Tracks one request from admission through the last response frame.
pub(super) struct RequestScope {
    phase: Rc<ConnPhase>,
    slot: Option<Arc<ResponseSlot>>,
    span: Option<Box<HttpSpan>>,
    complete: bool,
}

impl Drop for RequestScope {
    fn drop(&mut self) {
        if self.complete {
            self.phase.arm_flush(PendingFlush {
                slot: self.slot.take(),
                span: self.span.take(),
            });
            return;
        }
        self.cancel_slot();
        let mut state = self.phase.state.borrow_mut();
        let error = state.error.take();
        self.phase.leave_request(&mut state);
        drop(state);
        if let Some(span) = self.span.take() {
            let error = error.unwrap_or(IoError {
                kind: "client_disconnected",
                message: "client disconnected",
            });
            span.abort(error.kind, error.message);
        }
    }
}

impl RequestScope {
    pub(super) fn new(phase: Rc<ConnPhase>) -> Self {
        Self {
            slot: phase.enter_request(),
            phase,
            span: None,
            complete: false,
        }
    }

    fn cancel_slot(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.close_receiver();
            slot.cancel();
        }
    }

    #[inline]
    pub(super) fn attach_span(&mut self, span: HttpSpan) {
        self.span = Some(Box::new(span));
    }

    #[inline]
    pub(super) fn response_slot(&mut self) -> Arc<ResponseSlot> {
        Arc::clone(self.slot.get_or_insert_with(ResponseSlot::new))
    }

    /// Awaits the initial `Start` message directly on the attached `ResponseSlot` without cloning `Arc`.
    pub(super) async fn wait_start(&mut self) -> Result<Start, ()> {
        std::future::poll_fn(|cx| {
            self.slot
                .as_ref()
                .expect("slot attached before wait_start")
                .poll_recv(cx)
        })
        .await
    }

    /// Wraps a normal HTTP response so `ConnPhase` arms completion once the full body is ready and cancels on abort or drop.
    #[inline]
    pub(super) fn track(
        mut self,
        resp: Response<ResponseBody>,
    ) -> Response<TrackBody<ResponseBody>> {
        if let Some(span) = &mut self.span {
            span.record_status(resp.status());
        }
        // Hyper can fail to write the headers before it polls the first body frame.
        self.complete = resp.body().is_end_stream();
        resp.map(|body| TrackBody { body, scope: self })
    }

    pub(super) fn refuse(mut self, status: StatusCode) -> Response<TrackBody<ResponseBody>> {
        if let Some(slot) = self.slot.take() {
            slot.close_receiver();
        }
        self.track(refusal(status, WireProtocol::Http1))
    }
}

/// `http_body::Body` adapter that tracks request inflight count, `ConnPhase` arming, and abort cancellation.
pub(super) struct TrackBody<B> {
    body: B,
    scope: RequestScope,
}

impl<B: Body + Unpin> Body for TrackBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }

    #[inline]
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.body).poll_frame(cx);
        match &poll {
            Poll::Ready(Some(Err(_))) => {
                if let Some(span) = this.scope.span.take() {
                    span.abort("stream_aborted", "stream aborted");
                }
                this.scope.cancel_slot();
                this.scope.complete = false;
            }
            Poll::Ready(None) => this.scope.complete = true,
            Poll::Ready(Some(Ok(_))) => this.scope.complete = this.body.is_end_stream(),
            Poll::Pending => {}
        }
        poll
    }
}

/// `hyper::rt::{Read, Write}` wrapper that allocates and arms timers lazily only on `Poll::Pending`.
pub(super) struct TimedIo<S> {
    io: TokioIo<S>,
    phase: Rc<ConnPhase>,
    keepalive_timeout: Duration,
    /// Coarsening slack that avoids per-request `Sleep::reset()` wheel churn on busy keep-alive connections.
    keepalive_slack: Duration,
    write_timeout: Duration,
    read_sleep: Option<Pin<Box<Sleep>>>,
    read_armed_epoch: Option<u64>,
    read_idle_since: Option<Instant>,
    write_sleep: Option<Pin<Box<Sleep>>>,
    write_armed: bool,
}

impl<S> TimedIo<S> {
    pub(super) fn new(
        raw: S,
        phase: Rc<ConnPhase>,
        keepalive_timeout: Duration,
        write_timeout: Duration,
    ) -> Self {
        let keepalive_slack = (keepalive_timeout / 4).min(Duration::from_millis(250));
        Self {
            io: TokioIo::new(raw),
            phase,
            keepalive_timeout,
            keepalive_slack,
            write_timeout,
            read_sleep: None,
            read_armed_epoch: None,
            read_idle_since: None,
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
            self.phase.cancel_pending("write_timeout", "write timeout");
            tracing::warn!(target: "http", "response write timed out");
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "response write timed out",
            )));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> Read for TimedIo<S> {
    #[inline]
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.io).poll_read(cx, buf) {
            Poll::Ready(res) => Poll::Ready(res),
            Poll::Pending => {
                let current = this.phase.current();
                if current.phase != IoPhase::ReadHead {
                    return Poll::Pending;
                }
                if this.read_armed_epoch != Some(current.epoch) {
                    let now = Instant::now();
                    let target = now + this.keepalive_timeout;
                    this.read_idle_since = Some(now);
                    match &mut this.read_sleep {
                        Some(s) => {
                            if s.deadline() + this.keepalive_slack < target {
                                s.as_mut().reset(target);
                            }
                        }
                        None => {
                            this.read_sleep = Some(Box::pin(tokio::time::sleep_until(target)));
                        }
                    }
                    this.read_armed_epoch = Some(current.epoch);
                }
                if let Some(sleep) = &mut this.read_sleep
                    && sleep.as_mut().poll(cx).is_ready()
                {
                    if let Some(since) = this.read_idle_since {
                        let exact = since + this.keepalive_timeout;
                        if Instant::now() < exact {
                            sleep.as_mut().reset(exact);
                            if sleep.as_mut().poll(cx).is_pending() {
                                return Poll::Pending;
                            }
                        }
                    }
                    this.read_armed_epoch = None;
                    this.read_idle_since = None;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "keepalive timeout",
                    )));
                }
                Poll::Pending
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> Write for TimedIo<S> {
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.io).poll_write(cx, buf) {
            Poll::Ready(res) => {
                this.write_armed = false;
                if res.is_err() {
                    this.phase
                        .cancel_pending("response_write_error", "response write error");
                }
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx).map(|r| r.map(|()| 0)),
        }
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.io).poll_flush(cx) {
            Poll::Ready(res) => {
                this.write_armed = false;
                if res.is_ok() {
                    this.phase.on_flushed();
                } else {
                    this.phase
                        .cancel_pending("response_write_error", "response write error");
                }
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx),
        }
    }

    #[inline]
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.io).poll_shutdown(cx) {
            Poll::Ready(res) => {
                this.write_armed = false;
                if res.is_err() {
                    this.phase
                        .cancel_pending("response_write_error", "response write error");
                }
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx),
        }
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    #[inline]
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.io).poll_write_vectored(cx, bufs) {
            Poll::Ready(res) => {
                this.write_armed = false;
                if res.is_err() {
                    this.phase
                        .cancel_pending("response_write_error", "response write error");
                }
                Poll::Ready(res)
            }
            Poll::Pending => this.poll_write_stall(cx).map(|r| r.map(|()| 0)),
        }
    }
}
