use connectrpc::ErrorCode;

use super::*;

fn base_call() -> Call {
    Call {
        method: Arc::from("rapira.test.v1.EchoService/Echo"),
        protocol: Protocol::Grpc,
        metadata: HeaderMap::new(),
        deadline: None,
        remote: Addr::Inet(([127, 0, 0, 1], 50051).into()),
        tls: None,
        message: Bytes::new(),
        received_at: 0.0,
    }
}

fn unary_state(reply: oneshot::Sender<UnaryReply>) -> CallState {
    CallState::new(base_call(), Reply::Unary(reply))
}

/// `from_bytes` takes the obs-text bytes that a client can send.
fn map(lines: &[(&'static str, &'static str)]) -> HeaderMap {
    lines
        .iter()
        .map(|&(k, v)| {
            let value = HeaderValue::from_bytes(v.as_bytes()).expect("a valid field value");
            (HeaderName::from_static(k), value)
        })
        .collect()
}

fn owned(fields: &[(&str, &[&[u8]])]) -> Vec<MetadataField> {
    let mut out = Vec::new();
    for (name, values) in fields {
        out.push(MetadataField {
            name: HeaderName::from_bytes(name.as_bytes()).unwrap(),
            values: values.iter().map(|value| value.to_vec()).collect(),
        });
    }
    out
}

#[test]
fn reserved_names_cover_the_transport() {
    struct Case {
        name: &'static str,
        header: &'static str,
        reserved: bool,
    }
    const CASES: &[Case] = &[
        Case {
            name: "grpc- prefix",
            header: "grpc-timeout",
            reserved: true,
        },
        Case {
            name: "grpc- prefix with -bin",
            header: "grpc-status-details-bin",
            reserved: true,
        },
        Case {
            name: "content- prefix",
            header: "content-type",
            reserved: true,
        },
        Case {
            name: "connect- prefix",
            header: "connect-timeout-ms",
            reserved: true,
        },
        Case {
            name: "trailer- prefix",
            header: "trailer-x",
            reserved: true,
        },
        Case {
            name: "te",
            header: "te",
            reserved: true,
        },
        Case {
            name: "trailer",
            header: "trailer",
            reserved: true,
        },
        Case {
            name: "host",
            header: "host",
            reserved: true,
        },
        Case {
            name: "connection",
            header: "connection",
            reserved: true,
        },
        Case {
            name: "keep-alive",
            header: "keep-alive",
            reserved: true,
        },
        Case {
            name: "proxy-connection",
            header: "proxy-connection",
            reserved: true,
        },
        Case {
            name: "transfer-encoding",
            header: "transfer-encoding",
            reserved: true,
        },
        Case {
            name: "upgrade",
            header: "upgrade",
            reserved: true,
        },
        Case {
            name: "accept-encoding",
            header: "accept-encoding",
            reserved: true,
        },
        Case {
            name: "application name",
            header: "user-agent",
            reserved: false,
        },
        Case {
            name: "x- name",
            header: "x-user",
            reserved: false,
        },
        Case {
            name: "authorization",
            header: "authorization",
            reserved: false,
        },
        Case {
            name: "grpc without the dash",
            header: "grpcx",
            reserved: false,
        },
        Case {
            name: "x-grpc-web",
            header: "x-grpc-web",
            reserved: false,
        },
    ];
    for c in CASES {
        assert_eq!(reserved(c.header), c.reserved, "{}", c.name);
    }
}

#[test]
fn context_metadata_filters_and_decodes() {
    struct Case {
        name: &'static str,
        headers: &'static [(&'static str, &'static str)],
        expected: &'static [(&'static str, &'static [&'static [u8]])],
    }
    // Sources: PROTOCOL-HTTP2 Requests (padded and unpadded -bin values, split on ",", duplicates joined with ","), grpc-go decodeMetadataHeader (an empty -bin value is an empty value), RFC 9110 5.6.1 (whitespace around the ","), RFC 4648 ("AP8" is 00 ff, "AQI" is 01 02).
    const CASES: &[Case] = &[
        Case {
            name: "application key kept",
            headers: &[("user-agent", "t/1")],
            expected: &[("user-agent", &[b"t/1"])],
        },
        Case {
            name: "repeats keep order",
            headers: &[("x-user", "a"), ("x-user", "b")],
            expected: &[("x-user", &[b"a", b"b"])],
        },
        Case {
            name: "unpadded -bin",
            headers: &[("x-trace-bin", "AP8")],
            expected: &[("x-trace-bin", &[b"\x00\xff"])],
        },
        Case {
            name: "padded -bin",
            headers: &[("x-pad-bin", "AP8=")],
            expected: &[("x-pad-bin", &[b"\x00\xff"])],
        },
        Case {
            name: "undecodable -bin dropped",
            headers: &[("x-bad-bin", "!!")],
            expected: &[],
        },
        Case {
            name: "comma-separated -bin values split",
            headers: &[("x-trace-bin", "AP8,AQI")],
            expected: &[("x-trace-bin", &[b"\x00\xff", b"\x01\x02"])],
        },
        Case {
            name: "comma-separated -bin values with a space split",
            headers: &[("x-trace-bin", "AP8, AQI")],
            expected: &[("x-trace-bin", &[b"\x00\xff", b"\x01\x02"])],
        },
        Case {
            name: "empty -bin value kept",
            headers: &[("x-token-bin", "")],
            expected: &[("x-token-bin", &[b""])],
        },
        Case {
            name: "empty -bin value between commas kept",
            headers: &[("x-trace-bin", "AP8,,AQI")],
            expected: &[("x-trace-bin", &[b"\x00\xff", b"", b"\x01\x02"])],
        },
        Case {
            name: "non-ASCII text value dropped",
            headers: &[("x-user", "a"), ("x-user", "\u{e9}")],
            expected: &[("x-user", &[b"a"])],
        },
        Case {
            name: "text value with a tab dropped",
            headers: &[("x-user", "a\tb"), ("x-user", "c")],
            expected: &[("x-user", &[b"c"])],
        },
        Case {
            name: "key with only a non-printable value absent",
            headers: &[("x-user", "\u{e9}")],
            expected: &[],
        },
        Case {
            name: "reserved names dropped",
            headers: &[("grpc-timeout", "1S"), ("te", "trailers")],
            expected: &[],
        },
    ];
    for c in CASES {
        let headers = map(c.headers);
        let bin = decode_context_bin(&headers);
        let mut got = Vec::new();
        for_each_context_field(&headers, &bin, |key, values| {
            got.push(MetadataField {
                name: HeaderName::from_bytes(key.as_bytes()).unwrap(),
                values: values.map(<[u8]>::to_vec).collect(),
            });
        });
        assert_eq!(got, owned(c.expected), "{}", c.name);
    }
}

#[test]
fn wire_trims_text_values() {
    struct Case {
        name: &'static str,
        field: (&'static str, &'static [u8]),
        expected: &'static str,
    }
    // Sources: PROTOCOL-HTTP2 Requests ("ASCII-Value should not have leading or trailing whitespace. If it contains leading or trailing whitespace, it may be stripped."), RFC 9113 8.2.1 (a field value must not start or end with whitespace), RFC 4648 ("IA" is one space).
    const CASES: &[Case] = &[
        Case {
            name: "leading space stripped",
            field: ("x-cost", b"  12.30"),
            expected: "12.30",
        },
        Case {
            name: "trailing space stripped",
            field: ("x-note", b"done "),
            expected: "done",
        },
        Case {
            name: "inner space kept",
            field: ("x-note", b"a b"),
            expected: "a b",
        },
        Case {
            name: "only spaces become empty",
            field: ("x-note", b"   "),
            expected: "",
        },
        Case {
            name: "-bin value is encoded, not trimmed",
            field: ("x-b-bin", b" "),
            expected: "IA",
        },
    ];
    for c in CASES {
        let (name, value) = c.field;
        let fields = [MetadataField {
            name: HeaderName::from_static(name),
            values: vec![value.to_vec()],
        }];
        let map = wire(&fields);
        assert_eq!(
            map.get(name).map(HeaderValue::as_bytes),
            Some(c.expected.as_bytes()),
            "{}",
            c.name
        );
    }
}

#[test]
fn error_detail_normalizes_type_url_and_base64() {
    struct Case {
        name: &'static str,
        protocol: Protocol,
        type_url: &'static [u8],
        value: &'static [u8],
        want_url: &'static str,
        want_value: &'static str,
    }
    // RFC 4648: 0a 01 78 is "CgF4", 00 ff is "AP8" (unpadded).
    const CASES: &[Case] = &[
        Case {
            name: "grpc keeps full googleapis type URL",
            protocol: Protocol::Grpc,
            type_url: b"type.googleapis.com/google.rpc.ErrorInfo",
            value: b"\x0a\x01x",
            want_url: "type.googleapis.com/google.rpc.ErrorInfo",
            want_value: "CgF4",
        },
        Case {
            name: "grpc-web keeps full type URL",
            protocol: Protocol::GrpcWeb,
            type_url: b"type.googleapis.com/google.rpc.BadRequest",
            value: b"\x00\xff",
            want_url: "type.googleapis.com/google.rpc.BadRequest",
            want_value: "AP8",
        },
        Case {
            name: "connect strips prefix up to last slash",
            protocol: Protocol::Connect,
            type_url: b"type.googleapis.com/google.rpc.ErrorInfo",
            value: b"\x0a\x01x",
            want_url: "google.rpc.ErrorInfo",
            want_value: "CgF4",
        },
        Case {
            name: "connect keeps bare type name without slash",
            protocol: Protocol::Connect,
            type_url: b"google.rpc.ErrorInfo",
            value: b"",
            want_url: "google.rpc.ErrorInfo",
            want_value: "",
        },
    ];
    for c in CASES {
        let got = normalize_error_detail(c.protocol, c.type_url, c.value);
        assert_eq!(got.type_url, c.want_url, "{}", c.name);
        assert_eq!(got.value.as_deref(), Some(c.want_value), "{}", c.name);
        assert!(got.debug.is_none(), "{}", c.name);
    }
}

enum Setup {
    Open,
    Responded,
    HostClosed,
}

enum Want {
    Stored {
        name: &'static str,
        value: &'static [u8],
    },
    BadField(&'static CStr),
    Finalized,
}

#[test]
fn add_validates_per_contract() {
    struct Case {
        name: &'static str,
        setup: Setup,
        trailer: bool,
        binary: bool,
        key: &'static [u8],
        value: &'static [u8],
        want: Want,
    }
    // Sources: ResponseMetadata.php, PROTOCOL-HTTP2 Header-Name (0-9 a-z _ - .). A bad field is a ValueError before any state check.
    const CASES: &[Case] = &[
        Case {
            name: "text header lower-cases",
            setup: Setup::Open,
            trailer: false,
            binary: false,
            key: b"X-Cost",
            value: b"2.7",
            want: Want::Stored {
                name: "x-cost",
                value: b"2.7",
            },
        },
        Case {
            name: "binary header keeps raw bytes",
            setup: Setup::Open,
            trailer: false,
            binary: true,
            key: b"x-tok-bin",
            value: b"\x00\xff",
            want: Want::Stored {
                name: "x-tok-bin",
                value: b"\x00\xff",
            },
        },
        Case {
            name: "text trailer goes to the trailer half",
            setup: Setup::Open,
            trailer: true,
            binary: false,
            key: b"x-t",
            value: b"w",
            want: Want::Stored {
                name: "x-t",
                value: b"w",
            },
        },
        Case {
            name: "reserved name refused",
            setup: Setup::Open,
            trailer: false,
            binary: false,
            key: b"grpc-status",
            value: b"0",
            want: Want::BadField(c"the metadata name is reserved for the transport"),
        },
        Case {
            name: "text method refuses -bin",
            setup: Setup::Open,
            trailer: false,
            binary: false,
            key: b"x-tok-bin",
            value: b"a",
            want: Want::BadField(
                c"a metadata name with the -bin suffix takes binary values: use addBinaryHeader() or addBinaryTrailer()",
            ),
        },
        Case {
            name: "binary method needs -bin",
            setup: Setup::Open,
            trailer: true,
            binary: true,
            key: b"x-tok",
            value: b"a",
            want: Want::BadField(c"a binary metadata name must have the -bin suffix"),
        },
        Case {
            name: "non-ASCII text value",
            setup: Setup::Open,
            trailer: true,
            binary: false,
            key: b"x-a",
            value: "é".as_bytes(),
            want: Want::BadField(c"a text metadata value must be printable ASCII"),
        },
        Case {
            name: "control byte in text value",
            setup: Setup::Open,
            trailer: true,
            binary: false,
            key: b"x-a",
            value: b"a\nb",
            want: Want::BadField(c"a text metadata value must be printable ASCII"),
        },
        Case {
            name: "empty text value",
            setup: Setup::Open,
            trailer: false,
            binary: false,
            key: b"x-a",
            value: b"",
            want: Want::Stored {
                name: "x-a",
                value: b"",
            },
        },
        Case {
            name: "plus in the name",
            setup: Setup::Open,
            trailer: false,
            binary: false,
            key: b"x+debug",
            value: b"a",
            want: Want::BadField(c"a metadata name must use only 0-9 a-z _ - ."),
        },
        Case {
            name: "exclamation mark in the name",
            setup: Setup::Open,
            trailer: true,
            binary: false,
            key: b"x!a",
            value: b"a",
            want: Want::BadField(c"a metadata name must use only 0-9 a-z _ - ."),
        },
        Case {
            name: "empty name",
            setup: Setup::Open,
            trailer: false,
            binary: false,
            key: b"",
            value: b"a",
            want: Want::BadField(c"the metadata name is not a valid header name"),
        },
        Case {
            name: "bad name wins over finalized",
            setup: Setup::Responded,
            trailer: false,
            binary: false,
            key: b"grpc-x",
            value: b"a",
            want: Want::BadField(c"the metadata name is reserved for the transport"),
        },
        Case {
            name: "after finalize",
            setup: Setup::Responded,
            trailer: false,
            binary: false,
            key: b"x-a",
            value: b"a",
            want: Want::Finalized,
        },
        Case {
            name: "after host close",
            setup: Setup::HostClosed,
            trailer: true,
            binary: false,
            key: b"x-a",
            value: b"a",
            want: Want::Finalized,
        },
    ];
    for c in CASES {
        let (tx, rx) = oneshot::channel();
        let mut st = unary_state(tx);
        let _rx = match c.setup {
            Setup::Responded => {
                // SAFETY: A unary reply never writes a stream.
                assert_eq!(unsafe { st.finish(Ok(&[])) }, Verb::Ok, "{}", c.name);
                Some(rx)
            }
            Setup::HostClosed => {
                drop(rx);
                None
            }
            Setup::Open => Some(rx),
        };
        let v = st.add(c.trailer, c.binary, c.key, c.value);
        match c.want {
            Want::Stored { name, value } => {
                assert_eq!(v, Verb::Ok, "{}", c.name);
                let half = if c.trailer {
                    st.trailers()
                } else {
                    st.headers()
                };
                assert_eq!(half, owned(&[(name, &[value])]), "{}", c.name);
            }
            Want::BadField(msg) => assert_eq!(v, Verb::BadField(msg), "{}", c.name),
            Want::Finalized => assert_eq!(v, Verb::Finalized, "{}", c.name),
        }
    }
}

#[test]
fn closing_before_a_unary_reply_discards_the_call() {
    let (tx, rx) = oneshot::channel();
    let mut call = unary_state(tx);
    drop(rx);
    // SAFETY: A unary reply never writes a stream.
    assert_eq!(unsafe { call.finish(Ok(b"late")) }, Verb::Discarded);
}

#[test]
fn shedding_a_call_returns_unavailable() {
    let (reply, mut response) = oneshot::channel();
    unary_state(reply).shed();
    let error = response.try_recv().unwrap().outcome.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);

    let (head, mut response) = oneshot::channel();
    let (parts, _body) = mpsc::channel(1);
    let reply = Reply::Stream(StreamReply::new(head, parts));
    CallState::new(base_call(), reply).shed();
    let error = response.try_recv().unwrap().unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
}

#[test]
fn end_on_closed_head_discards_stream_call() {
    let (head, head_rx) = oneshot::channel();
    let (parts, _parts_rx) = mpsc::channel(1);
    let mut call = CallState::new(base_call(), Reply::Stream(StreamReply::new(head, parts)));
    assert_eq!(call.begin(), Verb::Ok);
    drop(head_rx);
    // SAFETY: `commit` returns false on the closed head channel before `stream::send` runs.
    unsafe { call.end() };
    assert!(call.settled());
    assert!(call.cancelled());
}

#[test]
fn release_message_clears_request_bytes() {
    let (tx, _rx) = oneshot::channel();
    let mut call = base_call();
    call.message = Bytes::from_static(b"proto-bytes");
    let mut st = CallState::new(call, Reply::Unary(tx));
    assert_eq!(st.request().message.as_ref(), b"proto-bytes");
    st.release_message();
    assert!(st.request().message.is_empty());
}
