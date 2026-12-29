//! HTTP/1.x connection driver built on `hyper::server::conn::http1`.

mod io;

use std::rc::Rc;

use http::{Method, Request as HttpRequest, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use rapira_sapi::CgiExchange;
use rapira_sapi::work::{Refused, Unit, now_unix_f64};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

use crate::drivers::ConnPeer;
use crate::intake::{self, Admit, Dispatch, IntakeLimits, Prepared};
use crate::middleware::Peer;
use crate::php::ExchangeState;
use crate::responder::{
    HttpResponder, ResponseBody, WireProtocol, build_php_response, build_short_response,
};
use crate::serve::Shard;

use io::{ConnPhase, RequestScope, TimedIo, TrackBody};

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
    mut req: HttpRequest<Incoming>,
) -> Result<Response<TrackBody<ResponseBody>>, std::convert::Infallible> {
    let mut scope = RequestScope::new(Rc::clone(&conn.phase));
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
        Ok(Admit::Pending(pending)) => pending.finish(&shared.cfg.middleware, &limits, || ()).await,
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
                    Ok(resp) => scope.track(resp),
                    Err(status) => scope.refuse(status),
                },
            );
        }
        Err(status) => return Ok(scope.refuse(status)),
    };

    let responder = HttpResponder::with_slot(scope.response_slot(), is_head);
    let unit = if shared.cfg.superglobals {
        Unit::Cgi(Box::new(CgiExchange::new(request, Box::new(responder))))
    } else {
        Unit::Dispatcher(Box::new(ExchangeState::new(request, multipart, responder)))
    };
    if let Err(refused) = shared.intake.submit(unit, budget_bytes).await {
        let status = match refused {
            Refused::OverBudget | Refused::Saturated => StatusCode::SERVICE_UNAVAILABLE,
        };
        return Ok(scope.refuse(status));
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
            Ok(resp) => scope.track(resp),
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
