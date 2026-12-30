//! HTTP/1.x connection driver built on `hyper::server::conn::http1`.

mod io;

use std::rc::Rc;

use http::{Method, Request as HttpRequest, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

use crate::drivers::{
    ConnPeer, apply_alt_svc, build_unit, prepare_request, refused_status, start_request_span,
};
use crate::intake::{BodyBudget, BodyReadError, Dispatch, Prepared};
use crate::responder::{
    HttpResponder, ResponseBody, WireProtocol, build_php_response, build_short_response,
};
use crate::serve::Shard;

use io::{ConnPhase, RequestScope, TimedIo, TrackBody};

impl BodyReadError for hyper::Error {
    fn status(&self) -> StatusCode {
        StatusCode::BAD_REQUEST
    }
}

impl BodyBudget for Incoming {}

/// Maximum HTTP/1.x request head size in bytes (`431 Request Header Fields Too Large` above this).
const MAX_HEADER_BYTES: usize = 64 << 10;

pub(crate) type Builder = http1::Builder;

/// Returns the HTTP/1.x connection builder shared across all shards.
pub(crate) fn builder() -> Builder {
    let mut builder = http1::Builder::new();
    builder
        .keep_alive(true)
        .auto_date_header(true)
        .writev(true)
        .max_buf_size(MAX_HEADER_BYTES)
        .max_header_size(MAX_HEADER_BYTES)
        .header_read_timeout(None);
    builder
}

struct Connection {
    shard: Rc<Shard>,
    phase: Rc<ConnPhase>,
    otel: crate::otel::ConnCache,
    peer: ConnPeer,
}

async fn handle_request(
    conn: Rc<Connection>,
    req: HttpRequest<Incoming>,
) -> Result<Response<TrackBody<ResponseBody>>, std::convert::Infallible> {
    let mut scope = RequestScope::new(Rc::clone(&conn.phase));
    let shared = &conn.shard.shared;
    let (req, span) = start_request_span(shared, &conn.peer, &conn.otel, &conn.shard.otel, req);
    if let Some(span) = span {
        scope.attach_span(span);
    }
    let is_head = req.method() == Method::HEAD;

    let Dispatch {
        request,
        multipart,
        budget_bytes,
        budget_lease,
        extensions,
    } = match prepare_request(req, &conn.peer, &shared.cfg, async || ()).await {
        Ok(Prepared::Dispatch(dispatch)) => dispatch,
        Ok(Prepared::Short(reply)) => {
            let closing = shared.closing.load(std::sync::atomic::Ordering::Acquire);
            return Ok(
                match build_short_response(
                    &shared.cfg.middleware,
                    WireProtocol::Http1,
                    is_head,
                    closing,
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
                        scope.track(resp)
                    }
                    Err(status) => scope.refuse(status),
                },
            );
        }
        Err(status) => return Ok(scope.refuse(status)),
    };

    let responder = HttpResponder::with_slot(scope.response_slot(), is_head);
    let unit = build_unit(shared.cfg.superglobals, request, multipart, responder);
    if let Err(refused) = shared
        .intake
        .submit_with_lease(unit, budget_bytes, budget_lease)
        .await
    {
        return Ok(scope.refuse(refused_status(refused)));
    }
    let start = match scope.wait_start().await {
        Ok(start) => start,
        Err(()) => return Ok(scope.refuse(StatusCode::BAD_GATEWAY)),
    };

    let closing = shared.closing.load(std::sync::atomic::Ordering::Acquire);
    Ok(
        match build_php_response(
            &shared.cfg.middleware,
            WireProtocol::Http1,
            is_head,
            closing,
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
                scope.track(resp)
            }
            Err(status) => scope.refuse(status),
        },
    )
}

/// Drives one HTTP/1.x connection until close or graceful drain.
pub(crate) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    shard: Rc<Shard>,
    peer: ConnPeer,
    stream: S,
    _open: watch::Receiver<()>,
) {
    let conn = Rc::new(Connection {
        phase: ConnPhase::new(Rc::clone(&shard.inflight)),
        shard,
        otel: crate::otel::ConnCache::default(),
        peer,
    });
    let shared = &conn.shard.shared;
    let io = TimedIo::new(
        stream,
        Rc::clone(&conn.phase),
        shared.cfg.keepalive_timeout,
        shared.cfg.write_timeout,
    );
    let svc = service_fn(|req| handle_request(Rc::clone(&conn), req));
    let mut http_conn = std::pin::pin!(shared.h1.serve_connection(io, svc));
    let res = tokio::select! {
        biased;
        () = conn.shard.drain.wait() => {
            http_conn.as_mut().graceful_shutdown();
            http_conn.await
        }
        res = http_conn.as_mut() => res,
    };
    if let Err(err) = res {
        tracing::debug!(target: "http", "connection closed with error: {err}");
    }
}
