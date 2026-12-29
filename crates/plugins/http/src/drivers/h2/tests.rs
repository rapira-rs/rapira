use std::cell::Cell;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use bytes::Bytes;
use h2::Reason;
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use http_body_util::BodyExt as _;
use rapira_net::{ListenAddr, PeerAddr};
use rapira_otel::SamplerHint;
use rapira_sapi::queue::PoolQueue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::LocalSet;
use tokio::time::Instant;

use super::io::{Detected, H2_PREFACE, H2Io, detect_h2c};
use super::stream::{H2BodyError, H2RecvBody, pump_response_body};
use super::*;
use crate::Config;
use crate::drivers::ConnPeer;
use crate::intake::BodyBudget;
use crate::middleware::{
    Middleware, MiddlewareChain, Phases, RequestCtx, RequestStep, ResponseHead,
};
use crate::responder::{Chunk, Start, WireProtocol, build_php_response};
use crate::serve::{Shard, ShardDrain};
use rapira_sapi::work::{BudgetLease, Held, Unit};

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

fn test_shard_with_middleware(
    keepalive_timeout: Duration,
    write_timeout: Duration,
    middleware: MiddlewareChain,
) -> (Rc<Shard>, Arc<PoolQueue>) {
    let (queue, intake) = PoolQueue::new();
    let cfg = Config {
        listen: ListenAddr::Tcp(([127, 0, 0, 1], 8443).into()),
        server_name: "localhost".to_owned(),
        server_port: 8443,
        max_body_size: 1024 * 1024,
        superglobals: false,
        write_timeout,
        keepalive_timeout,
        tls: None,
        http2: Some(Http2Settings {
            h2c: true,
            concurrent_streams_limit: 16,
            header_list_limit_bytes: 65_536,
            keepalive_interval: Duration::from_secs(2),
            keepalive_timeout: Duration::from_secs(2),
        }),
        middleware,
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
    (shard, queue)
}

fn test_shard(keepalive_timeout: Duration, write_timeout: Duration) -> (Rc<Shard>, Arc<PoolQueue>) {
    test_shard_with_middleware(
        keepalive_timeout,
        write_timeout,
        MiddlewareChain::new(Vec::new()),
    )
}

fn test_peer() -> ConnPeer {
    ConnPeer {
        remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
        server: PeerAddr::Inet(([127, 0, 0, 1], 8443).into()),
        tls: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn detect_h2c_classifies_preface_mismatch_short_and_eof() {
    enum Kind {
        H2,
        H1,
        Closed,
    }
    struct Case {
        name: &'static str,
        chunks: &'static [&'static [u8]],
        trigger_drain: bool,
        want: Kind,
        want_replay: &'static [u8],
    }
    let cases = [
        Case {
            name: "full preface selects h2",
            chunks: &[H2_PREFACE],
            trigger_drain: false,
            want: Kind::H2,
            want_replay: H2_PREFACE,
        },
        Case {
            name: "split preface selects h2",
            chunks: &[b"PRI * HTTP/", b"2.0\r\n\r\nSM\r\n\r\n"],
            trigger_drain: false,
            want: Kind::H2,
            want_replay: H2_PREFACE,
        },
        Case {
            name: "short HTTP/1.0 request falls back immediately",
            chunks: &[b"GET / HTTP/1.0\r\n\r\n"],
            trigger_drain: false,
            want: Kind::H1,
            want_replay: b"GET / HTTP/1.0\r\n\r\n",
        },
        Case {
            name: "divergent prefix falls back to h1",
            chunks: &[b"PRI * HTTP/1.1\r\n\r\n"],
            trigger_drain: false,
            want: Kind::H1,
            want_replay: b"PRI * HTTP/1.1\r\n\r\n",
        },
        Case {
            name: "empty eof closes cleanly",
            chunks: &[],
            trigger_drain: false,
            want: Kind::Closed,
            want_replay: b"",
        },
        Case {
            name: "partial preface eof closes cleanly",
            chunks: &[b"PRI"],
            trigger_drain: false,
            want: Kind::Closed,
            want_replay: b"",
        },
        Case {
            name: "drain during peek closes cleanly",
            chunks: &[],
            trigger_drain: true,
            want: Kind::Closed,
            want_replay: b"",
        },
    ];

    for case in cases {
        let (server, mut client) = tokio::io::duplex(64);
        let drain = ShardDrain::new();
        if case.trigger_drain {
            drain.trigger();
        } else {
            let chunks = case.chunks;
            tokio::spawn(async move {
                for chunk in chunks {
                    client.write_all(chunk).await.unwrap();
                    tokio::task::yield_now().await;
                }
                let _ = client.shutdown().await;
            });
        }
        let got = detect_h2c(server, Duration::from_secs(5), &drain).await;
        match (case.want, got) {
            (Kind::H2, Detected::H2(mut io)) => {
                let mut out = Vec::new();
                io.read_to_end(&mut out).await.unwrap();
                assert_eq!(out, case.want_replay, "{}", case.name);
            }
            (Kind::H1, Detected::H1(mut io)) => {
                let mut out = Vec::new();
                io.read_to_end(&mut out).await.unwrap();
                assert_eq!(out, case.want_replay, "{}", case.name);
            }
            (Kind::Closed, Detected::Closed) => {}
            _ => panic!("{}: unexpected detection outcome", case.name),
        }
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn h2_io_tracks_last_rx_and_enforces_write_timeout() {
    let start = Instant::now();
    let last_rx = Rc::new(Cell::new(start));
    let (server, mut peer) = tokio::io::duplex(8);
    let mut io = H2Io::new(server, Rc::clone(&last_rx), Duration::from_secs(2));

    tokio::time::advance(Duration::from_secs(1)).await;
    peer.write_all(b"ab").await.unwrap();
    let mut buf = [0u8; 4];
    let n = io.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"ab");
    assert_eq!(last_rx.get(), start + Duration::from_secs(1));

    let fill = [b'x'; 16];
    let mut cx = Context::from_waker(Waker::noop());
    let _ = Pin::new(&mut io).poll_write(&mut cx, &fill[..8]);
    assert!(matches!(
        Pin::new(&mut io).poll_write(&mut cx, &fill[..8]),
        Poll::Pending
    ));
    tokio::time::advance(Duration::from_secs(3)).await;
    let err = match Pin::new(&mut io).poll_write(&mut cx, &fill[..8]) {
        Poll::Ready(Err(e)) => e,
        other => panic!("expected write timeout, got {other:?}"),
    };
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn h2_keepalive_and_idle_timeouts_close_connections() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let (shard, _queue) = test_shard(Duration::from_secs(60), Duration::from_secs(5));
            let h2_cfg = Http2Settings {
                h2c: true,
                concurrent_streams_limit: 16,
                header_list_limit_bytes: 65_536,
                keepalive_interval: Duration::from_secs(1),
                keepalive_timeout: Duration::from_secs(1),
            };
            let (_open_tx, open_rx) = watch::channel(());
            let (server_io, mut client_io) = tokio::io::duplex(4096);
            let server_task = tokio::task::spawn_local(async move {
                serve(shard, test_peer(), server_io, open_rx, h2_cfg).await;
            });

            let started = Instant::now();
            client_io.write_all(H2_PREFACE).await.unwrap();
            client_io
                .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
                .await
                .unwrap();

            tokio::time::timeout(Duration::from_secs(5), server_task)
                .await
                .expect("keepalive timeout must close server task")
                .unwrap();
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(4),
                "unexpected keepalive elapsed: {elapsed:?}"
            );
        })
        .await;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (shard, _queue) = test_shard(Duration::from_secs(2), Duration::from_secs(5));
            let h2_cfg = Http2Settings {
                h2c: true,
                concurrent_streams_limit: 16,
                header_list_limit_bytes: 65_536,
                keepalive_interval: Duration::from_secs(30),
                keepalive_timeout: Duration::from_secs(30),
            };
            let (_open_tx, open_rx) = watch::channel(());
            let (server_io, client_io) = tokio::io::duplex(4096);
            let server_task = tokio::task::spawn_local(async move {
                serve(shard, test_peer(), server_io, open_rx, h2_cfg).await;
            });
            let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });

            // Complete one 400 request without a PHP worker so active_streams returns to 0.
            let bad = Request::builder()
                .method(Method::GET)
                .uri("https://example.test/bad")
                .header(http::header::HOST, "other.test")
                .body(())
                .unwrap();
            let (resp_fut, _) = client.send_request(bad, true).unwrap();
            let resp = resp_fut.await.unwrap();
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

            let idle_started = Instant::now();
            tokio::time::timeout(Duration::from_secs(5), server_task)
                .await
                .expect("idle timeout must close server task after completed request")
                .unwrap();
            let elapsed = idle_started.elapsed();
            assert!(
                elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(4),
                "unexpected idle elapsed: {elapsed:?}"
            );
            drop(client);
            driver.abort();
            let _ = driver.await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h2_recv_body_releases_capacity_for_large_post_and_drain_closes() {
    let local = LocalSet::new();
    local
        .run_until(async {
            // 1. Direct H2RecvBody flow-control check for a 96 KiB (> 64 KiB default window) POST.
            let (shard, _queue) = test_shard(Duration::from_secs(10), Duration::from_secs(5));
            let (_open_tx, open_rx) = watch::channel(());
            let test_conn = Rc::new(H2Conn {
                shard,
                otel: crate::otel::ConnCache::default(),
                peer: test_peer(),
                active_streams: Cell::new(0),
                last_idle: Cell::new(Instant::now()),
                waiting_idle: Cell::new(false),
                idle_notify: Notify::new(),
                buffered_rx_bytes: Cell::new(0),
                body_budget_limit: 256 << 10,
                spare_slots: RefCell::new(Vec::new()),
                _open: open_rx,
            });
            let (server_io, client_io) = tokio::io::duplex(256 << 10);
            let (reader_done_tx, mut reader_done_rx) = tokio::sync::oneshot::channel();
            let server_task = tokio::task::spawn_local(async move {
                let mut conn = h2::server::handshake(server_io).await.unwrap();
                let (req, mut send_resp) = conn.accept().await.unwrap().unwrap();
                let reader_conn = Rc::clone(&test_conn);
                let reader = tokio::task::spawn_local(async move {
                    let mut body = H2RecvBody::new(req.into_body(), reader_conn);
                    let mut got = Vec::new();
                    while let Some(frame) = body.frame().await {
                        let data = frame.unwrap().into_data().unwrap();
                        got.extend_from_slice(&data);
                    }
                    assert_eq!(got.len(), 96 << 10);
                    drop(body);
                    assert_eq!(test_conn.buffered_rx_bytes.get(), 0);
                    let _ = send_resp.send_response(http::Response::new(()), true);
                    let _ = reader_done_tx.send(());
                });
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut reader_done_rx => {
                            conn.graceful_shutdown();
                            let _ = std::future::poll_fn(|cx| conn.poll_closed(cx)).await;
                            break;
                        }
                        ev = conn.accept() => {
                            if ev.is_none() {
                                break;
                            }
                        }
                    }
                }
                reader.await.unwrap();
            });

            let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method(Method::POST)
                .uri("https://example.test/upload")
                .body(())
                .unwrap();
            let (resp_fut, mut send) = client.send_request(req, false).unwrap();
            let mut rem = Bytes::from(vec![b'z'; 96 << 10]);
            while !rem.is_empty() {
                send.reserve_capacity(rem.len());
                let avail = std::future::poll_fn(|cx| send.poll_capacity(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let part = rem.split_to(avail.min(rem.len()));
                send.send_data(part, rem.is_empty()).unwrap();
            }
            let resp = resp_fut.await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            drop(client);
            driver.abort();
            let _ = driver.await;
            let _ = server_task.await;

            // 2. ShardDrain cleanly triggers GOAWAY and closes serve().
            let (shard, _queue) = test_shard(Duration::from_secs(10), Duration::from_secs(5));
            let h2_cfg = shard.shared.cfg.http2.clone().unwrap();
            let (_open_tx, open_rx) = watch::channel(());
            let (server_io, client_io) = tokio::io::duplex(64 << 10);
            let server_shard = Rc::clone(&shard);
            let serve_task = tokio::task::spawn_local(async move {
                serve(server_shard, test_peer(), server_io, open_rx, h2_cfg).await;
            });
            let (_client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });
            shard.drain.trigger();
            tokio::time::timeout(Duration::from_secs(2), serve_task)
                .await
                .expect("drain must close server task")
                .unwrap();
            driver.abort();
            let _ = driver.await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h2_pump_resets_only_aborted_stream_while_sibling_sends_trailers() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let (server_io, client_io) = tokio::io::duplex(64 << 10);
            let server_task = tokio::task::spawn_local(async move {
                let mut conn = h2::server::handshake(server_io).await.unwrap();
                while let Some(Ok((req, mut send_resp))) = conn.accept().await {
                    let path = req.uri().path().to_owned();
                    tokio::task::spawn_local(async move {
                        let chain = MiddlewareChain::new(Vec::new());
                        let (tx, rx) = mpsc::channel(4);
                        if path == "/abort" {
                            tx.try_send(Chunk::Data(Bytes::from_static(b"part")))
                                .unwrap();
                            drop(tx);
                        } else {
                            let mut trailers = HeaderMap::new();
                            trailers.insert("x-ok", HeaderValue::from_static("yes"));
                            tx.try_send(Chunk::Data(Bytes::from_static(b"good")))
                                .unwrap();
                            tx.try_send(Chunk::End(Some(trailers))).unwrap();
                        }
                        let resp = build_php_response(
                            &chain,
                            WireProtocol::Http2,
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
                        let send = send_resp
                            .send_response(http::Response::from_parts(parts, ()), false)
                            .unwrap();
                        let _ = pump_response_body(send, body, Duration::from_secs(5)).await;
                    });
                }
            });

            let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });

            let (abort_fut, _) = client
                .send_request(Request::get("https://t/abort").body(()).unwrap(), true)
                .unwrap();
            let abort_resp = abort_fut.await.unwrap();
            let mut abort_body = abort_resp.into_body();
            let _ = abort_body.data().await.unwrap().unwrap();
            let err = abort_body.data().await.unwrap().unwrap_err();
            assert_eq!(err.reason(), Some(Reason::INTERNAL_ERROR));

            let (ok_fut, _) = client
                .send_request(Request::get("https://t/ok").body(()).unwrap(), true)
                .unwrap();
            let ok_resp = ok_fut.await.unwrap();
            assert_eq!(ok_resp.status(), StatusCode::OK);
            let mut ok_body = ok_resp.into_body();
            assert_eq!(
                ok_body.data().await.unwrap().unwrap(),
                Bytes::from_static(b"good")
            );
            let trailers = ok_body.trailers().await.unwrap().unwrap();
            assert_eq!(
                trailers.get("x-ok").and_then(|v| v.to_str().ok()),
                Some("yes")
            );

            drop(client);
            driver.abort();
            let _ = driver.await;
            server_task.abort();
            let _ = server_task.await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h2_recv_body_rejects_over_budget_without_releasing_capacity_and_frees_on_drop() {
    use crate::intake::BodyReadError;

    async fn run_case(body_budget_limit: usize, pre_reserve_pool: usize) {
        let local = LocalSet::new();
        local
            .run_until(async {
                let (shard, _queue) = test_shard(Duration::from_secs(10), Duration::from_secs(5));
                if pre_reserve_pool > 0 {
                    shard
                        .shared
                        .intake
                        .submit(dummy_unit(), pre_reserve_pool)
                        .await
                        .unwrap();
                }
                let (_open_tx, open_rx) = watch::channel(());
                let test_conn = Rc::new(H2Conn {
                    shard,
                    otel: crate::otel::ConnCache::default(),
                    peer: test_peer(),
                    active_streams: Cell::new(0),
                    last_idle: Cell::new(Instant::now()),
                    waiting_idle: Cell::new(false),
                    idle_notify: Notify::new(),
                    buffered_rx_bytes: Cell::new(0),
                    body_budget_limit,
                    spare_slots: RefCell::new(Vec::new()),
                    _open: open_rx,
                });
                let (server_io, client_io) = tokio::io::duplex(4096);
                let (frame1_ok_tx, frame1_ok_rx) = tokio::sync::oneshot::channel();
                let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
                let server_conn = Rc::clone(&test_conn);
                let server_task = tokio::task::spawn_local(async move {
                    let mut conn = h2::server::handshake(server_io).await.unwrap();
                    let (req, _) = conn.accept().await.unwrap().unwrap();
                    let reader_conn = Rc::clone(&server_conn);
                    let reader = tokio::task::spawn_local(async move {
                        let mut body = H2RecvBody::new(req.into_body(), reader_conn);
                        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
                        assert_eq!(first.len(), 12);
                        assert_eq!(server_conn.buffered_rx_bytes.get(), 12);
                        assert_eq!(body.recv.flow_control().used_capacity(), 0);
                        let _ = frame1_ok_tx.send(());

                        let err = match body.frame().await.unwrap() {
                            Err(e) => e,
                            Ok(_) => panic!("expected OverBudget error"),
                        };
                        assert!(matches!(err, H2BodyError::OverBudget));
                        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
                        assert_eq!(server_conn.buffered_rx_bytes.get(), 12);
                        assert_eq!(body.recv.flow_control().used_capacity(), 8);
                        drop(body);
                        assert_eq!(server_conn.buffered_rx_bytes.get(), 0);
                        let _ = done_tx.send(());
                    });
                    loop {
                        tokio::select! {
                            biased;
                            _ = &mut done_rx => break,
                            ev = conn.accept() => {
                                if ev.is_none() {
                                    break;
                                }
                            }
                        }
                    }
                    reader.await.unwrap();
                });

                let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
                let driver = tokio::task::spawn_local(async move {
                    let _ = conn.await;
                });
                let req = Request::builder()
                    .method(Method::POST)
                    .uri("https://example.test/big")
                    .body(())
                    .unwrap();
                let (_resp_fut, mut send) = client.send_request(req, false).unwrap();
                send.send_data(Bytes::from(vec![b'a'; 12]), false).unwrap();
                frame1_ok_rx.await.unwrap();
                send.send_data(Bytes::from(vec![b'b'; 8]), true).unwrap();
                server_task.await.unwrap();
                assert_eq!(test_conn.buffered_rx_bytes.get(), 0);
                if pre_reserve_pool > 0 {
                    assert!(
                        test_conn
                            .shard
                            .shared
                            .intake
                            .submit(dummy_unit(), 12)
                            .await
                            .is_ok()
                    );
                }
                drop(client);
                driver.abort();
                let _ = driver.await;
            })
            .await;
    }

    // Subcase 1: connection body_budget_limit exhausted on frame 2.
    run_case(16, 0).await;
    // Subcase 2: pool BODY_BUDGET exhausted on frame 2 (only 12 bytes free).
    run_case(1024 * 1024, (64 << 20) - 12).await;
}

#[tokio::test(flavor = "current_thread")]
async fn h2_recv_body_releases_spooled_bytes_and_transfers_lease() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let (shard, _queue) = test_shard(Duration::from_secs(10), Duration::from_secs(5));
            // Leave exactly 64 KiB free in pool BODY_BUDGET.
            shard
                .shared
                .intake
                .submit(dummy_unit(), (64 << 20) - (64 << 10))
                .await
                .unwrap();
            let (_open_tx, open_rx) = watch::channel(());
            let test_conn = Rc::new(H2Conn {
                shard,
                otel: crate::otel::ConnCache::default(),
                peer: test_peer(),
                active_streams: Cell::new(0),
                last_idle: Cell::new(Instant::now()),
                waiting_idle: Cell::new(false),
                idle_notify: Notify::new(),
                buffered_rx_bytes: Cell::new(0),
                body_budget_limit: 64 << 10,
                spare_slots: RefCell::new(Vec::new()),
                _open: open_rx,
            });
            let (server_io, client_io) = tokio::io::duplex(256 << 10);
            let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
            let server_conn = Rc::clone(&test_conn);
            let server_task = tokio::task::spawn_local(async move {
                let mut conn = h2::server::handshake(server_io).await.unwrap();
                // Stream 1: 192 KiB across 64 KiB connection cap and 64 KiB pool budget.
                let (req1, _) = conn.accept().await.unwrap().unwrap();
                let c1 = Rc::clone(&server_conn);
                let r1 = tokio::task::spawn_local(async move {
                    let mut body = H2RecvBody::new(req1.into_body(), Rc::clone(&c1));
                    let mut read = 0usize;
                    while let Some(frame) = body.frame().await {
                        let data = frame.unwrap().into_data().unwrap();
                        read += data.len();
                        body.release_spooled(data.len());
                        assert_eq!(c1.buffered_rx_bytes.get(), 0);
                    }
                    assert_eq!(read, 192 << 10);
                    let lease = body.take_budget_lease().expect("expected held lease");
                    assert_eq!(lease.len(), 64 << 10);
                    drop(body);
                    // Pool has 0 free bytes, so submit_with_lease must reuse the held lease and release 32 KiB.
                    c1.shard
                        .shared
                        .intake
                        .submit_with_lease(dummy_unit(), 32 << 10, Some(lease))
                        .await
                        .unwrap();
                    c1.shard
                        .shared
                        .intake
                        .submit(dummy_unit(), 32 << 10)
                        .await
                        .unwrap();
                    let _ = done_tx.send(());
                });
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut done_rx => break,
                        ev = conn.accept() => {
                            if ev.is_none() {
                                break;
                            }
                        }
                    }
                }
                r1.await.unwrap();
            });

            let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method(Method::POST)
                .uri("https://example.test/spool")
                .body(())
                .unwrap();
            let (_resp_fut, mut send) = client.send_request(req, false).unwrap();
            let mut rem = Bytes::from(vec![b's'; 192 << 10]);
            while !rem.is_empty() {
                send.reserve_capacity(rem.len());
                let avail = std::future::poll_fn(|cx| send.poll_capacity(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let part = rem.split_to(avail.min(rem.len()));
                send.send_data(part, rem.is_empty()).unwrap();
            }
            server_task.await.unwrap();
            drop(client);
            driver.abort();
            let _ = driver.await;
        })
        .await;

    // Subcase 2: release_spooled shrinks pool_lease above H2_POOL_BUDGET_QUANTUM (256 KiB).
    let local = LocalSet::new();
    local
        .run_until(async {
            let (shard, _queue) = test_shard(Duration::from_secs(10), Duration::from_secs(5));
            // Leave exactly 512 KiB free in pool BODY_BUDGET.
            shard
                .shared
                .intake
                .submit(dummy_unit(), (64 << 20) - (512 << 10))
                .await
                .unwrap();
            let (_open_tx, open_rx) = watch::channel(());
            let test_conn = Rc::new(H2Conn {
                shard,
                otel: crate::otel::ConnCache::default(),
                peer: test_peer(),
                active_streams: Cell::new(0),
                last_idle: Cell::new(Instant::now()),
                waiting_idle: Cell::new(false),
                idle_notify: Notify::new(),
                buffered_rx_bytes: Cell::new(0),
                body_budget_limit: 512 << 10,
                spare_slots: RefCell::new(Vec::new()),
                _open: open_rx,
            });
            let (server_io, client_io) = tokio::io::duplex(512 << 10);
            let (send_eos_tx, send_eos_rx) = tokio::sync::oneshot::channel();
            let (done_tx, mut done_rx) = tokio::sync::oneshot::channel();
            let server_conn = Rc::clone(&test_conn);
            let server_task = tokio::task::spawn_local(async move {
                let mut conn = h2::server::handshake(server_io).await.unwrap();
                let (req, _) = conn.accept().await.unwrap().unwrap();
                let c = Rc::clone(&server_conn);
                let reader = tokio::task::spawn_local(async move {
                    let mut body = H2RecvBody::new(req.into_body(), Rc::clone(&c));
                    let mut read = 0usize;
                    while read < (320 << 10) {
                        let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
                        read += data.len();
                    }
                    assert_eq!(read, 320 << 10);
                    assert_eq!(c.buffered_rx_bytes.get(), 320 << 10);
                    assert_eq!(
                        c.shard.shared.intake.submit(dummy_unit(), 1).await,
                        Err(rapira_sapi::work::Refused::OverBudget)
                    );

                    body.release_spooled(320 << 10);
                    assert_eq!(c.buffered_rx_bytes.get(), 0);
                    assert!(
                        c.shard
                            .shared
                            .intake
                            .submit(dummy_unit(), 256 << 10)
                            .await
                            .is_ok()
                    );
                    assert_eq!(
                        c.shard.shared.intake.submit(dummy_unit(), 1).await,
                        Err(rapira_sapi::work::Refused::OverBudget)
                    );

                    let _ = send_eos_tx.send(());
                    while let Some(frame) = body.frame().await {
                        assert!(frame.unwrap().into_data().unwrap().is_empty());
                    }
                    let lease = body.take_budget_lease().expect("expected held lease");
                    assert_eq!(lease.len(), 256 << 10);
                    let _ = done_tx.send(());
                });
                loop {
                    tokio::select! {
                        biased;
                        _ = &mut done_rx => break,
                        ev = conn.accept() => {
                            if ev.is_none() {
                                break;
                            }
                        }
                    }
                }
                reader.await.unwrap();
            });

            let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method(Method::POST)
                .uri("https://example.test/shrink")
                .body(())
                .unwrap();
            let (_resp_fut, mut send) = client.send_request(req, false).unwrap();
            let mut rem = Bytes::from(vec![b'q'; 320 << 10]);
            while !rem.is_empty() {
                send.reserve_capacity(rem.len());
                let avail = std::future::poll_fn(|cx| send.poll_capacity(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let part = rem.split_to(avail.min(rem.len()));
                send.send_data(part, false).unwrap();
            }
            send_eos_rx.await.unwrap();
            send.send_data(Bytes::new(), true).unwrap();
            server_task.await.unwrap();
            drop(client);
            driver.abort();
            let _ = driver.await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn h2_handle_stream_recycles_response_slot_into_spare_slots() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let (shard, _queue) = test_shard(Duration::from_secs(10), Duration::from_secs(5));
            for _ in 0..1024 {
                shard.shared.intake.submit(dummy_unit(), 0).await.unwrap();
            }
            let (_open_tx, open_rx) = watch::channel(());
            let test_conn = Rc::new(H2Conn {
                shard,
                otel: crate::otel::ConnCache::default(),
                peer: test_peer(),
                active_streams: Cell::new(0),
                last_idle: Cell::new(Instant::now()),
                waiting_idle: Cell::new(false),
                idle_notify: Notify::new(),
                buffered_rx_bytes: Cell::new(0),
                body_budget_limit: 64 << 10,
                spare_slots: RefCell::new(Vec::new()),
                _open: open_rx,
            });
            let (server_io, client_io) = tokio::io::duplex(16 << 10);
            let server_conn = Rc::clone(&test_conn);
            let server_task = tokio::task::spawn_local(async move {
                let mut conn = h2::server::handshake(server_io).await.unwrap();
                let (req1, send1) = conn.accept().await.unwrap().unwrap();
                stream::handle_stream(H2StreamScope::new(Rc::clone(&server_conn)), req1, send1)
                    .await;
                let first_ptr = {
                    let spares = server_conn.spare_slots.borrow();
                    assert_eq!(spares.len(), 1);
                    Arc::as_ptr(&spares[0])
                };
                let (req2, send2) = conn.accept().await.unwrap().unwrap();
                stream::handle_stream(H2StreamScope::new(Rc::clone(&server_conn)), req2, send2)
                    .await;
                let second_ptr = {
                    let spares = server_conn.spare_slots.borrow();
                    assert_eq!(spares.len(), 1);
                    Arc::as_ptr(&spares[0])
                };
                assert_eq!(first_ptr, second_ptr);
                conn.graceful_shutdown();
                let _ = std::future::poll_fn(|cx| conn.poll_closed(cx)).await;
            });

            let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });
            for _ in 0..2 {
                let (fut, _) = client
                    .send_request(
                        Request::get("https://example.test/full").body(()).unwrap(),
                        true,
                    )
                    .unwrap();
                let resp = fut.await.unwrap();
                assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            }
            drop(client);
            server_task.await.unwrap();
            driver.abort();
            let _ = driver.await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn h2_idle_graceful_shutdown_escalates_when_peer_ignores_shutdown_ping() {
    let local = LocalSet::new();
    local
        .run_until(async {
            let (shard, _queue) = test_shard(Duration::from_secs(2), Duration::from_secs(5));
            let h2_cfg = Http2Settings {
                h2c: true,
                concurrent_streams_limit: 16,
                header_list_limit_bytes: 65_536,
                keepalive_interval: Duration::from_secs(1),
                keepalive_timeout: Duration::from_secs(1),
            };
            let (_open_tx, open_rx) = watch::channel(());
            let (server_io, mut client_io) = tokio::io::duplex(4096);
            let started = Instant::now();
            let server_task = tokio::task::spawn_local(async move {
                serve(shard, test_peer(), server_io, open_rx, h2_cfg).await;
            });
            let peer_task = tokio::task::spawn_local(async move {
                client_io.write_all(H2_PREFACE).await.unwrap();
                client_io
                    .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                // Keep sending non-ACK PING frames without acknowledging Ping::SHUTDOWN.
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let ping = [0, 0, 8, 6, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8];
                    if client_io.write_all(&ping).await.is_err() {
                        break;
                    }
                }
            });

            tokio::time::timeout(Duration::from_secs(6), server_task)
                .await
                .expect("idle graceful shutdown must escalate and close")
                .unwrap();
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_secs(3) && elapsed < Duration::from_secs(5),
                "unexpected idle shutdown escalation elapsed: {elapsed:?}"
            );
            peer_task.abort();
            let _ = peer_task.await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn h2_open_receiver_stays_held_until_active_stream_scope_drops() {
    struct HoldMiddleware {
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    impl Middleware for HoldMiddleware {
        fn phases(&self) -> Phases {
            Phases::REQUEST
        }

        fn on_request<'a>(&'a self, _req: &'a mut RequestCtx) -> RequestStep<'a> {
            RequestStep::Async(Box::pin(async move {
                if let Some(tx) = self.entered.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let rx = self.release.lock().await.take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                None
            }))
        }
    }

    let local = LocalSet::new();
    local
        .run_until(async {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let mw = Arc::new(HoldMiddleware {
                entered: std::sync::Mutex::new(Some(entered_tx)),
                release: tokio::sync::Mutex::new(Some(release_rx)),
            });
            let (shard, _queue) = test_shard_with_middleware(
                Duration::from_secs(10),
                Duration::from_secs(5),
                MiddlewareChain::new(vec![mw]),
            );
            let h2_cfg = shard.shared.cfg.http2.clone().unwrap();
            let (open_tx, open_rx) = watch::channel(());
            let (server_io, client_io) = tokio::io::duplex(4096);
            let serve_shard = Rc::clone(&shard);
            let serve_task = tokio::task::spawn_local(async move {
                serve(serve_shard, test_peer(), server_io, open_rx, h2_cfg).await;
            });

            let (mut client, conn) = h2::client::handshake(client_io).await.unwrap();
            let driver = tokio::task::spawn_local(async move {
                let _ = conn.await;
            });
            let (_resp_fut, _) = client
                .send_request(
                    Request::get("https://example.test/hold").body(()).unwrap(),
                    true,
                )
                .unwrap();

            entered_rx.await.unwrap();
            assert_eq!(shard.inflight.get(), 1);

            drop(client);
            driver.abort();
            let _ = driver.await;
            tokio::time::timeout(Duration::from_secs(2), serve_task)
                .await
                .expect("serve must exit once client disconnects")
                .unwrap();

            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_eq!(shard.inflight.get(), 1);
            let mut closed = std::pin::pin!(open_tx.closed());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(
                closed.as_mut().poll(&mut cx).is_pending(),
                "open must remain held while detached handle_stream holds H2StreamScope"
            );

            let _ = release_tx.send(());
            tokio::time::timeout(Duration::from_secs(2), closed)
                .await
                .expect("open must close once detached handle_stream drops H2StreamScope");
            assert_eq!(shard.inflight.get(), 0);
        })
        .await;
}
