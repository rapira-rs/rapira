//! HTTP/2 connection driver built directly on `h2::server`.

pub(crate) mod io;
mod stream;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use h2::server::Builder;
use h2::{Ping, PingPong, Reason};
use http::HeaderValue;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::config::Http2Settings;
use crate::drivers::ConnPeer;
use crate::serve::Shard;

use io::H2Io;
use stream::{H2Conn, H2StreamScope};

/// Per-shard HTTP `Date` header cache formatted at most once per second.
pub(crate) struct DateCache(RefCell<(u64, HeaderValue)>);

impl DateCache {
    pub(crate) fn new() -> Self {
        let now = SystemTime::now();
        let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let value = HeaderValue::from_str(&httpdate::fmt_http_date(now))
            .expect("httpdate produces a valid HTTP header value");
        Self(RefCell::new((secs, value)))
    }

    pub(crate) fn now(&self) -> HeaderValue {
        let now = SystemTime::now();
        let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let mut cached = self.0.borrow_mut();
        if cached.0 != secs {
            cached.0 = secs;
            cached.1 = HeaderValue::from_str(&httpdate::fmt_http_date(now))
                .expect("httpdate produces a valid HTTP header value");
        }
        cached.1.clone()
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

async fn wait_idle_timeout(
    active_streams: &Cell<usize>,
    last_idle: &Cell<Instant>,
    idle_notify: &Notify,
    idle_timeout: Duration,
) {
    loop {
        if active_streams.get() > 0 {
            idle_notify.notified().await;
            continue;
        }
        let deadline = last_idle.get() + idle_timeout;
        tokio::select! {
            biased;
            () = idle_notify.notified() => {}
            () = tokio::time::sleep_until(deadline) => {
                if active_streams.get() == 0 && Instant::now() >= last_idle.get() + idle_timeout {
                    return;
                }
            }
        }
    }
}

/// Drives one HTTP/2 connection until close, idle timeout, keepalive timeout, or graceful drain.
pub(crate) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    shard: Rc<Shard>,
    peer: ConnPeer,
    stream: S,
    _open: watch::Receiver<()>,
    settings: Http2Settings,
) {
    let last_rx = Rc::new(Cell::new(Instant::now()));
    let io = H2Io::new(stream, Rc::clone(&last_rx), shard.shared.cfg.write_timeout);

    let mut builder = Builder::new();
    builder
        .max_concurrent_streams(settings.concurrent_streams_limit)
        .max_header_list_size(settings.header_list_limit_bytes);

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

    let active_streams = Rc::new(Cell::new(0usize));
    let last_idle = Rc::new(Cell::new(Instant::now()));
    let idle_notify = Rc::new(Notify::new());
    let conn = Rc::new(H2Conn {
        shard: Rc::clone(&shard),
        otel: crate::otel::ConnCache::default(),
        peer,
        active_streams: Rc::clone(&active_streams),
        last_idle: Rc::clone(&last_idle),
        idle_notify: Rc::clone(&idle_notify),
    });

    let idle_timeout = shard.shared.cfg.keepalive_timeout;
    let mut idle_fut = std::pin::pin!(wait_idle_timeout(
        &active_streams,
        &last_idle,
        &idle_notify,
        idle_timeout,
    ));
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
        Accepted(Option<Result<AcceptedStream, h2::Error>>),
        Closed(Result<(), h2::Error>),
    }

    loop {
        let step = tokio::select! {
            biased;
            () = shard.drain.wait(), if !draining => LoopStep::Drain,
            timed_out = &mut keepalive_fut, if keepalive_active => LoopStep::KeepaliveDone(timed_out),
            () = &mut idle_fut, if !draining => LoopStep::Idle,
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
                    h2_conn.abrupt_shutdown(Reason::NO_ERROR);
                }
            }
            LoopStep::Idle => {
                draining = true;
                h2_conn.graceful_shutdown();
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
            }
            LoopStep::Closed(res) => {
                if let Err(err) = res {
                    tracing::debug!(target: "http", "HTTP/2 connection closed with error: {err}");
                }
                break;
            }
        }
    }
}
