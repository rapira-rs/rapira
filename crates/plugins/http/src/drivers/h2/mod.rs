//! HTTP/2 connection driver built directly on `h2::server`.

pub(crate) mod io;
mod stream;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::pin::Pin;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use h2::server::Builder;
use h2::{Ping, PingPong, Reason};
use http::HeaderValue;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, Sleep};

use crate::config::Http2Settings;
use crate::drivers::ConnPeer;
use crate::serve::Shard;

use io::H2Io;
use stream::{H2Conn, H2StreamScope};

/// Per-stream outbound buffer cap on `h2::server::Builder`.
const H2_SEND_BUFFER_BYTES: usize = 64 << 10;
/// Upper cap for unread inbound request body bytes buffered across streams on one HTTP/2 connection.
const H2_CONN_BODY_BUDGET_CAP: usize = 16 << 20;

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

/// Sends HTTP/2 `PING` probes after `interval` without inbound bytes. Returns `true` on timeout.
async fn drive_keepalive(
    mut ping_pong: PingPong,
    last_rx: Rc<Cell<Instant>>,
    interval: Duration,
    timeout: Duration,
) -> bool {
    loop {
        let deadline = last_rx.get() + interval;
        tokio::time::sleep_until(deadline).await;
        if Instant::now() < last_rx.get() + interval {
            continue;
        }
        match tokio::time::timeout(timeout, ping_pong.ping(Ping::opaque())).await {
            Ok(Ok(_pong)) => last_rx.set(Instant::now()),
            Ok(Err(_)) => return false,
            Err(_) => return true,
        }
    }
}

async fn wait_idle_timeout(conn: &H2Conn, idle_timeout: Duration) {
    let mut sleep = std::pin::pin!(tokio::time::sleep_until(Instant::now() + idle_timeout));
    loop {
        sleep.as_mut().await;
        if conn.active_streams.get() > 0 {
            conn.waiting_idle.set(true);
            conn.idle_notify.notified().await;
            conn.waiting_idle.set(false);
            let next = conn.last_idle.get() + idle_timeout;
            sleep.as_mut().reset(next);
            continue;
        }
        let exact = conn.last_idle.get() + idle_timeout;
        if Instant::now() >= exact {
            return;
        }
        sleep.as_mut().reset(exact);
    }
}

/// Drives one HTTP/2 connection until close, idle timeout, keepalive timeout, or graceful drain.
pub(crate) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    shard: Rc<Shard>,
    peer: ConnPeer,
    stream: S,
    open: watch::Receiver<()>,
    settings: Http2Settings,
) {
    let last_rx = Rc::new(Cell::new(Instant::now()));
    let io = H2Io::new(stream, Rc::clone(&last_rx), shard.shared.cfg.write_timeout);

    let mut builder = Builder::new();
    builder
        .max_concurrent_streams(settings.concurrent_streams_limit)
        .max_header_list_size(settings.header_list_limit_bytes)
        .max_send_buffer_size(H2_SEND_BUFFER_BYTES);

    let handshake = tokio::select! {
        biased;
        () = shard.drain.wait() => return,
        res = tokio::time::timeout(
            shard.shared.cfg.keepalive_timeout,
            builder.handshake::<_, Bytes>(io),
        ) => res,
    };
    let mut h2_conn = match handshake {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            tracing::debug!(target: "http", "HTTP/2 handshake from {:?} failed: {err}", peer.remote);
            return;
        }
        Err(_) => {
            tracing::debug!(target: "http", "HTTP/2 handshake from {:?} timed out", peer.remote);
            return;
        }
    };

    let ping_pong = h2_conn.ping_pong();
    let keepalive_fut = ping_pong.map(|pp| {
        drive_keepalive(
            pp,
            Rc::clone(&last_rx),
            settings.keepalive_interval,
            settings.keepalive_timeout,
        )
    });
    let mut keepalive_fut = std::pin::pin!(async move {
        match keepalive_fut {
            Some(fut) => fut.await,
            None => false,
        }
    });

    let max_body = shard.shared.cfg.max_body_size;
    let body_budget_limit = max_body
        .saturating_mul(2)
        .min(H2_CONN_BODY_BUDGET_CAP)
        .max(max_body);
    let conn = Rc::new(H2Conn {
        shard: Rc::clone(&shard),
        otel: crate::otel::ConnCache::default(),
        peer,
        active_streams: Cell::new(0),
        last_idle: Cell::new(Instant::now()),
        waiting_idle: Cell::new(false),
        idle_notify: Notify::new(),
        buffered_rx_bytes: Cell::new(0),
        body_budget_limit,
        spare_slots: RefCell::new(Vec::new()),
        _open: open,
    });

    let idle_timeout = shard.shared.cfg.keepalive_timeout;
    let mut drain_fut = std::pin::pin!(shard.drain.wait());
    let mut idle_fut = std::pin::pin!(wait_idle_timeout(&conn, idle_timeout));
    let mut idle_shutdown_deadline: Option<Pin<Box<Sleep>>> = None;
    let mut draining = false;
    let mut accept_done = false;
    let mut keepalive_active = true;

    type AcceptedStream = (
        http::Request<h2::RecvStream>,
        h2::server::SendResponse<Bytes>,
    );
    enum LoopStep {
        Drain,
        KeepaliveDone(bool),
        Idle,
        IdleShutdownTimedOut,
        Accepted(Option<Result<AcceptedStream, h2::Error>>),
        Closed(Result<(), h2::Error>),
    }

    loop {
        let step = tokio::select! {
            biased;
            () = &mut drain_fut, if !draining => LoopStep::Drain,
            timed_out = &mut keepalive_fut, if keepalive_active => LoopStep::KeepaliveDone(timed_out),
            () = &mut idle_fut, if !draining => LoopStep::Idle,
            () = async {
                match idle_shutdown_deadline.as_mut() {
                    Some(sleep) => sleep.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_shutdown_deadline.is_some() => LoopStep::IdleShutdownTimedOut,
            event = async {
                if !accept_done {
                    LoopStep::Accepted(h2_conn.accept().await)
                } else {
                    LoopStep::Closed(std::future::poll_fn(|cx| h2_conn.poll_closed(cx)).await)
                }
            } => event,
        };
        match step {
            LoopStep::Drain => {
                draining = true;
                h2_conn.graceful_shutdown();
            }
            LoopStep::KeepaliveDone(timed_out) => {
                keepalive_active = false;
                if timed_out {
                    tracing::debug!(target: "http", "HTTP/2 keepalive PING timed out");
                    draining = true;
                    accept_done = true;
                    idle_shutdown_deadline = None;
                    h2_conn.abrupt_shutdown(Reason::NO_ERROR);
                }
            }
            LoopStep::Idle => {
                draining = true;
                h2_conn.graceful_shutdown();
                idle_shutdown_deadline =
                    Some(Box::pin(tokio::time::sleep(settings.keepalive_timeout)));
            }
            LoopStep::IdleShutdownTimedOut => {
                idle_shutdown_deadline = None;
                if !accept_done {
                    tracing::debug!(target: "http", "HTTP/2 idle graceful shutdown timed out");
                    accept_done = true;
                    h2_conn.abrupt_shutdown(Reason::NO_ERROR);
                }
            }
            LoopStep::Accepted(Some(Ok((req, send_resp)))) => {
                let scope = H2StreamScope::new(Rc::clone(&conn));
                tokio::task::spawn_local(stream::handle_stream(scope, req, send_resp));
            }
            LoopStep::Accepted(Some(Err(err))) => {
                tracing::debug!(target: "http", "HTTP/2 connection closed with error: {err}");
                break;
            }
            LoopStep::Accepted(None) => {
                accept_done = true;
                idle_shutdown_deadline = None;
            }
            LoopStep::Closed(res) => {
                if let Err(err) = res {
                    tracing::debug!(target: "http", "HTTP/2 connection closed with error: {err}");
                }
                break;
            }
        }
    }
    // Drop `h2_conn` now so detached stream tasks wake immediately and release `_open`.
    drop(h2_conn);
}
