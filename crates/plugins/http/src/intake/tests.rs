use crate::middleware::PeerAddr;
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::uri::Authority as UriAuthority;

use super::*;

fn peer() -> Peer {
    Peer {
        remote: PeerAddr::Inet(([127, 0, 0, 1], 40000).into()),
        server: PeerAddr::Inet(([127, 0, 0, 1], 8000).into()),
        tls: None,
        received_at: 1.5,
    }
}

#[test]
fn check_request_validates_host_and_body_cap() {
    struct Case {
        name: &'static str,
        version: Version,
        uri: &'static str,
        headers: &'static [(&'static str, &'static str)],
        superglobals: bool,
        max_body: usize,
        want_status: Option<u16>,
        want_authority: Option<&'static [u8]>,
        want_cl: Option<u64>,
    }
    let cases = [
        Case {
            name: "http11 requires host",
            version: Version::HTTP_11,
            uri: "/",
            headers: &[],
            superglobals: false,
            max_body: 1024,
            want_status: Some(400),
            want_authority: None,
            want_cl: None,
        },
        Case {
            name: "http11 rejects empty host",
            version: Version::HTTP_11,
            uri: "/",
            headers: &[("host", "   ")],
            superglobals: false,
            max_body: 1024,
            want_status: Some(400),
            want_authority: None,
            want_cl: None,
        },
        Case {
            name: "repeated host rejected",
            version: Version::HTTP_11,
            uri: "/",
            headers: &[("host", "a"), ("host", "b")],
            superglobals: false,
            max_body: 1024,
            want_status: Some(400),
            want_authority: None,
            want_cl: None,
        },
        Case {
            name: "http10 allows missing host",
            version: Version::HTTP_10,
            uri: "/ok",
            headers: &[],
            superglobals: false,
            max_body: 1024,
            want_status: None,
            want_authority: None,
            want_cl: None,
        },
        Case {
            name: "http11 absolute-form without host rejected",
            version: Version::HTTP_11,
            uri: "http://example.test/path",
            headers: &[],
            superglobals: false,
            max_body: 1024,
            want_status: Some(400),
            want_authority: None,
            want_cl: None,
        },
        Case {
            name: "http10 absolute-form without host uses uri authority",
            version: Version::HTTP_10,
            uri: "http://example.test/path",
            headers: &[],
            superglobals: false,
            max_body: 1024,
            want_status: None,
            want_authority: Some(b"example.test"),
            want_cl: None,
        },
        Case {
            name: "declared content-length over cap returns 413",
            version: Version::HTTP_11,
            uri: "/",
            headers: &[("host", "example.com"), ("content-length", "2048")],
            superglobals: false,
            max_body: 1024,
            want_status: Some(413),
            want_authority: None,
            want_cl: None,
        },
        Case {
            name: "valid http11 extracts host authority and parsed content-length",
            version: Version::HTTP_11,
            uri: "/",
            headers: &[
                ("host", "example.com:8080"),
                ("content-length", "512"),
                ("x_bad", "1"),
                ("x-good", "2"),
            ],
            superglobals: true,
            max_body: 1024,
            want_status: None,
            want_authority: Some(b"example.com:8080"),
            want_cl: Some(512),
        },
    ];

    for case in cases {
        let mut req = HttpRequest::builder()
            .version(case.version)
            .uri(case.uri)
            .body(())
            .unwrap();
        for &(k, v) in case.headers {
            req.headers_mut().append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        let (mut parts, ()) = req.into_parts();
        let res = check_request(&mut parts, case.superglobals, case.max_body);
        match case.want_status {
            Some(code) => {
                let status = res.expect_err(case.name);
                assert_eq!(status.as_u16(), code, "{}", case.name);
            }
            None => {
                let admitted = res.expect(case.name);
                let resolved = match &admitted.authority {
                    Authority::None => None,
                    Authority::HostHeader => {
                        parts.headers.get(HOST).map(|v| v.as_bytes().trim_ascii())
                    }
                    Authority::Explicit(a) => Some(a.as_str().as_bytes()),
                };
                assert_eq!(resolved, case.want_authority, "{}", case.name);
                assert_eq!(admitted.content_length, case.want_cl, "{}", case.name);
                if case.superglobals {
                    assert!(!parts.headers.contains_key("x_bad"), "{}", case.name);
                    assert!(parts.headers.contains_key("x-good"), "{}", case.name);
                }
            }
        }
    }
}

#[test]
fn headers_keep_the_per_name_wire_order() {
    let mut hdrs = HeaderMap::new();
    hdrs.append(
        HeaderName::from_static("x-probe"),
        HeaderValue::from_static("one"),
    );
    hdrs.append(
        HeaderName::from_static("accept"),
        HeaderValue::from_static("text/*"),
    );
    hdrs.append(
        HeaderName::from_static("x-probe"),
        HeaderValue::from_static("two"),
    );
    let mut req = HttpRequest::get("/a/b?x=1").body(()).unwrap();
    *req.headers_mut() = hdrs;
    let built = build_request(
        RequestCtx::new(req.into_parts().0, peer()),
        Authority::Explicit(UriAuthority::from_static("e2e")),
        ReadBody::default(),
    )
    .request;
    let probes: Vec<&[u8]> = built
        .headers
        .get_all("x-probe")
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    assert_eq!(probes, [&b"one"[..], &b"two"[..]]);
    assert_eq!(built.protocol, "HTTP/1.1");
    assert_eq!(built.authority_bytes(), Some(&b"e2e"[..]));
    assert_eq!(built.received_at, 1.5);

    let mut mixed = HeaderMap::new();
    for (name, val) in [
        ("x-zero", "0"),
        ("x_bad", "drop1"),
        ("x-first", "a"),
        ("x_bad", "drop2"),
        ("x-second", "b"),
        ("x-first", "c"),
    ] {
        mixed.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(val).unwrap(),
        );
    }
    drop_unsafe_field_names(&mut mixed);
    let keys: Vec<&str> = mixed.keys().map(HeaderName::as_str).collect();
    assert_eq!(keys, ["x-zero", "x-first", "x-second"]);
    let first_vals: Vec<&[u8]> = mixed
        .get_all("x-first")
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    assert_eq!(first_vals, [&b"a"[..], &b"c"[..]]);
}

/// PHP gets the origin-form view in `uri`; `target` keeps the absolute form and is None for the other forms. https://www.rfc-editor.org/rfc/rfc9112#section-3.2.2
#[test]
fn the_target_forms_map_to_uri_and_target() {
    struct Case {
        name: &'static str,
        method: &'static str,
        uri: &'static str,
        want_uri: &'static str,
        want_target: Option<&'static [u8]>,
    }
    let cases = [
        Case {
            name: "origin-form keeps the uri and has no target",
            method: "GET",
            uri: "/a/b?x=1",
            want_uri: "/a/b?x=1",
            want_target: None,
        },
        Case {
            name: "absolute-form yields an origin-form uri",
            method: "GET",
            uri: "http://h.example/admin?x=1",
            want_uri: "/admin?x=1",
            want_target: Some(b"http://h.example/admin?x=1"),
        },
        Case {
            name: "absolute-form without a path roots the uri",
            method: "GET",
            uri: "http://h.example?x=1",
            want_uri: "/?x=1",
            want_target: Some(b"http://h.example/?x=1"),
        },
        Case {
            name: "asterisk-form passes through",
            method: "OPTIONS",
            uri: "*",
            want_uri: "*",
            want_target: None,
        },
    ];
    for case in cases {
        let req = HttpRequest::builder()
            .method(case.method)
            .uri(case.uri)
            .body(())
            .unwrap();
        let built = build_request(
            RequestCtx::new(req.into_parts().0, peer()),
            Authority::None,
            ReadBody::default(),
        )
        .request;
        assert_eq!(built.uri.as_str(), case.want_uri, "{}", case.name);
        assert_eq!(built.target.as_deref(), case.want_target, "{}", case.name);
    }
}

#[test]
fn raw_body_buf_coalesces_small_frames_and_preserves_order() {
    struct Case {
        name: &'static str,
        frames: Vec<Vec<u8>>,
        want_part_lens: &'static [usize],
    }
    let cases = [
        Case {
            name: "empty body",
            frames: vec![],
            want_part_lens: &[],
        },
        Case {
            name: "single small frame stays inline",
            frames: vec![b"hello".to_vec()],
            want_part_lens: &[5],
        },
        Case {
            name: "small frames below threshold coalesce",
            frames: vec![b"abc".to_vec(), b"def".to_vec(), b"ghi".to_vec()],
            want_part_lens: &[9],
        },
        Case {
            name: "small frames crossing threshold flush and continue",
            frames: vec![
                vec![b'a'; COALESCE_MAX - 2],
                b"bcde".to_vec(),
                b"tail".to_vec(),
            ],
            want_part_lens: &[COALESCE_MAX + 2, 4],
        },
        Case {
            name: "small frame followed by large frame stays separate",
            frames: vec![b"head".to_vec(), vec![b'x'; COALESCE_MAX]],
            want_part_lens: &[4, COALESCE_MAX],
        },
        Case {
            name: "mixed large and small frames preserve exact byte order",
            frames: vec![
                vec![b'1'; COALESCE_MAX + 1],
                b"mid".to_vec(),
                vec![b'2'; COALESCE_MAX],
                b"end".to_vec(),
            ],
            want_part_lens: &[COALESCE_MAX + 1, 3, COALESCE_MAX, 3],
        },
    ];
    for case in cases {
        let want: Vec<u8> = case.frames.iter().flatten().copied().collect();
        let mut buf = RawBodyBuf::default();
        for frame in case.frames {
            buf.push(Bytes::from(frame));
        }
        let chunks = buf.into_chunks();
        assert_eq!(chunks.len(), want.len(), "{}", case.name);
        let got_part_lens: Vec<usize> = chunks.parts().iter().map(|p| p.len()).collect();
        assert_eq!(got_part_lens, case.want_part_lens, "{}", case.name);
        let mut got = Vec::with_capacity(want.len());
        for slice in chunks.parts() {
            got.extend_from_slice(slice);
        }
        assert_eq!(got, want, "{}", case.name);
    }

    let first = Bytes::from(b"head".to_vec());
    let first_ptr = first.as_ptr();
    let second = Bytes::from(vec![b'x'; COALESCE_MAX]);
    let second_ptr = second.as_ptr();
    let mut buf = RawBodyBuf::default();
    buf.push(first);
    buf.push(second);
    let chunks = buf.into_chunks();
    let parts = chunks.parts();
    assert_eq!(parts.len(), 2);
    assert_eq!(
        parts[0].as_ptr(),
        first_ptr,
        "small first frame must move without copy when second frame is large"
    );
    assert_eq!(parts[1].as_ptr(), second_ptr);
}

#[test]
fn http2_check_and_build_request_mapping() {
    struct Case {
        name: &'static str,
        method: &'static str,
        uri: &'static str,
        hosts: &'static [&'static str],
        want_status: Option<u16>,
        want_authority: Option<&'static [u8]>,
        want_uri: &'static str,
        want_target: Option<&'static [u8]>,
    }
    let cases = [
        Case {
            name: "authority only sets Explicit authority and :path target",
            method: "GET",
            uri: "https://example.test:8443/items?a=1",
            hosts: &[],
            want_status: None,
            want_authority: Some(b"example.test:8443"),
            want_uri: "/items?a=1",
            want_target: None,
        },
        Case {
            name: "matching authority and Host succeeds with authority precedence",
            method: "GET",
            uri: "https://EXAMPLE.test:8443/ok",
            hosts: &["example.test:8443"],
            want_status: None,
            want_authority: Some(b"EXAMPLE.test:8443"),
            want_uri: "/ok",
            want_target: None,
        },
        Case {
            name: "mismatching host rejected with 400",
            method: "GET",
            uri: "https://example.test:8443/ok",
            hosts: &["other.test:8443"],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "mismatching port rejected with 400",
            method: "GET",
            uri: "https://example.test:8443/ok",
            hosts: &["example.test:443"],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "empty Host rejected with 400",
            method: "GET",
            uri: "https://example.test/ok",
            hosts: &["  "],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "userinfo in authority rejected with 400",
            method: "GET",
            uri: "https://user@example.test/ok",
            hosts: &[],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "userinfo in Host rejected with 400",
            method: "GET",
            uri: "/ok",
            hosts: &["user@example.test"],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "Host without authority uses HostHeader",
            method: "GET",
            uri: "/only-host",
            hosts: &["host.test:8080"],
            want_status: None,
            want_authority: Some(b"host.test:8080"),
            want_uri: "/only-host",
            want_target: None,
        },
        Case {
            name: "missing authority and Host rejected with 400",
            method: "OPTIONS",
            uri: "*",
            hosts: &[],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "OPTIONS asterisk with Host succeeds",
            method: "OPTIONS",
            uri: "*",
            hosts: &["example.test:8443"],
            want_status: None,
            want_authority: Some(b"example.test:8443"),
            want_uri: "*",
            want_target: None,
        },
        Case {
            name: "non-numeric port in authority rejected with 400",
            method: "GET",
            uri: "https://example.test:bogus/ok",
            hosts: &[],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "overflowing port in authority rejected with 400",
            method: "GET",
            uri: "https://example.test:99999/ok",
            hosts: &[],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "trailing colon empty port in authority rejected with 400",
            method: "GET",
            uri: "https://example.test:/ok",
            hosts: &[],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "bogus authority port with matching host rejected with 400",
            method: "GET",
            uri: "https://example.test:bogus/ok",
            hosts: &["example.test"],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "empty host with port in Host rejected with 400",
            method: "GET",
            uri: "/ok",
            hosts: &[":80"],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "percent-encoded host rejected with 400",
            method: "GET",
            uri: "/ok",
            hosts: &["example%2ecom"],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "CONNECT uses authority as target",
            method: "CONNECT",
            uri: "tunnel.example:443",
            hosts: &[],
            want_status: None,
            want_authority: Some(b"tunnel.example:443"),
            want_uri: "/",
            want_target: Some(b"tunnel.example:443"),
        },
        Case {
            name: "CONNECT without authority rejected with 400",
            method: "CONNECT",
            uri: "/nope",
            hosts: &[],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
        Case {
            name: "non-CONNECT without path_and_query rejected with 400",
            method: "GET",
            uri: "example.test:443",
            hosts: &[],
            want_status: Some(400),
            want_authority: None,
            want_uri: "",
            want_target: None,
        },
    ];

    for version in [Version::HTTP_2, Version::HTTP_3] {
        let want_protocol = if version == Version::HTTP_2 {
            "HTTP/2.0"
        } else {
            "HTTP/3.0"
        };
        for case in &cases {
            let mut req = HttpRequest::builder()
                .method(case.method)
                .version(version)
                .uri(case.uri)
                .body(())
                .unwrap();
            for &h in case.hosts {
                req.headers_mut()
                    .append(HOST, HeaderValue::from_str(h).unwrap());
            }
            let (mut parts, ()) = req.into_parts();
            let res = check_request(&mut parts, false, 1024);
            match case.want_status {
                Some(code) => {
                    assert_eq!(res.expect_err(case.name).as_u16(), code, "{}", case.name);
                }
                None => {
                    let admitted = res.expect(case.name);
                    let built = build_request(
                        RequestCtx::new(parts, peer()),
                        admitted.authority,
                        ReadBody::default(),
                    )
                    .request;
                    assert_eq!(built.protocol, want_protocol, "{}", case.name);
                    assert_eq!(
                        built.authority_bytes(),
                        case.want_authority,
                        "{}",
                        case.name
                    );
                    assert_eq!(built.uri.as_str(), case.want_uri, "{}", case.name);
                    assert_eq!(built.target.as_deref(), case.want_target, "{}", case.name);
                }
            }
        }
    }
}
