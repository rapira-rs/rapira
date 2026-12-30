//! Unit tests for HTTP/3 request body budgeting, response pumping, trailers, timeouts, and `Alt-Svc`.

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, Bytes};
use h3::error::Code;
use h3::quic::{self as h3_quic, ConnectionErrorIncoming, StreamErrorIncoming, StreamId, WriteBuf};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header::ALT_SVC};
use http_body_util::BodyExt as _;
use rapira_net::{ListenAddr, PeerAddr};
use rapira_otel::SamplerHint;
use rapira_sapi::queue::PoolQueue;
use rapira_sapi::work::{BudgetLease, Held, Unit};
use tokio::sync::{mpsc, watch};

use super::quic::StoppedFut;
use super::stream::{H3Conn, H3RecvBody, pump_response_body};
use crate::Config;
use crate::drivers::{ConnBodyBudget, ConnPeer, DateCache, StreamEnd, apply_alt_svc};
use crate::intake::BodyBudget;
use crate::middleware::{MiddlewareChain, ResponseHead};
use crate::responder::{Chunk, Start, WireProtocol, build_php_response};
use crate::serve::{Shard, ShardDrain};

struct DummyHeld(Option<BudgetLease>);

impl Held for DummyHeld {
    fn settled(&self) -> bool {
        false
    }
    fn cancelled(&self) -> bool {
        false
    }
    fn discard(&mut self) {}
    fn lost(&mut self) {}
    fn shed(self: Box<Self>) {}
    fn class(&self) -> *mut rapira_sapi::zend_class_entry {
        std::ptr::null_mut()
    }
    fn attach_budget(&mut self, lease: BudgetLease) {
        self.0 = Some(lease);
    }
}

fn dummy_unit() -> Unit {
    Unit::Dispatcher(Box::new(DummyHeld(None)))
}

fn test_conn(body_budget_limit: usize) -> (Rc<H3Conn>, Arc<PoolQueue>, watch::Sender<()>) {
    let (queue, intake) = PoolQueue::new();
    let cfg = Config {
        listen: ListenAddr::Tcp(([127, 0, 0, 1], 8443).into()),
        server_name: "localhost".to_owned(),
        server_port: 8443,
        max_body_size: 1024 * 1024,
        superglobals: false,
        write_timeout: Duration::from_secs(5),
        keepalive_timeout: Duration::from_secs(5),
        tls: None,
        http2: None,
        http3: None,
        alt_svc: None,
        middleware: MiddlewareChain::new(Vec::new()),
        uploads: None,
        sendfile_root: None,
    };
    let shared = crate::serve::tests::test_shared(cfg, intake);
    let shard = Rc::new(Shard {
        otel: crate::otel::ServerInfo::new("localhost", 8443, SamplerHint::NeverRecord),
        shared,
        inflight: Rc::default(),
        drain: Rc::new(ShardDrain::new()),
        date_cache: DateCache::new(),
    });
    let (open_tx, open_rx) = watch::channel(());
    let conn = Rc::new(H3Conn {
        shard,
        otel: crate::otel::ConnCache::default(),
        peer: ConnPeer {
            remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
            server: PeerAddr::Inet(([127, 0, 0, 1], 8443).into()),
            tls: None,
        },
        active_streams: std::cell::Cell::new(0),
        draining: Rc::new(std::cell::Cell::new(false)),
        waiting_drain: std::cell::Cell::new(false),
        drain_notify: tokio::sync::Notify::new(),
        budget: ConnBodyBudget::new(body_budget_limit),
        spare_slots: std::cell::RefCell::new(Vec::new()),
        stopped_map: Rc::new(std::cell::RefCell::new(std::collections::HashMap::new())),
        _open: open_rx,
    });
    (conn, queue, open_tx)
}

#[derive(Default)]
struct StreamState {
    reset: Option<u64>,
    stopped: Option<u64>,
    stall_send: bool,
}

struct MemSend {
    id: StreamId,
    tx: Option<mpsc::UnboundedSender<Bytes>>,
    state: Arc<Mutex<StreamState>>,
    pending_write: Option<WriteBuf<Bytes>>,
}

impl h3_quic::SendStream<Bytes> for MemSend {
    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        if self.state.lock().unwrap().stall_send {
            return Poll::Pending;
        }
        if let Some(ref mut wb) = self.pending_write {
            while wb.has_remaining() {
                let n = wb.chunk().len();
                let bytes = wb.copy_to_bytes(n);
                if let Some(tx) = &self.tx {
                    let _ = tx.send(bytes);
                }
            }
            self.pending_write = None;
        }
        Poll::Ready(Ok(()))
    }

    fn send_data<D: Into<WriteBuf<Bytes>>>(&mut self, data: D) -> Result<(), StreamErrorIncoming> {
        self.pending_write = Some(data.into());
        Ok(())
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        if self.poll_ready(cx).is_pending() {
            return Poll::Pending;
        }
        self.tx = None;
        Poll::Ready(Ok(()))
    }

    fn reset(&mut self, reset_code: u64) {
        self.tx = None;
        self.state.lock().unwrap().reset = Some(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.id
    }
}

struct MemRecv {
    id: StreamId,
    rx: mpsc::UnboundedReceiver<Bytes>,
    peer_state: Arc<Mutex<StreamState>>,
}

impl h3_quic::RecvStream for MemRecv {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Ok(Some(bytes))),
            Poll::Ready(None) => match self.peer_state.lock().unwrap().reset {
                Some(code) => Poll::Ready(Err(StreamErrorIncoming::StreamTerminated {
                    error_code: code,
                })),
                None => Poll::Ready(Ok(None)),
            },
            Poll::Pending => Poll::Pending,
        }
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.peer_state.lock().unwrap().stopped = Some(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.id
    }
}

struct MemBidi {
    send: MemSend,
    recv: MemRecv,
}

impl h3_quic::BidiStream<Bytes> for MemBidi {
    type SendStream = MemSend;
    type RecvStream = MemRecv;

    fn split(self) -> (Self::SendStream, Self::RecvStream) {
        (self.send, self.recv)
    }
}

impl h3_quic::RecvStream for MemBidi {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        self.recv.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.recv.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.recv.recv_id()
    }
}

impl h3_quic::SendStream<Bytes> for MemBidi {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_ready(cx)
    }

    fn send_data<D: Into<WriteBuf<Bytes>>>(&mut self, data: D) -> Result<(), StreamErrorIncoming> {
        self.send.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.send.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.send.send_id()
    }
}

#[derive(Clone)]
struct MemOpener {
    next_uni: Arc<Mutex<u64>>,
    next_bi: Arc<Mutex<u64>>,
    peer_uni_tx: mpsc::UnboundedSender<MemRecv>,
    peer_bi_tx: mpsc::UnboundedSender<MemBidi>,
    local_send_states: Arc<Mutex<Vec<Arc<Mutex<StreamState>>>>>,
    remote_send_states: Arc<Mutex<Vec<Arc<Mutex<StreamState>>>>>,
}

impl h3_quic::OpenStreams<Bytes> for MemOpener {
    type BidiStream = MemBidi;
    type SendStream = MemSend;

    fn poll_open_bidi(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        let mut n = self.next_bi.lock().unwrap();
        let id = StreamId::try_from(*n).unwrap();
        *n += 4;
        let (a_tx, a_rx) = mpsc::unbounded_channel();
        let (b_tx, b_rx) = mpsc::unbounded_channel();
        let a_state = Arc::new(Mutex::new(StreamState::default()));
        let b_state = Arc::new(Mutex::new(StreamState::default()));
        self.local_send_states
            .lock()
            .unwrap()
            .push(Arc::clone(&a_state));
        self.remote_send_states
            .lock()
            .unwrap()
            .push(Arc::clone(&b_state));
        let local = MemBidi {
            send: MemSend {
                id,
                tx: Some(a_tx),
                state: Arc::clone(&a_state),
                pending_write: None,
            },
            recv: MemRecv {
                id,
                rx: b_rx,
                peer_state: Arc::clone(&b_state),
            },
        };
        let remote = MemBidi {
            send: MemSend {
                id,
                tx: Some(b_tx),
                state: b_state,
                pending_write: None,
            },
            recv: MemRecv {
                id,
                rx: a_rx,
                peer_state: a_state,
            },
        };
        let _ = self.peer_bi_tx.send(remote);
        Poll::Ready(Ok(local))
    }

    fn poll_open_send(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        let mut n = self.next_uni.lock().unwrap();
        let id = StreamId::try_from(*n).unwrap();
        *n += 4;
        let (tx, rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(StreamState::default()));
        let local = MemSend {
            id,
            tx: Some(tx),
            state: Arc::clone(&state),
            pending_write: None,
        };
        let remote = MemRecv {
            id,
            rx,
            peer_state: state,
        };
        let _ = self.peer_uni_tx.send(remote);
        Poll::Ready(Ok(local))
    }

    fn close(&mut self, _code: Code, _reason: &[u8]) {}
}

struct MemConn {
    opener: MemOpener,
    accept_uni: mpsc::UnboundedReceiver<MemRecv>,
    accept_bi: mpsc::UnboundedReceiver<MemBidi>,
}

impl h3_quic::OpenStreams<Bytes> for MemConn {
    type BidiStream = MemBidi;
    type SendStream = MemSend;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        self.opener.poll_open_bidi(cx)
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        self.opener.poll_open_send(cx)
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        self.opener.close(code, reason);
    }
}

impl h3_quic::Connection<Bytes> for MemConn {
    type RecvStream = MemRecv;
    type OpenStreams = MemOpener;

    fn poll_accept_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
        self.accept_uni.poll_recv(cx).map(|opt| {
            opt.ok_or(ConnectionErrorIncoming::ApplicationClose {
                error_code: Code::H3_NO_ERROR.value(),
            })
        })
    }

    fn poll_accept_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
        self.accept_bi.poll_recv(cx).map(|opt| {
            opt.ok_or(ConnectionErrorIncoming::ApplicationClose {
                error_code: Code::H3_NO_ERROR.value(),
            })
        })
    }

    fn opener(&self) -> Self::OpenStreams {
        self.opener.clone()
    }
}

fn mem_pair() -> (MemConn, MemConn) {
    let (c_uni_tx, s_uni_rx) = mpsc::unbounded_channel();
    let (s_uni_tx, c_uni_rx) = mpsc::unbounded_channel();
    let (c_bi_tx, s_bi_rx) = mpsc::unbounded_channel();
    let (s_bi_tx, c_bi_rx) = mpsc::unbounded_channel();
    let client = MemConn {
        opener: MemOpener {
            next_uni: Arc::new(Mutex::new(2)),
            next_bi: Arc::new(Mutex::new(0)),
            peer_uni_tx: c_uni_tx,
            peer_bi_tx: c_bi_tx,
            local_send_states: Arc::new(Mutex::new(Vec::new())),
            remote_send_states: Arc::new(Mutex::new(Vec::new())),
        },
        accept_uni: c_uni_rx,
        accept_bi: c_bi_rx,
    };
    let server = MemConn {
        opener: MemOpener {
            next_uni: Arc::new(Mutex::new(3)),
            next_bi: Arc::new(Mutex::new(1)),
            peer_uni_tx: s_uni_tx,
            peer_bi_tx: s_bi_tx,
            local_send_states: Arc::new(Mutex::new(Vec::new())),
            remote_send_states: Arc::new(Mutex::new(Vec::new())),
        },
        accept_uni: s_uni_rx,
        accept_bi: s_bi_rx,
    };
    (client, server)
}

#[test]
fn apply_alt_svc_respects_tls_presence_and_existing_header() {
    let alt = HeaderValue::from_static("h3=\":8443\"; ma=86400");

    let mut tls_hdrs = HeaderMap::new();
    apply_alt_svc(&mut tls_hdrs, Some(&alt), true);
    assert_eq!(tls_hdrs.get(ALT_SVC), Some(&alt));

    let mut plain_hdrs = HeaderMap::new();
    apply_alt_svc(&mut plain_hdrs, Some(&alt), false);
    assert!(!plain_hdrs.contains_key(ALT_SVC));

    let custom = HeaderValue::from_static("h3=\":9443\"; ma=60");
    let mut custom_hdrs = HeaderMap::new();
    custom_hdrs.insert(ALT_SVC, custom.clone());
    apply_alt_svc(&mut custom_hdrs, Some(&alt), true);
    assert_eq!(custom_hdrs.get(ALT_SVC), Some(&custom));

    let mut none_hdrs = HeaderMap::new();
    apply_alt_svc(&mut none_hdrs, None, true);
    assert!(!none_hdrs.contains_key(ALT_SVC));
}

#[tokio::test(flavor = "current_thread")]
async fn h3_recv_body_enforces_caps_releases_spooled_and_stops_on_early_drop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            // Subcase 1: release_spooled frees connection cap and shrinks pool lease above 256 KiB quantum.
            let (conn, _queue, _open_tx) = test_conn(512 << 10);
            conn.shard
                .shared
                .intake
                .submit(dummy_unit(), (64 << 20) - (512 << 10))
                .await
                .unwrap();

            let (client_mem, server_mem) = mem_pair();
            let client_send_states = Arc::clone(&client_mem.opener.local_send_states);
            let (client_driver, mut send_req) = h3::client::new(client_mem).await.unwrap();
            let _driver = tokio::task::spawn_local(async move {
                let mut d = client_driver;
                let _ = std::future::poll_fn(|cx| d.poll_close(cx)).await;
            });
            let mut server = h3::server::builder().build(server_mem).await.unwrap();

            let req = Request::builder()
                .method(Method::POST)
                .uri("https://example.test/upload")
                .body(())
                .unwrap();
            let mut client_stream = send_req.send_request(req).await.unwrap();
            client_stream
                .send_data(Bytes::from(vec![b'a'; 320 << 10]))
                .await
                .unwrap();

            let resolver = server.accept().await.unwrap().unwrap();
            let (_req, stream) = resolver.resolve_request().await.unwrap();
            let (_send, recv) = stream.split();
            let mut body = H3RecvBody::new(recv, Rc::clone(&conn), None);

            let mut read = 0usize;
            while read < (320 << 10) {
                let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
                read += data.len();
            }
            assert_eq!(read, 320 << 10);
            assert_eq!(conn.budget.buffered_rx_bytes.get(), 320 << 10);
            assert_eq!(conn.budget.leased_pool_bytes.get(), 320 << 10);
            assert_eq!(
                conn.shard
                    .shared
                    .intake
                    .submit(dummy_unit(), (192 << 10) + 1)
                    .await,
                Err(rapira_sapi::work::Refused::OverBudget)
            );

            body.release_spooled(320 << 10);
            assert_eq!(conn.budget.buffered_rx_bytes.get(), 0);
            assert_eq!(conn.budget.leased_pool_bytes.get(), 256 << 10);
            assert!(
                conn.shard
                    .shared
                    .intake
                    .submit(dummy_unit(), 256 << 10)
                    .await
                    .is_ok()
            );
            assert_eq!(
                conn.shard.shared.intake.submit(dummy_unit(), 1).await,
                Err(rapira_sapi::work::Refused::OverBudget)
            );

            let lease = body.take_budget_lease().expect("expected held lease");
            assert_eq!(lease.len(), 256 << 10);
            assert_eq!(conn.budget.leased_pool_bytes.get(), 0);
            drop(body);
            assert_eq!(conn.budget.buffered_rx_bytes.get(), 0);
            assert_eq!(
                client_send_states.lock().unwrap()[0]
                    .lock()
                    .unwrap()
                    .stopped,
                Some(Code::H3_NO_ERROR.value())
            );

            // Subcase 2: connection body_budget_limit rejects oversized frame with OverBudget status 503.
            let (tight_conn, _queue2, _open_tx2) = test_conn(16);
            let req2 = Request::builder()
                .method(Method::POST)
                .uri("https://example.test/tight")
                .body(())
                .unwrap();
            let mut client_stream2 = send_req.send_request(req2).await.unwrap();
            client_stream2
                .send_data(Bytes::from_static(b"0123456789abcdefX"))
                .await
                .unwrap();
            client_stream2.finish().await.unwrap();

            let resolver2 = server.accept().await.unwrap().unwrap();
            let (_req2, stream2) = resolver2.resolve_request().await.unwrap();
            let (_send2, recv2) = stream2.split();
            let mut tight_body = H3RecvBody::new(recv2, Rc::clone(&tight_conn), None);
            let err = tight_body
                .frame()
                .await
                .unwrap()
                .expect_err("expected OverBudget");
            assert_eq!(
                crate::intake::BodyReadError::status(&err),
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(tight_conn.budget.buffered_rx_bytes.get(), 0);
            assert_eq!(tight_conn.budget.leased_pool_bytes.get(), 0);
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn h3_pump_response_body_finishes_after_trailers_resets_and_cancels() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client_mem, server_mem) = mem_pair();
            let server_send_states = Arc::clone(&client_mem.opener.remote_send_states);
            let (client_driver, mut send_req) = h3::client::new(client_mem).await.unwrap();
            let _driver = tokio::task::spawn_local(async move {
                let mut d = client_driver;
                let _ = std::future::poll_fn(|cx| d.poll_close(cx)).await;
            });
            let mut server = h3::server::builder().build(server_mem).await.unwrap();

            // 1. Trailers followed by finish() delivers both body and trailers cleanly.
            let req = Request::get("https://example.test/trailers")
                .body(())
                .unwrap();
            let mut cstream = send_req.send_request(req).await.unwrap();
            cstream.finish().await.unwrap();
            let resolver = server.accept().await.unwrap().unwrap();
            let (_r, stream) = resolver.resolve_request().await.unwrap();
            let (mut send, _recv) = stream.split();

            let mut trailers = HeaderMap::new();
            trailers.insert("x-digest", HeaderValue::from_static("ok"));
            let (tx, rx) = mpsc::channel(4);
            tx.try_send(Chunk::Data(Bytes::from_static(b"hello")))
                .unwrap();
            tx.try_send(Chunk::End(Some(trailers.clone()))).unwrap();
            let resp = build_php_response(
                &MiddlewareChain::new(Vec::new()),
                WireProtocol::Http3,
                false,
                false,
                &http::Extensions::new(),
                Start::Stream {
                    head: ResponseHead::new(200),
                    rx,
                    needs_hop_strip: false,
                },
            )
            .await
            .unwrap();
            let (parts, body) = resp.into_parts();
            send.send_response(Response::from_parts(parts, ()))
                .await
                .unwrap();
            let mut none_stopped: Option<StoppedFut> = None;
            let end =
                pump_response_body(&mut send, body, Duration::from_secs(2), &mut none_stopped)
                    .await;
            assert!(matches!(end, StreamEnd::Done));

            let got_resp = cstream.recv_response().await.unwrap();
            assert_eq!(got_resp.status(), StatusCode::OK);
            let mut got_body = Vec::new();
            while let Some(mut chunk) = cstream.recv_data().await.unwrap() {
                got_body.extend_from_slice(&chunk.copy_to_bytes(chunk.remaining()));
            }
            assert_eq!(got_body, b"hello");
            assert_eq!(cstream.recv_trailers().await.unwrap(), Some(trailers));

            // 2. Peer stop signal cancels pump_response_body immediately.
            let req2 = Request::get("https://example.test/cancel")
                .body(())
                .unwrap();
            let mut cstream2 = send_req.send_request(req2).await.unwrap();
            cstream2.finish().await.unwrap();
            let resolver2 = server.accept().await.unwrap().unwrap();
            let (_r2, stream2) = resolver2.resolve_request().await.unwrap();
            let (mut send2, _recv2) = stream2.split();
            send2
                .send_response(Response::builder().status(200).body(()).unwrap())
                .await
                .unwrap();
            let (_tx2, rx2) = mpsc::channel(4);
            let resp2 = build_php_response(
                &MiddlewareChain::new(Vec::new()),
                WireProtocol::Http3,
                false,
                false,
                &http::Extensions::new(),
                Start::Stream {
                    head: ResponseHead::new(200),
                    rx: rx2,
                    needs_hop_strip: false,
                },
            )
            .await
            .unwrap();
            let mut ready_stopped: Option<StoppedFut> =
                Some(Box::pin(async { Ok(Some(quinn::VarInt::from_u32(0))) }));
            let end2 = pump_response_body(
                &mut send2,
                resp2.into_body(),
                Duration::from_secs(2),
                &mut ready_stopped,
            )
            .await;
            assert!(matches!(end2, StreamEnd::ClientReset));

            // 3. Aborted response body sends H3_INTERNAL_ERROR reset.
            let req3 = Request::get("https://example.test/abort").body(()).unwrap();
            let mut cstream3 = send_req.send_request(req3).await.unwrap();
            cstream3.finish().await.unwrap();
            let resolver3 = server.accept().await.unwrap().unwrap();
            let (_r3, stream3) = resolver3.resolve_request().await.unwrap();
            let (mut send3, _recv3) = stream3.split();
            send3
                .send_response(Response::builder().status(200).body(()).unwrap())
                .await
                .unwrap();
            let resp3 = build_php_response(
                &MiddlewareChain::new(Vec::new()),
                WireProtocol::Http3,
                false,
                false,
                &http::Extensions::new(),
                Start::Complete {
                    head: ResponseHead::new(200),
                    body: Bytes::from_static(b"partial"),
                    truncated: true,
                    needs_hop_strip: false,
                    trailers: None,
                },
            )
            .await
            .unwrap();
            let mut none_stopped3: Option<StoppedFut> = None;
            let end3 = pump_response_body(
                &mut send3,
                resp3.into_body(),
                Duration::from_secs(2),
                &mut none_stopped3,
            )
            .await;
            assert!(matches!(end3, StreamEnd::Aborted));
            assert_eq!(
                server_send_states.lock().unwrap()[2].lock().unwrap().reset,
                Some(Code::H3_INTERNAL_ERROR.value())
            );

            // 4. Write timeout resets the stream with H3_REQUEST_CANCELLED.
            let req4 = Request::get("https://example.test/timeout")
                .body(())
                .unwrap();
            let mut cstream4 = send_req.send_request(req4).await.unwrap();
            cstream4.finish().await.unwrap();
            let resolver4 = server.accept().await.unwrap().unwrap();
            let (_r4, stream4) = resolver4.resolve_request().await.unwrap();
            let (mut send4, _recv4) = stream4.split();
            send4
                .send_response(Response::builder().status(200).body(()).unwrap())
                .await
                .unwrap();
            server_send_states.lock().unwrap()[3]
                .lock()
                .unwrap()
                .stall_send = true;
            let (tx4, rx4) = mpsc::channel(4);
            tx4.try_send(Chunk::Data(Bytes::from_static(b"stalled")))
                .unwrap();
            tx4.try_send(Chunk::End(None)).unwrap();
            let resp4 = build_php_response(
                &MiddlewareChain::new(Vec::new()),
                WireProtocol::Http3,
                false,
                false,
                &http::Extensions::new(),
                Start::Stream {
                    head: ResponseHead::new(200),
                    rx: rx4,
                    needs_hop_strip: false,
                },
            )
            .await
            .unwrap();
            let mut none_stopped4: Option<StoppedFut> = None;
            let end4 = pump_response_body(
                &mut send4,
                resp4.into_body(),
                Duration::from_secs(2),
                &mut none_stopped4,
            )
            .await;
            assert!(matches!(end4, StreamEnd::WriteTimeout));
            assert_eq!(
                server_send_states.lock().unwrap()[3].lock().unwrap().reset,
                Some(Code::H3_REQUEST_CANCELLED.value())
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn stream_body_budget_prevents_tiny_streams_exhausting_global_budget_and_caps_cl() {
    use crate::drivers::StreamBodyBudget;

    // 1. 256 concurrent streams sending 1 byte each lease 256 bytes total, not 64 MiB.
    let (conn, _queue, _open_tx) = test_conn(16 << 20);
    conn.shard
        .shared
        .intake
        .submit(dummy_unit(), (64 << 20) - 256)
        .await
        .unwrap();
    let mut budgets: Vec<StreamBodyBudget> =
        (0..256).map(|_| StreamBodyBudget::new(None)).collect();
    for b in &mut budgets {
        assert!(b.charge(&conn.budget, &conn.shard.shared.intake, 1, false));
    }
    assert_eq!(conn.budget.buffered_rx_bytes.get(), 256);
    assert_eq!(conn.budget.leased_pool_bytes.get(), 256);
    assert_eq!(
        conn.shard.shared.intake.submit(dummy_unit(), 1).await,
        Err(rapira_sapi::work::Refused::OverBudget)
    );
    for b in &mut budgets {
        b.release_on_drop(&conn.budget);
    }
    assert_eq!(conn.budget.buffered_rx_bytes.get(), 0);
    assert_eq!(conn.budget.leased_pool_bytes.get(), 0);
    assert!(
        conn.shard
            .shared
            .intake
            .submit(dummy_unit(), 256)
            .await
            .is_ok()
    );

    // 2. Content-Length caps speculative reservation in charge (when ramp > remaining) and release_spooled.
    let (conn_cl, _queue_cl, _open_tx_cl) = test_conn(16 << 20);
    let cl = (100 << 10) + 10;
    conn_cl
        .shard
        .shared
        .intake
        .submit(dummy_unit(), (64 << 20) - (200 << 10))
        .await
        .unwrap();
    let mut cl_budget = StreamBodyBudget::new(Some(cl));
    assert!(cl_budget.charge(
        &conn_cl.budget,
        &conn_cl.shard.shared.intake,
        64 << 10,
        false
    ));
    assert_eq!(conn_cl.budget.leased_pool_bytes.get(), 64 << 10);
    // ramp (64 KiB) exceeds remaining (10 bytes), so charge must cap leased pool budget at Content-Length.
    assert!(cl_budget.charge(
        &conn_cl.budget,
        &conn_cl.shard.shared.intake,
        36 << 10,
        false
    ));
    assert_eq!(conn_cl.budget.leased_pool_bytes.get(), cl);
    assert_eq!(
        conn_cl
            .shard
            .shared
            .intake
            .submit(dummy_unit(), (200 << 10) - cl + 1)
            .await,
        Err(rapira_sapi::work::Refused::OverBudget)
    );
    cl_budget.release_spooled(&conn_cl.budget, 100 << 10);
    assert_eq!(conn_cl.budget.leased_pool_bytes.get(), 10);
    assert!(
        conn_cl
            .shard
            .shared
            .intake
            .submit(dummy_unit(), (200 << 10) - 10)
            .await
            .is_ok()
    );
    assert_eq!(
        conn_cl.shard.shared.intake.submit(dummy_unit(), 1).await,
        Err(rapira_sapi::work::Refused::OverBudget)
    );
    assert!(cl_budget.charge(&conn_cl.budget, &conn_cl.shard.shared.intake, 1, false));
    assert_eq!(conn_cl.budget.leased_pool_bytes.get(), 10);
    cl_budget.release_on_drop(&conn_cl.budget);
    assert_eq!(conn_cl.budget.leased_pool_bytes.get(), 0);
    assert!(
        conn_cl
            .shard
            .shared
            .intake
            .submit(dummy_unit(), 10)
            .await
            .is_ok()
    );

    // 3. Connection leased_pool_bytes caps speculative slack at conn.limit across spooled streams.
    let (conn_cap, _queue_cap, _open_tx_cap) = test_conn(128 << 10);
    conn_cap
        .shard
        .shared
        .intake
        .submit(dummy_unit(), (64 << 20) - (256 << 10))
        .await
        .unwrap();
    let mut s1 = StreamBodyBudget::new(None);
    let mut s2 = StreamBodyBudget::new(None);
    let mut s3 = StreamBodyBudget::new(None);
    assert!(s1.charge(
        &conn_cap.budget,
        &conn_cap.shard.shared.intake,
        48 << 10,
        false
    ));
    assert!(s1.charge(
        &conn_cap.budget,
        &conn_cap.shard.shared.intake,
        48 << 10,
        false
    ));
    s1.release_spooled(&conn_cap.budget, 96 << 10);
    assert!(s2.charge(
        &conn_cap.budget,
        &conn_cap.shard.shared.intake,
        48 << 10,
        false
    ));
    assert!(s2.charge(
        &conn_cap.budget,
        &conn_cap.shard.shared.intake,
        48 << 10,
        false
    ));
    s2.release_spooled(&conn_cap.budget, 96 << 10);
    assert!(s3.charge(
        &conn_cap.budget,
        &conn_cap.shard.shared.intake,
        48 << 10,
        false
    ));
    assert!(s3.charge(
        &conn_cap.budget,
        &conn_cap.shard.shared.intake,
        48 << 10,
        false
    ));
    s3.release_spooled(&conn_cap.budget, 96 << 10);
    assert_eq!(conn_cap.budget.buffered_rx_bytes.get(), 0);
    let leased = conn_cap.budget.leased_pool_bytes.get();
    assert!(
        leased <= conn_cap.budget.limit,
        "leased={leased} > limit={}",
        conn_cap.budget.limit
    );
    assert_eq!(
        conn_cap
            .shard
            .shared
            .intake
            .submit(dummy_unit(), (256 << 10) - leased + 1)
            .await,
        Err(rapira_sapi::work::Refused::OverBudget)
    );
    s1.release_on_drop(&conn_cap.budget);
    s2.release_on_drop(&conn_cap.budget);
    s3.release_on_drop(&conn_cap.budget);
    assert_eq!(conn_cap.budget.leased_pool_bytes.get(), 0);
    assert!(
        conn_cap
            .shard
            .shared
            .intake
            .submit(dummy_unit(), 256 << 10)
            .await
            .is_ok()
    );
}
