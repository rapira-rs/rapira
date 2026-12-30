use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use crate::middleware::{
    BodyEncoder, BodyStream, FlushMode, Middleware, MiddlewareChain, Peer, PeerAddr, Phases,
    RequestCtx, ResponseHead, ShortResponse,
};
use bytes::Bytes;
use http::header::{ACCEPT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderValue};
use http::{Extensions, HeaderMap, Method, StatusCode, Uri, Version};
use http_body::Body as _;
use tokio::sync::mpsc;

use super::slot::Chunk;
use super::*;

struct CountWaker(AtomicUsize);

impl Wake for CountWaker {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn count_waker() -> (Arc<CountWaker>, Waker) {
    let counter = Arc::new(CountWaker(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::clone(&counter));
    (counter, waker)
}

#[derive(Default)]
struct DrainedBody {
    bytes: Vec<u8>,
    trailers: Option<HeaderMap>,
    aborted: bool,
    pending_polls: usize,
}

fn drain_body(mut body: ResponseBody) -> DrainedBody {
    let mut cx = Context::from_waker(Waker::noop());
    let mut result = DrainedBody::default();
    loop {
        match Pin::new(&mut body).poll_frame(&mut cx) {
            Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                Ok(data) => result.bytes.extend_from_slice(&data),
                Err(frame) => {
                    if let Ok(trailers) = frame.into_trailers() {
                        result.trailers = Some(trailers);
                    }
                }
            },
            Poll::Ready(Some(Err(_))) => {
                result.aborted = true;
                return result;
            }
            Poll::Ready(None) => return result,
            Poll::Pending => {
                result.pending_polls += 1;
                assert!(result.pending_polls <= 4, "body stalled in drain_body");
            }
        }
    }
}

#[test]
fn response_slot_interleavings() {
    enum Action {
        SendBeforePoll,
        PollThenSend,
        PollTwiceWithNewWakerThenSend,
        CloseSenderBeforePoll,
        PollThenCloseSender,
        CloseReceiverBeforeSend,
        PollThenCloseReceiverBeforeSend,
        SendThenCloseReceiver,
    }
    struct Case {
        name: &'static str,
        action: Action,
        want_wakes: usize,
    }
    let cases = [
        Case {
            name: "send before poll resolves without waking",
            action: Action::SendBeforePoll,
            want_wakes: 0,
        },
        Case {
            name: "poll before send registers waker and wakes once",
            action: Action::PollThenSend,
            want_wakes: 1,
        },
        Case {
            name: "second poll replaces waker and wakes only the latest",
            action: Action::PollTwiceWithNewWakerThenSend,
            want_wakes: 1,
        },
        Case {
            name: "close sender before poll returns Err without waking",
            action: Action::CloseSenderBeforePoll,
            want_wakes: 0,
        },
        Case {
            name: "close sender after poll wakes receiver and returns Err",
            action: Action::PollThenCloseSender,
            want_wakes: 1,
        },
        Case {
            name: "close receiver before send returns Err to sender",
            action: Action::CloseReceiverBeforeSend,
            want_wakes: 0,
        },
        Case {
            name: "poll then drop receiver before send returns Err without waking",
            action: Action::PollThenCloseReceiverBeforeSend,
            want_wakes: 0,
        },
        Case {
            name: "send then drop receiver reclaims payload cleanly",
            action: Action::SendThenCloseReceiver,
            want_wakes: 0,
        },
    ];

    for case in cases {
        let slot = ResponseSlot::new();
        let mut tx = HttpResponder::with_slot(Arc::clone(&slot), false);
        let (w1_cnt, w1) = count_waker();
        let mut cx1 = Context::from_waker(&w1);
        match case.action {
            Action::SendBeforePoll => {
                tx.send_error(200);
                let res = slot.poll_recv(&mut cx1);
                assert!(
                    matches!(res, Poll::Ready(Ok(Start::Error(200)))),
                    "{}",
                    case.name
                );
                assert_eq!(
                    w1_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
            }
            Action::PollThenSend => {
                assert!(slot.poll_recv(&mut cx1).is_pending(), "{}", case.name);
                tx.send_error(201);
                assert_eq!(
                    w1_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
                let res = slot.poll_recv(&mut cx1);
                assert!(
                    matches!(res, Poll::Ready(Ok(Start::Error(201)))),
                    "{}",
                    case.name
                );
            }
            Action::PollTwiceWithNewWakerThenSend => {
                assert!(slot.poll_recv(&mut cx1).is_pending(), "{}", case.name);
                let (w2_cnt, w2) = count_waker();
                let mut cx2 = Context::from_waker(&w2);
                assert!(slot.poll_recv(&mut cx2).is_pending(), "{}", case.name);
                tx.send_error(202);
                assert_eq!(w1_cnt.0.load(Ordering::Relaxed), 0, "{}", case.name);
                assert_eq!(
                    w2_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
                let res = slot.poll_recv(&mut cx2);
                assert!(
                    matches!(res, Poll::Ready(Ok(Start::Error(202)))),
                    "{}",
                    case.name
                );
            }
            Action::CloseSenderBeforePoll => {
                drop(tx);
                let res = slot.poll_recv(&mut cx1);
                assert!(matches!(res, Poll::Ready(Err(()))), "{}", case.name);
                assert_eq!(
                    w1_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
            }
            Action::PollThenCloseSender => {
                assert!(slot.poll_recv(&mut cx1).is_pending(), "{}", case.name);
                drop(tx);
                assert_eq!(
                    w1_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
                let res = slot.poll_recv(&mut cx1);
                assert!(matches!(res, Poll::Ready(Err(()))), "{}", case.name);
            }
            Action::CloseReceiverBeforeSend => {
                slot.close_receiver();
                assert!(tx.send_start(Start::Error(200)).is_err(), "{}", case.name);
                assert_eq!(
                    w1_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
            }
            Action::PollThenCloseReceiverBeforeSend => {
                assert!(slot.poll_recv(&mut cx1).is_pending(), "{}", case.name);
                slot.close_receiver();
                assert!(tx.send_start(Start::Error(200)).is_err(), "{}", case.name);
                assert_eq!(
                    w1_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
            }
            Action::SendThenCloseReceiver => {
                assert!(tx.send_start(Start::Error(200)).is_ok(), "{}", case.name);
                slot.close_receiver();
                assert_eq!(
                    w1_cnt.0.load(Ordering::Relaxed),
                    case.want_wakes,
                    "{}",
                    case.name
                );
            }
        }
    }
}

#[test]
fn response_slot_cross_thread_stress() {
    const ITERS: u16 = if cfg!(miri) { 32 } else { 1000 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    for i in 0..ITERS {
        let slot = ResponseSlot::new();
        let mut tx = HttpResponder::with_slot(Arc::clone(&slot), false);
        let status = 200 + (i % 100);
        let handle = std::thread::spawn(move || {
            tx.send_error(status);
        });
        let (w_cnt, waker) = count_waker();
        let mut cx = Context::from_waker(&waker);
        let got = loop {
            match slot.poll_recv(&mut cx) {
                Poll::Ready(res) => break res,
                Poll::Pending => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "response slot timed out on iteration {i}"
                    );
                    std::thread::yield_now();
                }
            }
        };
        handle.join().unwrap();
        assert!(matches!(got, Ok(Start::Error(code)) if code == status));
        assert!(w_cnt.0.load(Ordering::Relaxed) <= 1);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn compressed_declared_under_run_aborts() {
    struct Case {
        name: &'static str,
        stream: bool,
        declared_len: u64,
        body_len: usize,
        want_abort: bool,
    }
    let cases = [
        Case {
            name: "one-shot compressed body shorter than content-length aborts",
            stream: false,
            declared_len: 100,
            body_len: 50,
            want_abort: true,
        },
        Case {
            name: "streamed compressed body shorter than content-length aborts",
            stream: true,
            declared_len: 100,
            body_len: 50,
            want_abort: true,
        },
        Case {
            name: "one-shot compressed body matching content-length completes",
            stream: false,
            declared_len: 100,
            body_len: 100,
            want_abort: false,
        },
        Case {
            name: "streamed compressed body matching content-length completes",
            stream: true,
            declared_len: 100,
            body_len: 100,
            want_abort: false,
        },
    ];

    let compress = Arc::new(crate::middleware::compress::Compress::new(
        crate::middleware::compress::resolve(crate::middleware::compress::Section {
            min_size: Some(16),
            ..Default::default()
        })
        .unwrap(),
    ));
    let chain = MiddlewareChain::new(vec![compress.clone() as Arc<dyn Middleware>]);

    let mut req_headers = HeaderMap::new();
    req_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
    let mut ctx = RequestCtx {
        method: Method::GET,
        uri: Uri::from_static("/"),
        version: Version::HTTP_11,
        headers: req_headers,
        peer: Peer {
            remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
            server: PeerAddr::Inet(([127, 0, 0, 1], 8000).into()),
            tls: None,
            received_at: 0.0,
        },
        extensions: Extensions::new(),
    };
    let _ = compress.on_request(&mut ctx);

    for case in cases {
        let mut head = ResponseHead::new(200);
        head.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        head.known_len = Some(case.declared_len);
        let start = if case.stream {
            let (tx, rx) = mpsc::channel(4);
            tx.try_send(Chunk::Data(Bytes::from(vec![b'x'; case.body_len])))
                .unwrap();
            tx.try_send(Chunk::End(None)).unwrap();
            Start::Stream {
                head,
                rx,
                needs_hop_strip: false,
            }
        } else {
            Start::Complete {
                head,
                body: Bytes::from(vec![b'x'; case.body_len]),
                truncated: false,
                needs_hop_strip: false,
                trailers: None,
            }
        };
        let resp = build_php_response(
            &chain,
            WireProtocol::Http1,
            false,
            false,
            &ctx.extensions,
            start,
        )
        .await
        .unwrap();
        assert_eq!(
            resp.headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "{}",
            case.name
        );
        let body = drain_body(resp.into_body());
        assert_eq!(body.aborted, case.want_abort, "{}", case.name);
    }
}

struct VecStream(Vec<io::Result<Bytes>>);

impl BodyStream for VecStream {
    fn poll_next_chunk(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Bytes>>> {
        Poll::Ready(self.0.try_remove(0))
    }
}

struct FailingEncoder {
    fail_write: bool,
    fail_finish: bool,
}

impl BodyEncoder for FailingEncoder {
    fn encode(&mut self, chunk: &[u8], mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()> {
        if !chunk.is_empty() {
            if self.fail_write {
                return Err(io::Error::other("encode write boom"));
            }
            out.extend_from_slice(chunk);
        }
        if mode == FlushMode::Finish && self.fail_finish {
            return Err(io::Error::other("encode finish boom"));
        }
        Ok(())
    }
}

struct FailingEncoderMw {
    fail_write: bool,
    fail_finish: bool,
}

impl Middleware for FailingEncoderMw {
    fn phases(&self) -> Phases {
        Phases::RESPONSE_HEAD
    }

    fn on_response_head(
        &self,
        _is_head: bool,
        _extensions: &Extensions,
        _head: &mut ResponseHead,
    ) -> Option<Box<dyn BodyEncoder>> {
        Some(Box::new(FailingEncoder {
            fail_write: self.fail_write,
            fail_finish: self.fail_finish,
        }))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn unified_normalizer_and_stream_invariants() {
    enum SourceKind {
        ShortFull,
        ShortStreamUnderRun,
        PhpComplete,
        PhpTruncated,
        PhpStream,
    }
    struct Case {
        name: &'static str,
        kind: SourceKind,
        status: u16,
        is_head: bool,
        declared_len: Option<u64>,
        fail_write: bool,
        fail_finish: bool,
        want_err: Option<StatusCode>,
        want_status: StatusCode,
        want_cl: Option<&'static str>,
        want_body: &'static [u8],
        want_abort: bool,
        want_pending_before_abort: bool,
    }
    let cases = [
        Case {
            name: "short middleware response with status <200 normalizes to 502",
            kind: SourceKind::ShortFull,
            status: 103,
            is_head: false,
            declared_len: Some(5),
            fail_write: false,
            fail_finish: false,
            want_err: None,
            want_status: StatusCode::BAD_GATEWAY,
            want_cl: None,
            want_body: b"",
            want_abort: false,
            want_pending_before_abort: false,
        },
        Case {
            name: "HEAD response keeps known Content-Length without body on 200",
            kind: SourceKind::ShortFull,
            status: 200,
            is_head: true,
            declared_len: Some(42),
            fail_write: false,
            fail_finish: false,
            want_err: None,
            want_status: StatusCode::OK,
            want_cl: Some("42"),
            want_body: b"",
            want_abort: false,
            want_pending_before_abort: false,
        },
        Case {
            name: "HEAD 304 never emits Content-Length",
            kind: SourceKind::ShortFull,
            status: 304,
            is_head: true,
            declared_len: Some(42),
            fail_write: false,
            fail_finish: false,
            want_err: None,
            want_status: StatusCode::NOT_MODIFIED,
            want_cl: None,
            want_body: b"",
            want_abort: false,
            want_pending_before_abort: false,
        },
        Case {
            name: "middleware stream shorter than known_len yields pending before abort",
            kind: SourceKind::ShortStreamUnderRun,
            status: 200,
            is_head: false,
            declared_len: Some(10),
            fail_write: false,
            fail_finish: false,
            want_err: None,
            want_status: StatusCode::OK,
            want_cl: None,
            want_body: b"hello",
            want_abort: true,
            want_pending_before_abort: true,
        },
        Case {
            name: "one-shot encoder failure returns Err(500) refusal status",
            kind: SourceKind::PhpComplete,
            status: 200,
            is_head: false,
            declared_len: Some(5),
            fail_write: false,
            fail_finish: true,
            want_err: Some(StatusCode::INTERNAL_SERVER_ERROR),
            want_status: StatusCode::INTERNAL_SERVER_ERROR,
            want_cl: None,
            want_body: b"",
            want_abort: false,
            want_pending_before_abort: false,
        },
        Case {
            name: "truncated pre-head encoder write failure returns Err(500) refusal status",
            kind: SourceKind::PhpTruncated,
            status: 200,
            is_head: false,
            declared_len: None,
            fail_write: true,
            fail_finish: false,
            want_err: Some(StatusCode::INTERNAL_SERVER_ERROR),
            want_status: StatusCode::INTERNAL_SERVER_ERROR,
            want_cl: None,
            want_body: b"",
            want_abort: false,
            want_pending_before_abort: false,
        },
        Case {
            name: "stream finish encoder failure yields pending before abort",
            kind: SourceKind::PhpStream,
            status: 200,
            is_head: false,
            declared_len: Some(5),
            fail_write: false,
            fail_finish: true,
            want_err: None,
            want_status: StatusCode::OK,
            want_cl: None,
            want_body: b"",
            want_abort: true,
            want_pending_before_abort: true,
        },
    ];

    for case in cases {
        let chain = if case.fail_write || case.fail_finish {
            MiddlewareChain::new(vec![Arc::new(FailingEncoderMw {
                fail_write: case.fail_write,
                fail_finish: case.fail_finish,
            })])
        } else {
            MiddlewareChain::new(Vec::new())
        };
        let ext = Extensions::new();

        let mut head = ResponseHead::new(case.status);
        head.known_len = case.declared_len;
        let res = match case.kind {
            SourceKind::ShortFull | SourceKind::ShortStreamUnderRun => {
                let response = if matches!(case.kind, SourceKind::ShortFull) {
                    ShortResponse::full(head, Bytes::from_static(b"hello"))
                } else {
                    ShortResponse {
                        head,
                        body: Bytes::from_static(b"hel"),
                        rest: Some(Box::new(VecStream(vec![Ok(Bytes::from_static(b"lo"))]))),
                    }
                };
                build_short_response(
                    &chain,
                    WireProtocol::Http1,
                    case.is_head,
                    false,
                    ShortCircuit {
                        outer_depth: 0,
                        response,
                        extensions: ext,
                    },
                )
                .await
            }
            SourceKind::PhpComplete | SourceKind::PhpTruncated => {
                build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    case.is_head,
                    false,
                    &ext,
                    Start::Complete {
                        head,
                        body: Bytes::from_static(b"hello"),
                        truncated: matches!(case.kind, SourceKind::PhpTruncated),
                        needs_hop_strip: false,
                        trailers: None,
                    },
                )
                .await
            }
            SourceKind::PhpStream => {
                let (tx, rx) = mpsc::channel(4);
                tx.try_send(Chunk::Data(Bytes::from_static(b"hello")))
                    .unwrap();
                tx.try_send(Chunk::End(None)).unwrap();
                build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    case.is_head,
                    false,
                    &ext,
                    Start::Stream {
                        head,
                        rx,
                        needs_hop_strip: false,
                    },
                )
                .await
            }
        };

        if let Some(want_err) = case.want_err {
            assert_eq!(res.err(), Some(want_err), "{}", case.name);
            continue;
        }
        let resp = res.expect(case.name);
        assert_eq!(resp.status(), case.want_status, "{}", case.name);
        assert_eq!(
            resp.headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            case.want_cl,
            "{}",
            case.name
        );

        let body = drain_body(resp.into_body());
        assert_eq!(body.bytes, case.want_body, "{}", case.name);
        assert_eq!(body.aborted, case.want_abort, "{}", case.name);
        if case.want_pending_before_abort {
            assert!(
                body.pending_polls >= 1,
                "{}: expected flush yield before abort",
                case.name
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn complete_response_encoding_offloads_large_bodies() {
    use std::sync::Mutex;
    use std::thread::ThreadId;

    struct ThreadRecordingEncoder {
        seen: Arc<Mutex<Option<ThreadId>>>,
    }

    impl BodyEncoder for ThreadRecordingEncoder {
        fn encode(&mut self, chunk: &[u8], _mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()> {
            *self.seen.lock().unwrap() = Some(std::thread::current().id());
            out.extend_from_slice(chunk);
            Ok(())
        }
    }

    struct ThreadRecordingMw {
        seen: Arc<Mutex<Option<ThreadId>>>,
    }

    impl Middleware for ThreadRecordingMw {
        fn phases(&self) -> Phases {
            Phases::RESPONSE_HEAD
        }

        fn on_response_head(
            &self,
            _is_head: bool,
            _extensions: &Extensions,
            _head: &mut ResponseHead,
        ) -> Option<Box<dyn BodyEncoder>> {
            Some(Box::new(ThreadRecordingEncoder {
                seen: Arc::clone(&self.seen),
            }))
        }
    }

    struct Case {
        name: &'static str,
        size: usize,
        want_offloaded: bool,
    }
    let cases = [
        Case {
            name: "body at inline threshold encodes on the current thread",
            size: INLINE_ENCODE_MAX,
            want_offloaded: false,
        },
        Case {
            name: "body above inline threshold encodes on blocking pool thread",
            size: INLINE_ENCODE_MAX + 1,
            want_offloaded: true,
        },
    ];

    let current_tid = std::thread::current().id();
    for case in cases {
        let seen = Arc::new(Mutex::new(None));
        let chain = MiddlewareChain::new(vec![Arc::new(ThreadRecordingMw {
            seen: Arc::clone(&seen),
        })]);
        let payload = vec![b'a'; case.size];
        let resp = build_php_response(
            &chain,
            WireProtocol::Http1,
            false,
            false,
            &Extensions::new(),
            Start::Complete {
                head: ResponseHead::new(200),
                body: Bytes::from(payload.clone()),
                truncated: false,
                needs_hop_strip: false,
                trailers: None,
            },
        )
        .await
        .expect(case.name);
        let body = drain_body(resp.into_body());
        assert!(!body.aborted, "{}", case.name);
        assert_eq!(body.bytes, payload, "{}", case.name);
        let ran_on = seen.lock().unwrap().expect("encoder ran");
        assert_eq!(ran_on != current_tid, case.want_offloaded, "{}", case.name);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn hop_by_hop_connection_nominations_do_not_strip_middleware_headers() {
    use crate::middleware::{Peer, PeerAddr, RequestCtx};
    use http::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, VARY};
    use http::{HeaderMap, HeaderValue, Method, Uri, Version};

    struct Case {
        name: &'static str,
        connection: &'static str,
        extra_header: Option<(&'static str, &'static str)>,
        want_extra_present: bool,
    }
    let cases = [
        Case {
            name: "Connection nominating content-encoding and vary preserves Compress headers",
            connection: "content-encoding, vary",
            extra_header: None,
            want_extra_present: false,
        },
        Case {
            name: "Connection nominating application header strips it before Compress runs",
            connection: "x-hop",
            extra_header: Some(("x-hop", "secret")),
            want_extra_present: false,
        },
    ];

    let compress = Arc::new(crate::middleware::compress::Compress::new(
        crate::middleware::compress::resolve(crate::middleware::compress::Section {
            min_size: Some(16),
            ..Default::default()
        })
        .unwrap(),
    ));
    let chain = MiddlewareChain::new(vec![compress.clone() as Arc<dyn Middleware>]);

    let mut req_headers = HeaderMap::new();
    req_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
    let mut ctx = RequestCtx {
        method: Method::GET,
        uri: Uri::from_static("/"),
        version: Version::HTTP_11,
        headers: req_headers,
        peer: Peer {
            remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
            server: PeerAddr::Inet(([127, 0, 0, 1], 8000).into()),
            tls: None,
            received_at: 0.0,
        },
        extensions: Extensions::new(),
    };
    let _ = compress.on_request(&mut ctx);

    for case in cases {
        let mut head = ResponseHead::new(200);
        head.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        head.headers
            .insert(CONNECTION, HeaderValue::from_static(case.connection));
        if let Some((k, v)) = case.extra_header {
            head.headers.insert(
                http::header::HeaderName::from_static(k),
                HeaderValue::from_static(v),
            );
        }
        let resp = build_php_response(
            &chain,
            WireProtocol::Http1,
            false,
            false,
            &ctx.extensions,
            Start::Complete {
                head,
                body: Bytes::from(vec![b'a'; 128]),
                truncated: false,
                needs_hop_strip: true,
                trailers: None,
            },
        )
        .await
        .expect(case.name);

        assert_eq!(
            resp.headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "{}",
            case.name
        );
        assert!(
            resp.headers()
                .get(VARY)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("accept-encoding")),
            "{}: missing Vary: Accept-Encoding",
            case.name
        );
        assert!(
            !resp.headers().contains_key(CONNECTION),
            "{}: Connection must be stripped",
            case.name
        );
        if let Some((k, _)) = case.extra_header {
            assert_eq!(
                resp.headers().contains_key(k),
                case.want_extra_present,
                "{}",
                case.name
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stream_body_offloads_file_streams_and_selects_flush_modes() {
    use std::sync::Mutex;
    use std::thread::ThreadId;

    struct EncodeCall {
        mode: FlushMode,
        tid: ThreadId,
    }

    struct RecordingEncoder {
        calls: Arc<Mutex<Vec<EncodeCall>>>,
    }

    impl BodyEncoder for RecordingEncoder {
        fn encode(&mut self, chunk: &[u8], mode: FlushMode, out: &mut Vec<u8>) -> io::Result<()> {
            self.calls.lock().unwrap().push(EncodeCall {
                mode,
                tid: std::thread::current().id(),
            });
            out.extend_from_slice(chunk);
            Ok(())
        }
    }

    struct RecordingMw {
        calls: Arc<Mutex<Vec<EncodeCall>>>,
    }

    impl Middleware for RecordingMw {
        fn phases(&self) -> Phases {
            Phases::RESPONSE_HEAD
        }

        fn on_response_head(
            &self,
            _is_head: bool,
            _extensions: &Extensions,
            _head: &mut ResponseHead,
        ) -> Option<Box<dyn BodyEncoder>> {
            Some(Box::new(RecordingEncoder {
                calls: Arc::clone(&self.calls),
            }))
        }
    }

    async fn collect_body(mut body: ResponseBody) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            let data = frame
                .expect("stream frame ok")
                .into_data()
                .expect("data frame");
            out.extend_from_slice(&data);
        }
        out
    }

    enum StreamKind {
        MiddlewareKnownLen,
        MiddlewareUnknownLen,
        PhpSmall,
        PhpLarge,
    }
    struct Case {
        name: &'static str,
        kind: StreamKind,
        want_modes: &'static [FlushMode],
        want_offloaded: bool,
    }
    let cases = [
        Case {
            name: "middleware file stream with known length offloads and finishes on final chunk",
            kind: StreamKind::MiddlewareKnownLen,
            want_modes: &[FlushMode::None, FlushMode::Finish],
            want_offloaded: true,
        },
        Case {
            name: "middleware stream with unknown length offloads chunks and trailing finish",
            kind: StreamKind::MiddlewareUnknownLen,
            want_modes: &[FlushMode::None, FlushMode::None, FlushMode::Finish],
            want_offloaded: true,
        },
        Case {
            name: "small interactive php stream flushes inline per chunk",
            kind: StreamKind::PhpSmall,
            want_modes: &[FlushMode::Sync, FlushMode::Sync, FlushMode::Finish],
            want_offloaded: false,
        },
        Case {
            name: "large interactive php chunk offloads while keeping sync flush",
            kind: StreamKind::PhpLarge,
            want_modes: &[FlushMode::Sync, FlushMode::Finish],
            want_offloaded: true,
        },
    ];

    let current_tid = std::thread::current().id();
    for case in cases {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let chain = MiddlewareChain::new(vec![Arc::new(RecordingMw {
            calls: Arc::clone(&calls),
        })]);
        let (resp, expected) = match case.kind {
            StreamKind::MiddlewareKnownLen | StreamKind::MiddlewareUnknownLen => {
                let first = Bytes::from(vec![b'a'; 64]);
                let second = Bytes::from(vec![b'b'; 64]);
                let mut expected = first.to_vec();
                expected.extend_from_slice(&second);
                let mut head = ResponseHead::new(200);
                head.known_len = matches!(case.kind, StreamKind::MiddlewareKnownLen)
                    .then_some(expected.len() as u64);
                let resp = build_short_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    ShortCircuit {
                        outer_depth: 1,
                        response: ShortResponse {
                            head,
                            body: first,
                            rest: Some(Box::new(VecStream(vec![Ok(second)]))),
                        },
                        extensions: Extensions::new(),
                    },
                )
                .await
                .expect(case.name);
                (resp, expected)
            }
            StreamKind::PhpSmall => {
                let (tx, rx) = mpsc::channel(4);
                tx.try_send(Chunk::Data(Bytes::from_static(b"one")))
                    .unwrap();
                tx.try_send(Chunk::Data(Bytes::from_static(b"two")))
                    .unwrap();
                tx.try_send(Chunk::End(None)).unwrap();
                let resp = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &Extensions::new(),
                    Start::Stream {
                        head: ResponseHead::new(200),
                        rx,
                        needs_hop_strip: false,
                    },
                )
                .await
                .expect(case.name);
                (resp, b"onetwo".to_vec())
            }
            StreamKind::PhpLarge => {
                let big = vec![b'z'; INLINE_ENCODE_MAX + 1];
                let (tx, rx) = mpsc::channel(4);
                tx.try_send(Chunk::Data(Bytes::from(big.clone()))).unwrap();
                tx.try_send(Chunk::End(None)).unwrap();
                let resp = build_php_response(
                    &chain,
                    WireProtocol::Http1,
                    false,
                    false,
                    &Extensions::new(),
                    Start::Stream {
                        head: ResponseHead::new(200),
                        rx,
                        needs_hop_strip: false,
                    },
                )
                .await
                .expect(case.name);
                (resp, big)
            }
        };

        let got = collect_body(resp.into_body()).await;
        assert_eq!(got, expected, "{}", case.name);
        let recorded = calls.lock().unwrap();
        let got_modes: Vec<FlushMode> = recorded.iter().map(|c| c.mode).collect();
        assert_eq!(got_modes, case.want_modes, "{}", case.name);
        match case.kind {
            StreamKind::MiddlewareKnownLen | StreamKind::MiddlewareUnknownLen => {
                assert!(
                    recorded
                        .iter()
                        .all(|c| (c.tid != current_tid) == case.want_offloaded),
                    "{}: every middleware stream encode must offload",
                    case.name
                );
            }
            StreamKind::PhpSmall => {
                assert!(
                    recorded.iter().all(|c| c.tid == current_tid),
                    "{}: small interactive chunks must stay inline",
                    case.name
                );
            }
            StreamKind::PhpLarge => {
                assert_ne!(
                    recorded[0].tid, current_tid,
                    "{}: large php chunk must offload",
                    case.name
                );
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn http2_responder_preserves_trailer_header_omits_connection_and_emits_trailers() {
    let mut trailers = HeaderMap::new();
    trailers.insert("x-checksum", HeaderValue::from_static("deadbeef"));

    for wire in [WireProtocol::Http2, WireProtocol::Http3] {
        // 1. Trailers-only complete response.
        let mut head = ResponseHead::new(200);
        head.headers
            .insert(TRAILER, HeaderValue::from_static("x-checksum"));
        head.headers
            .insert(CONNECTION, HeaderValue::from_static("keep-alive"));
        let resp = build_php_response(
            &MiddlewareChain::new(Vec::new()),
            wire,
            false,
            true,
            &Extensions::new(),
            Start::Complete {
                head,
                body: Bytes::new(),
                truncated: false,
                needs_hop_strip: true,
                trailers: Some(trailers.clone()),
            },
        )
        .await
        .unwrap();
        assert!(!resp.headers().contains_key(CONNECTION));
        assert_eq!(
            resp.headers().get(TRAILER).and_then(|v| v.to_str().ok()),
            Some("x-checksum")
        );
        let drained = drain_body(resp.into_body());
        assert!(drained.bytes.is_empty());
        assert_eq!(drained.trailers, Some(trailers.clone()));
        assert!(!drained.aborted);

        // 2. Streamed body with Content-Length and trailers waits for Chunk::End(Some(trailers)).
        let (tx, rx) = mpsc::channel(4);
        tx.try_send(Chunk::Data(Bytes::from_static(b"hello")))
            .unwrap();
        tx.try_send(Chunk::End(Some(trailers.clone()))).unwrap();
        let mut cl_head = ResponseHead::new(200);
        cl_head.known_len = Some(5);
        let resp = build_php_response(
            &MiddlewareChain::new(Vec::new()),
            wire,
            false,
            false,
            &Extensions::new(),
            Start::Stream {
                head: cl_head,
                rx,
                needs_hop_strip: false,
            },
        )
        .await
        .unwrap();
        let drained = drain_body(resp.into_body());
        assert_eq!(drained.bytes, b"hello");
        assert_eq!(drained.trailers, Some(trailers.clone()));
        assert!(!drained.aborted);

        // 3. Compressed streamed body with trailers emits gzip data then trailers.
        let compress = Arc::new(crate::middleware::compress::Compress::new(
            crate::middleware::compress::resolve(crate::middleware::compress::Section {
                min_size: Some(8),
                ..Default::default()
            })
            .unwrap(),
        ));
        let chain = MiddlewareChain::new(vec![compress.clone() as Arc<dyn Middleware>]);
        let mut req_headers = HeaderMap::new();
        req_headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let mut ctx = RequestCtx {
            method: Method::GET,
            uri: Uri::from_static("/"),
            version: if wire == WireProtocol::Http3 {
                Version::HTTP_3
            } else {
                Version::HTTP_2
            },
            headers: req_headers,
            peer: Peer {
                remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
                server: PeerAddr::Inet(([127, 0, 0, 1], 8443).into()),
                tls: None,
                received_at: 0.0,
            },
            extensions: Extensions::new(),
        };
        let _ = compress.on_request(&mut ctx);
        let (tx, rx) = mpsc::channel(4);
        tx.try_send(Chunk::Data(Bytes::from(vec![b'a'; 64])))
            .unwrap();
        tx.try_send(Chunk::End(Some(trailers.clone()))).unwrap();
        let mut c_head = ResponseHead::new(200);
        c_head
            .headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let resp = build_php_response(
            &chain,
            wire,
            false,
            false,
            &ctx.extensions,
            Start::Stream {
                head: c_head,
                rx,
                needs_hop_strip: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            resp.headers()
                .get(http::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        let drained = drain_body(resp.into_body());
        assert!(!drained.bytes.is_empty());
        assert_eq!(drained.trailers, Some(trailers.clone()));
        assert!(!drained.aborted);

        // 4. Bodiless 204 and 304 drop trailers; 101 returns 502 without Connection: close.
        for status in [204, 304] {
            let resp = build_php_response(
                &MiddlewareChain::new(Vec::new()),
                wire,
                false,
                true,
                &Extensions::new(),
                Start::Complete {
                    head: ResponseHead::new(status),
                    body: Bytes::new(),
                    truncated: false,
                    needs_hop_strip: false,
                    trailers: Some(trailers.clone()),
                },
            )
            .await
            .unwrap();
            assert!(resp.body().is_end_stream());
            assert!(!resp.headers().contains_key(CONNECTION));
            assert!(drain_body(resp.into_body()).trailers.is_none());
        }
        let resp_101 = build_php_response(
            &MiddlewareChain::new(Vec::new()),
            wire,
            false,
            true,
            &Extensions::new(),
            Start::Complete {
                head: ResponseHead::new(101),
                body: Bytes::new(),
                truncated: false,
                needs_hop_strip: false,
                trailers: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(resp_101.status(), StatusCode::BAD_GATEWAY);
        assert!(!resp_101.headers().contains_key(CONNECTION));
        assert!(
            !refusal(StatusCode::BAD_REQUEST, wire)
                .headers()
                .contains_key(CONNECTION)
        );
    }
}

#[test]
fn response_slot_interim_and_start_cross_thread_stress() {
    const ITERS: u16 = if cfg!(miri) { 32 } else { 200 };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut slot = ResponseSlot::new();
    for i in 0..ITERS {
        let mut tx = HttpResponder::with_multiplexed(Arc::clone(&slot), false);
        let status = 200 + (i % 100);
        let handle = std::thread::spawn(move || {
            let mut h1 = HeaderMap::new();
            h1.insert(
                http::header::LINK,
                HeaderValue::from_static("</a.css>; rel=preload"),
            );
            let mut h2 = HeaderMap::new();
            h2.insert(
                http::header::LINK,
                HeaderValue::from_static("</b.js>; rel=preload"),
            );
            let _ = tx.send_interim(h1);
            let _ = tx.send_interim(h2);
            tx.send_error(status);
        });
        let (_, waker) = count_waker();
        let mut cx = Context::from_waker(&waker);
        let mut hints = 0usize;
        let got = loop {
            match slot.poll_event(&mut cx) {
                Poll::Ready(SlotEvent::Interim(_)) => hints += 1,
                Poll::Ready(SlotEvent::Start(res)) => break res,
                Poll::Pending => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "interim stress timed out on iteration {i}"
                    );
                    std::thread::yield_now();
                }
            }
        };
        handle.join().unwrap();
        assert_eq!(hints, 2, "all 103 hints must arrive strictly before Start");
        assert!(matches!(got, Ok(Start::Error(code)) if code == status));
        assert!(ResponseSlot::try_reset(&mut slot));
    }
}

#[test]
fn response_slot_try_reset_clears_cancelled_interim_and_waker_for_reuse() {
    let mut slot = ResponseSlot::new();

    // Phase A: unread interim head + registered waker + cancelled + pending Start payload.
    let mut tx = HttpResponder::with_multiplexed(Arc::clone(&slot), false);
    let mut stale_hint = HeaderMap::new();
    stale_hint.insert(
        http::header::LINK,
        HeaderValue::from_static("</stale.css>; rel=preload"),
    );
    tx.send_interim(stale_hint).unwrap();
    let (stale_count, stale_waker) = count_waker();
    let mut stale_cx = Context::from_waker(&stale_waker);
    assert!(slot.poll_recv(&mut stale_cx).is_pending());
    slot.cancel();
    tx.send_error(500);
    assert!(!ResponseSlot::try_reset(&mut slot));
    drop(tx);
    assert!(ResponseSlot::try_reset(&mut slot));

    // Phase B: reset while a stale waker is registered with sole Arc ownership.
    let (stale_event_count, stale_event_waker) = count_waker();
    let mut stale_event_cx = Context::from_waker(&stale_event_waker);
    assert!(slot.poll_event(&mut stale_event_cx).is_pending());
    assert!(ResponseSlot::try_reset(&mut slot));

    // Phase C: reused slot behaves cleanly with fresh interim hints, waker, and Start.
    assert!(!slot.is_cancelled());
    let mut tx = HttpResponder::with_multiplexed(Arc::clone(&slot), false);
    let (new_count, new_waker) = count_waker();
    let mut new_cx = Context::from_waker(&new_waker);
    assert!(slot.poll_event(&mut new_cx).is_pending());
    let mut fresh_hint = HeaderMap::new();
    fresh_hint.insert(
        http::header::LINK,
        HeaderValue::from_static("</fresh.css>; rel=preload"),
    );
    tx.send_interim(fresh_hint).unwrap();
    tx.send_error(201);
    assert_eq!(stale_count.0.load(Ordering::Relaxed), 1);
    assert_eq!(stale_event_count.0.load(Ordering::Relaxed), 0);
    assert_eq!(new_count.0.load(Ordering::Relaxed), 1);
    match slot.poll_event(&mut new_cx) {
        Poll::Ready(SlotEvent::Interim(h)) => {
            assert_eq!(
                h.get(http::header::LINK).and_then(|v| v.to_str().ok()),
                Some("</fresh.css>; rel=preload")
            );
        }
        _ => panic!("expected fresh interim hint"),
    }
    match slot.poll_event(&mut new_cx) {
        Poll::Ready(SlotEvent::Start(Ok(Start::Error(code)))) => assert_eq!(code, 201),
        _ => panic!("expected fresh Start::Error(201)"),
    }
    drop(tx);
    assert!(ResponseSlot::try_reset(&mut slot));
}
