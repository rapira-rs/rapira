//! HTTP/3 connection driver built on `quinn` and `h3` (`0.0.x`, experimental).

mod quic;
mod stream;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::num::NonZero;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use http::HeaderValue;
use quinn::crypto::rustls::{HandshakeData, QuicServerConfig};
use quinn::{
    Endpoint, EndpointConfig, IdleTimeout, Incoming, ServerConfig, TransportConfig, VarInt,
};
use tokio::sync::{Notify, watch};

use crate::config::Http3Settings;
use crate::drivers::{ConnBodyBudget, ConnPeer, conn_body_budget_limit};
use crate::middleware::PeerAddr;
use crate::serve::Shard;

use quic::{QuicConnection, StoppedMap};
use stream::{H3Conn, H3StreamScope};

/// Limits peer-opened unidirectional streams (HTTP/3 requires control, QPACK encoder/decoder, and grease).
const H3_MAX_UNI_STREAMS: u32 = 16;
/// Limits buffered HTTP/3 extension streams waiting to be claimed.
const H3_MAX_BUFFERED_EXTENSION_STREAMS: usize = 16;
/// Upper cap for the QUIC connection-level flow-control receive window.
const H3_CONN_RECEIVE_WINDOW_CAP: usize = 1 << 20;
/// Upper cap for the QUIC per-stream flow-control receive window.
const H3_STREAM_RECEIVE_WINDOW_CAP: usize = 256 << 10;
/// Brief delay after sending `GOAWAY` or `RESET_STREAM` during drain so frames flush before `CONNECTION_CLOSE`.
const H3_DRAIN_FLUSH_WAIT: Duration = Duration::from_millis(50);

/// Eagerly bound UDP socket and validated QUIC configuration prepared before the IO runtime starts.
pub(crate) struct PreparedH3 {
    socket: UdpSocket,
    addr: SocketAddr,
    server_config: ServerConfig,
}

impl PreparedH3 {
    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

/// Active `quinn::Endpoint` owned by the control runtime.
pub(crate) struct StartedH3 {
    pub(crate) endpoint: Endpoint,
    pub(crate) addr: SocketAddr,
}

fn build_quic_config(
    tls: &rapira_net::tls::Settings,
    h3: &Http3Settings,
    max_body_size: usize,
) -> Result<ServerConfig> {
    let rustls_cfg = rapira_net::tls::build_quic_server_config(tls, &[b"h3"])?;
    let crypto = QuicServerConfig::try_from(rustls_cfg)
        .context("building QUIC TLS 1.3 server configuration")?;
    let stream_rwnd = max_body_size.clamp(64 << 10, H3_STREAM_RECEIVE_WINDOW_CAP) as u32;
    let conn_rwnd = max_body_size.clamp(stream_rwnd as usize, H3_CONN_RECEIVE_WINDOW_CAP) as u32;
    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(VarInt::from_u32(h3.concurrent_streams_limit))
        .max_concurrent_uni_streams(VarInt::from_u32(H3_MAX_UNI_STREAMS))
        .max_idle_timeout(Some(
            IdleTimeout::try_from(h3.idle_timeout).context("configuring QUIC idle timeout")?,
        ))
        .receive_window(VarInt::from_u32(conn_rwnd))
        .stream_receive_window(VarInt::from_u32(stream_rwnd))
        .datagram_receive_buffer_size(None)
        .keep_alive_interval(None);
    let mut server_config = ServerConfig::with_crypto(Arc::new(crypto));
    server_config.transport_config(Arc::new(transport));
    Ok(server_config)
}

/// Eagerly builds QUIC TLS config, binds the UDP socket without `SO_REUSEPORT`, and computes `Alt-Svc`.
pub(crate) fn prepare(
    tls: &rapira_net::tls::Settings,
    h3: &Http3Settings,
    udp_target: SocketAddr,
    max_body_size: usize,
) -> Result<(PreparedH3, Option<HeaderValue>)> {
    let server_config = build_quic_config(tls, h3, max_body_size)?;
    let socket =
        UdpSocket::bind(udp_target).with_context(|| format!("binding HTTP/3 UDP {udp_target}"))?;
    let addr = socket
        .local_addr()
        .context("reading bound HTTP/3 UDP address")?;
    let alt_svc = (h3.alt_svc_max_age_secs > 0).then(|| {
        let port = h3.alt_svc_port.map_or(addr.port(), NonZero::get);
        HeaderValue::from_str(&format!("h3=\":{port}\"; ma={}", h3.alt_svc_max_age_secs))
            .expect("ASCII Alt-Svc value is valid HeaderValue")
    });
    Ok((
        PreparedH3 {
            socket,
            addr,
            server_config,
        },
        alt_svc,
    ))
}

/// Attaches the bound UDP socket to a `quinn::Endpoint` running on the active control Tokio runtime.
pub(crate) fn start_endpoint(prepared: PreparedH3) -> Result<StartedH3> {
    let runtime = quinn::default_runtime().expect("control Tokio runtime must be active");
    let endpoint = Endpoint::new(
        EndpointConfig::default(),
        Some(prepared.server_config),
        prepared.socket,
        runtime,
    )
    .with_context(|| format!("starting HTTP/3 endpoint on {}", prepared.addr))?;
    Ok(StartedH3 {
        endpoint,
        addr: prepared.addr,
    })
}

/// Accepts incoming QUIC packets on the control runtime and dispatches handshakes to IO shards.
pub(crate) async fn run_accept(
    endpoint: &Endpoint,
    mut stop: watch::Receiver<bool>,
    local_addr: SocketAddr,
    dispatch: impl Fn(Incoming, SocketAddr, SocketAddr),
) -> Result<()> {
    loop {
        let incoming = tokio::select! {
            biased;
            _ = stop.wait_for(|&s| s) => return Ok(()),
            incoming = endpoint.accept() => incoming,
        };
        let Some(incoming) = incoming else {
            if *stop.borrow() {
                return Ok(());
            }
            return Err(anyhow!("HTTP/3 endpoint closed unexpectedly"));
        };
        let remote = incoming.remote_address();
        let local = if local_addr.ip().is_unspecified() {
            incoming
                .local_ip()
                .map_or(local_addr, |ip| SocketAddr::new(ip, local_addr.port()))
        } else {
            local_addr
        };
        dispatch(incoming, remote, local);
    }
}

fn extract_quic_tls(conn: &quinn::Connection) -> Arc<rapira_net::TlsInfo> {
    let (negotiated_protocol, requested_server_name) = match conn
        .handshake_data()
        .and_then(|data| data.downcast::<HandshakeData>().ok())
    {
        Some(data) => (data.protocol, data.server_name),
        None => (None, None),
    };
    let leaf_der = conn
        .peer_identity()
        .and_then(rapira_net::tls::quic_peer_leaf_der);
    Arc::new(rapira_net::tls::quic_tls_info(
        negotiated_protocol.as_deref(),
        requested_server_name,
        leaf_der.as_deref(),
    ))
}

/// Closes an active QUIC connection with `H3_INTERNAL_ERROR` if dropped while streams remain active.
struct ForcedDropGuard<'a> {
    conn: &'a H3Conn,
    quic_conn: &'a quinn::Connection,
    armed: bool,
}

impl Drop for ForcedDropGuard<'_> {
    fn drop(&mut self) {
        if self.armed && self.conn.active_streams.get() > 0 {
            self.quic_conn.close(
                VarInt::from_u64(h3::error::Code::H3_INTERNAL_ERROR.value())
                    .expect("H3 error code fits in QUIC VarInt"),
                b"drain timed out",
            );
        }
    }
}

struct AcceptedH3 {
    quic_conn: quinn::Connection,
    h3_conn: h3::server::Connection<QuicConnection, Bytes>,
    tls: Arc<rapira_net::TlsInfo>,
    stopped_map: StoppedMap,
    draining_flag: Rc<Cell<bool>>,
}

async fn accept_h3_connection(
    shard: &Shard,
    incoming: Incoming,
    remote: PeerAddr,
    header_list_limit_bytes: u32,
) -> Option<AcceptedH3> {
    // Accept on the shard runtime so TLS 1.3 handshake crypto and ConnectionDriver run on `rapira-io-{i}`.
    let connecting = match incoming.accept() {
        Ok(connecting) => connecting,
        Err(err) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 incoming handshake from {remote:?} rejected: {err}"
            );
            return None;
        }
    };
    let handshake_timeout = shard
        .shared
        .cfg
        .tls
        .as_ref()
        .expect("HTTP/3 requires [http.tls]")
        .handshake_timeout();
    let handshake = tokio::select! {
        biased;
        () = shard.drain.wait() => return None,
        res = tokio::time::timeout(handshake_timeout, connecting) => res,
    };
    let quic_conn = match handshake {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 handshake from {remote:?} failed: {err}"
            );
            return None;
        }
        Err(_) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 handshake from {remote:?} timed out"
            );
            return None;
        }
    };

    let tls = extract_quic_tls(&quic_conn);
    let stopped_map: StoppedMap = Rc::new(RefCell::new(HashMap::new()));
    let draining_flag = Rc::new(Cell::new(false));
    let quic_adapter = QuicConnection::new(
        quic_conn.clone(),
        Rc::clone(&stopped_map),
        Rc::clone(&draining_flag),
    );

    let mut builder = h3::server::builder();
    builder
        .max_field_section_size(u64::from(header_list_limit_bytes))
        .max_buffered_extension_streams(H3_MAX_BUFFERED_EXTENSION_STREAMS)
        .enable_webtransport(false)
        .enable_extended_connect(false)
        .enable_datagram(false)
        .max_webtransport_sessions(0);

    let h3_conn = match tokio::select! {
        biased;
        () = shard.drain.wait() => {
            quic_conn.close(VarInt::from_u64(h3::error::Code::H3_NO_ERROR.value()).expect("VarInt"), b"");
            return None;
        }
        res = tokio::time::timeout(handshake_timeout, builder.build(quic_adapter)) => res,
    } {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 connection setup from {remote:?} failed: {err}"
            );
            return None;
        }
        Err(_) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 connection setup from {remote:?} timed out"
            );
            return None;
        }
    };

    Some(AcceptedH3 {
        quic_conn,
        h3_conn,
        tls,
        stopped_map,
        draining_flag,
    })
}

/// Drives one QUIC/HTTP/3 connection on an IO shard `LocalSet` until close or graceful drain.
pub(crate) async fn serve(
    shard: Rc<Shard>,
    incoming: Incoming,
    remote: PeerAddr,
    server: PeerAddr,
    open: watch::Receiver<()>,
) {
    if shard.shared.closing.load(Ordering::Acquire) {
        return;
    }
    let h3_cfg = shard
        .shared
        .cfg
        .http3
        .as_ref()
        .expect("HTTP/3 requires [http.http3]");
    let header_list_limit_bytes = h3_cfg.header_list_limit_bytes;
    let idle_timeout = h3_cfg.idle_timeout;
    let Some(AcceptedH3 {
        quic_conn,
        mut h3_conn,
        tls,
        stopped_map,
        draining_flag,
    }) = accept_h3_connection(&shard, incoming, remote.clone(), header_list_limit_bytes).await
    else {
        return;
    };

    let body_budget_limit = conn_body_budget_limit(shard.shared.cfg.max_body_size);
    let conn = Rc::new(H3Conn {
        shard: Rc::clone(&shard),
        otel: crate::otel::ConnCache::default(),
        peer: ConnPeer {
            remote,
            server,
            tls: Some(tls),
        },
        active_streams: Cell::new(0),
        draining: draining_flag,
        waiting_drain: Cell::new(false),
        drain_notify: Notify::new(),
        budget: ConnBodyBudget::new(body_budget_limit),
        spare_slots: RefCell::new(Vec::new()),
        stopped_map,
        _open: open,
    });

    // Declared after h3_conn and conn so LocalSet drop closes with H3_INTERNAL_ERROR before h3_conn sends H3_NO_ERROR.
    let mut forced_drop = ForcedDropGuard {
        conn: &conn,
        quic_conn: &quic_conn,
        armed: true,
    };

    let mut drain_fut = std::pin::pin!(shard.drain.wait());
    let mut draining = false;
    let mut accept_done = false;

    enum LoopStep<T> {
        Drain,
        DrainIdle,
        ConnClosed,
        Accepted(T),
    }

    loop {
        if draining && conn.active_streams.get() == 0 {
            tokio::select! {
                _ = quic_conn.closed() => {}
                _ = tokio::time::sleep(H3_DRAIN_FLUSH_WAIT) => {}
            }
            break;
        }
        if accept_done && !draining && conn.active_streams.get() == 0 {
            // Keep the control stream and QUIC connection alive so queued or in-flight responses deliver and retransmit.
            tokio::select! {
                biased;
                () = &mut drain_fut => {
                    draining = true;
                    conn.draining.set(true);
                    continue;
                }
                _ = quic_conn.closed() => break,
                () = tokio::time::sleep(idle_timeout) => break,
            }
        }

        let step = tokio::select! {
            biased;
            () = &mut drain_fut, if !draining => LoopStep::Drain,
            () = conn.wait_no_active_streams(), if draining || accept_done => LoopStep::DrainIdle,
            _ = quic_conn.closed(), if accept_done => LoopStep::ConnClosed,
            accepted = h3_conn.accept(), if !accept_done => LoopStep::Accepted(accepted),
        };
        match step {
            LoopStep::Drain => {
                draining = true;
                conn.draining.set(true);
                if !accept_done
                    && tokio::time::timeout(H3_DRAIN_FLUSH_WAIT, h3_conn.shutdown(0))
                        .await
                        .is_err()
                    && conn.active_streams.get() == 0
                {
                    break;
                }
            }
            LoopStep::DrainIdle => continue,
            LoopStep::ConnClosed => break,
            LoopStep::Accepted(Ok(Some(resolver))) => {
                if draining {
                    drop(resolver);
                    continue;
                }
                let scope = H3StreamScope::new(Rc::clone(&conn));
                tokio::task::spawn_local(stream::handle_stream(scope, resolver));
            }
            LoopStep::Accepted(Ok(None)) => {
                accept_done = true;
            }
            LoopStep::Accepted(Err(err)) => {
                if !err.is_h3_no_error() {
                    tracing::debug!(
                        target: "http",
                        "HTTP/3 connection closed with error: {err}"
                    );
                }
                break;
            }
        }
    }
    forced_drop.armed = false;
    drop(h3_conn);
}
