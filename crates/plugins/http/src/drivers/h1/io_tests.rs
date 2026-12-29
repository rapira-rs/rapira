use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::middleware::{MiddlewareChain, PeerAddr, ResponseHead};
use bytes::Bytes;
use http::{Extensions, Request as HttpRequest, StatusCode};
use http_body::Body as _;
use hyper::rt::{Read, ReadBuf, Write};
use rapira_otel::opentelemetry::trace::{Status, TracerProvider as _};
use rapira_otel::opentelemetry::{InstrumentationScope, Value};
use rapira_otel::opentelemetry_sdk::error::OTelSdkResult;
use rapira_otel::opentelemetry_sdk::trace::{
    Sampler, SdkTracer, SdkTracerProvider, SpanData, SpanExporter,
};
use tokio::sync::mpsc;

use super::*;
use crate::responder::{
    Chunk, HttpResponder, ResponseSlot, Start, WireProtocol, build_php_response,
};

fn poll_read_once<S: AsyncRead + Unpin>(
    io: &mut TimedIo<S>,
    cx: &mut Context<'_>,
) -> Poll<io::Result<usize>> {
    let mut storage = [0u8; 64];
    let mut rb = ReadBuf::new(&mut storage);
    match Pin::new(io).poll_read(cx, rb.unfilled()) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(Ok(())) => Poll::Ready(Ok(rb.filled().len())),
        Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn timed_io_keepalive_and_write_timeouts() {
    enum Scenario {
        ReadHeadTimesOut,
        InRequestExemptFromKeepalive,
        BufferedFlushExemptFromKeepalive,
        KeepaliveSlackDefersToExactDeadline,
        WriteStallTimesOutAndCancelsPending,
        FlushSucceedsThenWriteErrCancels,
    }
    struct Case {
        name: &'static str,
        scenario: Scenario,
    }
    let cases = [
        Case {
            name: "idle ReadHead times out after keepalive_timeout",
            scenario: Scenario::ReadHeadTimesOut,
        },
        Case {
            name: "InRequest poll_read does not fire keepalive timeout",
            scenario: Scenario::InRequestExemptFromKeepalive,
        },
        Case {
            name: "buffered response awaiting flush does not fire keepalive timeout",
            scenario: Scenario::BufferedFlushExemptFromKeepalive,
        },
        Case {
            name: "busy keepalive within slack re-arms exact deadline without premature timeout",
            scenario: Scenario::KeepaliveSlackDefersToExactDeadline,
        },
        Case {
            name: "write stall past write_timeout returns TimedOut and cancels armed slot",
            scenario: Scenario::WriteStallTimesOutAndCancelsPending,
        },
        Case {
            name: "flush marks armed slot done while closed-peer write error cancels armed slot",
            scenario: Scenario::FlushSucceedsThenWriteErrCancels,
        },
    ];

    let mut cx = Context::from_waker(Waker::noop());
    for case in cases {
        let phase = ConnPhase::new(Rc::default());
        let (server, peer) = tokio::io::duplex(16);
        let mut io = TimedIo::new(
            server,
            Rc::clone(&phase),
            Duration::from_secs(1),
            Duration::from_millis(200),
        );

        match case.scenario {
            Scenario::ReadHeadTimesOut => {
                let _peer = peer;
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
                tokio::time::advance(Duration::from_millis(999)).await;
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
                tokio::time::advance(Duration::from_millis(2)).await;
                match poll_read_once(&mut io, &mut cx) {
                    Poll::Ready(Err(e)) => {
                        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{}", case.name)
                    }
                    other => panic!("{}: expected TimedOut, got {other:?}", case.name),
                }
            }
            Scenario::InRequestExemptFromKeepalive => {
                let _peer = peer;
                phase.enter_request();
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
                tokio::time::advance(Duration::from_secs(5)).await;
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
            }
            Scenario::BufferedFlushExemptFromKeepalive => {
                let _peer = peer;
                let mut scope = RequestScope::new(Rc::clone(&phase));
                let _tx = HttpResponder::with_slot(scope.response_slot(), false);
                let mut head = ResponseHead::new(200);
                head.known_len = Some(5);
                let resp = build_php_response(
                    &MiddlewareChain::new(Vec::new()),
                    WireProtocol::Http1,
                    false,
                    false,
                    &Extensions::new(),
                    Start::Complete {
                        head,
                        body: Bytes::from_static(b"hello"),
                        truncated: false,
                        needs_hop_strip: false,
                        trailers: None,
                    },
                )
                .await
                .unwrap();
                let tracked = scope.track(resp);
                // hyper drops TrackBody as soon as is_end_stream() is true, before poll_flush completes.
                assert!(!drain_track(tracked.into_body()), "{}", case.name);
                assert_eq!(phase.current().phase, IoPhase::InRequest, "{}", case.name);

                tokio::time::advance(Duration::from_secs(5)).await;
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}: keepalive timeout must not fire before flush completes",
                    case.name
                );

                assert!(
                    matches!(Pin::new(&mut io).poll_flush(&mut cx), Poll::Ready(Ok(()))),
                    "{}",
                    case.name
                );
                assert_eq!(phase.current().phase, IoPhase::ReadHead, "{}", case.name);

                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
                tokio::time::advance(Duration::from_secs(1)).await;
                match poll_read_once(&mut io, &mut cx) {
                    Poll::Ready(Err(e)) => {
                        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{}", case.name)
                    }
                    other => panic!(
                        "{}: expected TimedOut after flush, got {other:?}",
                        case.name
                    ),
                }
            }
            Scenario::KeepaliveSlackDefersToExactDeadline => {
                let _peer = peer;
                // Arm initial timer at t=0 (deadline t=1000ms, slack=250ms).
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
                tokio::time::advance(Duration::from_millis(100)).await;
                phase.enter_request();
                phase.leave_request(&mut phase.state.borrow_mut());
                // At t=100ms, target is t=1100ms (within 250ms slack of t=1000ms), so sleep keeps t=1000ms.
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
                // At t=1000ms, initial sleep expires; TimedIo must re-arm to exact t=1100ms and stay Pending.
                tokio::time::advance(Duration::from_millis(900)).await;
                assert!(
                    poll_read_once(&mut io, &mut cx).is_pending(),
                    "{}",
                    case.name
                );
                // At t=1100ms, exact deadline expires.
                tokio::time::advance(Duration::from_millis(100)).await;
                match poll_read_once(&mut io, &mut cx) {
                    Poll::Ready(Err(e)) => {
                        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{}", case.name)
                    }
                    other => panic!("{}: expected TimedOut, got {other:?}", case.name),
                }
            }
            Scenario::WriteStallTimesOutAndCancelsPending => {
                let _peer = peer;
                let slot = ResponseSlot::new();
                phase.enter_request();
                phase.arm_flush(PendingFlush {
                    slot: Some(Arc::clone(&slot)),
                    span: None,
                });
                // Fill the 16-byte duplex buffer first.
                let first = Pin::new(&mut io).poll_write(&mut cx, &[b'a'; 16]);
                assert!(matches!(first, Poll::Ready(Ok(16))), "{}", case.name);
                // Next write stalls and arms write_timeout (200ms).
                assert!(
                    Pin::new(&mut io).poll_write(&mut cx, b"more").is_pending(),
                    "{}",
                    case.name
                );
                tokio::time::advance(Duration::from_millis(200)).await;
                match Pin::new(&mut io).poll_write(&mut cx, b"more") {
                    Poll::Ready(Err(e)) => {
                        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{}", case.name)
                    }
                    other => panic!("{}: expected TimedOut, got {other:?}", case.name),
                }
                assert!(slot.is_cancelled(), "{}", case.name);
            }
            Scenario::FlushSucceedsThenWriteErrCancels => {
                let slot_ok = ResponseSlot::new();
                phase.enter_request();
                phase.arm_flush(PendingFlush {
                    slot: Some(Arc::clone(&slot_ok)),
                    span: None,
                });
                assert!(
                    matches!(Pin::new(&mut io).poll_flush(&mut cx), Poll::Ready(Ok(()))),
                    "{}",
                    case.name
                );
                assert!(
                    !slot_ok.is_cancelled(),
                    "{}: a successful flush must not cancel the slot",
                    case.name
                );

                // Drop peer so write errors with BrokenPipe and cancels the newly armed slot.
                drop(peer);
                let slot_err = ResponseSlot::new();
                phase.enter_request();
                phase.arm_flush(PendingFlush {
                    slot: Some(Arc::clone(&slot_err)),
                    span: None,
                });
                assert!(
                    matches!(
                        Pin::new(&mut io).poll_write(&mut cx, b"x"),
                        Poll::Ready(Err(_))
                    ),
                    "{}",
                    case.name
                );
                assert!(slot_err.is_cancelled(), "{}", case.name);
            }
        }
    }
}

fn drain_track(mut body: TrackBody<ResponseBody>) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    let mut pendings = 0usize;
    loop {
        match Pin::new(&mut body).poll_frame(&mut cx) {
            Poll::Ready(Some(Ok(_))) => {
                // Mirror hyper HTTP/1.1: stop polling once `is_end_stream()` flips true.
                if body.is_end_stream() {
                    return false;
                }
            }
            Poll::Ready(Some(Err(_))) => return true,
            Poll::Ready(None) => return false,
            Poll::Pending => {
                pendings += 1;
                assert!(pendings <= 4, "TrackBody stalled");
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn track_body_and_request_scope_lifecycle() {
    enum Kind {
        Empty,
        Once,
        StreamExactLen,
        StreamEndClean,
        StreamAbort,
        Refuse500,
        DropMidWaitStart,
    }
    struct Case {
        name: &'static str,
        kind: Kind,
        want_aborted: bool,
        want_armed_on_phase: bool,
        want_cancelled_without_flush: bool,
    }
    let cases = [
        Case {
            name: "Empty body arms ConnPhase at construction",
            kind: Kind::Empty,
            want_aborted: false,
            want_armed_on_phase: true,
            want_cancelled_without_flush: false,
        },
        Case {
            name: "Once body arms ConnPhase on final frame without extra poll",
            kind: Kind::Once,
            want_aborted: false,
            want_armed_on_phase: true,
            want_cancelled_without_flush: false,
        },
        Case {
            name: "Stream reaching declared_len arms ConnPhase on final frame",
            kind: Kind::StreamExactLen,
            want_aborted: false,
            want_armed_on_phase: true,
            want_cancelled_without_flush: false,
        },
        Case {
            name: "Stream ending on clean Chunk::End arms ConnPhase",
            kind: Kind::StreamEndClean,
            want_aborted: false,
            want_armed_on_phase: true,
            want_cancelled_without_flush: false,
        },
        Case {
            name: "Stream abort cancels slot immediately and never arms ConnPhase",
            kind: Kind::StreamAbort,
            want_aborted: true,
            want_armed_on_phase: false,
            want_cancelled_without_flush: true,
        },
        Case {
            name: "RequestScope::refuse releases its slot without arming ConnPhase",
            kind: Kind::Refuse500,
            want_aborted: false,
            want_armed_on_phase: false,
            want_cancelled_without_flush: false,
        },
        Case {
            name: "dropping RequestScope while awaiting Start closes receiver and cancels slot",
            kind: Kind::DropMidWaitStart,
            want_aborted: false,
            want_armed_on_phase: false,
            want_cancelled_without_flush: true,
        },
    ];

    let chain = MiddlewareChain::new(Vec::new());
    let ext = Extensions::new();
    for case in cases {
        let phase = ConnPhase::new(Rc::default());
        let mut scope = RequestScope::new(Rc::clone(&phase));
        let slot = scope.response_slot();
        let mut tx = HttpResponder::with_slot(Arc::clone(&slot), false);

        if matches!(case.kind, Kind::DropMidWaitStart) {
            {
                let mut wait = std::pin::pin!(scope.wait_start());
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert!(
                    matches!(
                        std::future::Future::poll(wait.as_mut(), &mut cx),
                        Poll::Pending
                    ),
                    "{}: wait_start must register waker before drop",
                    case.name
                );
            }
            drop(scope);
            assert_eq!(phase.current().phase, IoPhase::ReadHead, "{}", case.name);
            assert!(slot.is_cancelled(), "{}", case.name);
            let mut head = ResponseHead::new(200);
            head.known_len = Some(4);
            assert!(
                tx.write_complete(head, b"late", false, None).is_err(),
                "{}: receiver must be closed on mid-wait drop",
                case.name
            );
            continue;
        }

        let tracked = match case.kind {
            Kind::Empty => {
                let res = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &ext,
                    Start::Complete {
                        head: ResponseHead::new(204),
                        body: Bytes::new(),
                        truncated: false,
                        needs_hop_strip: false,
                        trailers: None,
                    },
                )
                .await
                .unwrap();
                scope.track(res)
            }
            Kind::Once => {
                let mut head = ResponseHead::new(200);
                head.known_len = Some(5);
                let res = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &ext,
                    Start::Complete {
                        head,
                        body: Bytes::from_static(b"hello"),
                        truncated: false,
                        needs_hop_strip: false,
                        trailers: None,
                    },
                )
                .await
                .unwrap();
                scope.track(res)
            }
            Kind::StreamExactLen | Kind::StreamEndClean | Kind::StreamAbort => {
                let (chunk_tx, chunk_rx) = mpsc::channel(4);
                chunk_tx
                    .try_send(Chunk::Data(Bytes::from_static(b"hello")))
                    .unwrap();
                let cl = match case.kind {
                    Kind::StreamExactLen => {
                        chunk_tx.try_send(Chunk::End(None)).unwrap();
                        Some(5)
                    }
                    Kind::StreamEndClean => {
                        chunk_tx.try_send(Chunk::End(None)).unwrap();
                        None
                    }
                    Kind::StreamAbort => None,
                    _ => unreachable!(),
                };
                drop(chunk_tx);
                let mut head = ResponseHead::new(200);
                head.known_len = cl;
                let res = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &ext,
                    Start::Stream {
                        head,
                        rx: chunk_rx,
                        needs_hop_strip: false,
                    },
                )
                .await
                .unwrap();
                scope.track(res)
            }
            Kind::Refuse500 => scope.refuse(StatusCode::INTERNAL_SERVER_ERROR),
            Kind::DropMidWaitStart => unreachable!(),
        };

        let aborted = drain_track(tracked.into_body());
        assert_eq!(aborted, case.want_aborted, "{}", case.name);

        if case.want_aborted {
            assert_eq!(phase.current().phase, IoPhase::ReadHead, "{}", case.name);
        } else {
            assert_eq!(
                phase.current().phase,
                IoPhase::InRequest,
                "{}: phase must stay InRequest until flush completes",
                case.name
            );
        }

        if case.want_armed_on_phase {
            assert!(
                !slot.is_cancelled(),
                "{}: armed slot waits for socket flush or error",
                case.name
            );
            phase.cancel_pending("test", "test");
            assert!(
                slot.is_cancelled(),
                "{}: cancel_pending must cancel armed slot",
                case.name
            );
        } else {
            phase.cancel_pending("test", "test");
            assert_eq!(
                slot.is_cancelled(),
                case.want_cancelled_without_flush,
                "{}",
                case.name
            );
        }
        assert_eq!(phase.current().phase, IoPhase::ReadHead, "{}", case.name);
    }
}

#[derive(Clone, Debug)]
struct RecordingExporter {
    exported: Arc<Mutex<Vec<SpanData>>>,
}

impl RecordingExporter {
    fn new() -> Self {
        Self {
            exported: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl SpanExporter for RecordingExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.exported.lock().unwrap().extend(batch);
        Ok(())
    }
}

fn recording_tracer() -> (SdkTracerProvider, SdkTracer, Arc<Mutex<Vec<SpanData>>>) {
    let exporter = RecordingExporter::new();
    let exported = Arc::clone(&exporter.exported);
    let provider = SdkTracerProvider::builder()
        .with_sampler(Sampler::AlwaysOn)
        .with_simple_exporter(exporter)
        .build();
    let tracer = provider.tracer_with_scope(InstrumentationScope::builder("rapira-test").build());
    (provider, tracer, exported)
}

fn test_http_span(tracer: &SdkTracer) -> crate::otel::HttpSpan {
    let (mut parts, ()) = HttpRequest::builder()
        .method("GET")
        .uri("/test")
        .body(())
        .unwrap()
        .into_parts();
    let conn_cache = crate::otel::ConnCache::default();
    let info =
        crate::otel::ServerInfo::new("localhost", 8000, rapira_otel::SamplerHint::AlwaysRecord);
    crate::otel::start_request(
        tracer,
        &mut parts,
        false,
        &PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
        &conn_cache,
        &info,
    )
    .expect("AlwaysOn sampler must record")
}

fn span_str_attr(span: &SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .and_then(|kv| match &kv.value {
            Value::String(s) => Some(s.as_str().to_owned()),
            _ => None,
        })
}

fn span_i64_attr(span: &SpanData, key: &str) -> Option<i64> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .and_then(|kv| match kv.value {
            Value::I64(n) => Some(n),
            _ => None,
        })
}

async fn trigger_write_timeout<S: tokio::io::AsyncWrite + Unpin>(
    io: &mut TimedIo<S>,
    cx: &mut Context<'_>,
    name: &str,
) {
    assert!(
        matches!(
            Pin::new(&mut *io).poll_write(cx, &[b'a'; 16]),
            Poll::Ready(Ok(16))
        ),
        "{name}"
    );
    assert!(
        Pin::new(&mut *io).poll_write(cx, b"more").is_pending(),
        "{name}"
    );
    tokio::time::advance(Duration::from_millis(200)).await;
    assert!(
        matches!(Pin::new(io).poll_write(cx, b"more"), Poll::Ready(Err(_))),
        "{name}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn http_span_lifecycle_records_flush_abort_and_write_failures() {
    enum Scenario {
        CompleteFlushOk,
        BufferedWriteTimeout,
        HeaderWriteTimeout,
        StreamWriteTimeout,
        StreamWriteError,
        StreamWriteTimeoutThenError,
        StreamAbort200,
        StreamAbort500,
        Refuse500FlushOk,
        DropMidWaitStart,
    }
    struct Case {
        name: &'static str,
        scenario: Scenario,
        want_status_code: Option<i64>,
        want_error_type: Option<&'static str>,
        want_status_msg: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "complete response flushed cleanly ends span without error",
            scenario: Scenario::CompleteFlushOk,
            want_status_code: Some(200),
            want_error_type: None,
            want_status_msg: None,
        },
        Case {
            name: "headers time out before the first buffered frame",
            scenario: Scenario::HeaderWriteTimeout,
            want_status_code: Some(200),
            want_error_type: Some("write_timeout"),
            want_status_msg: Some("write timeout"),
        },
        Case {
            name: "buffered response write timeout aborts armed span with write_timeout",
            scenario: Scenario::BufferedWriteTimeout,
            want_status_code: Some(200),
            want_error_type: Some("write_timeout"),
            want_status_msg: Some("write timeout"),
        },
        Case {
            name: "streaming response write timeout aborts TrackBody span with write_timeout",
            scenario: Scenario::StreamWriteTimeout,
            want_status_code: Some(200),
            want_error_type: Some("write_timeout"),
            want_status_msg: Some("write timeout"),
        },
        Case {
            name: "streaming response write error aborts TrackBody span with response_write_error",
            scenario: Scenario::StreamWriteError,
            want_status_code: Some(200),
            want_error_type: Some("response_write_error"),
            want_status_msg: Some("response write error"),
        },
        Case {
            name: "streaming response write timeout ignores secondary write error",
            scenario: Scenario::StreamWriteTimeoutThenError,
            want_status_code: Some(200),
            want_error_type: Some("write_timeout"),
            want_status_msg: Some("write timeout"),
        },
        Case {
            name: "stream abort records stream_aborted on 200",
            scenario: Scenario::StreamAbort200,
            want_status_code: Some(200),
            want_error_type: Some("stream_aborted"),
            want_status_msg: Some("stream aborted"),
        },
        Case {
            name: "500 streaming response keeps 500 error.type on stream abort",
            scenario: Scenario::StreamAbort500,
            want_status_code: Some(500),
            want_error_type: Some("500"),
            want_status_msg: Some(""),
        },
        Case {
            name: "refuse 500 records 500 error on flush",
            scenario: Scenario::Refuse500FlushOk,
            want_status_code: Some(500),
            want_error_type: Some("500"),
            want_status_msg: Some(""),
        },
        Case {
            name: "drop mid wait_start records client_disconnected",
            scenario: Scenario::DropMidWaitStart,
            want_status_code: None,
            want_error_type: Some("client_disconnected"),
            want_status_msg: Some("client disconnected"),
        },
    ];

    let chain = MiddlewareChain::new(Vec::new());
    let ext = Extensions::new();
    let mut cx = Context::from_waker(Waker::noop());

    for case in cases {
        let (provider, tracer, exported) = recording_tracer();
        let phase = ConnPhase::new(Rc::default());
        let (server, peer) = tokio::io::duplex(16);
        let mut io = TimedIo::new(
            server,
            Rc::clone(&phase),
            Duration::from_secs(1),
            Duration::from_millis(200),
        );
        let mut scope = RequestScope::new(Rc::clone(&phase));
        let _tx = HttpResponder::with_slot(scope.response_slot(), false);
        scope.attach_span(test_http_span(&tracer));

        match case.scenario {
            Scenario::CompleteFlushOk
            | Scenario::BufferedWriteTimeout
            | Scenario::HeaderWriteTimeout => {
                let _peer = peer;
                let mut head = ResponseHead::new(200);
                head.known_len = Some(5);
                let resp = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &ext,
                    Start::Complete {
                        head,
                        body: Bytes::from_static(b"hello"),
                        truncated: false,
                        needs_hop_strip: false,
                        trailers: None,
                    },
                )
                .await
                .unwrap();
                let tracked = scope.track(resp);
                if matches!(case.scenario, Scenario::HeaderWriteTimeout) {
                    trigger_write_timeout(&mut io, &mut cx, case.name).await;
                    drop(tracked);
                } else if matches!(case.scenario, Scenario::CompleteFlushOk) {
                    assert!(!drain_track(tracked.into_body()), "{}", case.name);
                    assert!(
                        matches!(Pin::new(&mut io).poll_flush(&mut cx), Poll::Ready(Ok(()))),
                        "{}",
                        case.name
                    );
                } else {
                    assert!(!drain_track(tracked.into_body()), "{}", case.name);
                    trigger_write_timeout(&mut io, &mut cx, case.name).await;
                }
            }
            Scenario::StreamWriteTimeout
            | Scenario::StreamWriteError
            | Scenario::StreamWriteTimeoutThenError => {
                let (chunk_tx, chunk_rx) = mpsc::channel(4);
                let resp = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &ext,
                    Start::Stream {
                        head: ResponseHead::new(200),
                        rx: chunk_rx,
                        needs_hop_strip: false,
                    },
                )
                .await
                .unwrap();
                let tracked = scope.track(resp);
                match case.scenario {
                    Scenario::StreamWriteTimeout => {
                        let _peer = peer;
                        trigger_write_timeout(&mut io, &mut cx, case.name).await;
                    }
                    Scenario::StreamWriteError => {
                        drop(peer);
                        assert!(
                            matches!(
                                Pin::new(&mut io).poll_write(&mut cx, b"x"),
                                Poll::Ready(Err(_))
                            ),
                            "{}",
                            case.name
                        );
                    }
                    Scenario::StreamWriteTimeoutThenError => {
                        trigger_write_timeout(&mut io, &mut cx, case.name).await;
                        drop(peer);
                        assert!(
                            matches!(
                                Pin::new(&mut io).poll_write(&mut cx, b"x"),
                                Poll::Ready(Err(_))
                            ),
                            "{}",
                            case.name
                        );
                    }
                    _ => unreachable!(),
                }
                drop(tracked);
                drop(chunk_tx);
            }
            Scenario::StreamAbort200 | Scenario::StreamAbort500 => {
                let status = if matches!(case.scenario, Scenario::StreamAbort500) {
                    500
                } else {
                    200
                };
                let (chunk_tx, chunk_rx) = mpsc::channel(4);
                chunk_tx
                    .try_send(Chunk::Data(Bytes::from_static(b"hello")))
                    .unwrap();
                drop(chunk_tx);
                let resp = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &ext,
                    Start::Stream {
                        head: ResponseHead::new(status),
                        rx: chunk_rx,
                        needs_hop_strip: false,
                    },
                )
                .await
                .unwrap();
                let tracked = scope.track(resp);
                assert!(drain_track(tracked.into_body()), "{}", case.name);
            }
            Scenario::Refuse500FlushOk => {
                let _peer = peer;
                let tracked = scope.refuse(StatusCode::INTERNAL_SERVER_ERROR);
                assert!(!drain_track(tracked.into_body()), "{}", case.name);
                assert!(
                    matches!(Pin::new(&mut io).poll_flush(&mut cx), Poll::Ready(Ok(()))),
                    "{}",
                    case.name
                );
            }
            Scenario::DropMidWaitStart => {
                drop(scope);
            }
        }

        drop(io);
        drop(phase);
        let _ = provider.shutdown();

        let spans = exported.lock().unwrap();
        assert_eq!(spans.len(), 1, "{}", case.name);
        let span = &spans[0];
        assert_eq!(
            span_i64_attr(span, "http.response.status_code"),
            case.want_status_code,
            "{}",
            case.name
        );
        assert_eq!(
            span_str_attr(span, "error.type").as_deref(),
            case.want_error_type,
            "{}",
            case.name
        );
        match (case.want_status_msg, &span.status) {
            (None, Status::Unset) => {}
            (Some(want), Status::Error { description }) => {
                assert_eq!(description.as_ref(), want, "{}", case.name);
            }
            other => panic!("{}: unexpected span status {other:?}", case.name),
        }
    }
}

struct ControlledShutdown {
    steps: std::collections::VecDeque<Poll<io::Result<()>>>,
}

impl AsyncRead for ControlledShutdown {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

impl AsyncWrite for ControlledShutdown {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .steps
            .pop_front()
            .unwrap_or(Poll::Ready(Ok(())))
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn timed_io_shutdown_enforces_write_timeout_and_resets_timer() {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);

    // Scenario 1: stalled poll_shutdown returns TimedOut and cancels pending flush.
    let (_provider, tracer, exported) = recording_tracer();
    let inflight = Rc::new(Cell::new(0));
    let phase = ConnPhase::new(Rc::clone(&inflight));
    phase.enter_request();
    phase.arm_flush(PendingFlush {
        slot: None,
        span: Some(Box::new(test_http_span(&tracer))),
    });
    let mut io = TimedIo::new(
        ControlledShutdown {
            steps: [Poll::Pending, Poll::Pending, Poll::Pending].into(),
        },
        Rc::clone(&phase),
        Duration::from_secs(60),
        Duration::from_millis(100),
    );
    assert!(Pin::new(&mut io).poll_shutdown(&mut cx).is_pending());
    tokio::time::advance(Duration::from_millis(99)).await;
    assert!(Pin::new(&mut io).poll_shutdown(&mut cx).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    match Pin::new(&mut io).poll_shutdown(&mut cx) {
        Poll::Ready(Err(err)) => assert_eq!(err.kind(), io::ErrorKind::TimedOut),
        other => panic!("expected TimedOut from stalled poll_shutdown, got {other:?}"),
    }
    assert_eq!(inflight.get(), 0);
    assert_eq!(
        span_str_attr(&exported.lock().unwrap()[0], "error.type").as_deref(),
        Some("write_timeout")
    );

    // Scenario 2: Ready(Ok(())) clears write_armed so a later stall gets a full window.
    let phase_ok = ConnPhase::new(Rc::new(Cell::new(0)));
    let mut io_ok = TimedIo::new(
        ControlledShutdown {
            steps: [
                Poll::Pending,
                Poll::Ready(Ok(())),
                Poll::Pending,
                Poll::Pending,
                Poll::Pending,
            ]
            .into(),
        },
        phase_ok,
        Duration::from_secs(60),
        Duration::from_millis(100),
    );
    assert!(Pin::new(&mut io_ok).poll_shutdown(&mut cx).is_pending());
    tokio::time::advance(Duration::from_millis(80)).await;
    assert!(matches!(
        Pin::new(&mut io_ok).poll_shutdown(&mut cx),
        Poll::Ready(Ok(()))
    ));
    assert!(Pin::new(&mut io_ok).poll_shutdown(&mut cx).is_pending());
    tokio::time::advance(Duration::from_millis(50)).await;
    assert!(
        Pin::new(&mut io_ok).poll_shutdown(&mut cx).is_pending(),
        "timer must reset after Ready(Ok(()))"
    );
    tokio::time::advance(Duration::from_millis(50)).await;
    match Pin::new(&mut io_ok).poll_shutdown(&mut cx) {
        Poll::Ready(Err(err)) => assert_eq!(err.kind(), io::ErrorKind::TimedOut),
        other => panic!("expected TimedOut after full reset window, got {other:?}"),
    }

    // Scenario 3: Ready(Err(_)) cancels pending flush with response_write_error.
    let (_provider_err, tracer_err, exported_err) = recording_tracer();
    let inflight_err = Rc::new(Cell::new(0));
    let phase_err = ConnPhase::new(Rc::clone(&inflight_err));
    phase_err.enter_request();
    phase_err.arm_flush(PendingFlush {
        slot: None,
        span: Some(Box::new(test_http_span(&tracer_err))),
    });
    let mut io_err = TimedIo::new(
        ControlledShutdown {
            steps: [Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)))].into(),
        },
        phase_err,
        Duration::from_secs(60),
        Duration::from_millis(100),
    );
    assert!(matches!(
        Pin::new(&mut io_err).poll_shutdown(&mut cx),
        Poll::Ready(Err(_))
    ));
    assert_eq!(inflight_err.get(), 0);
    let spans_err = exported_err.lock().unwrap();
    assert_eq!(
        span_str_attr(&spans_err[0], "error.type").as_deref(),
        Some("response_write_error")
    );
}
