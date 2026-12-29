//! The shared listener sends each HTTP connection to one local Tokio runtime.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{self, Poll, Waker};
use std::thread;
use std::time::Duration;

use crate::middleware::{Peer, PeerAddr};
use anyhow::{Context, Result, ensure};
use http::{Method, Request as HttpRequest, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use rapira_net::{ListenAddr, Serve};
use rapira_otel::opentelemetry_sdk::trace::SdkTracer;
use rapira_otel::{Otel, SamplerHint};
use rapira_sapi::CgiExchange;
use rapira_sapi::work::{Intake, Refused, Unit, now_unix_f64};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::LocalSet;

use crate::intake::{self, Admit, Dispatch, IntakeLimits, Prepared};
use crate::io::{ConnPhase, RequestScope, TimedIo, TrackBody};
use crate::php::ExchangeState;
use crate::responder::{HttpResponder, ResponseBody, build_php_response, build_short_response};
use crate::{Config, Server};

/// Maximum HTTP/1.x request head size in bytes (`431 Request Header Fields Too Large` above this).
const MAX_HEADER_BYTES: usize = 64 << 10;

struct Shared {
    cfg: Config,
    intake: Intake,
    builder: http1::Builder,
    tracer: Option<SdkTracer>,
    sampler_hint: SamplerHint,
    closing: AtomicBool,
}

struct DrainWaiters {
    slots: Vec<Option<Waker>>,
    free: Vec<usize>,
}

/// Shard-local drain broadcast with zero locks or atomics.
struct ShardDrain {
    closed: Cell<bool>,
    waiters: RefCell<DrainWaiters>,
}

impl ShardDrain {
    fn new() -> Self {
        Self {
            closed: Cell::new(false),
            waiters: RefCell::new(DrainWaiters {
                slots: Vec::new(),
                free: Vec::new(),
            }),
        }
    }

    fn trigger(&self) {
        if self.closed.replace(true) {
            return;
        }
        let slots = {
            let mut waiters = self.waiters.borrow_mut();
            waiters.free.clear();
            std::mem::take(&mut waiters.slots)
        };
        for waker in slots.into_iter().flatten() {
            waker.wake();
        }
    }

    fn wait(&self) -> DrainWait<'_> {
        DrainWait {
            drain: self,
            slot: None,
        }
    }
}

struct DrainWait<'a> {
    drain: &'a ShardDrain,
    slot: Option<usize>,
}

impl Future for DrainWait<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> Poll<()> {
        if self.drain.closed.get() {
            return Poll::Ready(());
        }
        let mut waiters = self.drain.waiters.borrow_mut();
        let waker = cx.waker();
        if let Some(idx) = self.slot {
            match &mut waiters.slots[idx] {
                Some(existing) if existing.will_wake(waker) => {}
                slot => *slot = Some(waker.clone()),
            }
        } else if let Some(idx) = waiters.free.pop() {
            waiters.slots[idx] = Some(waker.clone());
            self.slot = Some(idx);
        } else {
            let idx = waiters.slots.len();
            waiters.slots.push(Some(waker.clone()));
            self.slot = Some(idx);
        }
        Poll::Pending
    }
}

impl Drop for DrainWait<'_> {
    fn drop(&mut self) {
        let Some(idx) = self.slot.take() else {
            return;
        };
        // After trigger(), slots is empty and new waits resolve immediately.
        if self.drain.closed.get() {
            return;
        }
        let mut waiters = self.drain.waiters.borrow_mut();
        waiters.slots[idx] = None;
        waiters.free.push(idx);
    }
}

struct Shard {
    shared: Arc<Shared>,
    otel: crate::otel::ServerInfo,
    inflight: Rc<Cell<usize>>,
    drain: Rc<ShardDrain>,
}

struct Connection {
    shard: Rc<Shard>,
    phase: Rc<ConnPhase>,
    otel: crate::otel::ConnCache,
    remote: PeerAddr,
    server: PeerAddr,
    tls: Option<Arc<rapira_net::TlsInfo>>,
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
            conn.tls.is_some(),
            &conn.remote,
            &conn.otel,
            &conn.shard.otel,
        ) {
            scope.attach_span(span);
        }
        req = HttpRequest::from_parts(parts, body);
    }
    let is_head = req.method() == Method::HEAD;

    let peer = Peer {
        remote: conn.remote.clone(),
        server: conn.server.clone(),
        https: conn.tls.is_some(),
        tls: conn.tls.clone(),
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
        Ok(Admit::Pending(pending)) => pending.finish(&shared.cfg.middleware, &limits).await,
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
            let closing = shared.closing.load(Ordering::Acquire);
            return Ok(
                match build_short_response(&shared.cfg.middleware, is_head, closing, reply).await {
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

    let closing = shared.closing.load(Ordering::Acquire);
    Ok(
        match build_php_response(&shared.cfg.middleware, is_head, closing, &extensions, start).await
        {
            Ok(resp) => scope.track(resp),
            Err(status) => scope.refuse(status),
        },
    )
}

enum Socket {
    Tcp(std::net::TcpStream),
    Unix(std::os::unix::net::UnixStream),
}

struct Accepted {
    socket: Socket,
    remote: PeerAddr,
    server: PeerAddr,
    // Keeps the connection counted in Serving::open until serve() ends.
    open: watch::Receiver<()>,
}

impl Connection {
    fn spawn(shard: &Rc<Shard>, accepted: Accepted) {
        // Register the socket on this thread. Hyper uses the concrete stream for all IO.
        match accepted.socket {
            Socket::Tcp(s) => match shard.shared.cfg.tls.clone() {
                Some(acceptor) => {
                    let shard = Rc::clone(shard);
                    tokio::task::spawn_local(async move {
                        let stream = match TcpStream::from_std(s) {
                            Ok(stream) => stream,
                            Err(e) => {
                                tracing::debug!(
                                    target: "http",
                                    "registering connection from {:?}: {e}",
                                    accepted.remote
                                );
                                return;
                            }
                        };
                        let (tls_stream, tls_info) = tokio::select! {
                            biased;
                            () = shard.drain.wait() => return,
                            res = acceptor.accept(stream) => match res {
                                Ok(pair) => pair,
                                Err(e) => {
                                    tracing::debug!(
                                        target: "http",
                                        "TLS handshake from {:?} failed: {e}",
                                        accepted.remote
                                    );
                                    return;
                                }
                            },
                        };
                        let conn = Rc::new(Self {
                            phase: ConnPhase::new(Rc::clone(&shard.inflight)),
                            shard,
                            otel: crate::otel::ConnCache::default(),
                            remote: accepted.remote,
                            server: accepted.server,
                            tls: Some(tls_info),
                        });
                        conn.serve(Ok(tls_stream), accepted.open).await;
                    });
                }
                None => {
                    let conn = Rc::new(Self {
                        shard: Rc::clone(shard),
                        phase: ConnPhase::new(Rc::clone(&shard.inflight)),
                        otel: crate::otel::ConnCache::default(),
                        remote: accepted.remote,
                        server: accepted.server,
                        tls: None,
                    });
                    tokio::task::spawn_local(conn.serve(TcpStream::from_std(s), accepted.open));
                }
            },
            Socket::Unix(s) => {
                let conn = Rc::new(Self {
                    shard: Rc::clone(shard),
                    phase: ConnPhase::new(Rc::clone(&shard.inflight)),
                    otel: crate::otel::ConnCache::default(),
                    remote: accepted.remote,
                    server: accepted.server,
                    tls: None,
                });
                tokio::task::spawn_local(conn.serve(UnixStream::from_std(s), accepted.open));
            }
        }
    }

    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
        self: Rc<Self>,
        stream: std::io::Result<S>,
        _open: watch::Receiver<()>,
    ) {
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                tracing::debug!(target: "http", "registering connection from {:?}: {e}", self.remote);
                return;
            }
        };
        let shared = &self.shard.shared;
        let io = TimedIo::new(
            stream,
            Rc::clone(&self.phase),
            shared.cfg.keepalive_timeout,
            shared.cfg.write_timeout,
        );
        let svc = service_fn(|req| handle_request(Rc::clone(&self), req));
        let mut conn = std::pin::pin!(shared.builder.serve_connection(io, svc));
        let res = tokio::select! {
            biased;
            () = self.shard.drain.wait() => {
                conn.as_mut().graceful_shutdown();
                conn.await
            }
            res = conn.as_mut() => res,
        };
        if let Err(err) = res {
            tracing::debug!(target: "http", "connection closed with error: {err}");
        }
    }
}

struct ShardExitGuard {
    id: usize,
    tx: mpsc::UnboundedSender<usize>,
}

impl Drop for ShardExitGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(self.id);
    }
}

fn run_shard(
    id: usize,
    shared: Arc<Shared>,
    mut rx: mpsc::UnboundedReceiver<Accepted>,
    mut drain: watch::Receiver<bool>,
    ready: oneshot::Sender<std::io::Result<()>>,
    exited: mpsc::UnboundedSender<usize>,
) -> usize {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e));
            return 0;
        }
    };
    let _exit_guard = ShardExitGuard { id, tx: exited };
    let _ = ready.send(Ok(()));
    let shard = Rc::new(Shard {
        otel: crate::otel::ServerInfo::new(
            &shared.cfg.server_name,
            shared.cfg.server_port,
            shared.sampler_hint,
        ),
        shared,
        inflight: Rc::default(),
        drain: Rc::new(ShardDrain::new()),
    });
    let run = async move {
        let tasks = LocalSet::new();
        tasks
            .run_until(async {
                let shard_drain = Rc::clone(&shard.drain);
                tokio::task::spawn_local(async move {
                    if drain.wait_for(|&closing| closing).await.is_ok() {
                        shard_drain.trigger();
                    }
                });
                while let Some(accepted) = rx.recv().await {
                    Connection::spawn(&shard, accepted);
                }
            })
            .await;
        // Count unfinished requests before the local tasks drop their request scopes.
        shard.inflight.get()
    };
    // Dropping the runtime during unwinding waits for blocking file operations.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(run)));
    rt.shutdown_background();
    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

struct Serving {
    shared: Arc<Shared>,
    drain: watch::Sender<bool>,
    open: watch::Sender<()>,
    senders: Vec<mpsc::UnboundedSender<Accepted>>,
    threads: Vec<thread::JoinHandle<usize>>,
    next: AtomicUsize,
}

async fn wait_shards_ready(ready: Vec<oneshot::Receiver<std::io::Result<()>>>) -> Result<()> {
    for (i, status) in ready.into_iter().enumerate() {
        status
            .await
            .with_context(|| format!("HTTP IO thread {i} exited during startup"))?
            .with_context(|| format!("starting HTTP IO runtime {i}"))?;
    }
    Ok(())
}

/// Waits for the first shard thread to exit unexpectedly while serving.
async fn wait_shard_exit(exit_rx: &mut mpsc::UnboundedReceiver<usize>) -> Result<()> {
    let i = exit_rx
        .recv()
        .await
        .expect("serving starts at least one HTTP IO shard");
    Err(anyhow::anyhow!("HTTP IO thread {i} exited while serving"))
}

struct StartedServing {
    serving: Serving,
    exit_rx: mpsc::UnboundedReceiver<usize>,
}

impl Serving {
    async fn start(shared: Arc<Shared>) -> Result<StartedServing> {
        let count = thread::available_parallelism()
            .map_or(1, usize::from)
            .min(16);
        let (exit_tx, exit_rx) = mpsc::unbounded_channel();
        let mut serving = Self {
            shared,
            drain: watch::Sender::new(false),
            open: watch::Sender::new(()),
            senders: Vec::with_capacity(count),
            threads: Vec::with_capacity(count),
            next: AtomicUsize::new(0),
        };
        let mut ready = Vec::with_capacity(count);
        for i in 0..count {
            let (tx, rx) = mpsc::unbounded_channel();
            let (started, status) = oneshot::channel();
            let shared = Arc::clone(&serving.shared);
            let drain = serving.drain.subscribe();
            let exited = exit_tx.clone();
            let thread = thread::Builder::new()
                .name(format!("rapira-io-{i}"))
                .spawn(move || run_shard(i, shared, rx, drain, started, exited))
                .with_context(|| format!("spawning HTTP IO thread {i}"))?;
            serving.senders.push(tx);
            serving.threads.push(thread);
            ready.push(status);
        }
        drop(exit_tx);
        wait_shards_ready(ready).await?;
        Ok(StartedServing { serving, exit_rx })
    }

    async fn stop(mut self, result: Result<()>, grace: Duration) -> Result<()> {
        if let Err(err) = result {
            self.shared.closing.store(true, Ordering::Release);
            let _ = self.drain.send_replace(true);
            self.senders.clear();
            // Report the failure now. The server starts its stop deadline on this error.
            tokio::task::spawn_blocking(move || drop(self));
            return Err(err);
        }
        self.shared.closing.store(true, Ordering::Release);
        let open = self.open.receiver_count();
        let _ = self.drain.send_replace(true);
        tracing::info!(target: "http", "draining {open} open connections");
        let _ = tokio::time::timeout(grace, self.open.closed()).await;
        self.senders.clear();
        let stranded = tokio::task::spawn_blocking(move || self.join()).await??;
        ensure!(
            stranded == 0,
            "http drain timed out after {grace:?} with {stranded} request(s) in flight; their responses were cut short"
        );
        tracing::info!(target: "http", "drained cleanly; accept loop stopped");
        Ok(())
    }

    fn dispatch(&self, socket: Socket, remote: PeerAddr, server: PeerAddr) {
        let i = self.next.fetch_add(1, Ordering::Relaxed) % self.senders.len();
        let _ = self.senders[i].send(Accepted {
            socket,
            remote,
            server,
            open: self.open.subscribe(),
        });
    }

    fn join(&mut self) -> Result<usize> {
        self.senders.clear();
        let mut stranded = 0;
        let mut failed = false;
        for thread in self.threads.drain(..) {
            match thread.join() {
                Ok(count) => stranded += count,
                Err(_) => failed = true,
            }
        }
        ensure!(!failed, "HTTP IO thread panicked");
        Ok(stranded)
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        // Also join threads if another thread fails to start.
        let _ = self.join();
    }
}

impl Serve for Serving {
    fn spawn_tcp(&self, stream: std::net::TcpStream, peer: std::net::SocketAddr) {
        let local = match self.shared.cfg.listen {
            ListenAddr::Tcp(addr) if !addr.ip().is_unspecified() => addr,
            _ => match stream.local_addr() {
                Ok(addr) => addr,
                Err(e) => {
                    tracing::debug!(target: "http", "connection from {peer} dropped: {e}");
                    return;
                }
            },
        };
        self.dispatch(
            Socket::Tcp(stream),
            PeerAddr::Inet(peer),
            PeerAddr::Inet(local),
        );
    }

    fn spawn_unix(&self, stream: std::os::unix::net::UnixStream, peer: Option<PathBuf>) {
        let ListenAddr::Unix(path) = &self.shared.cfg.listen else {
            unreachable!("unix connection on a TCP listener");
        };
        self.dispatch(
            Socket::Unix(stream),
            PeerAddr::Unix(peer),
            PeerAddr::Unix(Some(path.clone())),
        );
    }
}

pub(crate) async fn serve(
    server: Server,
    intake: Intake,
    otel: Option<Arc<Otel>>,
    stop: watch::Receiver<bool>,
    drain_grace: Duration,
) -> Result<()> {
    let Server { config, prepared } = server;
    let mut builder = http1::Builder::new();
    builder
        .keep_alive(true)
        .auto_date_header(true)
        .writev(true)
        .max_buf_size(MAX_HEADER_BYTES)
        .max_header_size(MAX_HEADER_BYTES)
        .header_read_timeout(None);
    let shared = Arc::new(Shared {
        builder,
        tracer: otel.as_deref().map(Otel::tracer),
        sampler_hint: otel
            .as_deref()
            .map_or(SamplerHint::NeverRecord, Otel::sampler_hint),
        closing: AtomicBool::new(false),
        cfg: config,
        intake,
    });
    let StartedServing {
        serving,
        mut exit_rx,
    } = Serving::start(shared).await?;
    let result = tokio::select! {
        biased;
        result = prepared.run(stop, &serving) => result,
        result = wait_shard_exit(&mut exit_rx) => result,
    };
    serving.stop(result, drain_grace).await
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::{Mutex, mpsc as std_mpsc};
    use std::time::Instant;

    use crate::middleware::{
        BodyEncoder, FlushMode, Middleware, MiddlewareChain, Phases, RequestCtx, RequestStep,
        ResponseHead, ShortResponse,
    };
    use bytes::Bytes;
    use http::Extensions;
    use rapira_sapi::queue::PoolQueue;

    use super::*;

    struct LargeShortMw;

    impl Middleware for LargeShortMw {
        fn phases(&self) -> Phases {
            Phases::REQUEST
        }

        fn on_request<'a>(&'a self, _req: &'a mut RequestCtx) -> RequestStep<'a> {
            RequestStep::Async(Box::pin(async {
                Some(ShortResponse::full(
                    ResponseHead::new(200),
                    Bytes::from(vec![b'x'; 256 << 10]),
                ))
            }))
        }
    }

    struct BlockingEncoder {
        started: Option<std_mpsc::SyncSender<()>>,
        release: Arc<Mutex<Option<std_mpsc::Receiver<()>>>>,
    }

    impl BodyEncoder for BlockingEncoder {
        fn encode(&mut self, chunk: &[u8], _mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()> {
            if let Some(tx) = self.started.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_millis(1200));
            }
            out.extend_from_slice(chunk);
            Ok(())
        }
    }

    struct BlockingEncodeMw {
        started: std_mpsc::SyncSender<()>,
        release: Arc<Mutex<Option<std_mpsc::Receiver<()>>>>,
    }

    impl Middleware for BlockingEncodeMw {
        fn phases(&self) -> Phases {
            Phases::RESPONSE_HEAD
        }

        fn on_response_head(
            &self,
            _is_head: bool,
            _extensions: &Extensions,
            _head: &mut ResponseHead,
        ) -> Option<Box<dyn BodyEncoder>> {
            Some(Box::new(BlockingEncoder {
                started: Some(self.started.clone()),
                release: Arc::clone(&self.release),
            }))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_bounds_shutdown_when_blocking_task_is_stuck() {
        struct Case {
            name: &'static str,
            block_encode: bool,
            run_err: Option<&'static str>,
            grace: Duration,
            want_err_contains: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "idle shard drains cleanly within grace",
                block_encode: false,
                run_err: None,
                grace: Duration::from_millis(50),
                want_err_contains: None,
            },
            Case {
                name: "drain deadline cuts off stuck spawn_blocking task without hanging join",
                block_encode: true,
                run_err: None,
                grace: Duration::from_millis(50),
                want_err_contains: Some("http drain timed out"),
            },
            Case {
                name: "shard exit error returns immediately without waiting for stuck blocking task",
                block_encode: true,
                run_err: Some("HTTP IO thread 0 exited while serving"),
                grace: Duration::from_secs(5),
                want_err_contains: Some("HTTP IO thread 0 exited while serving"),
            },
        ];

        for case in cases {
            let (_queue, intake) = PoolQueue::new();
            let (started_tx, started_rx) = std_mpsc::sync_channel(1);
            let (release_tx, release_rx) = std_mpsc::sync_channel(1);
            let middleware: Vec<Arc<dyn Middleware>> = if case.block_encode {
                vec![
                    Arc::new(BlockingEncodeMw {
                        started: started_tx,
                        release: Arc::new(Mutex::new(Some(release_rx))),
                    }),
                    Arc::new(LargeShortMw),
                ]
            } else {
                Vec::new()
            };
            let config = Config {
                listen: ListenAddr::Unix(PathBuf::from("test.sock")),
                server_name: "localhost".to_owned(),
                server_port: 80,
                max_body_size: 1024 * 1024,
                superglobals: false,
                write_timeout: Duration::from_secs(5),
                keepalive_timeout: Duration::from_secs(5),
                tls: None,
                middleware: MiddlewareChain::new(middleware),
                uploads: None,
                sendfile_root: Some(PathBuf::from(".")),
            };
            let mut builder = http1::Builder::new();
            builder
                .keep_alive(true)
                .auto_date_header(true)
                .writev(true)
                .max_buf_size(MAX_HEADER_BYTES)
                .max_header_size(MAX_HEADER_BYTES)
                .header_read_timeout(None);
            let shared = Arc::new(Shared {
                builder,
                tracer: None,
                sampler_hint: SamplerHint::NeverRecord,
                closing: AtomicBool::new(false),
                cfg: config,
                intake,
            });
            let StartedServing { serving, .. } =
                Serving::start(shared).await.expect("start serving");

            let _client = if case.block_encode {
                let (mut client, server_stream) = UnixStream::pair().expect("unix socketpair");
                server_stream
                    .set_nonblocking(true)
                    .expect("set_nonblocking");
                serving.spawn_unix(server_stream, None);
                client
                    .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .expect("write request");
                started_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("blocking encoder started");
                Some(client)
            } else {
                None
            };

            let run_result = match case.run_err {
                Some(msg) => Err(anyhow::anyhow!(msg)),
                None => Ok(()),
            };
            let stop_start = Instant::now();
            let res = serving.stop(run_result, case.grace).await;
            let elapsed = stop_start.elapsed();
            let _ = release_tx.send(());

            match case.want_err_contains {
                None => assert!(res.is_ok(), "{}: res={res:?}", case.name),
                Some(needle) => {
                    let msg = format!("{:#}", res.expect_err(case.name));
                    assert!(msg.contains(needle), "{}: msg={msg}", case.name);
                }
            }
            assert!(
                elapsed < Duration::from_millis(500),
                "{}: stop took {elapsed:?}, expected bounded shutdown",
                case.name
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_closes_idle_keepalive_connections_immediately() {
        use std::io::Read as _;

        struct OkMw;
        impl Middleware for OkMw {
            fn phases(&self) -> Phases {
                Phases::REQUEST
            }
            fn on_request<'a>(&'a self, _req: &'a mut RequestCtx) -> RequestStep<'a> {
                RequestStep::Async(Box::pin(async {
                    Some(ShortResponse::full(
                        ResponseHead::new(200),
                        Bytes::from_static(b"ok"),
                    ))
                }))
            }
        }

        let (_queue, intake) = PoolQueue::new();
        let middleware: Vec<Arc<dyn Middleware>> = vec![Arc::new(OkMw)];
        let config = Config {
            listen: ListenAddr::Unix(PathBuf::from("test.sock")),
            server_name: "localhost".to_owned(),
            server_port: 80,
            max_body_size: 1024 * 1024,
            superglobals: false,
            write_timeout: Duration::from_secs(5),
            keepalive_timeout: Duration::from_secs(5),
            tls: None,
            middleware: MiddlewareChain::new(middleware),
            uploads: None,
            sendfile_root: Some(PathBuf::from(".")),
        };
        let mut builder = http1::Builder::new();
        builder
            .keep_alive(true)
            .auto_date_header(true)
            .writev(true)
            .max_buf_size(MAX_HEADER_BYTES)
            .max_header_size(MAX_HEADER_BYTES)
            .header_read_timeout(None);
        let shared = Arc::new(Shared {
            builder,
            tracer: None,
            sampler_hint: SamplerHint::NeverRecord,
            closing: AtomicBool::new(false),
            cfg: config,
            intake,
        });
        let StartedServing { serving, .. } = Serving::start(shared).await.expect("start serving");

        // Fresh idle connection (never sent a request).
        let (mut fresh_client, fresh_server) = UnixStream::pair().expect("unix socketpair");
        fresh_client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("fresh timeout");
        fresh_server.set_nonblocking(true).expect("nonblocking");
        serving.spawn_unix(fresh_server, None);

        // Keep-alive idle connection (completed one exchange and parked).
        let (mut used_client, used_server) = UnixStream::pair().expect("unix socketpair");
        used_server.set_nonblocking(true).expect("nonblocking");
        serving.spawn_unix(used_server, None);
        used_client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("write request");
        used_client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut buf = [0u8; 256];
        let n = used_client.read(&mut buf).expect("read response");
        assert!(
            std::str::from_utf8(&buf[..n])
                .expect("utf8")
                .contains("200 OK"),
            "unexpected response"
        );

        let start = Instant::now();
        let res = serving.stop(Ok(()), Duration::from_secs(2)).await;
        let elapsed = start.elapsed();
        assert!(res.is_ok(), "stop failed: {res:?}");
        assert!(
            elapsed < Duration::from_millis(500),
            "idle connections stalled stop for {elapsed:?}"
        );
        assert_eq!(fresh_client.read(&mut buf).expect("fresh eof"), 0);
        assert_eq!(used_client.read(&mut buf).expect("used eof"), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_shard_exit_reports_first_closed_shard() {
        enum Action {
            KeepOpen,
            CloseBeforePoll(usize),
            CloseAfterPoll(usize),
        }
        struct Case {
            name: &'static str,
            shards: usize,
            action: Action,
            want_err: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "all receivers stay open",
                shards: 3,
                action: Action::KeepOpen,
                want_err: None,
            },
            Case {
                name: "single shard closes after wait parks",
                shards: 1,
                action: Action::CloseAfterPoll(0),
                want_err: Some("HTTP IO thread 0 exited while serving"),
            },
            Case {
                name: "shard 0 closes before wait starts",
                shards: 3,
                action: Action::CloseBeforePoll(0),
                want_err: Some("HTTP IO thread 0 exited while serving"),
            },
            Case {
                name: "shard 2 closes after wait parks",
                shards: 3,
                action: Action::CloseAfterPoll(2),
                want_err: Some("HTTP IO thread 2 exited while serving"),
            },
        ];

        for case in cases {
            let (exit_tx, mut exit_rx) = mpsc::unbounded_channel();
            let mut guards: Vec<Option<ShardExitGuard>> = (0..case.shards)
                .map(|id| {
                    Some(ShardExitGuard {
                        id,
                        tx: exit_tx.clone(),
                    })
                })
                .collect();
            drop(exit_tx);
            if let Action::CloseBeforePoll(i) = case.action {
                guards[i].take();
            }
            let mut wait = std::pin::pin!(wait_shard_exit(&mut exit_rx));
            let early = tokio::select! {
                biased;
                res = &mut wait => Some(res),
                () = async {
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                } => None,
            };
            let got = match case.action {
                Action::KeepOpen | Action::CloseBeforePoll(_) => early,
                Action::CloseAfterPoll(i) => {
                    assert!(early.is_none(), "{}: resolved early: {early:?}", case.name);
                    guards[i].take();
                    Some(wait.await)
                }
            };
            match (case.want_err, got) {
                (None, None) => {}
                (Some(needle), Some(Err(err))) => {
                    let msg = format!("{err:#}");
                    assert!(msg.contains(needle), "{}: msg={msg}", case.name);
                }
                (want, got) => panic!("{}: want={want:?}, got={got:?}", case.name),
            }
        }
    }

    #[test]
    fn shard_drain_wakes_waiters_reuses_dropped_slots_and_resolves_after_trigger() {
        use std::task::Wake;

        struct CountWake(AtomicUsize);

        impl Wake for CountWake {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn make_waker() -> (Arc<CountWake>, Waker) {
            let counter = Arc::new(CountWake(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            (counter, waker)
        }

        let drain = ShardDrain::new();
        let (c1, waker1) = make_waker();
        let (c1_next, waker1_next) = make_waker();
        let (c2, waker2) = make_waker();
        let (c3, waker3) = make_waker();
        let (c4, waker4) = make_waker();

        let mut w1 = std::pin::pin!(drain.wait());
        let mut w2 = Box::pin(drain.wait());
        let mut w3 = std::pin::pin!(drain.wait());
        assert_eq!(
            w1.as_mut().poll(&mut task::Context::from_waker(&waker1)),
            Poll::Pending
        );
        assert_eq!(
            w2.as_mut().poll(&mut task::Context::from_waker(&waker2)),
            Poll::Pending
        );
        assert_eq!(
            w3.as_mut().poll(&mut task::Context::from_waker(&waker3)),
            Poll::Pending
        );
        assert_eq!(drain.waiters.borrow().slots.len(), 3);
        assert!(drain.waiters.borrow().free.is_empty());

        // Drop a parked waiter and verify its slot is released and reused.
        drop(w2);
        assert!(drain.waiters.borrow().slots[1].is_none());
        assert_eq!(drain.waiters.borrow().free, [1]);

        let mut w4 = Box::pin(drain.wait());
        assert_eq!(
            w4.as_mut().poll(&mut task::Context::from_waker(&waker4)),
            Poll::Pending
        );
        assert_eq!(w4.slot, Some(1));
        assert_eq!(drain.waiters.borrow().slots.len(), 3);
        assert!(drain.waiters.borrow().free.is_empty());

        // Re-poll with the same waker and then replace it.
        assert_eq!(
            w1.as_mut().poll(&mut task::Context::from_waker(&waker1)),
            Poll::Pending
        );
        assert_eq!(
            w1.as_mut()
                .poll(&mut task::Context::from_waker(&waker1_next)),
            Poll::Pending
        );

        drain.trigger();
        assert!(drain.waiters.borrow().slots.is_empty());
        assert!(drain.waiters.borrow().free.is_empty());
        assert_eq!(c1.0.load(Ordering::Relaxed), 0);
        assert_eq!(c1_next.0.load(Ordering::Relaxed), 1);
        assert_eq!(c2.0.load(Ordering::Relaxed), 0);
        assert_eq!(c3.0.load(Ordering::Relaxed), 1);
        assert_eq!(c4.0.load(Ordering::Relaxed), 1);

        // Drop one triggered waiter before re-polling it.
        drop(w4);
        assert_eq!(
            w1.as_mut()
                .poll(&mut task::Context::from_waker(&waker1_next)),
            Poll::Ready(())
        );
        assert_eq!(
            w3.as_mut().poll(&mut task::Context::from_waker(&waker3)),
            Poll::Ready(())
        );

        // Triggering again is a no-op.
        drain.trigger();
        assert_eq!(c1_next.0.load(Ordering::Relaxed), 1);
        assert_eq!(c3.0.load(Ordering::Relaxed), 1);

        // A waiter created after trigger resolves immediately without allocating a slot.
        let mut w5 = std::pin::pin!(drain.wait());
        let (c5, waker5) = make_waker();
        assert_eq!(
            w5.as_mut().poll(&mut task::Context::from_waker(&waker5)),
            Poll::Ready(())
        );
        assert_eq!(w5.slot, None);
        assert_eq!(c5.0.load(Ordering::Relaxed), 0);
        assert!(drain.waiters.borrow().slots.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn wait_shards_ready_propagates_startup_failures() {
        enum Outcome {
            Ok,
            BuildErr,
            Exited,
        }
        struct Case {
            name: &'static str,
            shards: &'static [Outcome],
            want_err_contains: Option<&'static str>,
        }
        let cases = [
            Case {
                name: "all shards ready returns Ok",
                shards: &[Outcome::Ok, Outcome::Ok],
                want_err_contains: None,
            },
            Case {
                name: "shard runtime build error returns Err with shard index",
                shards: &[Outcome::Ok, Outcome::BuildErr],
                want_err_contains: Some("starting HTTP IO runtime 1"),
            },
            Case {
                name: "shard exiting before signaling returns Err with shard index",
                shards: &[Outcome::Exited, Outcome::Ok],
                want_err_contains: Some("HTTP IO thread 0 exited during startup"),
            },
        ];

        for case in cases {
            let mut rxs = Vec::with_capacity(case.shards.len());
            for outcome in case.shards {
                let (tx, rx) = oneshot::channel();
                match outcome {
                    Outcome::Ok => tx.send(Ok(())).unwrap(),
                    Outcome::BuildErr => tx
                        .send(Err(io::Error::from_raw_os_error(libc::EMFILE)))
                        .unwrap(),
                    Outcome::Exited => drop(tx),
                }
                rxs.push(rx);
            }
            let got = wait_shards_ready(rxs).await;
            match case.want_err_contains {
                None => assert!(got.is_ok(), "{}: got={got:?}", case.name),
                Some(needle) => {
                    let msg = format!("{:#}", got.expect_err(case.name));
                    assert!(msg.contains(needle), "{}: msg={msg}", case.name);
                }
            }
        }
    }
}
