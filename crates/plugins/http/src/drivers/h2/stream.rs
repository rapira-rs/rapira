//! Per-stream HTTP/2 lifecycle, flow-controlled request body, `103` Early Hints, and trailers.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use h2::server::SendResponse;
use h2::{Reason, RecvStream, SendStream};
use http::header::DATE;
use http::{HeaderMap, Method, Request as HttpRequest, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::BodyExt as _;
use rapira_sapi::work::BudgetLease;
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, Sleep};

use crate::drivers::{
    ConnBodyBudget, ConnPeer, StreamBodyBudget, StreamEnd, StreamLifecycle, apply_alt_svc,
    build_unit, expects_continue, finalize_response_head, parsed_content_length, prepare_request,
    refused_status, start_request_span,
};
use crate::intake::{BodyBudget, BodyReadError, Dispatch, Prepared};
use crate::otel::HttpSpan;
use crate::responder::{
    HttpResponder, ResponseBody, ResponseSlot, SlotEvent, WireProtocol, build_php_response,
    build_short_response, refusal,
};
use crate::serve::Shard;

/// Shared per-connection state that every active stream task on the shard reads.
pub(super) struct H2Conn {
    pub(super) shard: Rc<Shard>,
    pub(super) otel: crate::otel::ConnCache,
    pub(super) peer: ConnPeer,
    pub(super) active_streams: Cell<usize>,
    pub(super) last_idle: Cell<Instant>,
    pub(super) waiting_idle: Cell<bool>,
    pub(super) idle_notify: Notify,
    pub(super) budget: ConnBodyBudget,
    pub(super) spare_slots: RefCell<Vec<Arc<ResponseSlot>>>,
    pub(super) _open: watch::Receiver<()>,
}

/// Error from reading an HTTP/2 request body.
#[derive(Debug)]
pub(super) enum H2BodyError {
    H2,
    OverBudget,
}

impl BodyReadError for H2BodyError {
    fn status(&self) -> StatusCode {
        match self {
            Self::H2 => StatusCode::BAD_REQUEST,
            Self::OverBudget => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

/// Adapts `h2::RecvStream` to `http_body::Body` and releases flow-control capacity only within budget.
pub(super) struct H2RecvBody {
    pub(super) recv: RecvStream,
    conn: Rc<H2Conn>,
    budget: StreamBodyBudget,
}

impl H2RecvBody {
    pub(super) fn new(recv: RecvStream, conn: Rc<H2Conn>, content_length: Option<usize>) -> Self {
        Self {
            recv,
            conn,
            budget: StreamBodyBudget::new(content_length),
        }
    }
}

impl BodyBudget for H2RecvBody {
    fn release_spooled(&mut self, bytes: usize) {
        self.budget.release_spooled(&self.conn.budget, bytes);
    }

    fn take_budget_lease(&mut self) -> Option<BudgetLease> {
        self.budget.take_budget_lease(&self.conn.budget)
    }
}

impl Drop for H2RecvBody {
    fn drop(&mut self) {
        self.budget.release_on_drop(&self.conn.budget);
    }
}

impl Body for H2RecvBody {
    type Data = Bytes;
    type Error = H2BodyError;

    fn is_end_stream(&self) -> bool {
        self.recv.is_end_stream()
    }

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        match this.recv.poll_data(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if !chunk.is_empty() {
                    let len = chunk.len();
                    if !this.budget.charge(
                        &this.conn.budget,
                        &this.conn.shard.shared.intake,
                        len,
                        this.recv.is_end_stream(),
                    ) {
                        return Poll::Ready(Some(Err(H2BodyError::OverBudget)));
                    }
                    let _ = this.recv.flow_control().release_capacity(len);
                }
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Some(Err(_))) => Poll::Ready(Some(Err(H2BodyError::H2))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Tracks one HTTP/2 stream from accept until `END_STREAM`, `RST_STREAM`, or task drop.
pub(super) struct H2StreamScope {
    conn: Rc<H2Conn>,
    lifecycle: StreamLifecycle,
}

impl H2StreamScope {
    pub(super) fn new(conn: Rc<H2Conn>) -> Self {
        conn.shard.inflight.set(conn.shard.inflight.get() + 1);
        conn.active_streams.set(conn.active_streams.get() + 1);
        Self {
            conn,
            lifecycle: StreamLifecycle::new(),
        }
    }

    fn attach_span(&mut self, span: HttpSpan) {
        self.lifecycle.attach_span(span);
    }

    fn record_status(&mut self, status: StatusCode) {
        self.lifecycle.record_status(status);
    }

    fn response_slot(&mut self) -> Arc<ResponseSlot> {
        self.lifecycle.response_slot(&self.conn.spare_slots)
    }

    fn poll_event(&self, cx: &mut Context<'_>) -> Poll<SlotEvent> {
        self.lifecycle.poll_event(cx)
    }

    fn finish(mut self) {
        self.lifecycle.finish(&self.conn.spare_slots);
    }

    fn abort(mut self, error_type: &'static str, message: &'static str) {
        self.lifecycle.abort(error_type, message);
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
            if self.conn.waiting_idle.replace(false) {
                self.conn.idle_notify.notify_one();
            }
        }
        self.lifecycle.finish_on_drop();
    }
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

async fn send_data_chunk(
    send_stream: &mut SendStream<Bytes>,
    mut rem: Bytes,
    frame_eos: bool,
    write_timeout: Duration,
    write_sleep: &mut Option<Pin<Box<Sleep>>>,
) -> Result<bool, StreamEnd> {
    enum CapacityEvent {
        Reset,
        Avail(Option<Result<usize, h2::Error>>),
        Timeout,
    }

    let mut sent_eos = false;
    while !rem.is_empty() {
        send_stream.reserve_capacity(rem.len());
        let mut armed = false;
        let event = std::future::poll_fn(|cx| {
            if send_stream.poll_reset(cx).is_ready() {
                return Poll::Ready(CapacityEvent::Reset);
            }
            if let Poll::Ready(avail) = send_stream.poll_capacity(cx) {
                return Poll::Ready(CapacityEvent::Avail(avail));
            }
            let sleep = match write_sleep {
                Some(s) => {
                    if !armed {
                        s.as_mut().reset(Instant::now() + write_timeout);
                        armed = true;
                    }
                    s
                }
                None => {
                    armed = true;
                    write_sleep.insert(Box::pin(tokio::time::sleep(write_timeout)))
                }
            };
            if sleep.as_mut().poll(cx).is_ready() {
                return Poll::Ready(CapacityEvent::Timeout);
            }
            Poll::Pending
        })
        .await;
        let avail = match event {
            CapacityEvent::Avail(Some(Ok(n))) => n,
            CapacityEvent::Reset
            | CapacityEvent::Avail(Some(Err(_)))
            | CapacityEvent::Avail(None) => return Err(StreamEnd::ClientReset),
            CapacityEvent::Timeout => {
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
    let mut write_sleep: Option<Pin<Box<Sleep>>> = None;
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
                        match send_data_chunk(
                            &mut send_stream,
                            chunk,
                            frame_eos,
                            write_timeout,
                            &mut write_sleep,
                        )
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
    req: HttpRequest<RecvStream>,
    mut send_resp: SendResponse<Bytes>,
) {
    let conn = Rc::clone(&scope.conn);
    let shared = &conn.shard.shared;
    let (req, span) = start_request_span(shared, &conn.peer, &conn.otel, &conn.shard.otel, req);
    if let Some(span) = span {
        scope.attach_span(span);
    }

    let is_head = req.method() == Method::HEAD;
    let expect_continue = expects_continue(req.headers());
    let content_length = parsed_content_length(req.headers());
    let req = req.map(|recv| H2RecvBody::new(recv, Rc::clone(&conn), content_length));

    let Dispatch {
        request,
        multipart,
        budget_bytes,
        budget_lease,
        extensions,
    } = match prepare_request(req, &conn.peer, &shared.cfg, async || {
        if expect_continue {
            send_informational_headers(&mut send_resp, StatusCode::CONTINUE, None);
        }
    })
    .await
    {
        Ok(Prepared::Dispatch(dispatch)) => dispatch,
        Ok(Prepared::Short(reply)) => {
            let resp = match build_short_response(
                &shared.cfg.middleware,
                WireProtocol::Http2,
                is_head,
                false,
                reply,
            )
            .await
            {
                Ok(mut resp) => {
                    apply_alt_svc(
                        resp.headers_mut(),
                        shared.cfg.alt_svc.as_ref(),
                        conn.peer.tls.is_some(),
                    );
                    resp
                }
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

    let responder = if shared.cfg.superglobals {
        HttpResponder::with_slot(scope.response_slot(), is_head)
    } else {
        HttpResponder::with_multiplexed(scope.response_slot(), is_head)
    };
    let unit = build_unit(shared.cfg.superglobals, request, multipart, responder);

    let submitted = tokio::select! {
        biased;
        _ = std::future::poll_fn(|cx| send_resp.poll_reset(cx)) => {
            scope.abort("client_disconnected", "client disconnected");
            return;
        }
        res = shared.intake.submit_with_lease(unit, budget_bytes, budget_lease) => res,
    };
    if let Err(refused) = submitted {
        let date = conn.shard.date_cache.now();
        send_refusal(scope, &mut send_resp, refused_status(refused), date);
        return;
    }

    let start = loop {
        let event = tokio::select! {
            biased;
            _ = std::future::poll_fn(|cx| send_resp.poll_reset(cx)) => None,
            event = std::future::poll_fn(|cx| scope.poll_event(cx)) => Some(event),
        };
        match event {
            None => {
                scope.abort("client_disconnected", "client disconnected");
                return;
            }
            Some(SlotEvent::Interim(early)) => {
                send_informational_headers(&mut send_resp, StatusCode::EARLY_HINTS, Some(early));
            }
            Some(SlotEvent::Start(Ok(start))) => break start,
            Some(SlotEvent::Start(Err(()))) => {
                let date = conn.shard.date_cache.now();
                send_refusal(scope, &mut send_resp, StatusCode::BAD_GATEWAY, date);
                return;
            }
        }
    };

    let resp = match build_php_response(
        &shared.cfg.middleware,
        WireProtocol::Http2,
        is_head,
        false,
        &extensions,
        start,
    )
    .await
    {
        Ok(mut resp) => {
            apply_alt_svc(
                resp.headers_mut(),
                shared.cfg.alt_svc.as_ref(),
                conn.peer.tls.is_some(),
            );
            resp
        }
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
    finalize_response_head(&mut parts, &body, is_head, date);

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
