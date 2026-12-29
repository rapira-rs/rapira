use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http::Method;
use http::header::{CONTENT_LENGTH, HeaderName};

use super::body::{ChunkParts, InputBuffer};
use super::cgi::{STREAM_FLUSH_THRESHOLD, status_field_code};
use super::*;

struct TestResponder {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    log: Arc<Mutex<Vec<String>>>,
    streaming: bool,
    finished: bool,
}

impl Drop for TestResponder {
    fn drop(&mut self) {
        if self.streaming && !self.finished {
            self.log.lock().unwrap().push("abort".to_owned());
        }
    }
}

impl CgiResponder for TestResponder {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn respond(self: Box<Self>, head: ResponseHead, body: Vec<u8>, truncated: bool) {
        self.log.lock().unwrap().push(format!(
            "respond {} truncated={truncated} body={}",
            head.status,
            String::from_utf8_lossy(&body)
        ));
    }

    fn start_stream(
        &mut self,
        head: ResponseHead,
        declared_cl: Option<u64>,
        body: Vec<u8>,
    ) -> bool {
        if self.is_cancelled() {
            return false;
        }
        self.streaming = true;
        self.log.lock().unwrap().push(format!(
            "start {} cl={declared_cl:?} body={}",
            head.status,
            String::from_utf8_lossy(&body)
        ));
        true
    }

    fn write_chunk(&mut self, chunk: &[u8]) -> bool {
        if self.is_cancelled() {
            return false;
        }
        let entry = if chunk.len() > 64 {
            format!("chunk len={}", chunk.len())
        } else {
            format!("chunk {}", String::from_utf8_lossy(chunk))
        };
        self.log.lock().unwrap().push(entry);
        true
    }

    fn finish_stream(mut self: Box<Self>) {
        self.finished = true;
        self.log.lock().unwrap().push("finish".to_owned());
    }
}

pub(crate) fn responder(cancelled: bool) -> (Box<dyn CgiResponder>, Arc<Mutex<Vec<String>>>) {
    let ctl = controllable_responder();
    ctl.cancelled
        .store(cancelled, std::sync::atomic::Ordering::Relaxed);
    (ctl.responder, ctl.log)
}

struct ControllableResponder {
    responder: Box<dyn CgiResponder>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    log: Arc<Mutex<Vec<String>>>,
}

fn controllable_responder() -> ControllableResponder {
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    ControllableResponder {
        responder: Box::new(TestResponder {
            cancelled: Arc::clone(&cancelled),
            log: Arc::clone(&log),
            streaming: false,
            finished: false,
        }),
        cancelled,
        log,
    }
}

#[test]
fn status_field_code_takes_the_leading_integer() {
    assert_eq!(status_field_code(b"404"), Some(404));
    assert_eq!(status_field_code(b"404 Not Found"), Some(404));
    assert_eq!(status_field_code(b"  503   "), Some(503));
}

/// An unparseable or out-of-range value leaves the status unchanged; the caller drops the field in both cases.
#[test]
fn status_field_code_rejects_implausible_values() {
    assert_eq!(status_field_code(b""), None);
    assert_eq!(status_field_code(b"Not Found"), None);
    assert_eq!(status_field_code(b"99"), None);
    assert_eq!(status_field_code(b"600"), None);
    assert_eq!(status_field_code(b"70000"), None);
}

pub(crate) fn empty_request() -> Request {
    Request {
        method: Method::GET,
        uri: RequestUri::Static(""),
        target: None,
        authority: Authority::None,
        https: false,
        protocol: "HTTP/1.1",
        remote: Addr::Inet(([127, 0, 0, 1], 8080).into()),
        server: Addr::Inet(([127, 0, 0, 1], 8080).into()),
        tls: None,
        headers: RequestHeaders::new(),
        body: Chunks::default(),
        received_at: 0.0,
    }
}

fn head_of(status: u16, headers: &[(&str, &str)]) -> ResponseHead {
    let (resp, _log) = responder(false);
    let mut ex = CgiExchange::new(empty_request(), resp);
    let mut hdrs = ResponseHeaders::new();
    for (k, v) in headers {
        hdrs.append(
            HeaderName::from_bytes(k.as_bytes()).unwrap(),
            http::HeaderValue::from_str(v).unwrap(),
        );
    }
    ex.send_headers(|| (status, hdrs));
    ex.head.expect("send_headers records a head")
}

/// The seal publishes the reply once: a failure gets a 500 head when none was sent, a body cut mid-stream gets no content-length, and a refusal gets its status head.
#[test]
fn the_seal_applies_the_verdict_once() {
    struct Case {
        name: &'static str,
        /// The head the cycle committed before the seal.
        head: Option<u16>,
        body: &'static str,
        teardown_write: bool,
        seal: fn(&mut CgiExchange),
        want: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "a buffered reply ends as one response",
            head: Some(200),
            body: "ok",
            teardown_write: true,
            seal: |c| c.end(false),
            want: &["respond 200 truncated=false body=ok"],
        },
        Case {
            name: "a failure before any head sends a 500",
            head: None,
            body: "",
            teardown_write: false,
            seal: |c| c.end(true),
            want: &["respond 500 truncated=false body="],
        },
        Case {
            name: "a failure after teardown flush keeps the head and buffered body without truncation",
            head: Some(200),
            body: "ok",
            teardown_write: true,
            seal: |c| c.end(true),
            want: &["respond 200 truncated=false body=ok"],
        },
        Case {
            name: "a failure after a streamed body marks truncation",
            head: Some(200),
            body: "part",
            teardown_write: false,
            seal: |c| c.end(true),
            want: &["respond 200 truncated=true body=part"],
        },
        Case {
            name: "a second seal sends nothing",
            head: Some(200),
            body: "ok",
            teardown_write: true,
            seal: |c| {
                c.end(false);
                c.end(true);
            },
            want: &["respond 200 truncated=false body=ok"],
        },
        Case {
            name: "a refusal sends the status head",
            head: None,
            body: "",
            teardown_write: false,
            seal: |c| c.refuse(503),
            want: &["respond 503 truncated=false body="],
        },
    ];
    for case in cases {
        let (resp, log) = responder(false);
        let mut ex = CgiExchange::new(empty_request(), resp);
        if let Some(status) = case.head {
            ex.send_headers(|| (status, ResponseHeaders::new()));
        }
        if case.teardown_write {
            ex.begin_teardown();
        }
        if !case.body.is_empty() {
            assert_eq!(
                ex.write_body(case.body.as_bytes(), || 200),
                Ok(case.body.len()),
                "{}",
                case.name
            );
        }
        (case.seal)(&mut ex);
        assert_eq!(log.lock().unwrap().as_slice(), case.want, "{}", case.name);
    }
}

#[test]
fn write_body_and_send_headers_invariants() {
    struct Case {
        name: &'static str,
        cancelled: bool,
        first_head: Option<u16>,
        second_head: Option<u16>,
        write: &'static [u8],
        fallback_status: u16,
        want_write_ok: bool,
        want_log: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "write_body commits implicit fallback status when no head was sent",
            cancelled: false,
            first_head: None,
            second_head: None,
            write: b"hi",
            fallback_status: 201,
            want_write_ok: true,
            want_log: &["respond 201 truncated=false body=hi"],
        },
        Case {
            name: "second send_headers is ignored after head is committed",
            cancelled: false,
            first_head: Some(202),
            second_head: Some(404),
            write: b"ok",
            fallback_status: 200,
            want_write_ok: true,
            want_log: &["respond 202 truncated=false body=ok"],
        },
        Case {
            name: "write_body on cancelled client returns Err and seals without truncation",
            cancelled: true,
            first_head: Some(200),
            second_head: None,
            write: b"drop",
            fallback_status: 200,
            want_write_ok: false,
            want_log: &["respond 200 truncated=false body="],
        },
    ];
    for case in cases {
        let (resp, log) = responder(case.cancelled);
        let mut ex = CgiExchange::new(empty_request(), resp);
        if let Some(s) = case.first_head {
            ex.send_headers(|| (s, ResponseHeaders::new()));
        }
        if let Some(s) = case.second_head {
            ex.send_headers(|| {
                assert!(
                    case.first_head.is_none(),
                    "{}: second send_headers must not invoke builder",
                    case.name
                );
                (s, ResponseHeaders::new())
            });
        }
        let res = ex.write_body(case.write, || case.fallback_status);
        assert_eq!(res.is_ok(), case.want_write_ok, "{}", case.name);
        ex.end(false);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            case.want_log,
            "{}",
            case.name
        );
    }
}

/// The `Status:` field sets the code, never reaches the client, and matches case-insensitively, because php-src passes the spelling of the app.
#[test]
fn commit_head_consumes_the_status_field() {
    let head = head_of(200, &[("status", "404 Not Found"), ("X-Keep", "kept")]);
    assert_eq!(head.status, 404);
    assert_eq!(head.headers.len(), 1);
    assert!(head.headers.contains_key(HeaderName::from_static("x-keep")));
}

/// The host still removes an unparseable `Status:` and invents no code. A forwarded `Status:` would put a literal `Status:` field on the wire.
#[test]
fn commit_head_drops_an_unparseable_status_without_changing_the_code() {
    let head = head_of(201, &[("Status", "NotFound")]);
    assert_eq!(head.status, 201);
    assert!(head.headers.is_empty());
}

/// RFC 3875 §6.3.3 makes `Status` the script's own result code, so it overrides the code php-src already recorded.
#[test]
fn commit_head_lets_the_status_field_override_the_recorded_code() {
    assert_eq!(head_of(500, &[("Status", "404")]).status, 404);
}

/// A read fills the buffer across the part boundaries and is short only at the end of the body.
#[test]
fn chunks_read_in_order_across_the_parts() {
    struct Case {
        name: &'static str,
        parts: &'static [&'static [u8]],
        /// The buffer length of each read, in order.
        reads: &'static [usize],
        /// The bytes that each read gives.
        want: &'static [&'static [u8]],
    }
    let cases = [
        Case {
            name: "a read crosses the seam between two parts",
            parts: &[b"abc", b"def"],
            reads: &[4, 4, 1],
            want: &[b"abcd", b"ef", b""],
        },
        Case {
            name: "a read longer than the rest gives the rest",
            parts: &[b"abc", b"def"],
            reads: &[2, 10, 4],
            want: &[b"ab", b"cdef", b""],
        },
        Case {
            name: "a zero-length read in the middle moves nothing",
            parts: &[b"abc", b"def"],
            reads: &[2, 0, 4],
            want: &[b"ab", b"", b"cdef"],
        },
        Case {
            name: "an empty part changes nothing",
            parts: &[b"abc", b"", b"def"],
            reads: &[4, 4],
            want: &[b"abcd", b"ef"],
        },
        Case {
            name: "an empty body reads nothing",
            parts: &[],
            reads: &[4],
            want: &[b""],
        },
    ];
    for case in cases {
        let mut body = CgiBody::from(Chunks::new(
            case.parts.iter().map(|p| Bytes::from_static(p)).collect(),
        ));
        let mut got: Vec<Vec<u8>> = Vec::new();
        for &n in case.reads {
            let mut buf = vec![0; n];
            let read = body.read_post(&mut buf);
            got.push(buf[..read].to_vec());
        }
        assert_eq!(got, case.want, "{}", case.name);
    }
}

#[test]
fn opening_input_does_not_consume_a_multipart_body() {
    let mut chunks = CgiBody::from(Chunks::new(vec![
        Bytes::from_static(b"hello "),
        Bytes::from_static(b"world"),
    ]));
    let mut cursor = chunks.cursor(BodyView::Input);
    let mut from_read = [0; 11];
    assert_eq!(chunks.read_post(&mut from_read), 11);
    assert_eq!(&from_read, b"hello world");
    assert_eq!(cursor.read(&mut [0; 16]), 0);
}

#[test]
fn failed_body_cursor_seek_keeps_existing_position() {
    struct Case {
        name: &'static str,
        offset: i64,
        whence: i32,
    }
    let cases = [
        Case {
            name: "negative SEEK_SET fails without moving cursor",
            offset: -1,
            whence: libc::SEEK_SET,
        },
        Case {
            name: "negative SEEK_CUR past start fails without moving cursor",
            offset: -10,
            whence: libc::SEEK_CUR,
        },
        Case {
            name: "unknown whence fails without moving cursor",
            offset: 0,
            whence: 99,
        },
    ];
    for case in cases {
        let mut chunks = CgiBody::from(Chunks::new(vec![
            Bytes::from_static(b"hello "),
            Bytes::from_static(b"world"),
        ]));
        let mut cursor = chunks.cursor(BodyView::Input);
        let mut head = [0u8; 6];
        assert_eq!(cursor.read(&mut head), 6, "{}", case.name);
        assert_eq!(cursor.seek(case.offset, case.whence), None, "{}", case.name);
        let mut tail = [0u8; 5];
        assert_eq!(cursor.read(&mut tail), 5, "{}", case.name);
        assert_eq!(&tail, b"world", "{}", case.name);
    }
}

#[test]
fn body_cursor_seek_and_buffer_transitions() {
    struct SeekCase {
        name: &'static str,
        view: BodyView,
        first_read: usize,
        offset: i64,
        whence: i32,
        want_pos: i64,
        second_read: usize,
        want_bytes: &'static [u8],
        want_fixed_len: Option<usize>,
    }
    let seek_cases = [
        SeekCase {
            name: "raw cursor SEEK_END reads the tail",
            view: BodyView::Raw,
            first_read: 0,
            offset: -5,
            whence: libc::SEEK_END,
            want_pos: 6,
            second_read: 5,
            want_bytes: b"world",
            want_fixed_len: Some(11),
        },
        SeekCase {
            name: "raw cursor SEEK_CUR rewinds across chunk boundary",
            view: BodyView::Raw,
            first_read: 8,
            offset: -4,
            whence: libc::SEEK_CUR,
            want_pos: 4,
            second_read: 4,
            want_bytes: b"o wo",
            want_fixed_len: Some(11),
        },
        SeekCase {
            name: "input cursor SEEK_SET past buffered bytes fills on read",
            view: BodyView::Input,
            first_read: 2,
            offset: 4,
            whence: libc::SEEK_SET,
            want_pos: 4,
            second_read: 5,
            // fill(5) advances buffered from 2 to 7, so offset 4..7 yields "o w".
            want_bytes: b"o w",
            want_fixed_len: None,
        },
        SeekCase {
            name: "input cursor SEEK_END uses currently buffered length",
            view: BodyView::Input,
            first_read: 4,
            offset: -2,
            whence: libc::SEEK_END,
            want_pos: 2,
            second_read: 4,
            want_bytes: b"llo ",
            want_fixed_len: None,
        },
    ];
    for case in seek_cases {
        let mut body = CgiBody::from(Chunks::new(vec![
            Bytes::from_static(b"hello "),
            Bytes::from_static(b"world"),
        ]));
        let mut cursor = body.cursor(case.view);
        assert_eq!(cursor.fixed_len(), case.want_fixed_len, "{}", case.name);
        if case.first_read > 0 {
            let mut head = vec![0; case.first_read];
            assert_eq!(cursor.read(&mut head), case.first_read, "{}", case.name);
        }
        assert_eq!(
            cursor.seek(case.offset, case.whence),
            Some(case.want_pos),
            "{}",
            case.name
        );
        let mut got = vec![0; case.second_read];
        let n = cursor.read(&mut got);
        assert_eq!(&got[..n], case.want_bytes, "{}", case.name);
    }

    // Form snapshot sees only already-buffered bytes; buffer_form moves the unread suffix,
    // and a second buffer_form or read_post on Fixed returns empty.
    let mut body = CgiBody::from(Chunks::new(vec![
        Bytes::from_static(b"a=1&"),
        Bytes::from_static(b"b=2&c=3"),
    ]));
    let mut input = body.cursor(BodyView::Input);
    let mut prefix = [0u8; 6];
    assert_eq!(input.read(&mut prefix), 6);
    assert_eq!(&prefix, b"a=1&b=");

    let mut warn_form = body.cursor(BodyView::Form);
    assert_eq!(warn_form.fixed_len(), Some(6));
    let mut buf = [0u8; 16];
    let n = warn_form.read(&mut buf);
    assert_eq!(&buf[..n], b"a=1&b=");

    body.buffer_form();
    let mut parsed = body.cursor(BodyView::Form);
    assert_eq!(parsed.fixed_len(), Some(5));
    let n = parsed.read(&mut buf);
    assert_eq!(&buf[..n], b"2&c=3");
    assert_eq!(body.read_post(&mut buf), 0);

    body.buffer_form();
    assert_eq!(body.cursor(BodyView::Input).read(&mut buf), 0);
    assert_eq!(BodyView::from_ffi(0), Some(BodyView::Raw));
    assert_eq!(BodyView::from_ffi(1), Some(BodyView::Input));
    assert_eq!(BodyView::from_ffi(2), Some(BodyView::Form));
    assert_eq!(BodyView::from_ffi(3), None);
}

#[test]
fn input_buffer_snapshot_take_unread_and_pending_fill_invariants() {
    // 1. After read_post empties frame 0, snapshot must emit zero empty frames.
    let mut buf = InputBuffer::default();
    buf.parts = ChunkParts::Many(vec![
        Bytes::from_static(b"aa"),
        Bytes::from_static(b"bbcc"),
        Bytes::from_static(b"dd"),
    ]);
    let mut post = [0u8; 2];
    assert_eq!(buf.read_post(&mut post), 2);
    assert_eq!(&post, b"aa");
    let empty_snap = buf.snapshot();
    assert!(empty_snap.is_empty());
    assert!(
        empty_snap.parts().is_empty(),
        "empty snapshot must not retain empty frames"
    );

    // Fill 2 bytes from frame 1 ("bb") while leaving "cc" unbuffered; snapshot must omit empty frame 0.
    buf.fill(2);
    let partial_snap = buf.snapshot();
    assert_eq!(partial_snap.len(), 2);
    assert!(
        partial_snap.parts().iter().all(|p| !p.is_empty()),
        "snapshot must omit empty frames: {:?}",
        partial_snap.parts()
    );

    // Partial read_post leaves pending ("c"), then fill re-inserts pending into Many and buffers it.
    let mut one = [0u8; 1];
    assert_eq!(buf.read_post(&mut one), 1);
    assert_eq!(&one, b"c");
    buf.fill(2);
    let after_pending = buf.snapshot();
    assert_eq!(after_pending.len(), 4);
    assert!(after_pending.parts().iter().all(|p| !p.is_empty()));

    // 2. Single frame: fill -> partial read_post -> fill promotes Single to Many cleanly.
    let mut single = CgiBody::from(Chunks::single(Bytes::from_static(b"abcdef")));
    let mut input = single.cursor(BodyView::Input);
    let mut head = [0u8; 2];
    assert_eq!(input.read(&mut head), 2);
    assert_eq!(&head, b"ab");
    let mut skipped = [0u8; 1];
    assert_eq!(single.read_post(&mut skipped), 1);
    assert_eq!(&skipped, b"c");
    let mut rest = [0u8; 8];
    let n = input.read(&mut rest);
    assert_eq!(&rest[..n], b"def");

    // 3. take_unread on unread Single and unread Many frames, plus mid-Many with existing cursor.
    let mut unread_single = CgiBody::from(Chunks::single(Bytes::from_static(b"solo")));
    let _ = unread_single.cursor(BodyView::Input);
    unread_single.buffer_form();
    let mut out = [0u8; 8];
    let n = unread_single.cursor(BodyView::Form).read(&mut out);
    assert_eq!(&out[..n], b"solo");

    let mut unread_many = CgiBody::from(Chunks::new(vec![
        Bytes::from_static(b"ab"),
        Bytes::from_static(b"cd"),
    ]));
    let _ = unread_many.cursor(BodyView::Input);
    unread_many.buffer_form();
    let n = unread_many.cursor(BodyView::Form).read(&mut out);
    assert_eq!(&out[..n], b"abcd");

    let mut mid = CgiBody::from(Chunks::new(vec![
        Bytes::from_static(b"11"),
        Bytes::from_static(b"2233"),
        Bytes::from_static(b"44"),
    ]));
    let mut post2 = [0u8; 2];
    assert_eq!(mid.read_post(&mut post2), 2);
    let mut retained = mid.cursor(BodyView::Input);
    // read_post consumed 2 bytes without buffering them, so reading 3 bytes triggers fill(3).
    let mut first = [0u8; 3];
    assert_eq!(retained.read(&mut first), 3);
    assert_eq!(&first, b"223");
    mid.buffer_form();
    let n = mid.cursor(BodyView::Form).read(&mut out);
    assert_eq!(&out[..n], b"344");
    // Existing cursor can rewind and re-read its buffered bytes without index corruption.
    assert_eq!(retained.seek(0, libc::SEEK_SET), Some(0));
    let n = retained.read(&mut out);
    assert_eq!(&out[..n], b"223");
}

#[test]
fn cgi_method_maps_all_standard_and_custom_methods() {
    struct Case {
        raw: &'static str,
        want: &'static [u8],
    }
    let cases = [
        Case {
            raw: "GET",
            want: b"GET",
        },
        Case {
            raw: "POST",
            want: b"POST",
        },
        Case {
            raw: "PUT",
            want: b"PUT",
        },
        Case {
            raw: "DELETE",
            want: b"DELETE",
        },
        Case {
            raw: "HEAD",
            want: b"HEAD",
        },
        Case {
            raw: "OPTIONS",
            want: b"OPTIONS",
        },
        Case {
            raw: "PATCH",
            want: b"PATCH",
        },
        Case {
            raw: "CONNECT",
            want: b"CONNECT",
        },
        Case {
            raw: "TRACE",
            want: b"TRACE",
        },
        Case {
            raw: "QUERY",
            want: b"QUERY",
        },
        Case {
            raw: "query",
            want: b"query",
        },
        Case {
            raw: "Custom-Long-Method-Name",
            want: b"Custom-Long-Method-Name",
        },
    ];
    for case in cases {
        let method = Method::from_bytes(case.raw.as_bytes()).unwrap();
        assert_eq!(cgi_method(&method).to_bytes(), case.want, "{}", case.raw);
    }
}

#[test]
fn parse_declared_content_length_rules() {
    struct Case {
        name: &'static str,
        values: &'static [&'static str],
        want: Option<u64>,
    }
    let cases = [
        Case {
            name: "absent header returns none",
            values: &[],
            want: None,
        },
        Case {
            name: "single decimal value parses",
            values: &["42"],
            want: Some(42),
        },
        Case {
            name: "surrounding ascii whitespace is trimmed",
            values: &["  128 \t "],
            want: Some(128),
        },
        Case {
            name: "zero is valid",
            values: &["0"],
            want: Some(0),
        },
        Case {
            name: "u64 max parses",
            values: &["18446744073709551615"],
            want: Some(u64::MAX),
        },
        Case {
            name: "overflow above u64 max returns none",
            values: &["18446744073709551616"],
            want: None,
        },
        Case {
            name: "empty value returns none",
            values: &[""],
            want: None,
        },
        Case {
            name: "plus sign returns none",
            values: &["+10"],
            want: None,
        },
        Case {
            name: "negative value returns none",
            values: &["-1"],
            want: None,
        },
        Case {
            name: "non-digit returns none",
            values: &["10b"],
            want: None,
        },
        Case {
            name: "identical duplicate values parse",
            values: &["10", " 10 "],
            want: Some(10),
        },
        Case {
            name: "conflicting duplicate values return none",
            values: &["10", "20"],
            want: None,
        },
        Case {
            name: "valid followed by invalid returns none",
            values: &["10", "bad"],
            want: None,
        },
    ];
    for case in cases {
        let mut headers = ResponseHeaders::new();
        for &v in case.values {
            headers.append(CONTENT_LENGTH, http::HeaderValue::from_str(v).unwrap());
        }
        assert_eq!(
            parse_declared_content_length(&headers),
            case.want,
            "{}",
            case.name
        );
    }
}

#[test]
fn flush_streaming_lifecycle_and_errors() {
    enum Op {
        Head(u16, &'static [(&'static str, &'static str)]),
        Write(&'static [u8]),
        Flush,
        Cancel,
        FinishResponse(bool),
        End(bool),
    }
    struct Case {
        name: &'static str,
        method: Method,
        ops: &'static [Op],
        want_ops_ok: &'static [bool],
        want_log: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "head-only flush starts stream and later writes flush cleanly",
            method: Method::GET,
            ops: &[
                Op::Head(200, &[("content-type", "text/event-stream")]),
                Op::Flush,
                Op::Write(b"a"),
                Op::Write(b"b"),
                Op::Flush,
                Op::Flush,
                Op::Write(b"c"),
                Op::End(false),
            ],
            want_ops_ok: &[true, true, true, true, true, true, true, true],
            want_log: &["start 200 cl=None body=", "chunk ab", "chunk c", "finish"],
        },
        Case {
            name: "flush without prior head uses fallback status",
            method: Method::GET,
            ops: &[Op::Flush, Op::End(false)],
            want_ops_ok: &[true, true],
            want_log: &["start 201 cl=None body=", "finish"],
        },
        Case {
            name: "error after flush drops trailing bytes and aborts stream",
            method: Method::GET,
            ops: &[
                Op::Head(200, &[]),
                Op::Write(b"sent"),
                Op::Flush,
                Op::Write(b"unsent"),
                Op::End(true),
            ],
            want_ops_ok: &[true, true, true, true, true],
            want_log: &["start 200 cl=None body=sent", "abort"],
        },
        Case {
            name: "error after head-only flush aborts stream",
            method: Method::GET,
            ops: &[Op::Head(200, &[]), Op::Flush, Op::End(true)],
            want_ops_ok: &[true, true, true],
            want_log: &["start 200 cl=None body=", "abort"],
        },
        Case {
            name: "finish_response after flush finishes stream and ignores later writes and flushes",
            method: Method::GET,
            ops: &[
                Op::Head(200, &[]),
                Op::Write(b"one"),
                Op::Flush,
                Op::Write(b"two"),
                Op::FinishResponse(false),
                Op::Write(b"after"),
                Op::Flush,
                Op::End(false),
            ],
            want_ops_ok: &[true, true, true, true, true, true, true, true],
            want_log: &["start 200 cl=None body=one", "chunk two", "finish"],
        },
        Case {
            name: "failed finish_response after flush aborts stream",
            method: Method::GET,
            ops: &[
                Op::Head(200, &[]),
                Op::Write(b"part"),
                Op::Flush,
                Op::FinishResponse(true),
                Op::End(true),
            ],
            want_ops_ok: &[true, true, true, true, true],
            want_log: &["start 200 cl=None body=part", "abort"],
        },
        Case {
            name: "cancelled client before flush returns Err without starting stream",
            method: Method::GET,
            ops: &[Op::Head(200, &[]), Op::Cancel, Op::Flush, Op::End(false)],
            want_ops_ok: &[true, true, false, true],
            want_log: &[],
        },
        Case {
            name: "cancelled client after flush aborts on next flush",
            method: Method::GET,
            ops: &[
                Op::Head(200, &[]),
                Op::Write(b"first"),
                Op::Flush,
                Op::Cancel,
                Op::Flush,
                Op::End(false),
            ],
            want_ops_ok: &[true, true, true, true, false, true],
            want_log: &["start 200 cl=None body=first", "abort"],
        },
        Case {
            name: "cancelled client after flush aborts on next write",
            method: Method::GET,
            ops: &[
                Op::Head(200, &[]),
                Op::Flush,
                Op::Cancel,
                Op::Write(b"x"),
                Op::End(false),
            ],
            want_ops_ok: &[true, true, true, false, true],
            want_log: &["start 200 cl=None body=", "abort"],
        },
        Case {
            name: "HEAD flush drops body bytes and preserves declared length",
            method: Method::HEAD,
            ops: &[
                Op::Head(200, &[("content-length", "11")]),
                Op::Write(b"ignored"),
                Op::Flush,
                Op::Write(b"more"),
                Op::End(false),
            ],
            want_ops_ok: &[true, true, true, true, true],
            want_log: &["start 200 cl=Some(11) body=", "finish"],
        },
        Case {
            name: "204 flush drops body bytes",
            method: Method::GET,
            ops: &[
                Op::Head(204, &[]),
                Op::Write(b"ignored"),
                Op::Flush,
                Op::Write(b"more"),
                Op::End(false),
            ],
            want_ops_ok: &[true, true, true, true, true],
            want_log: &["start 204 cl=None body=", "finish"],
        },
    ];

    for case in cases {
        let ControllableResponder {
            responder: resp,
            cancelled,
            log,
        } = controllable_responder();
        let mut req = empty_request();
        req.method = case.method.clone();
        let mut ex = CgiExchange::new(req, resp);
        let mut got_ok = Vec::new();
        for op in case.ops {
            let ok = match op {
                Op::Head(status, fields) => {
                    let mut hdrs = ResponseHeaders::new();
                    for (k, v) in *fields {
                        hdrs.append(
                            HeaderName::from_bytes(k.as_bytes()).unwrap(),
                            http::HeaderValue::from_str(v).unwrap(),
                        );
                    }
                    ex.send_headers(|| (*status, hdrs));
                    true
                }
                Op::Write(bytes) => ex.write_body(bytes, || 201).is_ok(),
                Op::Flush => ex.flush(|| 201),
                Op::Cancel => {
                    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                    true
                }
                Op::FinishResponse(failed) => {
                    ex.finish_response(*failed);
                    true
                }
                Op::End(errored) => {
                    ex.end(*errored);
                    true
                }
            };
            got_ok.push(ok);
        }
        assert_eq!(got_ok, case.want_ops_ok, "{}", case.name);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            case.want_log,
            "{}",
            case.name
        );
    }
}

#[test]
fn flush_streaming_content_length_enforcement() {
    struct Case {
        name: &'static str,
        cl_headers: &'static [&'static str],
        before_flush: &'static [u8],
        after_flush: &'static [&'static [u8]],
        want_log: &'static [&'static str],
    }
    let cases = [
        Case {
            name: "exact match on initial flush seals immediately",
            cl_headers: &["5"],
            before_flush: b"01234",
            after_flush: &[b"extra"],
            want_log: &["start 200 cl=Some(5) body=01234", "finish"],
        },
        Case {
            name: "overrun on initial flush truncates to declared length and seals",
            cl_headers: &["5"],
            before_flush: b"0123456789",
            after_flush: &[b"more"],
            want_log: &["start 200 cl=Some(5) body=01234", "finish"],
        },
        Case {
            name: "exact match across later writes coalesces and seals",
            cl_headers: &["5"],
            before_flush: b"01",
            after_flush: &[b"2", b"34", b"surplus"],
            want_log: &["start 200 cl=Some(5) body=01", "chunk 234", "finish"],
        },
        Case {
            name: "overrun on later write caps to remaining bytes and seals",
            cl_headers: &["5"],
            before_flush: b"012",
            after_flush: &[b"3456789", b"more"],
            want_log: &["start 200 cl=Some(5) body=012", "chunk 34", "finish"],
        },
        Case {
            name: "zero declared content-length seals immediately and drops later writes",
            cl_headers: &["0"],
            before_flush: b"ignored",
            after_flush: &[b"more"],
            want_log: &["start 200 cl=Some(0) body=", "finish"],
        },
        Case {
            name: "conflicting duplicate content-length falls back to chunked",
            cl_headers: &["3", "5"],
            before_flush: b"0123",
            after_flush: &[b"45"],
            want_log: &["start 200 cl=None body=0123", "chunk 45", "finish"],
        },
        Case {
            name: "invalid content-length falls back to chunked",
            cl_headers: &["abc"],
            before_flush: b"0123",
            after_flush: &[b"45"],
            want_log: &["start 200 cl=None body=0123", "chunk 45", "finish"],
        },
    ];
    for case in cases {
        let (resp, log) = responder(false);
        let mut ex = CgiExchange::new(empty_request(), resp);
        let mut hdrs = ResponseHeaders::new();
        for &cl in case.cl_headers {
            hdrs.append(CONTENT_LENGTH, http::HeaderValue::from_str(cl).unwrap());
        }
        ex.send_headers(|| (200, hdrs));
        if !case.before_flush.is_empty() {
            assert_eq!(
                ex.write_body(case.before_flush, || 200),
                Ok(case.before_flush.len()),
                "{}",
                case.name
            );
        }
        assert!(ex.flush(|| 200), "{}", case.name);
        for &chunk in case.after_flush {
            assert_eq!(
                ex.write_body(chunk, || 200),
                Ok(chunk.len()),
                "{}",
                case.name
            );
        }
        assert!(ex.flush(|| 200), "{}", case.name);
        ex.end(false);
        assert_eq!(
            log.lock().unwrap().as_slice(),
            case.want_log,
            "{}",
            case.name
        );
    }
}

#[test]
fn flush_streaming_coalesces_up_to_threshold_and_drains_large_writes() {
    let (resp, log) = responder(false);
    let mut ex = CgiExchange::new(empty_request(), resp);
    ex.send_headers(|| (200, ResponseHeaders::new()));
    assert!(ex.flush(|| 200));

    // Three 24 KiB writes coalesce to 48 KiB before the third crosses 64 KiB and drains.
    let part = vec![b'x'; 24 << 10];
    assert_eq!(ex.write_body(&part, || 200), Ok(part.len()));
    assert_eq!(ex.write_body(&part, || 200), Ok(part.len()));
    assert_eq!(log.lock().unwrap().as_slice(), &["start 200 cl=None body="]);
    assert_eq!(ex.write_body(&part, || 200), Ok(part.len()));
    assert_eq!(
        log.lock().unwrap().as_slice(),
        &["start 200 cl=None body=", "chunk len=49152"]
    );
    assert_eq!(ex.body.len(), 24 << 10);

    // Writes at or above STREAM_FLUSH_THRESHOLD flush the buffer and bypass buffering.
    let large = vec![b'y'; STREAM_FLUSH_THRESHOLD];
    assert_eq!(ex.write_body(&large, || 200), Ok(large.len()));
    assert!(ex.body.is_empty());
    assert_eq!(ex.write_body(&large, || 200), Ok(large.len()));
    assert!(ex.body.is_empty());
    ex.end(false);
    assert_eq!(
        log.lock().unwrap().as_slice(),
        &[
            "start 200 cl=None body=",
            "chunk len=49152",
            "chunk len=24576",
            "chunk len=65536",
            "chunk len=65536",
            "finish",
        ]
    );
}

#[test]
fn teardown_suppresses_implicit_flush_and_errored_streaming_writes() {
    // Unflushed response with teardown implicit flush stays buffered until end().
    let (resp, log) = responder(false);
    let mut ex = CgiExchange::new(empty_request(), resp);
    ex.begin_teardown();
    ex.mark_errored(true);
    assert!(!ex.head_committed());
    assert!(ex.flush(|| 200));
    assert!(!ex.head_committed());
    ex.end(true);
    assert_eq!(
        log.lock().unwrap().as_slice(),
        &["respond 500 truncated=false body="]
    );

    // Already-streaming errored exchange drops large teardown writes and aborts cleanly.
    let (resp, log) = responder(false);
    let mut ex = CgiExchange::new(empty_request(), resp);
    ex.send_headers(|| (200, ResponseHeaders::new()));
    assert!(ex.head_committed());
    assert_eq!(ex.write_body(b"sent", || 200), Ok(4));
    assert!(ex.flush(|| 200));
    ex.begin_teardown();
    ex.mark_errored(true);
    let big = vec![b'z'; STREAM_FLUSH_THRESHOLD + 1];
    assert_eq!(ex.write_body(&big, || 200), Ok(big.len()));
    assert!(ex.flush(|| 200));
    ex.end(true);
    assert_eq!(
        log.lock().unwrap().as_slice(),
        &["start 200 cl=None body=sent", "abort"]
    );
}

#[test]
fn teardown_write_body_reserves_exact_length() {
    let (resp, _log) = responder(false);
    let mut ex = CgiExchange::new(empty_request(), resp);
    ex.begin_teardown();
    assert_eq!(ex.write_body(b"ok", || 200), Ok(2));
    assert!(
        ex.body.capacity() < 4096,
        "teardown flush must not over-reserve 4 KiB; capacity={}",
        ex.body.capacity()
    );
}
