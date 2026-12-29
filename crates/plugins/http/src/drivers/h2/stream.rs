//! Per-stream HTTP/2 lifecycle, flow-controlled request body, `103` Early Hints, and trailers.

use std::cell::Cell;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use h2::server::SendResponse;
use h2::{Reason, RecvStream, SendStream};
use http::header::{CONTENT_LENGTH, DATE, EXPECT};
use http::{HeaderMap, Method, Request as HttpRequest, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::BodyExt as _;
use rapira_sapi::CgiExchange;
use rapira_sapi::work::{Refused, Unit, now_unix_f64};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use crate::drivers::ConnPeer;
use crate::intake::{self, Admit, Dispatch, IntakeLimits, Prepared};
use crate::middleware::Peer;
use crate::otel::HttpSpan;
use crate::php::ExchangeState;
use crate::responder::{
    HttpResponder, INTERIM_CHANNEL_CAP, ResponseBody, ResponseSlot, WireProtocol,
    build_php_response, build_short_response, is_bodiless_status, refusal,
};
use crate::serve::Shard;

/// Shared per-connection state that every active stream task on the shard reads.
pub(super) struct H2Conn {
    pub(super) shard: Rc<Shard>,
    pub(super) otel: crate::otel::ConnCache,
    pub(super) peer: ConnPeer,
    pub(super) active_streams: Rc<Cell<usize>>,
    pub(super) last_idle: Rc<Cell<Instant>>,
    pub(super) idle_notify: Rc<Notify>,
}

/// Adapts `h2::RecvStream` to `http_body::Body` and returns flow-control capacity when it reads each chunk.
pub(super) struct H2RecvBody(pub(super) RecvStream);

impl Body for H2RecvBody {
    type Data = Bytes;
    type Error = h2::Error;

    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        match this.0.poll_data(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if !chunk.is_empty() {
                    let _ = this.0.flow_control().release_capacity(chunk.len());
                }
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Tracks one HTTP/2 stream from accept until `END_STREAM`, `RST_STREAM`, or task drop.
pub(super) struct H2StreamScope {
    conn: Rc<H2Conn>,
    slot: Option<Arc<ResponseSlot>>,
    span: Option<Box<HttpSpan>>,
    finished: bool,
}

impl H2StreamScope {
    pub(super) fn new(conn: Rc<H2Conn>) -> Self {
        conn.shard.inflight.set(conn.shard.inflight.get() + 1);
        let prev = conn.active_streams.get();
        conn.active_streams.set(prev + 1);
        if prev == 0 {
            conn.idle_notify.notify_one();
        }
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
        Arc::clone(self.slot.get_or_insert_with(ResponseSlot::new))
    }

    fn cancel_slot(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.close_receiver();
            slot.cancel();
        }
    }

    fn finish(mut self) {
        self.finished = true;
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

impl Drop for H2StreamScope {
    fn drop(&mut self) {
        let inflight = self.conn.shard.inflight.get();
        self.conn.shard.inflight.set(inflight - 1);
        let active = self.conn.active_streams.get() - 1;
        self.conn.active_streams.set(active);
        if active == 0 {
            self.conn.last_idle.set(Instant::now());
            self.conn.idle_notify.notify_one();
        }
        if !self.finished {
            self.cancel_slot();
            if let Some(span) = self.span.take() {
                span.abort("client_disconnected", "client disconnected");
            }
        }
    }
}

fn expects_continue(headers: &HeaderMap) -> bool {
    headers.get_all(EXPECT).iter().any(|v| {
        v.as_bytes()
            .split(|&b| b == b',')
            .any(|tok| tok.trim_ascii().eq_ignore_ascii_case(b"100-continue"))
    })
}

fn send_informational_headers(
    send_resp: &mut SendResponse<Bytes>,
    status: StatusCode,
    headers: Option<HeaderMap>,
) {
    let Ok(mut resp) = Response::builder().status(status).body(()) else {
        return;
    };
    if let Some(headers) = headers {
        *resp.headers_mut() = headers;
    }
    let _ = send_resp.send_informational(resp);
}

fn send_refusal(
    scope: H2StreamScope,
    send_resp: &mut SendResponse<Bytes>,
    status: StatusCode,
    date: http::HeaderValue,
) {
    let mut scope = scope;
    let mut resp = refusal(status, WireProtocol::Http2);
    resp.headers_mut().entry(DATE).or_insert(date);
    scope.record_status(resp.status());
    let (parts, _) = resp.into_parts();
    if send_resp
        .send_response(Response::from_parts(parts, ()), true)
        .is_ok()
    {
        scope.finish();
    } else {
        scope.abort("client_disconnected", "client disconnected");
    }
}

pub(super) enum StreamEnd {
    Done,
    ClientReset,
    WriteTimeout,
    Aborted,
}

async fn send_data_chunk(
    send_stream: &mut SendStream<Bytes>,
    mut rem: Bytes,
    frame_eos: bool,
    write_timeout: Duration,
) -> Result<bool, StreamEnd> {
    enum CapacityEvent {
        Reset,
        Avail(Option<Result<usize, h2::Error>>),
    }

    let mut sent_eos = false;
    while !rem.is_empty() {
        send_stream.reserve_capacity(rem.len());
        let avail = match tokio::time::timeout(
            write_timeout,
            std::future::poll_fn(|cx| {
                if send_stream.poll_reset(cx).is_ready() {
                    return Poll::Ready(CapacityEvent::Reset);
                }
                send_stream.poll_capacity(cx).map(CapacityEvent::Avail)
            }),
        )
        .await
        {
            Ok(CapacityEvent::Avail(Some(Ok(n)))) => n,
            Ok(CapacityEvent::Reset)
            | Ok(CapacityEvent::Avail(Some(Err(_))))
            | Ok(CapacityEvent::Avail(None)) => return Err(StreamEnd::ClientReset),
            Err(_) => {
                send_stream.send_reset(Reason::CANCEL);
                return Err(StreamEnd::WriteTimeout);
            }
        };
        let send_len = avail.min(rem.len());
        let part = rem.split_to(send_len);
        let part_eos = rem.is_empty() && frame_eos;
        if send_stream.send_data(part, part_eos).is_err() {
            return Err(StreamEnd::ClientReset);
        }
        if part_eos {
            sent_eos = true;
        }
    }
    Ok(sent_eos)
}

pub(super) async fn pump_response_body(
    mut send_stream: SendStream<Bytes>,
    mut body: ResponseBody,
    write_timeout: Duration,
) -> StreamEnd {
    loop {
        let next = tokio::select! {
            biased;
            _ = std::future::poll_fn(|cx| send_stream.poll_reset(cx)) => {
                return StreamEnd::ClientReset;
            }
            frame = body.frame() => frame,
        };
        match next {
            Some(Ok(frame)) => {
                let frame_eos = body.is_end_stream();
                match frame.into_data() {
                    Ok(chunk) => {
                        match send_data_chunk(&mut send_stream, chunk, frame_eos, write_timeout)
                            .await
                        {
                            Ok(true) => return StreamEnd::Done,
                            Ok(false) => {}
                            Err(end) => return end,
                        }
                    }
                    Err(frame) => {
                        if let Ok(trailers) = frame.into_trailers() {
                            if send_stream.send_trailers(trailers).is_err() {
                                return StreamEnd::ClientReset;
                            }
                            return StreamEnd::Done;
                        }
                    }
                }
            }
            Some(Err(_)) => {
                send_stream.send_reset(Reason::INTERNAL_ERROR);
                return StreamEnd::Aborted;
            }
            None => {
                if send_stream.send_data(Bytes::new(), true).is_err() {
                    return StreamEnd::ClientReset;
                }
                return StreamEnd::Done;
            }
        }
    }
}

/// Processes one accepted HTTP/2 stream through intake, PHP execution, `103` hints, and streaming response.
pub(super) async fn handle_stream(
    mut scope: H2StreamScope,
    mut req: HttpRequest<RecvStream>,
    mut send_resp: SendResponse<Bytes>,
) {
    let conn = Rc::clone(&scope.conn);
    let shared = &conn.shard.shared;
    if let Some(tracer) = &shared.tracer {
        let (mut parts, body) = req.into_parts();
        if let Some(span) = crate::otel::start_request(
            tracer,
            &mut parts,
            conn.peer.tls.is_some(),
            &conn.peer.remote,
            &conn.otel,
            &conn.shard.otel,
        ) {
            scope.attach_span(span);
        }
        req = HttpRequest::from_parts(parts, body);
    }

    let is_head = req.method() == Method::HEAD;
    let expect_continue = expects_continue(req.headers());
    let req = req.map(H2RecvBody);
    let peer = Peer {
        remote: conn.peer.remote.clone(),
        server: conn.peer.server.clone(),
        tls: conn.peer.tls.clone(),
        received_at: now_unix_f64(),
    };
    let limits = IntakeLimits {
        superglobals: shared.cfg.superglobals,
        max_body_size: shared.cfg.max_body_size,
        body_timeout: shared.cfg.keepalive_timeout,
        uploads: shared.cfg.uploads.as_ref(),
    };

    let prepared = match intake::admit(req, peer, &shared.cfg.middleware, &limits) {
        Ok(Admit::Ready(dispatch)) => Ok(Prepared::Dispatch(dispatch)),
        Ok(Admit::Pending(pending)) => {
            pending
                .finish(&shared.cfg.middleware, &limits, || {
                    if expect_continue {
                        send_informational_headers(&mut send_resp, StatusCode::CONTINUE, None);
                    }
                })
                .await
        }
        Err(status) => Err(status),
    };

    let Dispatch {
        request,
        multipart,
        budget_bytes,
        extensions,
    } = match prepared {
        Ok(Prepared::Dispatch(dispatch)) => dispatch,
        Ok(Prepared::Short(reply)) => {
            let closing = shared.closing.load(Ordering::Acquire);
            let resp = match build_short_response(
                &shared.cfg.middleware,
                WireProtocol::Http2,
                is_head,
                closing,
                reply,
            )
            .await
            {
                Ok(resp) => resp,
                Err(status) => refusal(status, WireProtocol::Http2),
            };
            finish_response(
                scope,
                &mut send_resp,
                resp,
                is_head,
                shared.cfg.write_timeout,
            )
            .await;
            return;
        }
        Err(status) => {
            let date = conn.shard.date_cache.now();
            send_refusal(scope, &mut send_resp, status, date);
            return;
        }
    };

    let slot = scope.response_slot();
    let (interim_tx, mut interim_rx) = mpsc::channel(INTERIM_CHANNEL_CAP);
    let responder = HttpResponder::with_h2(Arc::clone(&slot), is_head, interim_tx);
    let unit = if shared.cfg.superglobals {
        Unit::Cgi(Box::new(CgiExchange::new(request, Box::new(responder))))
    } else {
        Unit::Dispatcher(Box::new(ExchangeState::new(request, multipart, responder)))
    };

    let submitted = tokio::select! {
        biased;
        _ = std::future::poll_fn(|cx| send_resp.poll_reset(cx)) => {
            scope.abort("client_disconnected", "client disconnected");
            return;
        }
        res = shared.intake.submit(unit, budget_bytes) => res,
    };
    if let Err(refused) = submitted {
        let status = match refused {
            Refused::OverBudget | Refused::Saturated => StatusCode::SERVICE_UNAVAILABLE,
        };
        let date = conn.shard.date_cache.now();
        send_refusal(scope, &mut send_resp, status, date);
        return;
    }

    let start = loop {
        let wait_start = std::future::poll_fn(|cx| slot.poll_recv(cx));
        tokio::select! {
            biased;
            _ = std::future::poll_fn(|cx| send_resp.poll_reset(cx)) => {
                scope.abort("client_disconnected", "client disconnected");
                return;
            }
            Some(early) = interim_rx.recv() => {
                send_informational_headers(&mut send_resp, StatusCode::EARLY_HINTS, Some(early));
            }
            res = wait_start => match res {
                Ok(start) => break start,
                Err(()) => {
                    let date = conn.shard.date_cache.now();
                    send_refusal(scope, &mut send_resp, StatusCode::BAD_GATEWAY, date);
                    return;
                }
            },
        }
    };
    // Deliver any 103 queued just before Start before the final HEADERS frame.
    while let Ok(early) = interim_rx.try_recv() {
        send_informational_headers(&mut send_resp, StatusCode::EARLY_HINTS, Some(early));
    }

    let closing = shared.closing.load(Ordering::Acquire);
    let resp = match build_php_response(
        &shared.cfg.middleware,
        WireProtocol::Http2,
        is_head,
        closing,
        &extensions,
        start,
    )
    .await
    {
        Ok(resp) => resp,
        Err(status) => refusal(status, WireProtocol::Http2),
    };
    finish_response(
        scope,
        &mut send_resp,
        resp,
        is_head,
        shared.cfg.write_timeout,
    )
    .await;
}

async fn finish_response(
    mut scope: H2StreamScope,
    send_resp: &mut SendResponse<Bytes>,
    resp: Response<ResponseBody>,
    is_head: bool,
    write_timeout: Duration,
) {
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
    let Ok(send_stream) = send_resp.send_response(Response::from_parts(parts, ()), end_of_stream)
    else {
        scope.abort("client_disconnected", "client disconnected");
        return;
    };
    if end_of_stream {
        scope.finish();
        return;
    }

    match pump_response_body(send_stream, body, write_timeout).await {
        StreamEnd::Done => scope.finish(),
        StreamEnd::ClientReset => scope.abort("client_disconnected", "client disconnected"),
        StreamEnd::WriteTimeout => scope.abort("write_timeout", "write timeout"),
        StreamEnd::Aborted => scope.abort("stream_aborted", "stream aborted"),
    }
}
