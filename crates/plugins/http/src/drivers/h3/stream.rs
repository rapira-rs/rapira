//! Per-stream HTTP/3 lifecycle, flow-controlled request body, `103` Early Hints, trailers, and drain ACK waits.

use std::cell::{Cell, RefCell};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, Bytes};
use h3::error::Code;
use h3::quic as h3_quic;
use h3::server::{RequestResolver, RequestStream};
use http::header::{CONTENT_LENGTH, DATE};
use http::{HeaderMap, Method, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::BodyExt as _;
use rapira_sapi::work::BudgetLease;
use tokio::sync::{Notify, watch};

use crate::drivers::h3::quic::{QuicConnection, StoppedFut, StoppedMap};
use crate::drivers::{
    ConnPeer, build_unit, expects_continue, prepare_request, refused_status, start_request_span,
};
use crate::intake::{BodyBudget, BodyReadError, Dispatch, Prepared};
use crate::otel::HttpSpan;
use crate::responder::{
    HttpResponder, ResponseBody, ResponseSlot, SlotEvent, WireProtocol, build_php_response,
    build_short_response, is_bodiless_status, refusal,
};
use crate::serve::Shard;

const SPARE_SLOT_LIMIT: usize = 16;
/// Pool `BODY_BUDGET` reservation step for HTTP/3 inbound data frames.
const H3_POOL_BUDGET_QUANTUM: usize = 256 << 10;
/// Bounds how long a draining stream waits for the peer QUIC stack to ACK final bytes and FIN.
const H3_DRAIN_ACK_CAP: Duration = Duration::from_secs(5);

/// Shared per-connection state read by every active HTTP/3 stream task on one IO shard.
pub(super) struct H3Conn {
    pub(super) shard: Rc<Shard>,
    pub(super) otel: crate::otel::ConnCache,
    pub(super) peer: ConnPeer,
    pub(super) active_streams: Cell<usize>,
    pub(super) draining: Rc<Cell<bool>>,
    pub(super) waiting_drain: Cell<bool>,
    pub(super) drain_notify: Notify,
    pub(super) buffered_rx_bytes: Cell<usize>,
    pub(super) body_budget_limit: usize,
    pub(super) spare_slots: RefCell<Vec<Arc<ResponseSlot>>>,
    pub(super) stopped_map: StoppedMap,
    pub(super) _open: watch::Receiver<()>,
}

impl H3Conn {
    pub(super) async fn wait_no_active_streams(&self) {
        while self.active_streams.get() > 0 {
            self.waiting_drain.set(true);
            self.drain_notify.notified().await;
            self.waiting_drain.set(false);
        }
    }

    fn take_stopped(&self, stream_id: u64) -> Option<StoppedFut> {
        self.stopped_map.borrow_mut().remove(&stream_id)
    }
}

/// Error from reading an HTTP/3 request body.
#[derive(Debug)]
pub(super) enum H3BodyError {
    H3,
    OverBudget,
}

impl BodyReadError for H3BodyError {
    fn status(&self) -> StatusCode {
        match self {
            Self::H3 => StatusCode::BAD_REQUEST,
            Self::OverBudget => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// Adapts an HTTP/3 receive stream to `http_body::Body` with per-connection and pool budget caps.
pub(super) struct H3RecvBody<S>
where
    S: h3_quic::RecvStream,
{
    recv: RequestStream<S, Bytes>,
    conn: Rc<H3Conn>,
    conn_reserved: usize,
    pool_used: usize,
    pool_lease: Option<BudgetLease>,
    eof: bool,
}

impl<S> H3RecvBody<S>
where
    S: h3_quic::RecvStream,
{
    pub(super) fn new(recv: RequestStream<S, Bytes>, conn: Rc<H3Conn>) -> Self {
        Self {
            recv,
            conn,
            conn_reserved: 0,
            pool_used: 0,
            pool_lease: None,
            eof: false,
        }
    }
}

impl<S> BodyBudget for H3RecvBody<S>
where
    S: h3_quic::RecvStream,
{
    fn release_spooled(&mut self, bytes: usize) {
        let release_conn = bytes.min(self.conn_reserved);
        if release_conn > 0 {
            self.conn_reserved -= release_conn;
            self.conn
                .buffered_rx_bytes
                .set(self.conn.buffered_rx_bytes.get() - release_conn);
        }
        self.pool_used = self.pool_used.saturating_sub(bytes);
        if let Some(lease) = &mut self.pool_lease {
            let keep = self.pool_used.saturating_add(H3_POOL_BUDGET_QUANTUM);
            if lease.len() > keep {
                lease.release(lease.len() - keep);
            }
        }
    }

    fn take_budget_lease(&mut self) -> Option<BudgetLease> {
        self.pool_lease.take()
    }
}

impl<S> Drop for H3RecvBody<S>
where
    S: h3_quic::RecvStream,
{
    fn drop(&mut self) {
        if self.conn_reserved > 0 {
            self.conn
                .buffered_rx_bytes
                .set(self.conn.buffered_rx_bytes.get() - self.conn_reserved);
        }
        if !self.eof {
            self.recv.stop_sending(Code::H3_NO_ERROR);
        }
    }
}

impl<S> Body for H3RecvBody<S>
where
    S: h3_quic::RecvStream + Unpin,
{
    type Data = Bytes;
    type Error = H3BodyError;

    fn is_end_stream(&self) -> bool {
        self.eof
    }

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.eof {
            return Poll::Ready(None);
        }
        match this.recv.poll_recv_data(cx) {
            Poll::Ready(Ok(Some(mut buf))) => {
                let len = buf.remaining();
                if len == 0 {
                    return Poll::Ready(Some(Ok(Frame::data(Bytes::new()))));
                }
                let next_conn = this.conn.buffered_rx_bytes.get().saturating_add(len);
                if next_conn > this.conn.body_budget_limit {
                    return Poll::Ready(Some(Err(H3BodyError::OverBudget)));
                }
                let next_pool = this.pool_used.saturating_add(len);
                let held = this.pool_lease.as_ref().map_or(0, BudgetLease::len);
                if next_pool > held {
                    let min_add = next_pool - held;
                    let conn_room = this
                        .conn
                        .body_budget_limit
                        .saturating_sub(this.conn.buffered_rx_bytes.get());
                    let pref_add = min_add
                        .div_ceil(H3_POOL_BUDGET_QUANTUM)
                        .saturating_mul(H3_POOL_BUDGET_QUANTUM)
                        .min(conn_room)
                        .max(min_add);
                    if !this.conn.shard.shared.intake.try_grow_budget(
                        &mut this.pool_lease,
                        min_add,
                        pref_add,
                    ) {
                        return Poll::Ready(Some(Err(H3BodyError::OverBudget)));
                    }
                }
                this.conn.buffered_rx_bytes.set(next_conn);
                this.conn_reserved += len;
                this.pool_used = next_pool;
                let chunk = buf.copy_to_bytes(len);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Ok(None)) => {
                this.eof = true;
                Poll::Ready(None)
            }
            Poll::Ready(Err(_)) => {
                this.eof = true;
                Poll::Ready(Some(Err(H3BodyError::H3)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Tracks one HTTP/3 stream from accept until FIN, reset, or task drop.
pub(super) struct H3StreamScope {
    conn: Rc<H3Conn>,
    slot: Option<Arc<ResponseSlot>>,
    span: Option<Box<HttpSpan>>,
    finished: bool,
}

impl H3StreamScope {
    pub(super) fn new(conn: Rc<H3Conn>) -> Self {
        conn.shard.inflight.set(conn.shard.inflight.get() + 1);
        conn.active_streams.set(conn.active_streams.get() + 1);
        Self {
            conn,
            slot: None,
            span: None,
            finished: false,
        }
    }

    fn attach_span(&mut self, span: HttpSpan) {
        self.span = Some(Box::new(span));
    }

    fn record_status(&mut self, status: StatusCode) {
        if let Some(span) = &mut self.span {
            span.record_status(status);
        }
    }

    fn response_slot(&mut self) -> Arc<ResponseSlot> {
        Arc::clone(self.slot.get_or_insert_with(|| {
            self.conn
                .spare_slots
                .borrow_mut()
                .pop()
                .unwrap_or_else(ResponseSlot::new)
        }))
    }

    fn poll_event(&self, cx: &mut Context<'_>) -> Poll<SlotEvent> {
        self.slot
            .as_ref()
            .expect("slot attached before poll_event")
            .poll_event(cx)
    }

    fn cancel_slot(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.close_receiver();
            slot.cancel();
        }
    }

    fn finish(mut self) {
        self.finished = true;
        if let Some(mut slot) = self.slot.take()
            && ResponseSlot::try_reset(&mut slot)
        {
            let mut spares = self.conn.spare_slots.borrow_mut();
            if spares.len() < SPARE_SLOT_LIMIT {
                spares.push(slot);
            }
        }
        if let Some(span) = self.span.take() {
            span.finish();
        }
    }

    fn abort(mut self, error_type: &'static str, message: &'static str) {
        self.finished = true;
        self.cancel_slot();
        if let Some(span) = self.span.take() {
            span.abort(error_type, message);
        }
    }
}

impl Drop for H3StreamScope {
    fn drop(&mut self) {
        let inflight = self.conn.shard.inflight.get();
        self.conn.shard.inflight.set(inflight - 1);
        let active = self.conn.active_streams.get() - 1;
        self.conn.active_streams.set(active);
        if active == 0 && self.conn.waiting_drain.replace(false) {
            self.conn.drain_notify.notify_one();
        }
        if !self.finished {
            self.cancel_slot();
            if let Some(span) = self.span.take() {
                span.abort("client_disconnected", "client disconnected");
            }
        }
    }
}

async fn send_informational_headers<S>(
    send_stream: &mut RequestStream<S, Bytes>,
    status: StatusCode,
    headers: Option<HeaderMap>,
    write_timeout: Duration,
) where
    S: h3_quic::SendStream<Bytes>,
{
    let Ok(mut resp) = Response::builder().status(status).body(()) else {
        return;
    };
    if let Some(headers) = headers {
        *resp.headers_mut() = headers;
    }
    let _ = tokio::time::timeout(write_timeout, send_stream.send_response(resp)).await;
}

async fn send_refusal<S>(
    mut scope: H3StreamScope,
    send_stream: &mut RequestStream<S, Bytes>,
    status: StatusCode,
    date: http::HeaderValue,
    write_timeout: Duration,
) where
    S: h3_quic::SendStream<Bytes>,
{
    let mut resp = refusal(status, WireProtocol::Http3);
    resp.headers_mut().entry(DATE).or_insert(date);
    scope.record_status(resp.status());
    let (parts, _) = resp.into_parts();
    let head = Response::from_parts(parts, ());
    let ok = match tokio::time::timeout(write_timeout, send_stream.send_response(head)).await {
        Ok(Ok(())) => matches!(
            tokio::time::timeout(write_timeout, send_stream.finish()).await,
            Ok(Ok(()))
        ),
        Ok(Err(_)) => false,
        Err(_) => {
            send_stream.stop_stream(Code::H3_REQUEST_CANCELLED);
            false
        }
    };
    if ok {
        scope.finish();
    } else {
        scope.abort("client_disconnected", "client disconnected");
    }
}

async fn wait_stopped(stopped: &mut Option<StoppedFut>) {
    match stopped.as_mut() {
        Some(fut) => {
            let _ = fut.await;
        }
        None => std::future::pending::<()>().await,
    }
}

pub(super) enum StreamEnd {
    Done,
    ClientReset,
    WriteTimeout,
    Aborted,
}

pub(super) async fn pump_response_body<S>(
    send_stream: &mut RequestStream<S, Bytes>,
    mut body: ResponseBody,
    write_timeout: Duration,
    stopped: &mut Option<StoppedFut>,
) -> StreamEnd
where
    S: h3_quic::SendStream<Bytes>,
{
    loop {
        let next = tokio::select! {
            biased;
            () = wait_stopped(stopped) => return StreamEnd::ClientReset,
            frame = body.frame() => frame,
        };
        match next {
            Some(Ok(frame)) => match frame.into_data() {
                Ok(chunk) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    match tokio::time::timeout(write_timeout, send_stream.send_data(chunk)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => return StreamEnd::ClientReset,
                        Err(_) => {
                            send_stream.stop_stream(Code::H3_REQUEST_CANCELLED);
                            return StreamEnd::WriteTimeout;
                        }
                    }
                }
                Err(frame) => {
                    if let Ok(trailers) = frame.into_trailers() {
                        match tokio::time::timeout(
                            write_timeout,
                            send_stream.send_trailers(trailers),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => return StreamEnd::ClientReset,
                            Err(_) => {
                                send_stream.stop_stream(Code::H3_REQUEST_CANCELLED);
                                return StreamEnd::WriteTimeout;
                            }
                        }
                        // h3::server::RequestStream::send_trailers does not send FIN.
                        return match tokio::time::timeout(write_timeout, send_stream.finish()).await
                        {
                            Ok(Ok(())) => StreamEnd::Done,
                            Ok(Err(_)) => StreamEnd::ClientReset,
                            Err(_) => {
                                send_stream.stop_stream(Code::H3_REQUEST_CANCELLED);
                                StreamEnd::WriteTimeout
                            }
                        };
                    }
                }
            },
            Some(Err(_)) => {
                send_stream.stop_stream(Code::H3_INTERNAL_ERROR);
                return StreamEnd::Aborted;
            }
            None => {
                return match tokio::time::timeout(write_timeout, send_stream.finish()).await {
                    Ok(Ok(())) => StreamEnd::Done,
                    Ok(Err(_)) => StreamEnd::ClientReset,
                    Err(_) => {
                        send_stream.stop_stream(Code::H3_REQUEST_CANCELLED);
                        StreamEnd::WriteTimeout
                    }
                };
            }
        }
    }
}

/// Processes one accepted HTTP/3 stream through header read, intake, PHP execution, `103` hints, and streaming response.
pub(super) async fn handle_stream(
    mut scope: H3StreamScope,
    resolver: RequestResolver<QuicConnection, Bytes>,
) {
    let conn = Rc::clone(&scope.conn);
    let shared = &conn.shard.shared;
    let resolved =
        tokio::time::timeout(shared.cfg.keepalive_timeout, resolver.resolve_request()).await;
    let (req, stream) = match resolved {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            tracing::debug!(target: "http", "HTTP/3 request resolve failed: {err}");
            scope.abort("protocol_error", "request resolve failed");
            return;
        }
        Err(_) => {
            tracing::debug!(target: "http", "HTTP/3 request header read timed out");
            scope.abort("read_timeout", "request header read timed out");
            return;
        }
    };

    let (mut send_stream, recv_stream) = stream.split();
    let mut stopped = conn.take_stopped(send_stream.send_id().into_inner());
    let (req, span) = start_request_span(shared, &conn.peer, &conn.otel, &conn.shard.otel, req);
    if let Some(span) = span {
        scope.attach_span(span);
    }

    let is_head = req.method() == Method::HEAD;
    let expect_continue = expects_continue(req.headers());
    let write_timeout = shared.cfg.write_timeout;
    let req = req.map(|()| H3RecvBody::new(recv_stream, Rc::clone(&conn)));

    let Dispatch {
        request,
        multipart,
        budget_bytes,
        budget_lease,
        extensions,
    } = match prepare_request(req, &conn.peer, &shared.cfg, async || {
        if expect_continue {
            send_informational_headers(&mut send_stream, StatusCode::CONTINUE, None, write_timeout)
                .await;
        }
    })
    .await
    {
        Ok(Prepared::Dispatch(dispatch)) => dispatch,
        Ok(Prepared::Short(reply)) => {
            let resp = match build_short_response(
                &shared.cfg.middleware,
                WireProtocol::Http3,
                is_head,
                false,
                reply,
            )
            .await
            {
                Ok(resp) => resp,
                Err(status) => refusal(status, WireProtocol::Http3),
            };
            finish_response(
                scope,
                &mut send_stream,
                resp,
                is_head,
                write_timeout,
                &mut stopped,
            )
            .await;
            return;
        }
        Err(status) => {
            let date = conn.shard.date_cache.now();
            send_refusal(scope, &mut send_stream, status, date, write_timeout).await;
            return;
        }
    };

    let responder = if shared.cfg.superglobals {
        HttpResponder::with_slot(scope.response_slot(), is_head)
    } else {
        HttpResponder::with_multiplexed(scope.response_slot(), is_head)
    };
    let unit = build_unit(shared.cfg.superglobals, request, multipart, responder);

    let submitted = tokio::select! {
        biased;
        () = wait_stopped(&mut stopped) => {
            scope.abort("client_disconnected", "client disconnected");
            return;
        }
        res = shared.intake.submit_with_lease(unit, budget_bytes, budget_lease) => res,
    };
    if let Err(refused) = submitted {
        let date = conn.shard.date_cache.now();
        send_refusal(
            scope,
            &mut send_stream,
            refused_status(refused),
            date,
            write_timeout,
        )
        .await;
        return;
    }

    let start = loop {
        let event = tokio::select! {
            biased;
            () = wait_stopped(&mut stopped) => None,
            event = std::future::poll_fn(|cx| scope.poll_event(cx)) => Some(event),
        };
        match event {
            None => {
                scope.abort("client_disconnected", "client disconnected");
                return;
            }
            Some(SlotEvent::Interim(early)) => {
                send_informational_headers(
                    &mut send_stream,
                    StatusCode::EARLY_HINTS,
                    Some(early),
                    write_timeout,
                )
                .await;
            }
            Some(SlotEvent::Start(Ok(start))) => break start,
            Some(SlotEvent::Start(Err(()))) => {
                let date = conn.shard.date_cache.now();
                send_refusal(
                    scope,
                    &mut send_stream,
                    StatusCode::BAD_GATEWAY,
                    date,
                    write_timeout,
                )
                .await;
                return;
            }
        }
    };

    let resp = match build_php_response(
        &shared.cfg.middleware,
        WireProtocol::Http3,
        is_head,
        false,
        &extensions,
        start,
    )
    .await
    {
        Ok(resp) => resp,
        Err(status) => refusal(status, WireProtocol::Http3),
    };
    finish_response(
        scope,
        &mut send_stream,
        resp,
        is_head,
        write_timeout,
        &mut stopped,
    )
    .await;
}

async fn finish_response<S>(
    mut scope: H3StreamScope,
    send_stream: &mut RequestStream<S, Bytes>,
    resp: Response<ResponseBody>,
    is_head: bool,
    write_timeout: Duration,
    stopped: &mut Option<StoppedFut>,
) where
    S: h3_quic::SendStream<Bytes>,
{
    let date = scope.conn.shard.date_cache.now();
    scope.record_status(resp.status());
    let (mut parts, body) = resp.into_parts();
    if !is_head
        && !is_bodiless_status(parts.status.as_u16())
        && !parts.headers.contains_key(CONTENT_LENGTH)
        && let Some(len) = body.size_hint().exact()
    {
        parts
            .headers
            .insert(CONTENT_LENGTH, http::HeaderValue::from(len));
    }
    parts.headers.entry(DATE).or_insert(date);

    let end_of_stream = body.is_end_stream();
    let head = Response::from_parts(parts, ());
    match tokio::time::timeout(write_timeout, send_stream.send_response(head)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            scope.abort("client_disconnected", "client disconnected");
            return;
        }
        Err(_) => {
            send_stream.stop_stream(Code::H3_REQUEST_CANCELLED);
            scope.abort("write_timeout", "write timeout");
            return;
        }
    }

    let end = if end_of_stream {
        match tokio::time::timeout(write_timeout, send_stream.finish()).await {
            Ok(Ok(())) => StreamEnd::Done,
            Ok(Err(_)) => StreamEnd::ClientReset,
            Err(_) => {
                send_stream.stop_stream(Code::H3_REQUEST_CANCELLED);
                StreamEnd::WriteTimeout
            }
        }
    } else {
        pump_response_body(send_stream, body, write_timeout, stopped).await
    };

    match end {
        StreamEnd::Done => {
            // Wait for peer FIN ACK during graceful drain so dropping h3_conn does not discard queued frames.
            if scope.conn.draining.get()
                && let Some(fut) = stopped.take()
            {
                let _ = tokio::time::timeout(write_timeout.min(H3_DRAIN_ACK_CAP), fut).await;
            }
            scope.finish();
        }
        StreamEnd::ClientReset => scope.abort("client_disconnected", "client disconnected"),
        StreamEnd::WriteTimeout => scope.abort("write_timeout", "write timeout"),
        StreamEnd::Aborted => scope.abort("stream_aborted", "stream aborted"),
    }
}
