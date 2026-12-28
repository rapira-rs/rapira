use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use http::Method;
use http::header::{HeaderName, HeaderValue};
use rapira_config::Mode;
use tests::wire::submit;
use tests::{Resp, drain_resp, req};

use crate::harness::{Spawn, diagnostics, fixture_path, scratch_dir};

fn send(addr: SocketAddr, method: Method, target: &str, headers: &[(&str, &str)]) -> Resp {
    let mut r = req(target);
    *r.method_mut() = method;
    for &(name, value) in headers {
        r.headers_mut().append(
            HeaderName::from_bytes(name.as_bytes()).expect("header name"),
            HeaderValue::from_str(value).expect("header value"),
        );
    }
    let resp = drain_resp(submit(addr, r).expect("submit request"));
    assert!(
        resp.ended && !resp.truncated,
        "incomplete HTTP response for {target}: ended={}, truncated={}, head={:?}",
        resp.ended,
        resp.truncated,
        resp.head
    );
    resp
}

struct RawResp {
    status: u16,
    head: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn has_vary_accept_encoding(&self) -> bool {
        self.headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("vary") && v.to_ascii_lowercase().contains("accept-encoding")
        })
    }
}

/// Sends an HTTP/1.1 request with `Connection: close` over a raw TCP socket and reads through EOF so stray payload bytes on `HEAD` and `304` are not hidden by a client body parser.
fn send_raw_no_body(
    addr: SocketAddr,
    method: Method,
    target: &str,
    headers: &[(&str, &str)],
) -> RawResp {
    let mut stream = TcpStream::connect(addr).expect("connect raw tcp");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let mut raw_req =
        format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for &(name, value) in headers {
        raw_req.push_str(name);
        raw_req.push_str(": ");
        raw_req.push_str(value);
        raw_req.push_str("\r\n");
    }
    raw_req.push_str("\r\n");
    stream.write_all(raw_req.as_bytes()).expect("write raw req");

    let mut wire = Vec::new();
    stream
        .take(64 * 1024)
        .read_to_end(&mut wire)
        .expect("read raw response through EOF");
    let split = wire
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response header terminator");
    let head = String::from_utf8_lossy(&wire[..split]).into_owned();
    let body = wire[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    let mut parsed_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            parsed_headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    RawResp {
        status,
        head,
        headers: parsed_headers,
        body,
    }
}

fn gunzip(data: &[u8]) -> Vec<u8> {
    let mut dec = flate2::read::GzDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).expect("valid gzip stream");
    out
}

fn unzstd(data: &[u8]) -> Vec<u8> {
    zstd::stream::decode_all(data).expect("valid zstd stream")
}

/// The dispatcher can append a file slice after any non-final write.
#[test]
fn compress_middleware_negotiates_and_encodes_php_responses() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("compress/worker.php"))
        .http_extra("middleware = [\"compress\"]\n[http.compress]\nmin_size = 64")
        .spawn();
    let expected_text = "hello rapira compression ".repeat(100);

    struct Case {
        name: &'static str,
        target: &'static str,
        accept: Option<&'static str>,
        want_encoding: Option<&'static str>,
        want_etag: Option<&'static str>,
        want_body: String,
    }
    let cases = [
        Case {
            name: "zstd preferred over gzip on equal quality",
            target: "/?case=text",
            accept: Some("gzip, zstd"),
            want_encoding: Some("zstd"),
            want_etag: Some("W/\"v1\""),
            want_body: expected_text.clone(),
        },
        Case {
            name: "gzip selected when client requests gzip only",
            target: "/?case=text",
            accept: Some("gzip"),
            want_encoding: Some("gzip"),
            want_etag: Some("W/\"v1\""),
            want_body: expected_text.clone(),
        },
        Case {
            name: "quality weights select gzip over lower-q zstd",
            target: "/?case=text",
            accept: Some("zstd;q=0.5, gzip;q=0.9"),
            want_encoding: Some("gzip"),
            want_etag: Some("W/\"v1\""),
            want_body: expected_text.clone(),
        },
        Case {
            name: "q=0 disables encoding",
            target: "/?case=text",
            accept: Some("gzip;q=0, zstd;q=0"),
            want_encoding: None,
            want_etag: Some("\"v1\""),
            want_body: expected_text.clone(),
        },
        Case {
            name: "response below min_size stays uncompressed",
            target: "/?case=small",
            accept: Some("gzip, zstd"),
            want_encoding: None,
            want_etag: None,
            want_body: "tiny".to_owned(),
        },
        Case {
            name: "incompressible MIME stays uncompressed",
            target: "/?case=binary",
            accept: Some("gzip, zstd"),
            want_encoding: None,
            want_etag: None,
            want_body: "B".repeat(4096),
        },
        Case {
            name: "pre-encoded response keeps existing content-encoding",
            target: "/?case=preencoded",
            accept: Some("gzip, zstd"),
            want_encoding: Some("br"),
            want_etag: None,
            want_body: "P".repeat(4096),
        },
        Case {
            name: "no-transform cache-control skips compression",
            target: "/?case=notransform",
            accept: Some("gzip, zstd"),
            want_encoding: None,
            want_etag: None,
            want_body: "N".repeat(4096),
        },
        Case {
            name: "streaming chunked PHP response compresses incrementally",
            target: "/?case=stream",
            accept: Some("gzip"),
            want_encoding: Some("gzip"),
            want_etag: None,
            want_body: format!("{}{}", "alpha-".repeat(200), "omega-".repeat(200)),
        },
    ];

    for case in cases {
        let headers: Vec<(&str, &str)> = case
            .accept
            .map(|v| vec![("Accept-Encoding", v)])
            .unwrap_or_default();
        let resp = send(srv.addr, Method::GET, case.target, &headers);
        assert_eq!(resp.status(), 200, "{}\n{}", case.name, diagnostics(&srv));
        assert_eq!(
            resp.header("content-encoding").as_deref(),
            case.want_encoding,
            "{}: head={:?}",
            case.name,
            resp.head
        );
        if let Some(etag) = case.want_etag {
            assert_eq!(
                resp.header("etag").as_deref(),
                Some(etag),
                "{}: head={:?}",
                case.name,
                resp.head
            );
        }
        if matches!(case.want_encoding, Some("gzip" | "zstd")) {
            let vary = resp.header("vary").unwrap_or_default();
            assert!(
                vary.to_ascii_lowercase().contains("accept-encoding"),
                "{}: missing Vary: Accept-Encoding in {:?}",
                case.name,
                resp.head
            );
        }
        let decoded = match case.want_encoding {
            Some("gzip") => gunzip(&resp.body),
            Some("zstd") => unzstd(&resp.body),
            _ => resp.body,
        };
        assert_eq!(
            String::from_utf8_lossy(&decoded),
            case.want_body,
            "{}",
            case.name
        );
    }

    // sendFile() transparently routes through BodyEncoder when compression is active.
    let file_path = srv.dir.join("http/large.txt");
    let file_contents = "sendfile-compressed-line\n".repeat(400);
    std::fs::write(&file_path, &file_contents).expect("write sendfile fixture");
    let resp = send(
        srv.addr,
        Method::GET,
        "/?case=sendfile",
        &[
            ("Accept-Encoding", "zstd"),
            ("X-Path", &file_path.display().to_string()),
        ],
    );
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.header("content-encoding").as_deref(), Some("zstd"));
    assert_eq!(resp.header("vary").as_deref(), Some("Accept-Encoding"));
    assert_eq!(String::from_utf8_lossy(&unzstd(&resp.body)), file_contents);

    struct Slice {
        name: &'static str,
        target: &'static str,
        suffix: &'static str,
    }
    for case in [
        Slice {
            name: "one write",
            target: "/?case=slice",
            suffix: "",
        },
        Slice {
            name: "non-final slice",
            target: "/?case=slice&suffix",
            suffix: "suffix",
        },
    ] {
        let resp = send(
            srv.addr,
            Method::GET,
            case.target,
            &[
                ("Accept-Encoding", "gzip"),
                ("X-Path", &file_path.display().to_string()),
            ],
        );
        assert_eq!(resp.status(), 200, "{}", case.name);
        assert_eq!(resp.header("content-encoding"), None, "{}", case.name);
        let expected = format!("{}{}", &file_contents[100..2148], case.suffix);
        assert_eq!(resp.body, expected.as_bytes(), "{}", case.name);
    }
}

#[test]
fn compression_preserves_the_bytes_that_php_hashed() {
    let srv = Spawn::http(Mode::Dispatcher, fixture_path("compress/worker.php"))
        .http_extra("middleware = [\"compress\"]")
        .spawn();
    struct Case {
        name: &'static str,
        encoding: &'static str,
    }
    for case in [
        Case {
            name: "content-digest",
            encoding: "gzip",
        },
        Case {
            name: "repr-digest",
            encoding: "zstd",
        },
    ] {
        let resp = send(
            srv.addr,
            Method::GET,
            &format!("/?case={}", case.name),
            &[("Accept-Encoding", case.encoding)],
        );
        assert_eq!(resp.status(), 200, "{}", case.name);
        assert_eq!(resp.header("content-encoding"), None, "{}", case.name);
        assert_eq!(resp.body, vec![b'D'; 4096], "{}", case.name);
        // SHA-256 of the 4096 bytes above.
        assert_eq!(
            resp.header(case.name).as_deref(),
            Some("sha-256=:Jn5dK7QhOL3yPMtfveoJOFFp3kxob3wSA0zNe7DGiZ0=:"),
            "{}",
            case.name
        );
    }
}

/// Onion order applies outer `compress` to inner `static` hits, while `static` outer to `compress` serves static hits uncompressed.
#[test]
fn compress_and_static_follow_config_onion_order() {
    let root = scratch_dir();
    let css = "body { color: red; }\n".repeat(200);
    let large_cached_css = "/* cached-200k */ body { color: blue; }\n".repeat(5_200);
    let disk_stream_css = "/* stream-300k */ body { color: green; }\n".repeat(7_600);
    std::fs::write(root.join("app.css"), &css).expect("write app.css");
    std::fs::write(root.join("cached.css"), &large_cached_css).expect("write cached.css");
    std::fs::write(root.join("stream.css"), &disk_stream_css).expect("write stream.css");

    struct Case {
        name: &'static str,
        order: &'static str,
        static_encoded: Option<&'static str>,
        php_encoded: Option<&'static str>,
    }
    let cases = [
        Case {
            name: "compress outside static compresses both static hits and PHP misses",
            order: "[\"compress\", \"static\"]",
            static_encoded: Some("gzip"),
            php_encoded: Some("gzip"),
        },
        Case {
            name: "static outside compress serves static hits raw and compresses PHP misses",
            order: "[\"static\", \"compress\"]",
            static_encoded: None,
            php_encoded: Some("gzip"),
        },
    ];

    for case in cases {
        let srv = Spawn::http(Mode::Dispatcher, fixture_path("compress/worker.php"))
            .http_extra(&format!(
                "middleware = {}\n[http.compress]\nmin_size = 64\n[http.static]\nroot = \"{}\"",
                case.order,
                root.display()
            ))
            .spawn();

        let static_resp = send(
            srv.addr,
            Method::GET,
            "/app.css",
            &[("Accept-Encoding", "gzip")],
        );
        assert_eq!(static_resp.status(), 200, "{}", case.name);
        assert_eq!(
            static_resp.header("content-encoding").as_deref(),
            case.static_encoded,
            "{}: static head={:?}",
            case.name,
            static_resp.head
        );
        let decoded = match case.static_encoded {
            Some("gzip") => gunzip(&static_resp.body),
            _ => static_resp.body,
        };
        assert_eq!(String::from_utf8_lossy(&decoded), css, "{}", case.name);

        if case.static_encoded.is_some() {
            for (target, expected, coding) in [
                ("/cached.css", &large_cached_css, "gzip"),
                ("/cached.css", &large_cached_css, "zstd"),
                ("/stream.css", &disk_stream_css, "gzip"),
                ("/stream.css", &disk_stream_css, "zstd"),
            ] {
                let resp = send(
                    srv.addr,
                    Method::GET,
                    target,
                    &[("Accept-Encoding", coding)],
                );
                assert_eq!(resp.status(), 200, "{target} ({coding})");
                assert_eq!(
                    resp.header("content-encoding").as_deref(),
                    Some(coding),
                    "{target} ({coding})"
                );
                let decoded = match coding {
                    "gzip" => gunzip(&resp.body),
                    "zstd" => unzstd(&resp.body),
                    _ => unreachable!(),
                };
                assert_eq!(
                    String::from_utf8_lossy(&decoded),
                    *expected,
                    "{target} ({coding})"
                );
            }
        }

        let php_resp = send(
            srv.addr,
            Method::GET,
            "/?case=text",
            &[("Accept-Encoding", "gzip")],
        );
        assert_eq!(php_resp.status(), 200, "{}", case.name);
        assert_eq!(
            php_resp.header("content-encoding").as_deref(),
            case.php_encoded,
            "{}: php head={:?}",
            case.name,
            php_resp.head
        );
        let decoded = match case.php_encoded {
            Some("gzip") => gunzip(&php_resp.body),
            Some("zstd") => unzstd(&php_resp.body),
            _ => php_resp.body,
        };
        assert_eq!(
            String::from_utf8_lossy(&decoded),
            "hello rapira compression ".repeat(100),
            "{}",
            case.name
        );
    }
}

#[test]
fn worker_head_omits_the_coding_when_php_discards_the_body() {
    let srv = Spawn::http(Mode::Worker, tests::fixture("worker/hello-worker.php"))
        .http_extra("middleware = [\"compress\"]\n[http.compress]\nmin_size = 64")
        .spawn();
    let headers = [("Accept-Encoding", "gzip")];
    struct Case {
        name: &'static str,
        target: String,
        encoding: Option<&'static str>,
    }
    for case in [
        Case {
            name: "short",
            target: "/".into(),
            encoding: None,
        },
        Case {
            name: "long",
            target: format!("/?q={}", "a".repeat(256)),
            encoding: Some("gzip"),
        },
    ] {
        let get = send(srv.addr, Method::GET, &case.target, &headers);
        let head = send_raw_no_body(srv.addr, Method::HEAD, &case.target, &headers);
        assert_eq!(get.status(), 200, "{}", case.name);
        assert_eq!(head.status, 200, "{}", case.name);
        assert_eq!(
            get.header("content-encoding").as_deref(),
            case.encoding,
            "{}",
            case.name
        );
        assert_eq!(head.header("content-encoding"), None, "{}", case.name);
        assert_eq!(head.header("content-length"), None, "{}", case.name);
        assert!(head.body.is_empty(), "{}", case.name);
    }
}

/// HEAD responses apply compression headers using the representation length and omit the uncompressed Content-Length.
#[test]
fn compress_middleware_handles_head_without_uncompressed_content_length() {
    let root = scratch_dir();
    let css = "body { color: red; }\n".repeat(200);
    std::fs::write(root.join("app.css"), &css).expect("write app.css");

    let srv = Spawn::http(Mode::Dispatcher, fixture_path("compress/worker.php"))
        .http_extra(&format!(
            "middleware = [\"compress\", \"static\"]\n[http.compress]\nmin_size = 64\n[http.static]\nroot = \"{}\"",
            root.display()
        ))
        .spawn();

    struct Case {
        name: &'static str,
        target: &'static str,
        accept: Option<&'static str>,
        want_encoding: Option<&'static str>,
        want_content_length: Option<&'static str>,
        want_etag: Option<&'static str>,
        match_get: bool,
    }
    let cases = [
        Case {
            name: "HEAD uses the size of the omitted body for min_size",
            target: "/?case=small",
            accept: Some("gzip"),
            want_encoding: None,
            want_content_length: None,
            want_etag: None,
            match_get: true,
        },
        Case {
            name: "HEAD compresses when omitted body exceeds min_size without Content-Length",
            target: "/?case=text",
            accept: Some("gzip"),
            want_encoding: Some("gzip"),
            want_content_length: None,
            want_etag: Some("W/\"v1\""),
            match_get: true,
        },
        Case {
            name: "HEAD on PHP response with gzip removes uncompressed content-length",
            target: "/?case=head_cl",
            accept: Some("gzip"),
            want_encoding: Some("gzip"),
            want_content_length: None,
            want_etag: Some("W/\"v1\""),
            match_get: false,
        },
        Case {
            name: "HEAD on static file with zstd uses file length and omits uncompressed content-length",
            target: "/app.css",
            accept: Some("zstd"),
            want_encoding: Some("zstd"),
            want_content_length: None,
            want_etag: None,
            match_get: false,
        },
        Case {
            name: "HEAD without Accept-Encoding keeps uncompressed content-length",
            target: "/?case=head_cl",
            accept: None,
            want_encoding: None,
            want_content_length: Some("2500"),
            want_etag: Some("\"v1\""),
            match_get: false,
        },
    ];

    for case in cases {
        let headers: Vec<(&str, &str)> = case
            .accept
            .map(|v| vec![("Accept-Encoding", v)])
            .unwrap_or_default();
        let resp = send_raw_no_body(srv.addr, Method::HEAD, case.target, &headers);
        if case.match_get {
            let get = send(srv.addr, Method::GET, case.target, &headers);
            assert_eq!(
                get.header("content-encoding").as_deref(),
                resp.header("content-encoding")
            );
            assert_eq!(get.header("vary").as_deref(), resp.header("vary"));
        }
        assert_eq!(resp.status, 200, "{}\n{}", case.name, diagnostics(&srv));
        assert!(
            resp.body.is_empty(),
            "{}: HEAD wire bytes after headers must be empty, got {:?}",
            case.name,
            resp.body
        );
        assert_eq!(
            resp.header("content-encoding"),
            case.want_encoding,
            "{}: head={:?}",
            case.name,
            resp.head
        );
        assert_eq!(
            resp.header("content-length"),
            case.want_content_length,
            "{}: head={:?}",
            case.name,
            resp.head
        );
        if let Some(etag) = case.want_etag {
            assert_eq!(
                resp.header("etag"),
                Some(etag),
                "{}: head={:?}",
                case.name,
                resp.head
            );
        }
        if case.want_encoding.is_some() {
            assert!(
                resp.has_vary_accept_encoding(),
                "{}: missing Vary: Accept-Encoding in {:?}",
                case.name,
                resp.head
            );
        }
    }
}

/// Static preconditions and byte ranges use the selected representation and keep Vary aligned with full responses.
#[test]
fn static_preconditions_and_ranges_use_the_selected_representation() {
    let root = scratch_dir();
    let css = "body { color: blue; }\n".repeat(200);
    std::fs::write(root.join("app.css"), &css).expect("write app.css");
    let png = vec![0x89u8; 4096];
    std::fs::write(root.join("logo.png"), &png).expect("write logo.png");

    let srv = Spawn::http(Mode::Dispatcher, fixture_path("compress/worker.php"))
        .http_extra(&format!(
            "middleware = [\"compress\", \"static\"]\n[http.compress]\nmin_size = 64\n[http.static]\nroot = \"{}\"",
            root.display()
        ))
        .spawn();

    let css_resp = send(
        srv.addr,
        Method::GET,
        "/app.css",
        &[("Accept-Encoding", "gzip")],
    );
    assert_eq!(css_resp.status(), 200);
    let css_weak_etag = css_resp.header("etag").expect("css etag");
    assert!(
        css_weak_etag.starts_with("W/\""),
        "css 200 etag={css_weak_etag}"
    );
    let css_strong_etag = css_weak_etag.strip_prefix("W/").unwrap().to_owned();
    let css_last_mod = css_resp.header("last-modified").expect("css last-modified");

    let identity = send(srv.addr, Method::GET, "/app.css", &[]);
    assert_eq!(
        identity.header("etag").as_deref(),
        Some(css_strong_etag.as_str())
    );
    for accept in [Some("gzip"), None] {
        let mut req_headers = vec![("Range", "bytes=0-3")];
        if let Some(enc) = accept {
            req_headers.push(("Accept-Encoding", enc));
        }
        let range = send(srv.addr, Method::GET, "/app.css", &req_headers);
        assert_eq!(range.status(), 206, "accept={accept:?}");
        assert_eq!(range.body, b"body", "accept={accept:?}");
        assert_eq!(
            range.header("etag").as_deref(),
            Some(css_strong_etag.as_str()),
            "accept={accept:?}"
        );
        assert_eq!(range.header("content-encoding"), None, "accept={accept:?}");
        assert_eq!(
            range.header("vary").as_deref(),
            Some("Accept-Encoding"),
            "accept={accept:?}"
        );
    }

    let resume = send(
        srv.addr,
        Method::GET,
        "/app.css",
        &[
            ("Accept-Encoding", "gzip"),
            ("If-Range", &css_strong_etag),
            ("Range", "bytes=0-3"),
        ],
    );
    assert_eq!(resume.status(), 200);
    assert_eq!(resume.header("etag"), Some(css_weak_etag.clone()));
    assert_eq!(gunzip(&resume.body), css.as_bytes());

    struct IfMatch {
        name: &'static str,
        method: Method,
        coding: &'static str,
    }
    for case in [
        IfMatch {
            name: "GET with gzip rejects the identity tag",
            method: Method::GET,
            coding: "gzip",
        },
        IfMatch {
            name: "HEAD with zstd rejects the identity tag",
            method: Method::HEAD,
            coding: "zstd",
        },
    ] {
        let response = send_raw_no_body(
            srv.addr,
            case.method,
            "/app.css",
            &[
                ("Accept-Encoding", case.coding),
                ("If-Match", &css_strong_etag),
            ],
        );
        assert_eq!(response.status, 412, "{}: {}", case.name, response.head);
        assert!(response.body.is_empty(), "{}", case.name);
    }
    let any = send(
        srv.addr,
        Method::GET,
        "/app.css",
        &[("Accept-Encoding", "gzip"), ("If-Match", "*")],
    );
    assert_eq!(any.status(), 200);
    assert_eq!(gunzip(&any.body), css.as_bytes());

    let png_resp = send(
        srv.addr,
        Method::GET,
        "/logo.png",
        &[("Accept-Encoding", "gzip")],
    );
    assert_eq!(png_resp.status(), 200);
    let png_strong_etag = png_resp.header("etag").expect("png etag");
    assert!(
        png_strong_etag.starts_with('"'),
        "png 200 etag={png_strong_etag}"
    );
    let png_range = send(
        srv.addr,
        Method::GET,
        "/logo.png",
        &[
            ("Accept-Encoding", "gzip"),
            ("If-Match", &png_strong_etag),
            ("If-Range", &png_strong_etag),
            ("Range", "bytes=0-3"),
        ],
    );
    assert_eq!(png_range.status(), 206);
    assert_eq!(png_range.body, &png[..4]);
    assert_eq!(
        png_range.header("etag").as_deref(),
        Some(png_strong_etag.as_str())
    );
    assert_eq!(png_range.header("content-encoding"), None);
    assert_eq!(png_range.header("vary"), None);

    struct Case {
        name: &'static str,
        target: &'static str,
        cond_header: &'static str,
        cond_value: String,
        accept: Option<&'static str>,
        want_etag: String,
        want_vary: bool,
    }
    let cases = [
        Case {
            name: "304 css via If-None-Match with gzip weakens etag and keeps Vary",
            target: "/app.css",
            cond_header: "If-None-Match",
            cond_value: css_weak_etag.clone(),
            accept: Some("gzip"),
            want_etag: css_weak_etag.clone(),
            want_vary: true,
        },
        Case {
            name: "304 css via If-Modified-Since with gzip weakens etag and keeps Vary",
            target: "/app.css",
            cond_header: "If-Modified-Since",
            cond_value: css_last_mod,
            accept: Some("gzip"),
            want_etag: css_weak_etag,
            want_vary: true,
        },
        Case {
            name: "304 css without Accept-Encoding keeps strong etag and keeps Vary",
            target: "/app.css",
            cond_header: "If-None-Match",
            cond_value: css_strong_etag.clone(),
            accept: None,
            want_etag: css_strong_etag,
            want_vary: true,
        },
        Case {
            name: "304 incompressible png with gzip keeps strong etag without Vary",
            target: "/logo.png",
            cond_header: "If-None-Match",
            cond_value: png_strong_etag.clone(),
            accept: Some("gzip"),
            want_etag: png_strong_etag,
            want_vary: false,
        },
    ];

    for case in cases {
        let mut headers = vec![(case.cond_header, case.cond_value.as_str())];
        if let Some(ae) = case.accept {
            headers.push(("Accept-Encoding", ae));
        }
        let resp = send_raw_no_body(srv.addr, Method::GET, case.target, &headers);
        assert_eq!(resp.status, 304, "{}: head={:?}", case.name, resp.head);
        assert!(
            resp.body.is_empty(),
            "{}: 304 wire bytes after headers must be empty, got {:?}",
            case.name,
            resp.body
        );
        assert_eq!(
            resp.header("content-encoding"),
            None,
            "{}: 304 must not set content-encoding",
            case.name
        );
        assert_eq!(
            resp.header("etag"),
            Some(case.want_etag.as_str()),
            "{}: head={:?}",
            case.name,
            resp.head
        );
        assert_eq!(
            resp.has_vary_accept_encoding(),
            case.want_vary,
            "{}: head={:?}",
            case.name,
            resp.head
        );
    }
}
