//! Protocol-specific HTTP connection drivers sharing the core intake, middleware, responder, and pool.

pub(crate) mod h1;
pub(crate) mod h2;
pub(crate) mod h3;

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{ALT_SVC, EXPECT};
use http::{HeaderMap, HeaderValue, Request as HttpRequest, StatusCode};
use http_body::Body;
use rapira_sapi::CgiExchange;
use rapira_sapi::types::Request;
use rapira_sapi::work::{Refused, Unit, now_unix_f64};

use crate::Config;
use crate::intake::{self, Admit, BodyBudget, BodyReadError, IntakeLimits, Prepared};
use crate::middleware::{Peer, PeerAddr};
use crate::multipart::MultipartBody;
use crate::otel::{self, ConnCache, HttpSpan, ServerInfo};
use crate::php::ExchangeState;
use crate::responder::HttpResponder;
use crate::serve::Shared;

/// Connection peer metadata passed from the accept/handshake stage into a protocol driver.
pub(crate) struct ConnPeer {
    pub remote: PeerAddr,
    pub server: PeerAddr,
    pub tls: Option<Arc<rapira_net::TlsInfo>>,
}

struct CachedDate {
    secs: u64,
    value: HeaderValue,
}

fn format_date_header(now: SystemTime) -> HeaderValue {
    HeaderValue::from_str(&httpdate::fmt_http_date(now))
        .expect("httpdate produces a valid HTTP header value")
}

/// Per-shard HTTP `Date` header cache formatted at most once per second.
pub(crate) struct DateCache {
    cached: RefCell<CachedDate>,
}

impl DateCache {
    pub(crate) fn new() -> Self {
        let now = SystemTime::now();
        let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Self {
            cached: RefCell::new(CachedDate {
                secs,
                value: format_date_header(now),
            }),
        }
    }

    pub(crate) fn now(&self) -> HeaderValue {
        let now = SystemTime::now();
        let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let mut cached = self.cached.borrow_mut();
        if cached.secs != secs {
            cached.secs = secs;
            cached.value = format_date_header(now);
        }
        cached.value.clone()
    }
}

/// Returns true when the request asks for `100-continue` before sending its body.
pub(crate) fn expects_continue(headers: &HeaderMap) -> bool {
    headers.get_all(EXPECT).iter().any(|v| {
        v.as_bytes()
            .split(|&b| b == b',')
            .any(|tok| tok.trim_ascii().eq_ignore_ascii_case(b"100-continue"))
    })
}

/// Adds `Alt-Svc` on HTTPS responses when configured and not already set by the application or middleware.
pub(crate) fn apply_alt_svc(headers: &mut HeaderMap, alt_svc: Option<&HeaderValue>, is_tls: bool) {
    if is_tls && let Some(val) = alt_svc {
        headers.entry(ALT_SVC).or_insert_with(|| val.clone());
    }
}

/// Starts an OpenTelemetry server span when tracing is enabled and rewrites `traceparent` on `req`.
pub(crate) fn start_request_span<B>(
    shared: &Shared,
    peer: &ConnPeer,
    otel_cache: &ConnCache,
    shard_otel: &ServerInfo,
    mut req: HttpRequest<B>,
) -> (HttpRequest<B>, Option<HttpSpan>) {
    let Some(tracer) = &shared.tracer else {
        return (req, None);
    };
    let (mut parts, body) = req.into_parts();
    let span = otel::start_request(
        tracer,
        &mut parts,
        peer.tls.is_some(),
        &peer.remote,
        otel_cache,
        shard_otel,
    );
    req = HttpRequest::from_parts(parts, body);
    (req, span)
}

/// Runs request admission, middleware, and body reading with the driver's `on_read_body` hook.
pub(crate) async fn prepare_request<B: Body<Data = Bytes> + BodyBudget + Unpin>(
    req: HttpRequest<B>,
    conn_peer: &ConnPeer,
    cfg: &Config,
    on_read_body: impl AsyncFnOnce(),
) -> Result<Prepared, StatusCode>
where
    B::Error: BodyReadError,
{
    let peer = Peer {
        remote: conn_peer.remote.clone(),
        server: conn_peer.server.clone(),
        tls: conn_peer.tls.clone(),
        received_at: now_unix_f64(),
    };
    let limits = IntakeLimits {
        superglobals: cfg.superglobals,
        max_body_size: cfg.max_body_size,
        body_timeout: cfg.keepalive_timeout,
        uploads: cfg.uploads.as_ref(),
    };
    match intake::admit(req, peer, &cfg.middleware, &limits) {
        Ok(Admit::Ready(dispatch)) => Ok(Prepared::Dispatch(dispatch)),
        Ok(Admit::Pending(pending)) => pending.finish(&cfg.middleware, &limits, on_read_body).await,
        Err(status) => Err(status),
    }
}

/// Wraps a prepared request in the CGI or Dispatcher SAPI work unit.
pub(crate) fn build_unit(
    superglobals: bool,
    request: Request,
    multipart: Option<Box<MultipartBody>>,
    responder: HttpResponder,
) -> Unit {
    if superglobals {
        Unit::Cgi(Box::new(CgiExchange::new(request, Box::new(responder))))
    } else {
        Unit::Dispatcher(Box::new(ExchangeState::new(request, multipart, responder)))
    }
}

/// Maps a pool queue refusal to its HTTP response status.
pub(crate) fn refused_status(refused: Refused) -> StatusCode {
    match refused {
        Refused::OverBudget | Refused::Saturated => StatusCode::SERVICE_UNAVAILABLE,
    }
}
