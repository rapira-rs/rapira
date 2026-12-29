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
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use http::HeaderValue;
use quinn::crypto::rustls::{HandshakeData, QuicServerConfig};
use quinn::{
    Connecting, Endpoint, EndpointConfig, IdleTimeout, ServerConfig, TransportConfig, VarInt,
};
use tokio::sync::{Notify, watch};

use crate::config::Http3Settings;
use crate::drivers::ConnPeer;
use crate::middleware::PeerAddr;
use crate::serve::Shard;

use quic::{QuicConnection, StoppedMap};
use stream::{H3Conn, H3StreamScope};

/// Limits peer-opened unidirectional streams (HTTP/3 requires control, QPACK encoder/decoder, and grease).
const H3_MAX_UNI_STREAMS: u32 = 16;
/// Limits buffered HTTP/3 extension streams waiting to be claimed.
const H3_MAX_BUFFERED_EXTENSION_STREAMS: usize = 16;
/// Connection-level QUIC flow-control receive window.
const H3_CONN_RECEIVE_WINDOW: u32 = 16 << 20;
/// Per-stream QUIC flow-control receive window.
const H3_STREAM_RECEIVE_WINDOW: u32 = 1 << 20;
/// Upper cap for unread inbound request body bytes buffered across streams on one HTTP/3 connection.
const H3_CONN_BODY_BUDGET_CAP: usize = 16 << 20;
/// Brief delay after sending `GOAWAY` on an idle draining connection so the frame flushes before `CONNECTION_CLOSE`.
const H3_IDLE_GOAWAY_FLUSH_WAIT: Duration = Duration::from_millis(50);

/// Eagerly bound UDP socket and validated QUIC configuration prepared before the IO runtime starts.
pub(crate) struct PreparedH3 {
    socket: UdpSocket,
    addr: SocketAddr,
    server_config: ServerConfig,
    handshake_timeout: Duration,
    header_list_limit_bytes: u32,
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
    pub(crate) handshake_timeout: Duration,
    pub(crate) header_list_limit_bytes: u32,
}

fn build_quic_config(tls: &rapira_net::tls::Settings, h3: &Http3Settings) -> Result<ServerConfig> {
    let rustls_cfg = rapira_net::tls::build_quic_server_config(tls, &[b"h3"])?;
    let crypto = QuicServerConfig::try_from(rustls_cfg)
        .context("building QUIC TLS 1.3 server configuration")?;
    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(VarInt::from_u32(h3.concurrent_streams_limit))
        .max_concurrent_uni_streams(VarInt::from_u32(H3_MAX_UNI_STREAMS))
        .max_idle_timeout(Some(
            IdleTimeout::try_from(h3.idle_timeout).context("configuring QUIC idle timeout")?,
        ))
        .receive_window(VarInt::from_u32(H3_CONN_RECEIVE_WINDOW))
        .stream_receive_window(VarInt::from_u32(H3_STREAM_RECEIVE_WINDOW))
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
) -> Result<(PreparedH3, Option<HeaderValue>)> {
    let server_config = build_quic_config(tls, h3)?;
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
            handshake_timeout: tls.handshake_timeout,
            header_list_limit_bytes: h3.header_list_limit_bytes,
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
        handshake_timeout: prepared.handshake_timeout,
        header_list_limit_bytes: prepared.header_list_limit_bytes,
    })
}

/// Accepts incoming QUIC handshakes on the control runtime and dispatches them to IO shards.
pub(crate) async fn run_accept(
    endpoint: &Endpoint,
    mut stop: watch::Receiver<bool>,
    local_addr: SocketAddr,
    handshake_timeout: Duration,
    header_list_limit_bytes: u32,
    dispatch: impl Fn(Connecting, SocketAddr, SocketAddr, Duration, u32),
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
        let connecting = match incoming.accept() {
            Ok(connecting) => connecting,
            Err(err) => {
                tracing::debug!(
                    target: "http",
                    "HTTP/3 incoming handshake from {remote} rejected: {err}"
                );
                continue;
            }
        };
        dispatch(
            connecting,
            remote,
            local,
            handshake_timeout,
            header_list_limit_bytes,
        );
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

/// Drives one QUIC/HTTP/3 connection on an IO shard `LocalSet` until close or graceful drain.
pub(crate) async fn serve(
    shard: Rc<Shard>,
    connecting: Connecting,
    remote: PeerAddr,
    server: PeerAddr,
    handshake_timeout: Duration,
    header_list_limit_bytes: u32,
    open: watch::Receiver<()>,
) {
    let handshake = tokio::select! {
        biased;
        () = shard.drain.wait() => return,
        res = tokio::time::timeout(handshake_timeout, connecting) => res,
    };
    let quic_conn = match handshake {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 handshake from {remote:?} failed: {err}"
            );
            return;
        }
        Err(_) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 handshake from {remote:?} timed out"
            );
            return;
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

    let mut h3_conn = match tokio::select! {
        biased;
        () = shard.drain.wait() => {
            quic_conn.close(VarInt::from_u64(h3::error::Code::H3_NO_ERROR.value()).expect("VarInt"), b"");
            return;
        }
        res = tokio::time::timeout(handshake_timeout, builder.build(quic_adapter)) => res,
    } {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 connection setup from {remote:?} failed: {err}"
            );
            return;
        }
        Err(_) => {
            tracing::debug!(
                target: "http",
                "HTTP/3 connection setup from {remote:?} timed out"
            );
            return;
        }
    };

    let max_body = shard.shared.cfg.max_body_size;
    let body_budget_limit = max_body
        .saturating_mul(2)
        .min(H3_CONN_BODY_BUDGET_CAP)
        .max(max_body);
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
        buffered_rx_bytes: Cell::new(0),
        body_budget_limit,
        spare_slots: RefCell::new(Vec::new()),
        stopped_map,
        _open: open,
    });

    let mut drain_fut = std::pin::pin!(shard.drain.wait());
    let mut draining = false;
    let mut had_active_at_drain = false;

    enum LoopStep<T> {
        Drain,
        DrainIdle,
        Accepted(T),
    }

    loop {
        if draining && conn.active_streams.get() == 0 {
            if !had_active_at_drain {
                tokio::select! {
                    _ = quic_conn.closed() => {}
                    _ = tokio::time::sleep(H3_IDLE_GOAWAY_FLUSH_WAIT) => {}
                }
            }
            break;
        }

        let step = tokio::select! {
            biased;
            () = &mut drain_fut, if !draining => LoopStep::Drain,
            () = conn.wait_no_active_streams(), if draining => LoopStep::DrainIdle,
            accepted = h3_conn.accept() => LoopStep::Accepted(accepted),
        };
        match step {
            LoopStep::Drain => {
                draining = true;
                conn.draining.set(true);
                had_active_at_drain = conn.active_streams.get() > 0;
                let _ = h3_conn.shutdown(0).await;
            }
            LoopStep::DrainIdle => break,
            LoopStep::Accepted(Ok(Some(resolver))) => {
                if draining {
                    drop(resolver);
                    continue;
                }
                let scope = H3StreamScope::new(Rc::clone(&conn));
                tokio::task::spawn_local(stream::handle_stream(scope, resolver));
            }
            LoopStep::Accepted(Ok(None)) => break,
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
    drop(h3_conn);
}
