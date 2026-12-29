//! Protocol-specific HTTP connection drivers sharing the core intake, middleware, responder, and pool.

pub(crate) mod h1;
pub(crate) mod h2;
pub(crate) mod h3;

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{ALT_SVC, CONTENT_LENGTH, DATE, EXPECT};
use http::{HeaderMap, HeaderValue, Request as HttpRequest, StatusCode};
use http_body::Body;
use rapira_sapi::CgiExchange;
use rapira_sapi::types::Request;
use rapira_sapi::work::{BudgetLease, Intake, Refused, Unit, now_unix_f64};

use crate::Config;
use crate::intake::{self, Admit, BodyBudget, BodyReadError, IntakeLimits, Prepared};
use crate::middleware::{Peer, PeerAddr};
use crate::multipart::MultipartBody;
use crate::otel::{self, ConnCache, HttpSpan, ServerInfo};
use crate::php::ExchangeState;
use crate::responder::{HttpResponder, ResponseBody, ResponseSlot, SlotEvent, is_bodiless_status};
use crate::serve::Shared;

/// Upper cap for unread inbound request body bytes buffered or leased across streams on one multiplexed connection.
pub(crate) const CONN_BODY_BUDGET_CAP: usize = 16 << 20;
/// Maximum speculative pool `BODY_BUDGET` slack per multiplexed stream after ramp-up.
pub(crate) const POOL_BUDGET_QUANTUM: usize = 256 << 10;
/// Cap for recycled `ResponseSlot` instances per multiplexed connection.
pub(crate) const SPARE_SLOT_LIMIT: usize = 16;

/// Returns the per-connection inbound request body budget limit for `max_body`.
pub(crate) fn conn_body_budget_limit(max_body: usize) -> usize {
    max_body
        .saturating_mul(2)
        .min(CONN_BODY_BUDGET_CAP)
        .max(max_body)
}

/// Parses an inbound `Content-Length` header value when present and valid.
pub(crate) fn parsed_content_length(headers: &HeaderMap) -> Option<usize> {
    let raw = headers.get(CONTENT_LENGTH)?.as_bytes().trim_ascii();
    usize::try_from(rapira_sapi::types::parse_content_length(raw)?).ok()
}

/// Shared per-connection inbound byte and pool-lease counters for multiplexed streams.
pub(crate) struct ConnBodyBudget {
    pub(crate) buffered_rx_bytes: Cell<usize>,
    pub(crate) leased_pool_bytes: Cell<usize>,
    pub(crate) limit: usize,
}

impl ConnBodyBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            buffered_rx_bytes: Cell::new(0),
            leased_pool_bytes: Cell::new(0),
            limit,
        }
    }
}

/// Per-stream inbound body budget accounting shared by HTTP/2 and HTTP/3.
pub(crate) struct StreamBodyBudget {
    conn_reserved: usize,
    pool_used: usize,
    total_received: usize,
    content_length: Option<usize>,
    pool_lease: Option<BudgetLease>,
}

impl StreamBodyBudget {
    pub(crate) fn new(content_length: Option<usize>) -> Self {
        Self {
            conn_reserved: 0,
            pool_used: 0,
            total_received: 0,
            content_length,
            pool_lease: None,
        }
    }

    /// Charges `len` inbound bytes against the connection cap and global pool budget.
    pub(crate) fn charge(
        &mut self,
        conn: &ConnBodyBudget,
        intake: &Intake,
        len: usize,
        is_end_stream: bool,
    ) -> bool {
        if len == 0 {
            return true;
        }
        let next_conn = conn.buffered_rx_bytes.get().saturating_add(len);
        if next_conn > conn.limit {
            return false;
        }
        let next_pool = self.pool_used.saturating_add(len);
        let held = self.pool_lease.as_ref().map_or(0, BudgetLease::len);
        if next_pool > held {
            let min_add = next_pool - held;
            let pref_add = if is_end_stream {
                min_add
            } else {
                // Ramp speculative reservation proportionally to received bytes so tiny streams do not drain global budget.
                let ramp = self.total_received.min(POOL_BUDGET_QUANTUM);
                let mut desired = min_add.saturating_add(ramp);
                if let Some(cl) = self.content_length {
                    let after = self.total_received.saturating_add(len);
                    let remaining = cl.saturating_sub(after);
                    desired = desired.min(min_add.saturating_add(remaining));
                }
                let conn_room = conn.limit.saturating_sub(conn.leased_pool_bytes.get());
                desired.min(conn_room).max(min_add)
            };
            if !intake.try_grow_budget(&mut self.pool_lease, min_add, pref_add) {
                return false;
            }
            let new_held = self.pool_lease.as_ref().map_or(0, BudgetLease::len);
            conn.leased_pool_bytes
                .set(conn.leased_pool_bytes.get().saturating_add(new_held - held));
        }
        conn.buffered_rx_bytes.set(next_conn);
        self.conn_reserved += len;
        self.pool_used = next_pool;
        self.total_received = self.total_received.saturating_add(len);
        true
    }

    /// Releases spooled bytes back to the connection cap and shrinks excess speculative pool lease.
    pub(crate) fn release_spooled(&mut self, conn: &ConnBodyBudget, bytes: usize) {
        let release_conn = bytes.min(self.conn_reserved);
        if release_conn > 0 {
            self.conn_reserved -= release_conn;
            conn.buffered_rx_bytes
                .set(conn.buffered_rx_bytes.get() - release_conn);
        }
        self.pool_used = self.pool_used.saturating_sub(bytes);
        if let Some(lease) = &mut self.pool_lease {
            let mut slack = self.total_received.min(POOL_BUDGET_QUANTUM);
            if let Some(cl) = self.content_length {
                slack = slack.min(cl.saturating_sub(self.total_received));
            }
            let other_leased = conn.leased_pool_bytes.get().saturating_sub(lease.len());
            let conn_cap = conn.limit.saturating_sub(other_leased);
            let keep = self
                .pool_used
                .saturating_add(slack)
                .min(conn_cap)
                .max(self.pool_used);
            if lease.len() > keep {
                let release = lease.len() - keep;
                lease.release(release);
                conn.leased_pool_bytes
                    .set(conn.leased_pool_bytes.get().saturating_sub(release));
            }
        }
    }

    /// Transfers the held pool lease to the dispatched work unit and clears it from the connection lease count.
    pub(crate) fn take_budget_lease(&mut self, conn: &ConnBodyBudget) -> Option<BudgetLease> {
        let lease = self.pool_lease.take()?;
        conn.leased_pool_bytes
            .set(conn.leased_pool_bytes.get().saturating_sub(lease.len()));
        Some(lease)
    }

    /// Releases remaining connection reservations and pool leases when the stream body drops.
    pub(crate) fn release_on_drop(&mut self, conn: &ConnBodyBudget) {
        if self.conn_reserved > 0 {
            conn.buffered_rx_bytes
                .set(conn.buffered_rx_bytes.get() - self.conn_reserved);
            self.conn_reserved = 0;
        }
        if let Some(lease) = self.pool_lease.take() {
            conn.leased_pool_bytes
                .set(conn.leased_pool_bytes.get().saturating_sub(lease.len()));
        }
    }
}

/// Shared response-slot pooling and OpenTelemetry span lifecycle for multiplexed streams.
pub(crate) struct StreamLifecycle {
    slot: Option<Arc<ResponseSlot>>,
    span: Option<Box<HttpSpan>>,
}

impl StreamLifecycle {
    pub(crate) fn new() -> Self {
        Self {
            slot: None,
            span: None,
        }
    }

    pub(crate) fn attach_span(&mut self, span: HttpSpan) {
        self.span = Some(Box::new(span));
    }

    pub(crate) fn record_status(&mut self, status: StatusCode) {
        if let Some(span) = &mut self.span {
            span.record_status(status);
        }
    }

    pub(crate) fn response_slot(
        &mut self,
        spare_slots: &RefCell<Vec<Arc<ResponseSlot>>>,
    ) -> Arc<ResponseSlot> {
        Arc::clone(self.slot.get_or_insert_with(|| {
            spare_slots
                .borrow_mut()
                .pop()
                .unwrap_or_else(ResponseSlot::new)
        }))
    }

    pub(crate) fn poll_event(&self, cx: &mut Context<'_>) -> Poll<SlotEvent> {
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

    pub(crate) fn finish(&mut self, spare_slots: &RefCell<Vec<Arc<ResponseSlot>>>) {
        if let Some(mut slot) = self.slot.take()
            && ResponseSlot::try_reset(&mut slot)
        {
            let mut spares = spare_slots.borrow_mut();
            if spares.len() < SPARE_SLOT_LIMIT {
                spares.push(slot);
            }
        }
        if let Some(span) = self.span.take() {
            span.finish();
        }
    }

    pub(crate) fn abort(&mut self, error_type: &'static str, message: &'static str) {
        self.cancel_slot();
        if let Some(span) = self.span.take() {
            span.abort(error_type, message);
        }
    }
}

impl Drop for StreamLifecycle {
    fn drop(&mut self) {
        self.cancel_slot();
        if let Some(span) = self.span.take() {
            span.abort("client_disconnected", "client disconnected");
        }
    }
}

/// Terminal outcome from pumping a multiplexed HTTP/2 or HTTP/3 response body.
pub(crate) enum StreamEnd {
    Done,
    ClientReset,
    WriteTimeout,
    Aborted,
}

/// Inserts derived `Content-Length` and fallback `Date` headers before sending a response head.
pub(crate) fn finalize_response_head(
    parts: &mut http::response::Parts,
    body: &ResponseBody,
    is_head: bool,
    date: HeaderValue,
) {
    if !is_head
        && !is_bodiless_status(parts.status.as_u16())
        && !parts.headers.contains_key(CONTENT_LENGTH)
        && let Some(len) = body.size_hint().exact()
    {
        parts.headers.insert(CONTENT_LENGTH, HeaderValue::from(len));
    }
    parts.headers.entry(DATE).or_insert(date);
}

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
